//! Read component inputs from an archive or a staged installation.
use crate::error::{USTBLError, USTBLResult};
use crate::file_error::AtPath;
use crate::utils::fs::safe_relative;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use zip::ZipArchive;

fn invalid(message: impl std::fmt::Display) -> USTBLError {
  USTBLError(format!("MultiMC: {message}"))
}
fn read_entry(archive: &mut ZipArchive<&File>, name: &str, limit: u64) -> USTBLResult<Vec<u8>> {
  safe_relative(name)?;
  let mut entry = archive.by_name(name)?;
  if entry.is_dir()
    || entry.size() > limit
    || entry.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000)
  {
    return Err(invalid(format!("invalid archive entry: {name}")));
  }
  let mut bytes = Vec::new();
  (&mut entry).take(limit + 1).read_to_end(&mut bytes)?;
  if bytes.len() as u64 > limit {
    return Err(invalid("archive entry exceeds size limit"));
  }
  Ok(bytes)
}

/// Where a pack's own files come from. Names are relative to the pack root,
/// e.g. `patches/<uid>.json` or `libraries/<file>`.
pub trait PackFiles {
  fn exists(&mut self, name: &str) -> bool;
  fn read(&mut self, name: &str, limit: u64) -> USTBLResult<Vec<u8>>;
}

/// A pack that arrived as a MultiMC archive; `base` is its root folder in the zip.
pub struct ZipFiles<'a> {
  archive: ZipArchive<&'a File>,
  base: String,
}

impl<'a> ZipFiles<'a> {
  pub fn new(file: &'a File, base: &str) -> USTBLResult<Self> {
    Ok(Self {
      archive: ZipArchive::new(file)?,
      base: base.to_string(),
    })
  }
}

impl PackFiles for ZipFiles<'_> {
  fn exists(&mut self, name: &str) -> bool {
    self
      .archive
      .index_for_name(&format!("{}{name}", self.base))
      .is_some()
  }

  fn read(&mut self, name: &str, limit: u64) -> USTBLResult<Vec<u8>> {
    read_entry(&mut self.archive, &format!("{}{name}", self.base), limit)
  }
}

/// A pack whose files were fetched one by one into a folder. Maps pack-relative
/// names to the files that hold them.
#[derive(Default)]
pub struct StagedFiles {
  pub files: HashMap<String, std::path::PathBuf>,
}

impl PackFiles for StagedFiles {
  fn exists(&mut self, name: &str) -> bool {
    self.files.contains_key(name)
  }

  fn read(&mut self, name: &str, limit: u64) -> USTBLResult<Vec<u8>> {
    safe_relative(name)?;
    let path = self
      .files
      .get(name)
      .ok_or_else(|| invalid(format!("missing pack file: {name}")))?;
    if fs::metadata(path).at(path)?.len() > limit {
      return Err(invalid("pack file exceeds size limit"));
    }
    Ok(fs::read(path).at(path)?)
  }
}
