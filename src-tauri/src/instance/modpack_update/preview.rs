//! The preview of a platform modpack update, made without downloading the
//! archive.
//!
//! A downloaded archive is described by [`super::sources::remote_from_archive`]:
//! every override entry is extracted and hashed. The preview reads the central
//! directory instead (see [`super::range_zip`]), which has each entry's size
//! and CRC32 but no SHA-1, and keys the override files like this:
//!
//! * a local file (either variant) or the cached baseline copy of the path with
//!   the same size and CRC32 is that content: the entry takes the candidate's
//!   SHA-1;
//! * when the baseline has the path at the same size but nothing local can be
//!   checked against it, the entry is read and hashed for real;
//! * everything else differs from every candidate, so a key derived from path,
//!   CRC32 and size stands in. It is never equal to a real key.
//!
//! Files the merge needs the content of are fetched after the first comparison,
//! given their real key, and compared once more. The result is only a preview:
//! its files are [`FileSource::Listed`] and can never be applied. Confirming a
//! preview still downloads the whole archive, and [`accepts`] decides whether
//! the plan computed from that archive is the one the player looked at.

use super::diff::{ConflictKind, FileKey, DISABLED_SUFFIX};
use super::plan::{compare, finish, requires_reinstall, Prepared};
use super::plan::{compute_loader_change, LoaderChange};
use super::range_zip::{read_listing, LocalSource, RangeSource, ZipEntry, ZipListing};
use super::remote::{FileSource, RemoteFile, RemoteModpack};
use super::sources::{assemble_remote, ArchiveFacts, LatestVersion};
use crate::error::{USTBLError, USTBLResult};
use crate::instance::helpers::modpack::baseline::ModpackBaseline;
use crate::instance::helpers::modpack::misc::{is_launcher_metadata_path, is_update_state_path};
use crate::instance::helpers::modpack::multimc::profile::safe_relative;
use crate::instance::helpers::modpack::{base_store, text};
use crate::instance::models::misc::InstanceError;
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// The largest text file read through ranges to be merged.
const MAX_TEXT_BYTES: u64 = 64 * 1024 * 1024;

/// How many times fetched contents may change the comparison before the
/// preview gives up and leaves the exact path to decide.
const MAX_ROUNDS: usize = 8;

/// The files of the archive's override directories, by instance path. The
/// listing's counterpart of `list_override_entries`: later layers replace
/// earlier ones, launcher metadata is skipped, and symlinks and files in the\r\n/// update state directory are an error.
pub fn override_entries(
  listing: &ZipListing,
  overrides_paths: &[String],
  instance_name: &str,
) -> USTBLResult<BTreeMap<String, ZipEntry>> {
  let mut found = BTreeMap::new();
  for overrides_path in overrides_paths {
    let prefix = format!("{}/", overrides_path.trim_end_matches('/'));
    for entry in &listing.entries {
      let relative = match entry.name.strip_prefix(&prefix) {
        Some(relative) if !relative.is_empty() && !entry.is_dir() => relative.to_string(),
        _ => continue,
      };
      safe_relative(&relative)?;
      if entry.is_symlink() {
        return Err(USTBLError("Modpack symlinks are not supported".into()));
      }
      if is_update_state_path(&relative) {
        return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
      }
      if is_launcher_metadata_path(&relative, instance_name) {
        continue;
      }
      found.insert(relative, entry.clone());
    }
  }
  Ok(found)
}

/// The key standing in for an entry whose content is known to differ from
/// every local candidate. Forty hex digits like a real SHA-1, derived from
/// what the central directory says, so the same entry gets the same key
/// whenever it is read.
pub fn synthetic_key(path: &str, crc32: u32, size: u64) -> FileKey {
  let mut hasher = Sha1::new();
  hasher.update(b"ustbl-preview\0");
  hasher.update(path.as_bytes());
  hasher.update(b"\0");
  hasher.update(crc32.to_le_bytes());
  hasher.update(size.to_le_bytes());
  FileKey {
    sha1: hex::encode(hasher.finalize()),
    size,
  }
}

