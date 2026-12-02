//! How the files on disk differ from the line's current release, as the
//! publish tree marks them. Deleted files are not here: the tree already shows
//! them as ghosts.

use super::defaults::DiskFile;
use crate::error::USTBLResult;
use crate::instance::helpers::modpack::multimc::profile::safe_relative;
use crate::instance::models::misc::InstanceError;
use crate::instance::modpack_core::base_store;
use crate::instance::modpack_core::baseline::ModpackBaseline;
use crate::instance::modpack_core::change_core::{self, ChangeClass, Judge, Spec};
use crate::instance::modpack_core::keys::DISABLED_SUFFIX;
use crate::instance::modpack_core::local_scan::LocalScanCache;
use crate::instance::modpack_core::published::PreviousRelease;
use crate::instance::modpack_core::text::{self, normalize_text, NotTextReason, MAX_TEXT_SIZE};
use crate::instance::modpack_core::text_diff::{
  lines_of, unified_diff_hiding, DiffHunk, CONTEXT_LINES,
};
use crate::instance::modpack_update::changes::logical_disk_path;
use crate::instance::modpack_update::ignores;
use serde::Serialize;
use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishChange {
  /// The enabled name, as the tree lists the file.
  pub path: String,
  /// Never `Deleted` or `AddedExcluded`: the tree shows deleted files as
  /// ghosts, and every unlisted file is just added.
  pub kind: ChangeClass,
  /// The previous release's content; absent for an added file.
  pub previous_sha1: Option<String>,
  pub previous_size: Option<u64>,
  pub local_size: Option<u64>,
  /// The player-side ignore list names the file. Only a mark: publishing
  /// follows the tree.
  pub local_ignored: bool,
  /// The verified platform version used to recover a missing base copy.
  pub previous_version_id: Option<String>,
  pub previous_project_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishBaseCandidate {
  pub path: String,
  pub sha1: String,
  pub size: u64,
}

/// Select the one remote object eligible for recovering a missing publish base.
/// The caller performs the network operation only when this returns an index.
pub fn select_publish_base(
  has_base: bool,
  path: &str,
  sha1: &str,
  local_size: Option<u64>,
  remote: &[PublishBaseCandidate],
) -> Option<usize> {
  if has_base
    || !text::is_text_path(path, &[])
    || local_size.is_none_or(|size| size > MAX_TEXT_SIZE as u64)
  {
    return None;
  }
  remote.iter().position(|file| {
    file.path.eq_ignore_ascii_case(path)
      && file.sha1.eq_ignore_ascii_case(sha1)
      && file.size <= MAX_TEXT_SIZE as u64
  })
}

fn folded(path: &str) -> String {
  path.to_lowercase()
}

/// One entry per changed file. A file whose size differs from the previous
/// release is changed without being hashed; an added file is not read at all.
/// Hashes come from `cache`, which the local-change scan shares.
pub fn classify(
  root: &Path,
  cache: &Mutex<LocalScanCache>,
  files: &[DiskFile],
  previous: Option<&PreviousRelease>,
  locally_ignored: &HashSet<String>,
) -> io::Result<Vec<PublishChange>> {
  let entries = change_core::classify(&Spec {
    root,
    cache,
    release: previous.map_or(&[], |release| &release.files),
    files,
    judge: Judge::Release,
  })?;
  Ok(
    entries
      .into_iter()
      .map(|entry| PublishChange {
        local_ignored: locally_ignored.contains(&folded(&entry.path)),
        path: entry.path,
        kind: entry.class,
        previous_sha1: entry.baseline.as_ref().map(|key| key.sha1.clone()),
        previous_size: entry.baseline.as_ref().map(|key| key.size),
        local_size: entry.size,
        previous_version_id: previous.and_then(|release| release.version_id.clone()),
        previous_project_id: previous.and_then(|release| release.project_id.clone()),
      })
      .collect(),
  )
}
/// Paths the player ignored: records of managed files and of added files, in
/// the form the tree lists them. Empty without a baseline.
pub fn locally_ignored(root: &Path, baseline: Option<&ModpackBaseline>) -> HashSet<String> {
  let Some(baseline) = baseline else {
    return HashSet::new();
  };
  let ignored = ignores::read_valid(root, baseline);
  ignored
    .files
    .keys()
    .map(|path| folded(path))
    .chain(
      ignored
        .added
        .iter()
        .map(|path| folded(logical_disk_path(path))),
    )
    .collect()
}

fn is_sha1(value: &str) -> bool {
  value.len() == 40 && value.chars().all(|c| c.is_ascii_hexdigit())
}

/// Why the publish tree has no line diff to show for a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PublishDiffUnavailable {
  NotTextType,
  TooLarge,
  Binary,
  NotUtf8,
  /// The file on disk is gone or cannot be read.
  LocalMissing,
  /// The previous release's text is not kept locally.
  BaseMissing,
}

