//! A managed file that differs from what the modpack installed.

use super::keys::FileKey;
use super::text;
use super::text_diff::DiffHunk;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LocalChangeKind {
  Modified,
  Deleted,
  /// Only the disabled state differs: the file sits at the other variant
  /// with the recorded content.
  Disabled,
  /// Same as `Disabled`, the other way round.
  Enabled,
}

/// Why a modified file comes without a line diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NoDiffReason {
  /// The local file is not text, for the reason given (`NotTextReason`).
  NotTextType,
  TooLarge,
  Binary,
  NotUtf8,
  /// The installed text was not kept, so there is nothing to compare with.
  BaseMissing,
  /// Both variants sit on disk; delete one to see what it holds.
  BothVariants,
}

impl From<text::NotTextReason> for NoDiffReason {
  fn from(reason: text::NotTextReason) -> Self {
    match reason {
      text::NotTextReason::NotTextType => Self::NotTextType,
      text::NotTextReason::TooLarge => Self::TooLarge,
      text::NotTextReason::Binary => Self::Binary,
      text::NotTextReason::NotUtf8 => Self::NotUtf8,
    }
  }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalChange {
  pub path: String,
  pub kind: LocalChangeKind,
  pub baseline: FileKey,
  pub local: Option<FileKey>,
  /// Line diff of the normalized texts, installed → local.
  pub hunks: Option<Vec<DiffHunk>>,
  pub no_diff: Option<NoDiffReason>,
  /// A modified file whose disabled state also flipped.
  #[serde(default)]
  pub toggled: bool,
}