/// SHA-1 and CRC32 of a local file of exactly `size` bytes; `None` for any
/// other file or when it cannot be read.
fn probe(path: &Path, size: u64) -> Option<(String, u32)> {
  let meta = std::fs::metadata(path).ok()?;
  if !meta.is_file() || meta.len() != size {
    return None;
  }
  let mut file = File::open(path).ok()?;
  let (mut sha1, mut crc) = (Sha1::new(), crc32fast::Hasher::new());
  let mut buffer = vec![0u8; 64 * 1024];
  loop {
    let read = file.read(&mut buffer).ok()?;
    if read == 0 {
      break;
    }
    sha1.update(&buffer[..read]);
    crc.update(&buffer[..read]);
  }
  Some((hex::encode(sha1.finalize()), crc.finalize()))
}

/// What the mapping decided for one override entry.
#[derive(Debug, PartialEq, Eq)]
pub enum Mapped {
  /// The entry is this exact content.
  Same(FileKey),
  /// It may be the baseline's content and nothing local can say so: the
  /// entry has to be hashed for real.
  Unknown,
  /// It differs from every candidate.
  Different(FileKey),
}

/// Map one override entry to a key. `path` is the entry's instance path as
/// the archive spells it; the `.disabled` suffix of a disabled mod belongs to
/// the variant, not to the path the baseline knows.
fn map_entry(
  root: &Path,
  baseline: &BTreeMap<String, FileKey>,
  path: &str,
  entry: &ZipEntry,
) -> Mapped {
  let enabled = if path.to_lowercase().ends_with(DISABLED_SUFFIX) {
    &path[..path.len() - DISABLED_SUFFIX.len()]
  } else {
    path
  };
  let candidates = [
    root.join(enabled),
    root.join(format!("{enabled}{DISABLED_SUFFIX}")),
  ];
  let probes: Vec<(String, u32)> = candidates
    .iter()
    .filter_map(|candidate| probe(candidate, entry.size))
    .collect();
  if let Some((sha1, _)) = probes.iter().find(|(_, crc)| *crc == entry.crc32) {
    return Mapped::Same(FileKey {
      sha1: sha1.clone(),
      size: entry.size,
    });
  }
  if let Some(base) = baseline.get(enabled).filter(|base| base.size == entry.size) {
    let copy = base_store::load(root, &base.sha1)
      .ok()
      .flatten()
      .filter(|bytes| bytes.len() as u64 == base.size);
    match copy {
      Some(bytes) if crc32fast::hash(&bytes) == entry.crc32 => {
        return Mapped::Same(base.clone());
      }
      Some(_) => {}
      None => {
        // A local file that is the baseline would have been probed above and
        // its CRC32 told the entry apart from it.
        if !probes.iter().any(|(sha1, _)| *sha1 == base.sha1) {
          return Mapped::Unknown;
        }
      }
    }
  }
  Mapped::Different(synthetic_key(path, entry.crc32, entry.size))
}

/// Describe the version a listing stands for, the preview counterpart of
/// `remote_from_archive`. Fetches content only for entries the mapping cannot
/// settle from local state.
pub async fn preview_remote(
  facts: ArchiveFacts,
  latest: &LatestVersion,
  listing: &ZipListing,
  source: &dyn RangeSource,
  root: &Path,
  instance_name: &str,
  baseline: &ModpackBaseline,
) -> USTBLResult<RemoteModpack> {
  let entries = override_entries(listing, &facts.overrides_paths, instance_name)?;
  let baseline_keys: BTreeMap<String, FileKey> = baseline
    .files
    .iter()
    .filter_map(|file| file.key().map(|key| (file.path.clone(), key)))
    .collect();
  let root_owned = root.to_path_buf();
  let mapped = tokio::task::spawn_blocking(move || {
    entries
      .into_iter()
      .map(|(path, entry)| {
        let mapped = map_entry(&root_owned, &baseline_keys, &path, &entry);
        (path, entry, mapped)
      })
      .collect::<Vec<_>>()
  })
  .await
  .map_err(|e| USTBLError(e.to_string()))?;

  let mut overrides = Vec::with_capacity(mapped.len());
  let mut hashed = 0usize;
  for (path, entry, mapped) in mapped {
    let (key, exact) = match mapped {
      Mapped::Same(key) => (key, true),
      Mapped::Different(key) => (key, false),
      Mapped::Unknown => {
        hashed += 1;
        (listing.hash_entry(source, &entry).await?, true)
      }
    };
    overrides.push(RemoteFile {
      path,
      key,
      source: FileSource::Listed {
        entry: entry.name,
        exact,
      },
      disabled: false,
      once: false,
    });
  }
  log::info!(
    "modpack preview overrides: {} entries, {hashed} read for their hash",
    overrides.len()
  );
  let remote = assemble_remote(latest, facts, overrides);
  remote.validate(instance_name)?;
  Ok(remote)
}

