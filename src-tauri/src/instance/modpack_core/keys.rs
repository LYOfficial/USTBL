//! Content keys of modpack files and what is on disk for one path.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Suffix the launcher gives to a mod the player switched off.
pub const DISABLED_SUFFIX: &str = ".disabled";

/// The key instance paths are compared by: Windows does not tell file names
/// apart by case.
pub fn path_key(path: &str) -> String {
  path.to_lowercase()
}

/// Whether `value` is a 40-character hexadecimal SHA-1 digest.
pub fn is_sha1(value: &str) -> bool {
  value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The manifest name represented by a disk path. Only mods use `.disabled` as
/// a file attribute; a file with that suffix elsewhere is an ordinary path.
pub fn logical_disk_path(path: &str) -> &str {
  let folded = path.to_lowercase();
  if folded.starts_with("mods/") && folded.ends_with(DISABLED_SUFFIX) {
    &path[..path.len() - DISABLED_SUFFIX.len()]
  } else {
    path
  }
}

/// Finds whichever on-disk variant (`<path>` or `<path>.disabled`) exists as a
/// regular file under `root`, preferring the enabled name.
pub fn resolve_disk_variant(root: &Path, path: &str) -> Option<PathBuf> {
  let enabled = root.join(path);
  if enabled.is_file() {
    return Some(enabled);
  }
  let disabled = root.join(format!("{path}{DISABLED_SUFFIX}"));
  if disabled.is_file() {
    return Some(disabled);
  }
  None
}

#[derive(Debug, PartialEq, Eq, Clone, Hash, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileKey {
  pub sha1: String,
  pub size: u64,
}

/// What is on disk for one managed path.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum LocalState {
  Absent,
  /// `<path>` exists; `<path>.disabled` does not.
  Present(FileKey),
  /// Only `<path>.disabled` exists.
  Disabled(FileKey),
  /// Both variants exist at once; keys are (enabled, disabled). The update
  /// plan refuses such paths when the new version or the baseline involves
  /// them: the player has to delete one variant by hand.
  Both(FileKey, FileKey),
}

impl LocalState {
  /// The content key of the file, from whichever variant holds it. `Both`
  /// reads as the enabled variant.
  pub fn key(&self) -> Option<&FileKey> {
    match self {
      LocalState::Absent => None,
      LocalState::Present(key) | LocalState::Disabled(key) => Some(key),
      LocalState::Both(enabled, _) => Some(enabled),
    }
  }

  /// Which variant the file sits at, when it exists at all.
  pub fn variant_disabled(&self) -> Option<bool> {
    match self {
      LocalState::Absent => None,
      LocalState::Present(_) | LocalState::Both(..) => Some(false),
      LocalState::Disabled(_) => Some(true),
    }
  }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ChangeKind {
  Add,
  Update,
  Delete,
  /// The file only moves between its enabled and disabled variants.
  Disable,
  Enable,
  /// The modpack stops managing the file but leaves it on disk (it goes
  /// dormant, or its baseline entry is dropped while it stays).
  Retire,
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn is_sha1_validates_length_and_hex_digits() {
    assert!(is_sha1("0123456789abcdef0123456789ABCDEF01234567"));
    assert!(!is_sha1("0123456789abcdef"));
    assert!(!is_sha1("0123456789abcdef0123456789abcdef0123456g"));
  }

  #[test]
  fn logical_disk_path_only_strips_disabled_under_mods() {
    assert_eq!(logical_disk_path("mods/a.jar.disabled"), "mods/a.jar");
    assert_eq!(logical_disk_path("MODS/a.jar.DISABLED"), "MODS/a.jar");
    assert_eq!(
      logical_disk_path("config/a.toml.disabled"),
      "config/a.toml.disabled"
    );
    assert_eq!(logical_disk_path("mods/a.jar"), "mods/a.jar");
  }
}
