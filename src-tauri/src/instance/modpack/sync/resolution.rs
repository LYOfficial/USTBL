//! Turning the player's answers to a plan's conflicts into the contents the
//! update writes.

use super::diff::{ConflictChoice, Diff};
use super::plan::Prepared;
use crate::error::USTBLResult;
use crate::instance::models::misc::InstanceError;
use crate::instance::modpack::core::merge::merge_with_choices;
use crate::instance::modpack::core::text;
use std::collections::BTreeMap;

/// A merge keeps the local line endings. When nothing of the local side is
/// left, write the published bytes instead: the file then matches the new
/// baseline and the local scan does not report it as changed.
pub(super) fn remote_if_equivalent(path: &str, merged: Vec<u8>, remote: &[u8]) -> Vec<u8> {
  match (
    text::normalize_text(path, &merged),
    text::normalize_text(path, remote),
  ) {
    (Some(merged_text), Some(remote_text)) if merged_text == remote_text => remote.to_vec(),
    _ => merged,
  }
}

/// Describe how each conflict was answered, for the apply log: the whole
/// file, single blocks (`path#index`), or the default (take the new version).
pub(super) fn describe_conflict_resolutions(
  diff: &Diff,
  choices: &BTreeMap<String, ConflictChoice>,
) -> Vec<String> {
  let mut described = Vec::new();
  for conflict in &diff.conflicts {
    if conflict.hunks.is_empty() {
      let choice = choices.get(&conflict.path).copied().unwrap_or_default();
      described.push(format!("{}:file={choice:?}", conflict.path));
    } else {
      let selected: Vec<String> = (0..conflict.hunks.len())
        .map(|index| {
          let choice = choices
            .get(&format!("{}#{index}", conflict.path))
            .copied()
            .unwrap_or_default();
          format!("#{index}={choice:?}")
        })
        .collect();
      described.push(format!("{}:hunks[{}]", conflict.path, selected.join(",")));
    }
  }
  described
}

pub(super) fn selected_hunk_contents(
  prepared: &Prepared,
  choices: &mut BTreeMap<String, ConflictChoice>,
) -> USTBLResult<BTreeMap<String, Vec<u8>>> {
  let mut result = prepared.merged_contents.clone();
  for conflict in &prepared.diff.conflicts {
    if conflict.hunks.is_empty() && choices.get(&conflict.path) == Some(&ConflictChoice::KeepLocal)
    {
      if let Some(bytes) = prepared.restored_locals.get(&conflict.path) {
        result.insert(conflict.path.clone(), bytes.clone());
      }
    }
  }
  for (path, (base, local, remote)) in &prepared.conflict_sources {
    let hunk_count = prepared
      .diff
      .conflicts
      .iter()
      .find(|conflict| conflict.path == *path)
      .map(|conflict| conflict.hunks.len())
      .unwrap_or(0);
    let selected: Vec<usize> = (0..)
      .take(hunk_count)
      .filter(|index| choices.get(&format!("{path}#{index}")) != Some(&ConflictChoice::KeepLocal))
      .collect();
    if hunk_count == 0 {
      continue;
    }
    choices.insert(path.clone(), ConflictChoice::TakeRemote);
    let merged = merge_with_choices(path, base, local, remote, &selected)
      .map_err(|_| InstanceError::ModpackUpdateMergeInvalid)?;
    result.insert(path.clone(), remote_if_equivalent(path, merged, remote));
  }
  Ok(result)
}
