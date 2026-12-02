//! Local changes against the release the instance last matched.
//!
//! One function decides every entry, for the detail list and for the count of
//! the status badge alike: the count is the entries marked `counted`.

use super::change_core::{classify as classify_against, Baseline, Judge, Spec};
pub use super::change_core::{ChangeClass, ChangeDetailEntry};
use super::diff::{FileKey, DISABLED_SUFFIX};
use super::ignores::{self, IgnoreError, Ignores};
use super::plan::{local_changes, scan_cache, LocalChange};
use super::release::Release;
use super::remote::RuleKind;
use crate::error::USTBLResult;
use crate::instance::helpers::modpack::baseline::ModpackBaseline;
use crate::instance::models::misc::{ModpackFileList, SuggestedEntry};
use crate::instance::modpack_publish::defaults::{self, create_initial_model};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// The manifest name represented by a disk path. Only mods use `.disabled` as
/// a file attribute; a file with that suffix elsewhere is an ordinary path.
pub(crate) fn logical_disk_path(path: &str) -> &str {
  let folded = path.to_lowercase();
  if folded.starts_with("mods/") && folded.ends_with(DISABLED_SUFFIX) {
    &path[..path.len() - DISABLED_SUFFIX.len()]
  } else {
    path
  }
}

fn suggested_of(listed: &[SuggestedEntry]) -> Vec<defaults::SuggestedEntry> {
  listed
    .iter()
    .map(|entry| defaults::SuggestedEntry {
      path: entry.path.clone(),
      kind: if entry.kind == "dir" {
        RuleKind::Dir
      } else {
        RuleKind::File
      },
    })
    .collect()
}

/// Every local change of the instance against `release`.
///
/// - `disk` is the file listing as `list_files` gives it (`.disabled` names
///   still in place); `suggested` is its suggested-blacklist part.
/// - Modified and deleted files follow `local_changes`: content is judged
///   against the installed baseline, normalized text, with the player's
///   ignores applied. Nothing else compares content.
/// - A switched file is one whose variant on disk differs from the release's
///   `disabled`; only existence of the variants is looked at.
/// - First-install (`once`) files are skipped unless `with_diff` is set, which
///   also adds line diffs. They are never counted.
/// - Files on disk that the release does not list are added; whether they
///   would be published decides `Added` against `AddedExcluded`.
pub(super) async fn compute_changes(
  root: &Path,
  baseline: &ModpackBaseline,
  release: &Release,
  ignored: &Ignores,
  disk: &[String],
  suggested: &[SuggestedEntry],
  with_diff: bool,
) -> USTBLResult<Vec<ChangeDetailEntry>> {
  let whole_ignored: HashSet<String> = ignored
    .files
    .iter()
    .filter(|(_, entry)| entry.whole)
    .map(|(path, _)| path.to_lowercase())
    .collect();
  let local: HashMap<String, LocalChange> = local_changes(root, baseline, with_diff)
    .await?
    .into_iter()
    .map(|change| (change.path.to_lowercase(), change))
    .collect();
  // A whole-file ignore is anchored on the managed baseline entry.
  let managed: HashMap<String, FileKey> = baseline
    .files
    .iter()
    .filter(|file| file.is_managed())
    .filter_map(|file| file.key().map(|key| (file.path.to_lowercase(), key)))
    .collect();
  let previous = release.to_previous();
  let defaults = create_initial_model(disk, Some(&previous), &suggested_of(suggested));
  let ignored = ignored.clone();
  let root = root.to_path_buf();
  let entries = tokio::task::spawn_blocking(move || {
    let ignored_added = |path: &str| ignored.ignores_added(path);
    let published = |path: &str| defaults.publishes(path);
    classify_against(&Spec {
      root: &root,
      cache: scan_cache(),
      release: &previous.files,
      files: &defaults.files,
      judge: Judge::Baseline(Baseline {
        changes: &local,
        managed: &managed,
        ignored_whole: &whole_ignored,
        ignored_added: &ignored_added,
        published: &published,
        rules: &previous.rules,
        with_diff,
      }),
    })
  })
  .await
  .map_err(|error| crate::error::USTBLError(error.to_string()))??;
  Ok(entries)
}
/// The detail list: every entry for the files `list_files` found.
pub async fn classify(
  root: &Path,
  baseline: &ModpackBaseline,
  release: &Release,
  listed: &ModpackFileList,
) -> USTBLResult<Vec<ChangeDetailEntry>> {
  let ignored = ignores::read_valid_for_release(root, baseline, release);
  compute_changes(
    root,
    baseline,
    release,
    &ignored,
    &listed.all,
    &listed.suggested,
    true,
  )
  .await
}

/// How many entries count toward the local-change number.
pub async fn count(root: &Path, baseline: &ModpackBaseline) -> USTBLResult<usize> {
  let (release, _) = super::release::release_for(root, baseline);
  let ignored = ignores::read_valid_for_release(root, baseline, &release);
  let name = root
    .file_name()
    .map(|name| name.to_string_lossy().into_owned())
    .unwrap_or_default();
  let listed = {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
      crate::instance::helpers::modpack::export::list_content_files(&root, &name)
    })
    .await
    .map_err(|error| crate::error::USTBLError(error.to_string()))??
  };
  let entries = compute_changes(
    root,
    baseline,
    &release,
    &ignored,
    &listed.all,
    &listed.suggested,
    false,
  )
  .await?;
  Ok(entries.iter().filter(|entry| entry.counted).count())
}

/// Keep an added file as the player's own. The file must currently be listed
/// as added (or added-but-excluded), otherwise the request is stale.
pub(super) async fn ignore_added_file(
  root: &Path,
  baseline: &ModpackBaseline,
  release: &Release,
  listed: &ModpackFileList,
  path: &str,
) -> Result<(), IgnoreError> {
  let ignored = ignores::read_valid_for_release(root, baseline, release);
  let entries = compute_changes(
    root,
    baseline,
    release,
    &ignored,
    &listed.all,
    &listed.suggested,
    false,
  )
  .await
  .map_err(|error| IgnoreError::Io(error.0))?;
  let wanted = logical_disk_path(path);
  let entry = entries.iter().find(|entry| {
    matches!(entry.class, ChangeClass::Added | ChangeClass::AddedExcluded)
      && entry.path.eq_ignore_ascii_case(wanted)
  });
  match entry {
    Some(entry) => ignores::add_added(root, baseline, release, &entry.path),
    None => Err(IgnoreError::Mismatch),
  }
}

#[cfg(test)]
mod tests;