/// A comparison against a preview remote.
pub struct PreviewRun {
  pub prepared: Prepared,
  pub remote: RemoteModpack,
  pub loader_change: Option<LoaderChange>,
}

/// Compare the instance with a preview remote the way the exact path compares
/// it with a full one. Conflicting text files need their content to merge: it
/// is read through `source`, the file gets its real key, and the comparison
/// runs again before the merge starts.
pub async fn run_preview(
  root: &Path,
  baseline: &ModpackBaseline,
  mut remote: RemoteModpack,
  listing: &ZipListing,
  source: &dyn RangeSource,
  fresh: bool,
) -> USTBLResult<PreviewRun> {
  if requires_reinstall(baseline, &remote, fresh) {
    // The exact path words this; the preview does not.
    return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
  }
  let loader_change = compute_loader_change(&baseline.loader, &remote.loader);
  let mut contents: BTreeMap<String, Vec<u8>> = BTreeMap::new();
  let mut fetched: BTreeSet<String> = BTreeSet::new();
  let mut rounds = 0;
  let compared = loop {
    let compared = compare(root, baseline, &remote).await?;
    if !compared.both_variants.is_empty() {
      return Err(InstanceError::ModpackUpdateBothVariants.into());
    }
    let wanted: Vec<String> = compared
      .diff
      .conflicts
      .iter()
      .filter(|conflict| {
        conflict.kind == ConflictKind::ModifiedLocallyChangedRemotely
          && text::is_text_path(&conflict.path, &[])
          && !fetched.contains(&conflict.path)
      })
      .map(|conflict| conflict.path.clone())
      .collect();
    if wanted.is_empty() {
      break compared;
    }
    rounds += 1;
    if rounds > MAX_ROUNDS {
      return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
    }
    for path in wanted {
      let file = remote
        .files
        .iter_mut()
        .find(|file| file.path == path)
        .ok_or(InstanceError::ModpackUpdateRemoteInvalid)?;
      let FileSource::Listed { entry, exact } = &mut file.source else {
        return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
      };
      let zip_entry = listing
        .find(entry)
        .ok_or(InstanceError::ModpackUpdateRemoteInvalid)?;
      let bytes = listing
        .read_entry_bytes(source, zip_entry, MAX_TEXT_BYTES)
        .await?;
      // The key follows the content that was read, never the other way round.
      file.key = FileKey {
        sha1: hex::encode(Sha1::digest(&bytes)),
        size: bytes.len() as u64,
      };
      *exact = true;
      if text::is_text_path(&path, &bytes) {
        contents.insert(path.clone(), bytes);
      }
      fetched.insert(path);
    }
    remote.path_index = Arc::new(OnceLock::new());
  };
  let prepared = finish(compared, root, &remote, &contents)?;
  Ok(PreviewRun {
    prepared,
    remote,
    loader_change,
  })
}

/// Describe the version a listing stands for, apply the player's optional
/// choice and plan the update: the same steps whether the bytes are read by
/// ranges or from the archive on disk.
#[allow(clippy::too_many_arguments)]
pub async fn preview_from_listing(
  facts: ArchiveFacts,
  latest: &LatestVersion,
  listing: &ZipListing,
  source: &dyn RangeSource,
  root: &Path,
  instance_name: &str,
  baseline: &ModpackBaseline,
  optional_choice: &[String],
  fresh: bool,
) -> USTBLResult<PreviewRun> {
  let mut remote = preview_remote(
    facts,
    latest,
    listing,
    source,
    root,
    instance_name,
    baseline,
  )
  .await?;
  super::optional::select(&mut remote, root, baseline, optional_choice);
  run_preview(root, baseline, remote, listing, source, fresh).await
}