impl From<NotTextReason> for PublishDiffUnavailable {
  fn from(reason: NotTextReason) -> Self {
    match reason {
      NotTextReason::NotTextType => Self::NotTextType,
      NotTextReason::TooLarge => Self::TooLarge,
      NotTextReason::Binary => Self::Binary,
      NotTextReason::NotUtf8 => Self::NotUtf8,
    }
  }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishFileDiff {
  /// Empty when only line endings, a BOM or a properties timestamp differ.
  pub hunks: Option<Vec<DiffHunk>>,
  pub unavailable: Option<PublishDiffUnavailable>,
}

impl PublishFileDiff {
  fn without(reason: PublishDiffUnavailable) -> Self {
    Self {
      hunks: None,
      unavailable: Some(reason),
    }
  }
}

/// The line diff of a file from the previous release's text to the one on
/// disk, or the reason it cannot be drawn. The checks run in this order: the
/// file on disk exists, its type and size, its content (NUL byte, UTF-8), the
/// previous text is kept, that text is text. The hash names a file inside the
/// instance's base store, so anything but a SHA-1 is refused, as is a path that
/// leaves the instance.
pub fn file_diff(root: &Path, path: &str, previous_sha1: &str) -> USTBLResult<PublishFileDiff> {
  use PublishDiffUnavailable::{BaseMissing, LocalMissing};
  safe_relative(path)?;
  if !is_sha1(previous_sha1) {
    return Err(InstanceError::ModpackUpdateUnsupported.into());
  }
  let enabled = root.join(path);
  let disabled = root.join(format!("{path}{DISABLED_SUFFIX}"));
  let file = if enabled.is_file() {
    enabled
  } else if disabled.is_file() {
    disabled
  } else {
    return Ok(PublishFileDiff::without(LocalMissing));
  };
  let Ok(meta) = std::fs::metadata(&file) else {
    return Ok(PublishFileDiff::without(LocalMissing));
  };
  // Size is judged before reading, so a huge file is never loaded.
  if let Err(reason) = text::size_reason(path, meta.len()) {
    return Ok(PublishFileDiff::without(reason.into()));
  }
  let Ok(local) = std::fs::read(&file) else {
    return Ok(PublishFileDiff::without(LocalMissing));
  };
  if let Err(reason) = text::text_reason(path, &local) {
    return Ok(PublishFileDiff::without(reason.into()));
  }
  let Ok(Some(before)) = base_store::load(root, &previous_sha1.to_lowercase()) else {
    return Ok(PublishFileDiff::without(BaseMissing));
  };
  let (Some(old), Some(new)) = (normalize_text(path, &before), normalize_text(path, &local)) else {
    let reason = text::text_reason(path, &before).err();
    return Ok(PublishFileDiff::without(
      reason.map_or(BaseMissing, Into::into),
    ));
  };
  Ok(PublishFileDiff {
    hunks: Some(unified_diff_hiding(
      &lines_of(&old),
      &lines_of(&new),
      CONTEXT_LINES,
      &|_| false,
    )),
    unavailable: None,
  })
}

#[cfg(test)]
mod tests;
