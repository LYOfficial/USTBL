//! Building the delta pack a version is published with.
//!
//! The pack holds each object once, as `objects/<sha1 of the content>`, so the
//! platform can index it and hand out single entries later. The bytes depend
//! only on the objects: entries are ordered by hash, timestamps are fixed and no
//! data descriptors are used. A pack that went missing from disk can therefore
//! be built again and still match the hash the platform was promised.

use super::manifest::PackObject;
use crate::error::{USTBLError, USTBLResult};
use crate::file_error::{tag, AtPath};
use crate::instance::modpack::core::baseline::hash_file;
use crate::utils::fs::ensure_no_reparse_point;
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;
use zip::result::ZipError;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, System, ZipArchive, ZipWriter};

/// A zip error; its I/O cases name `path`, the pack file being written or read.
fn zip_error(path: &Path) -> impl Fn(ZipError) -> USTBLError + '_ {
  move |error| match error {
    ZipError::Io(error) => USTBLError::from(tag(error, path, None)),
    other => other.into(),
  }
}

const COPY_BUFFER: usize = 256 * 1024;

/// Local header length `build_pack` writes for every entry: 30 fixed bytes +
/// the entry name + the ZIP64 extended field `large_file(true)` adds. The
/// extra field is 20 bytes (two sizes) while the entry's own offset still
/// fits in 32 bits, 28 bytes (plus that offset) once it does not (§5.2).
/// Entry names are `objects/<sha1 of the content>`; the
/// length only depends on the name and where the entry starts, never its
/// content. Measured against this crate's actual `zip` version; cross-check
/// against vUSTB's verify constant once it lands.
const LOCAL_HEADER_FIXED_LEN: u64 = 30;
const ZIP64_EXTRA_SHORT_LEN: u64 = 20;
const ZIP64_EXTRA_LONG_LEN: u64 = 28;
/// Entry offsets at or above this no longer fit the plain 32-bit field, so
/// `large_file(true)` widens the ZIP64 extra field to carry the offset too.
const ZIP64_OFFSET_THRESHOLD: u64 = 0xFFFF_FFFF;

/// `header_start` is the entry's own offset into the file, the quantity
/// §5.2's threshold is defined against (not, e.g., the central directory's
/// offset).
fn local_header_len(name: &str, header_start: u64) -> u64 {
  let extra = if header_start < ZIP64_OFFSET_THRESHOLD {
    ZIP64_EXTRA_SHORT_LEN
  } else {
    ZIP64_EXTRA_LONG_LEN
  };
  LOCAL_HEADER_FIXED_LEN + name.len() as u64 + extra
}

/// Everything §5.2 requires of one entry that can be read off its metadata
/// without decompressing it: a `objects/<sha1>` name that strictly follows
/// the previous one (so entries are sorted and no name repeats), no
/// encryption or data descriptor, a supported compression method, and a data
/// offset that follows from its own header length alone. Pulled out as a
/// pure function of plain facts so the structural rules are testable without
/// hand-crafting zip byte streams for each violation.
#[allow(clippy::too_many_arguments)]
fn entry_structurally_valid(
  name: &str,
  previous_name: Option<&str>,
  encrypted: bool,
  using_data_descriptor: bool,
  compression: CompressionMethod,
  header_start: u64,
  data_start: u64,
  expected_header_start: u64,
) -> bool {
  if name
    .strip_prefix("objects/")
    .filter(|sha1| sha1.len() == 40)
    .is_none()
  {
    return false;
  }
  if previous_name.is_some_and(|previous| previous >= name) {
    return false;
  }
  if encrypted || using_data_descriptor {
    return false;
  }
  if !matches!(
    compression,
    CompressionMethod::Stored | CompressionMethod::Deflated
  ) {
    return false;
  }
  if header_start != expected_header_start {
    return false;
  }
  data_start == header_start + local_header_len(name, header_start)
}

/// The whole-file sha1 and size of a pack that passed `verify_pack`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedPack {
  pub sha1: String,
  pub size: u64,
}

/// Write the pack for `objects` to `dest`. Every object is hashed on the way
/// in: a file that changed since it was scanned fails the build rather than
/// ending up under the wrong name.
///
/// The pack's own sha1 is not computed here: every pack goes through
/// `verify_pack` before it is used, and that read yields the hash. (Hashing
/// the bytes as they are written does not work: `ZipWriter` seeks back to
/// patch each entry's local header once its data is written.)
pub(super) fn build_pack(objects: &[PackObject], dest: &Path, root: &Path) -> USTBLResult<()> {
  let mut ordered: Vec<&PackObject> = objects.iter().collect();
  ordered.sort_by(|a, b| a.sha1.cmp(&b.sha1));
  for object in &ordered {
    if object.path.starts_with(root) {
      ensure_no_reparse_point(root, &object.path)
        .map_err(|error| tag(error, &object.path, Some(root)))?;
    }
  }

  let mut zip = ZipWriter::new(File::create(dest).at(dest)?);
  let mut buffer = vec![0u8; COPY_BUFFER];
  for object in ordered {
    let method = if object.stored {
      CompressionMethod::Stored
    } else {
      CompressionMethod::Deflated
    };
    let options = SimpleFileOptions::default()
      .compression_method(method)
      .last_modified_time(DateTime::default())
      .system(System::Unix)
      .unix_permissions(0o644)
      .large_file(true);
    zip
      .start_file(format!("objects/{}", object.sha1), options)
      .map_err(zip_error(dest))?;

    if object.path.starts_with(root) {
      ensure_no_reparse_point(root, &object.path)
        .map_err(|error| tag(error, &object.path, Some(root)))?;
    }
    let mut source = File::open(&object.path).at(&object.path)?;
    let mut hasher = Sha1::new();
    loop {
      let read = source.read(&mut buffer).at(&object.path)?;
      if read == 0 {
        break;
      }
      hasher.update(&buffer[..read]);
      zip.write_all(&buffer[..read]).at(dest)?;
    }
    if hex::encode(hasher.finalize()) != object.sha1 {
      return Err(USTBLError(format!(
        "文件在发布过程中发生了变化: {}",
        object.path.display()
      )));
    }
  }
  zip.finish().map_err(zip_error(dest))?.flush().at(dest)?;
  Ok(())
}