/// What a player sees of a plan, and what applying it does, without the keys
/// of the files to write (those differ between a preview and a full plan by
/// design). Compared line by line, so a difference can be named.
pub fn shape(prepared: &Prepared, loader_change: &Option<LoaderChange>) -> Vec<String> {
  let size = |key: &Option<FileKey>| key.as_ref().map(|key| key.size);
  let mut lines = Vec::new();
  for (label, changes) in [
    ("change", &prepared.diff.changes),
    ("merged", &prepared.diff.auto_merged),
  ] {
    for change in changes {
      lines.push(format!(
        "{label}|{}|{:?}|{}|{:?}|{:?}",
        change.path,
        change.kind,
        change.restored,
        size(&change.remote),
        change.local_size
      ));
    }
  }
  for conflict in &prepared.diff.conflicts {
    lines.push(format!(
      "conflict|{}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{}",
      conflict.path,
      conflict.kind,
      conflict.baseline,
      conflict.local,
      size(&conflict.remote),
      conflict.remote_disabled,
      conflict.local_disabled,
      serde_json::to_string(&conflict.hunks).unwrap_or_default()
    ));
  }
  for path in &prepared.diff.already_current {
    lines.push(format!("current|{path}"));
  }
  for (path, disabled) in &prepared.variants {
    lines.push(format!("variant|{path}|{disabled}"));
  }
  for (path, dirs) in &prepared.prune_dirs {
    lines.push(format!("prune|{path}|{}", dirs.join(",")));
  }
  lines.push(format!("loader|{:?}", loader_change));
  if prepared.restore_components {
    lines.push("components|restore".to_string());
  }
  lines
}

/// Whether the plan computed from the downloaded archive is the one the player
/// confirmed. The confirmed hash came from a preview, whose keys differ from
/// the full plan's; so the preview is rebuilt from the archive now on disk
/// (through the same code, with the archive as the byte source). If that gives
/// the confirmed hash, the instance and the version are what the player looked
/// at; the full plan must then show them the same changes, conflicts and merges.
#[allow(clippy::too_many_arguments)]
pub async fn accepts(
  facts: ArchiveFacts,
  latest: &LatestVersion,
  archive: &Path,
  root: &Path,
  instance_name: &str,
  baseline: &ModpackBaseline,
  fresh: bool,
  optional_choice: &[String],
  confirmed: &str,
  full: &Prepared,
  full_loader_change: &Option<LoaderChange>,
) -> bool {
  let attempt = async {
    let source = LocalSource::new(PathBuf::from(archive));
    let listing = read_listing(&source).await?;
    preview_from_listing(
      facts,
      latest,
      &listing,
      &source,
      root,
      instance_name,
      baseline,
      optional_choice,
      fresh,
    )
    .await
  };
  let run = match attempt.await {
    Ok(run) => run,
    Err(error) => {
      log::info!("modpack update: preview cannot be rebuilt from the archive: {error:?}");
      return false;
    }
  };
  if run.prepared.plan_hash != confirmed {
    log::info!(
      "modpack update: rebuilt preview plan_hash={} differs from confirmed {confirmed}",
      run.prepared.plan_hash
    );
    return false;
  }
  let (previewed, applied) = (
    shape(&run.prepared, &run.loader_change),
    shape(full, full_loader_change),
  );
  if previewed != applied {
    let first = previewed
      .iter()
      .zip(&applied)
      .find(|(a, b)| a != b)
      .map(|(a, b)| format!("preview `{a}` vs full `{b}`"))
      .unwrap_or_else(|| format!("{} vs {} lines", previewed.len(), applied.len()));
    log::info!("modpack update: preview and full plan differ: {first}");
    return false;
  }
  true
}

#[cfg(test)]
mod tests;
