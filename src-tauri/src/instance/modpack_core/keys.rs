//! Content keys of modpack files and what is on disk for one path.

use serde::{Deserialize, Serialize};

/// Suffix the launcher gives to a mod the player switched off.
pub const DISABLED_SUFFIX: &str = ".disabled";

/// The key instance paths are compared by: Windows does not tell file names
/// apart by case.
pub fn path_key(path: &str) -> String {
  path.to_lowercase()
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