/// Build the pack again for an upload resumed after its pack went missing.
/// It has to come out as the pack the platform was promised; one that does
/// not is removed again. The result has passed `verify_pack`.
pub(super) fn rebuild_pack(
  objects: &[PackObject],
  dest: &Path,
  expected_sha1: &str,
  expected_size: u64,
  root: &Path,
) -> USTBLResult<()> {
  build_pack(objects, dest, root)?;
  let built = verify_pack(dest, None)?;
  if built.sha1 != expected_sha1 || built.size != expected_size {
    let _ = std::fs::remove_file(dest);
    return Err(USTBLError(
      "实例中的文件在上次发布后发生了变化，无法继续，请放弃这个任务后重新发布".into(),
    ));
  }
  Ok(())
}

/// The packs this process has already run the self-check on, keyed by path.
/// `ensure_pack` consults this before reading a pack back: a pack that was
/// just built and verified here does not need the second read, while a pack
/// resumed from disk after a restart (never marked) always gets it.
static VERIFIED_PACKS: LazyLock<Mutex<HashMap<PathBuf, (u64, SystemTime)>>> =
  LazyLock::new(|| Mutex::new(HashMap::new()));

/// Remember that this process verified the pack at `path` with this size and
/// modification time.
pub(super) fn mark_verified(path: &Path, size: u64, modified: SystemTime) {
  if let Ok(mut packs) = VERIFIED_PACKS.lock() {
    packs.insert(path.to_path_buf(), (size, modified));
  }
}

/// Whether the file at `path` is still exactly what this process verified:
/// same size, same modification time. A missing entry (a pack from an
/// earlier run) or any change answers no.
pub(super) fn is_verified(path: &Path) -> bool {
  let Ok(meta) = std::fs::metadata(path) else {
    return false;
  };
  let Ok(modified) = meta.modified() else {
    return false;
  };
  VERIFIED_PACKS
    .lock()
    .ok()
    .and_then(|packs| packs.get(path).copied())
    .is_some_and(|marked| marked == (meta.len(), modified))
}

/// Checks a pack against the rules `build_pack` guarantees and the server's
/// verify step relies on (§5.2, §8.2): entries sit back to back in sorted,
/// unique-name order with the central directory immediately after the last
/// one and no trailing comment; no entry is encrypted, uses a data
/// descriptor, or is compressed with anything but STORED/DEFLATE; each entry
/// decompresses to the sha1 its name promises and the CRC32 the central
/// directory records; data offsets follow from the local header length
/// alone; and, given `expected_sha1`, the whole file's sha1 matches it.
/// `None` is for a pack just built, whose sha1 is not known yet; the caller
/// then takes the returned one (and compares it itself where a record says
/// what it has to be). Used before the first upload, whenever the pack is
/// rebuilt during resume, and on a pack resumed from disk.
pub fn verify_pack(path: &Path, expected_sha1: Option<&str>) -> USTBLResult<VerifiedPack> {
  let bad = || USTBLError("本地包的内容校验未通过，无法继续，请放弃这个任务后重新发布".into());

  let (sha1, size) = hash_file(path)?;
  if expected_sha1.is_some_and(|expected| expected != sha1) {
    return Err(bad());
  }

  let mut zip = ZipArchive::new(File::open(path).at(path)?).map_err(zip_error(path))?;
  if !zip.comment().is_empty() {
    return Err(bad());
  }

  let mut expected_header_start = 0u64;
  let mut previous_name: Option<String> = None;
  for i in 0..zip.len() {
    let mut entry = zip.by_index(i)?;
    let name = entry.name().map_err(|_| bad())?.to_string();
    let data_start = entry.data_start().ok_or_else(bad)?;
    let object_sha1 = name
      .strip_prefix("objects/")
      .filter(|sha1| sha1.len() == 40)
      .ok_or_else(bad)?;
    if !entry_structurally_valid(
      &name,
      previous_name.as_deref(),
      entry.encrypted(),
      entry.flags().is_using_data_descriptor(),
      entry.compression(),
      entry.header_start(),
      data_start,
      expected_header_start,
    ) {
      return Err(bad());
    }
    previous_name = Some(name.clone());

    // `zip` checks the CRC32 itself (via `Crc32Reader`) as the entry is read
    // to the end; an I/O error here means the entry's CRC32 did not match the
    // central directory's record.
    let mut hasher = Sha1::new();
    let mut buffer = vec![0u8; COPY_BUFFER];
    loop {
      let read = entry.read(&mut buffer).map_err(|_| bad())?;
      if read == 0 {
        break;
      }
      hasher.update(&buffer[..read]);
    }
    if hex::encode(hasher.finalize()) != object_sha1 {
      return Err(bad());
    }

    expected_header_start = data_start + entry.compressed_size();
  }
  // The central directory starts right where the last entry's data ends.
  if !zip.is_empty() && zip.central_directory_start() != expected_header_start {
    return Err(bad());
  }
  Ok(VerifiedPack { sha1, size })
}

#[cfg(test)]
mod tests;
