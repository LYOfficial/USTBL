//! Comparing an instance with the version it is being updated to.

use super::decide::{
  decide, disabled_outcome, Action, Base, DecisionConflict, DecisionInput, Local, NextBaseline,
  Policy,
};
use super::diff::{
  collect_local_states, scan_path, ChangeKind, Conflict, ConflictChoice, ConflictKind, Diff,
  FileChange, FileKey, LocalState, Operation, DISABLED_SUFFIX,
};
use super::ignores::{self, Ignores};
use super::optional::OptionalFile;
use super::remote::{RemoteModpack, RemoteRule, RuleKind, RuleState};
use crate::error::{USTBLError, USTBLResult};
use crate::file_error::AtPath;
use crate::instance::modpack::core::baseline::{
  BaselineFile, BaselineLoader, ComponentRef, ModpackBaseline,
};
use crate::instance::modpack::core::local_scan::{
  collect_states_cached, record_states, LocalScanCache,
};
use crate::instance::modpack::core::merge::{merge_text, text_conflicts, TextMergeError};
use crate::instance::modpack::core::text_diff::{
  edits, lines_of, unified_diff_hiding, CONTEXT_LINES,
};
use crate::instance::modpack::core::{base_store, text};
use serde::Serialize;
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Mutex;

/// The hash memory of the local-change scans, for the whole process. Counting
/// and listing read it; preview and apply only ever write to it.
static SCAN_CACHE: std::sync::LazyLock<Mutex<LocalScanCache>> =
  std::sync::LazyLock::new(|| Mutex::new(LocalScanCache::default()));

/// Lock the cache, replacing a poisoned one with an empty cache.
fn cache() -> std::sync::MutexGuard<'static, LocalScanCache> {
  SCAN_CACHE
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The shared scan cache. Poisoning is not an error for a cache: the poisoned
/// contents are dropped, which only costs the next scan a full re-hash.
pub(crate) fn scan_cache() -> &'static Mutex<LocalScanCache> {
  &SCAN_CACHE
}

type ConflictSources = BTreeMap<String, (Vec<u8>, Vec<u8>, Vec<u8>)>;

pub struct Prepared {
  pub diff: Diff,
  /// Identifies this exact comparison. Applying with a different hash means
  /// the instance or the published version moved since the player looked.
  pub plan_hash: String,
  /// Bytes for automatically merged files, keyed by relative path.
  pub merged_contents: BTreeMap<String, Vec<u8>>,
  pub conflict_sources: ConflictSources,
  /// Local text after restoring its ignored ranges, before any remote merge.
  pub restored_locals: BTreeMap<String, Vec<u8>>,
  /// The baseline entries the update records when it commits.
  pub next_baseline: Vec<BaselineFile>,
  /// The variant each `Add`/`Update` change's written path ends up at
  /// (`true` = `.disabled`). Conflict paths carry theirs on the conflict.
  pub variants: BTreeMap<String, bool>,
  /// Delete-rule directories pruned after a deletion, by deleted path.
  pub prune_dirs: BTreeMap<String, Vec<String>>,
  /// The local ignores that apply to the baseline, and the file as stored
  /// (the apply writes the former back when they differ).
  pub ignores: Ignores,
  pub ignores_on_disk: Ignores,
  /// The update rebuilds the component profile from the new version's pack.
  /// Part of the plan hash: a version that only changes its components is not
  /// an update with nothing to do.
  pub restore_components: bool,
}

/// The pieces of one comparison, so the conflict setup can finish the work
/// without hashing the local files a second time.
pub struct Compared {
  pub diff: Diff,
  /// The baseline entries the update records when it commits.
  pub next_baseline: Vec<BaselineFile>,
  /// The variant each `Add`/`Update` change's written path ends up at
  /// (`true` = `.disabled`). Conflict paths carry theirs on the conflict.
  pub variants: BTreeMap<String, bool>,
  /// Paths with both variants on disk that the remote or the baseline
  /// involves. Planning refuses these outright.
  pub both_variants: Vec<String>,
  /// Delete-rule directories pruned after a deletion, by deleted path.
  pub prune_dirs: BTreeMap<String, Vec<String>>,
  /// Local text after restoring its ignored ranges, before any remote merge.
  pub restored_locals: BTreeMap<String, Vec<u8>>,
  /// Restored local text that is the final content without a remote merge.
  pub restored_writes: BTreeSet<String>,
  /// The local ignores that apply to the baseline, and the file as stored.
  pub ignores: Ignores,
  pub ignores_on_disk: Ignores,
  /// Whether the update rebuilds the component profile (see `Prepared`).
  pub restore_components: bool,
}

/// The baseline entries by path, managed and dormant alike.
fn baseline_map(baseline: &ModpackBaseline) -> BTreeMap<String, BaselineFile> {
  baseline
    .files
    .iter()
    .map(|file| (file.path.clone(), file.clone()))
    .collect()
}

pub(super) fn plan_hash(
  remote: &RemoteModpack,
  diff: &Diff,
  next_baseline: &[BaselineFile],
  ignores: &Ignores,
  restore_components: bool,
) -> String {
  let mut hasher = Sha1::new();
  hasher.update(remote.version_id.as_bytes());
  hasher.update(b"\0");
  hasher.update(remote.content_hash().as_bytes());
  hasher.update(b"\0");
  hasher.update(serde_json::to_vec(diff).unwrap_or_default());
  hasher.update(b"\0");
  hasher.update(serde_json::to_vec(next_baseline).unwrap_or_default());
  hasher.update(b"\0");
  hasher.update(serde_json::to_vec(ignores).unwrap_or_default());
  // Only a rebuilding plan adds to the input, so every other plan keeps the
  // hash it had before this existed.
  if let (true, Some(pack)) = (restore_components, &remote.component_pack) {
    hasher.update(b"\0components\0");
    hasher.update(pack.fingerprint().as_bytes());
  }
  hex::encode(hasher.finalize())
}

/// What an update does about the component profile of the instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ComponentAction {
  /// Leave the profile as it is (and switch the loader, if it changed).
  Keep,
  /// Rebuild the profile from the new version's component pack inside the
  /// update transaction. It takes the place of the loader switch.
  Restore,
  /// The instance cannot be updated in place.
  Reinstall,
}

fn minecraft_version(chain: &[ComponentRef]) -> Option<&str> {
  chain
    .iter()
    .find(|component| component.uid == "net.minecraft")
    .map(|component| component.version.as_str())
}

/// Whether the new version's component pack differs from what the instance was
/// rebuilt from: a different fingerprint (a baseline without one counts as
/// different) or a different loader, which the chain carries.
///
/// It does not depend on whether the instance is `fresh`: a fresh instance's
/// baseline has no fingerprint, so a pack always differs from it.
fn components_changed(baseline: &ModpackBaseline, remote: &RemoteModpack) -> bool {
  let Some(pack) = &remote.component_pack else {
    return false;
  };
  baseline.component_fingerprint.as_deref() != Some(pack.fingerprint().as_str())
    || remote.loader.canonical() != baseline.loader.canonical()
}

/// What to do with the component profile when updating to `remote`.
///
/// A component chain decides the libraries, loader patches and launch arguments
/// of an instance, which files cannot express. A version without a chain
/// changes nothing here. An instance that was created for the modpack and has
/// not installed any version yet (`fresh`) has nothing to lose: the engine
/// restores the chain into it.
///
/// Otherwise the instance must have been installed with a chain too, and the
/// Minecraft version, an unchangeable property of the instance, must not move;
/// anything else needs a reinstall. Within the same Minecraft version, a pack
/// that differs from the recorded one (patches, local libraries, the launch
/// arguments of `instance.cfg`, or the loader) is rebuilt in place.
pub(super) fn component_action(
  baseline: &ModpackBaseline,
  remote: &RemoteModpack,
  fresh: bool,
) -> ComponentAction {
  let Some(wanted) = &remote.components else {
    return ComponentAction::Keep;
  };
  if fresh && remote.component_pack.is_some() {
    return ComponentAction::Restore;
  }
  let Some(have) = baseline.component_refs() else {
    return ComponentAction::Reinstall;
  };
  if remote.component_pack.is_none() {
    // Nothing to rebuild from: only an identical chain is an in-place update.
    return if &have == wanted {
      ComponentAction::Keep
    } else {
      ComponentAction::Reinstall
    };
  }
  if minecraft_version(&have) != minecraft_version(wanted) {
    return ComponentAction::Reinstall;
  }
  if components_changed(baseline, remote) {
    ComponentAction::Restore
  } else {
    ComponentAction::Keep
  }
}

/// Whether the new version needs a clean install instead of an in-place update.
pub(super) fn requires_reinstall(
  baseline: &ModpackBaseline,
  remote: &RemoteModpack,
  fresh: bool,
) -> bool {
  component_action(baseline, remote, fresh) == ComponentAction::Reinstall
}

#[derive(Debug, Clone, PartialEq, serde::Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoaderChange {
  pub from: BaselineLoader,
  pub to: BaselineLoader,
}

pub(super) fn compute_loader_change(
  baseline: &BaselineLoader,
  remote: &BaselineLoader,
) -> Option<LoaderChange> {
  let from = baseline.canonical();
  let to = remote.canonical();
  (to != from).then_some(LoaderChange { from, to })
}

#[derive(Debug, Clone, serde::Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdatePlan {
  pub from_version_id: String,
  pub to_version_id: String,
  pub to_label: String,
  pub changes: Vec<FileChange>,
  pub conflicts: Vec<Conflict>,
  pub auto_merged: Vec<FileChange>,
  pub loader_change: Option<LoaderChange>,
  /// Components whose version differs between the installed chain and the new
  /// version's chain. Display only: the chains already take part in
  /// `plan_hash` through the baseline and the remote content hash.
  #[serde(default)]
  pub component_changes: Vec<ComponentChange>,
  /// The new version changes the component chain, so it has to be installed
  /// again. No changes are planned and `apply_modpack_update` refuses.
  pub reinstall_required: bool,
  /// The update rebuilds the instance's component profile (client json,
  /// libraries, launch arguments) from the new version's component pack, which
  /// differs from the one the instance was set up with.
  #[serde(default)]
  pub restore_components: bool,
  /// The instance already matches the new version: applying only moves the
  /// recorded version forward, nothing is written to the files. Never set
  /// while the component profile is rebuilt.
  pub fast_forward: bool,
  pub plan_hash: String,
  /// Optional files the pack has that the player was never asked about. They
  /// are not enabled unless the player's pick (`optional_choice` of the
  /// preview) names them.
  #[serde(default)]
  pub new_optional: Vec<OptionalFile>,
}

/// One component whose version differs between the installed chain and the
/// new version's chain. `from` is `None` for an added component, `to` for a
/// removed one.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentChange {
  pub uid: String,
  pub from: Option<String>,
  pub to: Option<String>,
}

/// The components that differ between the installed chain and the new
/// version's chain, sorted by uid. Empty when the new version carries no chain
/// (Modrinth/CurseForge packs) or the chains are equal. An instance without a
/// recorded chain counts as an empty one, so every component is an addition.
pub fn component_changes(
  baseline: &ModpackBaseline,
  remote: &RemoteModpack,
) -> Vec<ComponentChange> {
  let Some(wanted) = &remote.components else {
    return Vec::new();
  };
  let have = baseline.component_refs().unwrap_or_default();
  let versions = |chain: &[ComponentRef]| -> BTreeMap<String, String> {
    chain
      .iter()
      .map(|component| (component.uid.clone(), component.version.clone()))
      .collect()
  };
  let (from, to) = (versions(&have), versions(wanted));
  let uids: BTreeSet<&String> = from.keys().chain(to.keys()).collect();
  uids
    .into_iter()
    .filter(|uid| from.get(*uid) != to.get(*uid))
    .map(|uid| ComponentChange {
      uid: uid.clone(),
      from: from.get(uid).cloned(),
      to: to.get(uid).cloned(),
    })
    .collect()
}

/// The fingerprint to record in the baseline an update writes: the new pack's
/// when the profile is rebuilt, the recorded one otherwise.
pub(super) fn next_component_fingerprint(
  baseline: &ModpackBaseline,
  remote: &RemoteModpack,
  action: ComponentAction,
) -> Option<String> {
  match (action, &remote.component_pack) {
    (ComponentAction::Restore, Some(pack)) => Some(pack.fingerprint()),
    _ => baseline.component_fingerprint.clone(),
  }
}

/// How many local changes the instance shows: managed files that differ from
/// the release it matched (a file the player switched off counts) plus files
/// added to the content directories. The same decision as the change list.
pub(super) async fn count_local_changes(
  root: &Path,
  baseline: &ModpackBaseline,
) -> USTBLResult<usize> {
  super::changes::count(root, baseline).await
}

/// Forget this instance's scan entries (deleted, or stopped following).
pub fn invalidate_scan_cache(root: &Path) {
  cache().invalidate(root);
}

pub use crate::instance::modpack::core::local_change::{
  LocalChange, LocalChangeKind, NoDiffReason,
};

/// Managed files that differ from what the modpack installed, by path. Text
/// files that only differ in normalized-away noise are not changes. With
/// `with_diff` each modified text file carries its line diff. Dormant entries
/// are never changes.
pub(super) async fn local_changes(
  root: &Path,
  baseline: &ModpackBaseline,
  with_diff: bool,
) -> USTBLResult<Vec<LocalChange>> {
  let entries = baseline_map(baseline);
  let ignores = ignores::read_valid(root, baseline);
  let keys: BTreeMap<String, FileKey> = entries
    .iter()
    .filter(|(path, file)| {
      file.is_managed() && !ignores.files.get(*path).is_some_and(|entry| entry.whole)
    })
    .filter_map(|(path, file)| file.key().map(|key| (path.clone(), key)))
    .collect();
  let disabled_map: BTreeMap<String, bool> = entries
    .iter()
    .filter(|(_, file)| file.is_managed())
    .map(|(path, file)| (path.clone(), file.disabled))
    .collect();
  let root = root.to_path_buf();
  tokio::task::spawn_blocking(move || {
    // The local scan reads the hash cache; a file whose size already differs
    // from the baseline is a change without being hashed again.
    let local = collect_states_cached(scan_cache(), &root, &keys)?;
    let mut changes = Vec::new();
    for (path, key) in keys {
      let baseline_disabled = disabled_map[&path];
      let state = local.get(&path).cloned().unwrap_or(LocalState::Absent);
      let variant = state.variant_disabled();
      let toggled = variant.is_some_and(|disabled| disabled != baseline_disabled);
      if let LocalState::Both(enabled, _) = &state {
        changes.push(LocalChange {
          path,
          kind: LocalChangeKind::Modified,
          baseline: key,
          local: Some(enabled.clone()),
          hunks: None,
          no_diff: Some(NoDiffReason::BothVariants),
          toggled,
        });
        continue;
      }
      let local_key = match state.key() {
        Some(found) if *found == key && !toggled => continue,
        Some(found) if *found == key && toggled => {
          changes.push(LocalChange {
            path,
            kind: if baseline_disabled {
              LocalChangeKind::Enabled
            } else {
              LocalChangeKind::Disabled
            },
            baseline: key,
            local: Some(found.clone()),
            hunks: None,
            no_diff: None,
            toggled: false,
          });
          continue;
        }
        Some(found) => found.clone(),
        None => {
          changes.push(LocalChange {
            path,
            kind: LocalChangeKind::Deleted,
            baseline: key,
            local: None,
            hunks: None,
            no_diff: None,
            toggled: false,
          });
          continue;
        }
      };
      let local_path = match variant {
        Some(true) => format!("{path}{DISABLED_SUFFIX}"),
        _ => path.clone(),
      };
      let local_file = root.join(&local_path);
      let local_bytes = std::fs::read(&local_file).at_in(&local_file, &root)?;
      let local_text = text::normalize_text(&path, &local_bytes);
      let base_text = match &local_text {
        Some(_) => base_store::load(&root, &key.sha1)
          .ok()
          .flatten()
          .and_then(|base| text::normalize_text(&path, &base)),
        None => None,
      };
      // Changes the player ignored do not count: a file whose every change
      // is ignored reads like an unchanged one.
      let entry = ignores.files.get(&path);
      let lines = match (&base_text, &local_text) {
        (Some(base), Some(local)) => Some((lines_of(base), lines_of(local))),
        _ => None,
      };
      let same = lines.as_ref().is_some_and(|(base, local)| {
        base == local || entry.is_some_and(|entry| ignores::all_ignored(entry, &edits(base, local)))
      });
      let (hunks, no_diff) = match (base_text, local_text) {
        (Some(_), Some(_)) if same && !toggled => continue,
        (Some(_), Some(_)) if same && toggled => {
          changes.push(LocalChange {
            path,
            kind: if baseline_disabled {
              LocalChangeKind::Enabled
            } else {
              LocalChangeKind::Disabled
            },
            baseline: key,
            local: Some(local_key),
            hunks: None,
            no_diff: None,
            toggled: false,
          });
          continue;
        }
        (Some(_), Some(_)) => (
          with_diff
            .then(|| {
              lines.as_ref().map(|(base, local)| {
                unified_diff_hiding(base, local, CONTEXT_LINES, &|edit| {
                  entry.is_some_and(|entry| ignores::is_ignored(entry, edit))
                })
              })
            })
            .flatten(),
          None,
        ),
        (None, Some(_)) => (None, Some(NoDiffReason::BaseMissing)),
        _ => (
          None,
          Some(
            text::text_reason(&path, &local_bytes)
              .err()
              .map_or(NoDiffReason::NotTextType, Into::into),
          ),
        ),
      };
      changes.push(LocalChange {
        path,
        kind: LocalChangeKind::Modified,
        baseline: key,
        local: Some(local_key),
        hunks,
        no_diff,
        toggled,
      });
    }
    Ok::<_, USTBLError>(changes)
  })
  .await
  .map_err(|e| USTBLError(e.to_string()))?
}

/// Prepare an update and merge eligible text conflicts when remote bytes are
/// available. Remote bytes are supplied by the caller because their source may
/// be an archive, a campus pack, or a download.
#[cfg(test)]
pub(super) async fn prepare_with_contents(
  root: &Path,
  baseline: &ModpackBaseline,
  remote: &RemoteModpack,
  remote_contents: &BTreeMap<String, Vec<u8>>,
) -> USTBLResult<Prepared> {
  let compared = compare(root, baseline, remote).await?;
  finish(compared, root, remote, remote_contents)
}

/// The files inside a delete `dir` rule's directory that the decision has to
/// see: every regular file below it, as (disk spelling, logical path) pairs.
/// The logical path folds the `.disabled` suffix back to the enabled name.
fn enumerate_under(
  root: &Path,
  dir: &str,
  found: &mut BTreeMap<String, String>,
) -> USTBLResult<()> {
  let base = root.join(dir);
  if !base.is_dir() {
    return Ok(());
  }
  let mut stack = vec![base];
  while let Some(current) = stack.pop() {
    for entry in std::fs::read_dir(&current).at_in(&current, root)? {
      let entry = entry.at_in(&current, root)?;
      let file_type = entry.file_type().at_in(&entry.path(), root)?;
      let relative = entry
        .path()
        .strip_prefix(root)
        .map_err(|_| USTBLError("delete rule escaped the instance".into()))?
        .to_string_lossy()
        .replace('\\', "/");
      if file_type.is_dir() {
        stack.push(entry.path());
      } else if file_type.is_file() {
        let logical = relative
          .strip_suffix(DISABLED_SUFFIX)
          .unwrap_or(&relative)
          .to_string();
        found.insert(relative, logical);
      }
      // Anything else (symlinks, sockets) is not a managed file.
    }
  }
  Ok(())
}

/// The path a case-insensitive file system finds for `logical`: the baseline
/// or manifest spelling when one folds to it (§3), the disk's own otherwise.
fn canonical_path(
  logical: &str,
  baseline: &BTreeMap<String, String>,
  remote: &RemoteModpack,
) -> String {
  if let Some(path) = baseline.get(&logical.to_lowercase()) {
    return path.clone();
  }
  match remote.file_of(logical) {
    Some(file) => file.path.clone(),
    None => logical.to_string(),
  }
}

/// Collects paths one spelling per case-folded name. The first spelling added
/// wins, so callers add the remote's spellings before the baseline's.
#[derive(Default)]
struct FoldedPaths(BTreeMap<String, String>);

impl FoldedPaths {
  fn insert(&mut self, path: &str) {
    self
      .0
      .entry(path.to_lowercase())
      .or_insert_with(|| path.to_string());
  }
}

/// The baseline re-keyed to the candidate spellings: an entry whose path only
/// differs in case from its candidate (the remote renamed it) moves to the
/// candidate's spelling, so the next baseline records the remote's spelling
/// and the decision sees one entry for the one file. When the baseline holds
/// several spellings of one name, the entry spelled like the candidate wins.
fn align_baseline(
  baseline: BTreeMap<String, BaselineFile>,
  paths: &BTreeSet<String>,
) -> BTreeMap<String, BaselineFile> {
  let spellings: BTreeMap<String, &String> = paths
    .iter()
    .map(|path| (path.to_lowercase(), path))
    .collect();
  let mut aligned: BTreeMap<String, BaselineFile> = BTreeMap::new();
  for (path, mut entry) in baseline {
    let Some(spelling) = spellings.get(&path.to_lowercase()) else {
      aligned.insert(path, entry);
      continue;
    };
    if aligned.contains_key(spelling.as_str()) && path != **spelling {
      continue;
    }
    entry.path = (*spelling).clone();
    aligned.insert((*spelling).clone(), entry);
  }
  aligned
}

/// The candidate paths the decision runs over: the baseline, the shipped
/// files, the `file` rules, and everything a delete `dir` rule covers.
/// `rule_dirs` collects the delete `dir` rules for the prune map. Paths that
/// fold to the same name are one candidate (§3): the remote's spelling wins
/// over the baseline's, which wins over the disk's, so a file the new version
/// only renames in case is one change, not a delete plus a write.
fn candidate_paths(
  root: &Path,
  baseline: &BTreeMap<String, BaselineFile>,
  remote: &RemoteModpack,
) -> USTBLResult<(BTreeSet<String>, Vec<RemoteRule>)> {
  let mut folded = FoldedPaths::default();
  for file in &remote.files {
    folded.insert(&file.path);
  }
  let mut delete_dirs = Vec::new();
  for rule in &remote.rules {
    match (rule.kind, rule.state) {
      (RuleKind::File, _) => folded.insert(&rule.path),
      (RuleKind::Dir, RuleState::Delete) => delete_dirs.push(rule.clone()),
      (RuleKind::Dir, RuleState::Ignore) => {}
    }
  }
  for path in baseline.keys() {
    folded.insert(path);
  }
  // Enumerate under each delete dir rule, but only where no more specific
  // rule or shipped file shields the file.
  let baseline_folded: BTreeMap<String, String> = baseline
    .keys()
    .map(|path| (path.to_lowercase(), path.clone()))
    .collect();
  let mut found = BTreeMap::new();
  for rule in &delete_dirs {
    enumerate_under(root, &rule.path, &mut found)?;
  }
  for (_, logical) in found {
    if matches!(remote.policy_of(&logical), Policy::Delete) {
      // Only this rule family may delete it; keep the canonical spelling.
      folded.insert(&canonical_path(&logical, &baseline_folded, remote));
    }
  }
  let paths = folded.0.into_values().collect();
  Ok((paths, delete_dirs))
}

/// Paths nothing sits at under their own spelling, paired with the disk file
/// whose name only differs in case. The comparison reads the file under its
/// canonical name afterwards, so one file is decided exactly once.
fn find_folded_matches(
  root: &Path,
  paths: &BTreeSet<String>,
  states: &BTreeMap<String, LocalState>,
) -> Vec<(String, String, LocalState)> {
  let mut matches = Vec::new();
  for path in paths {
    if states
      .get(path)
      .is_some_and(|state| *state != LocalState::Absent)
    {
      continue;
    }
    let name = path.rsplit_once('/').map(|(_, name)| name).unwrap_or(path);
    let dir = match path.rsplit_once('/') {
      Some((dir, _)) => root.join(dir),
      None => root.to_path_buf(),
    };
    let Some(spelling) = std::fs::read_dir(&dir)
      .ok()
      .into_iter()
      .flatten()
      .flatten()
      .map(|entry| entry.file_name().to_string_lossy().into_owned())
      .find(|entry| {
        entry.to_lowercase() == name.to_lowercase()
          || (entry.to_lowercase() == format!("{}{}", name, DISABLED_SUFFIX).to_lowercase())
      })
    else {
      continue;
    };
    // A `.disabled` spelling folds back to the enabled logical name;
    // `scan_path` reports it as the disabled variant of that path.
    let logical = spelling
      .strip_suffix(DISABLED_SUFFIX)
      .unwrap_or(&spelling)
      .to_string();
    let spelling = match path.rsplit_once('/') {
      Some((dir, _)) => format!("{dir}/{logical}"),
      None => logical,
    };
    if let Ok(state) = scan_path(root, &spelling) {
      if state != LocalState::Absent {
        matches.push((path.clone(), spelling, state));
      }
    }
  }
  matches
}

/// How `compare` decides one path: the baseline entry, the possibly restored
/// local state, the remote's policy and the local ignores.
struct DecisionContext<'a> {
  pub remote: &'a RemoteModpack,
  pub ignores: &'a Ignores,
}

/// Decide one path and fold the outcome into the diff, the next baseline, the
/// variant map and the prune map. Pure apart from the data `compare` already
/// collected.
#[allow(clippy::too_many_arguments)]
fn decide_path(
  path: &str,
  context: &DecisionContext,
  baseline: Option<&BaselineFile>,
  local: &LocalState,
  actual_local: &LocalState,
  restored_local: bool,
  delete_dirs: &[RemoteRule],
  diff: &mut Diff,
  next_baseline: &mut BTreeMap<String, BaselineFile>,
  variants: &mut BTreeMap<String, bool>,
  prune_dirs: &mut BTreeMap<String, Vec<String>>,
  restored_writes: &mut BTreeSet<String>,
) {
  let remote = context.remote;
  let policy = remote.policy_of(path);
  let ship = remote.ship_of(path);
  let base = match baseline {
    None => Base::None,
    Some(entry) if entry.is_managed() => match entry.key() {
      Some(key) => Base::Managed {
        key,
        disabled: entry.disabled,
      },
      // A managed entry without content cannot exist on this branch; treat
      // it like a dormant one defensively.
      None => Base::Dormant {
        key: None,
        disabled: entry.disabled,
      },
    },
    Some(entry) => Base::Dormant {
      key: entry.key(),
      disabled: entry.disabled,
    },
  };
  let local_decision = match local {
    LocalState::Absent => Local::Absent,
    LocalState::Present(key) => Local::Present {
      key: key.clone(),
      disabled: false,
    },
    LocalState::Disabled(key) => Local::Present {
      key: key.clone(),
      disabled: true,
    },
    LocalState::Both(enabled, disabled) => Local::Both {
      enabled: enabled.clone(),
      disabled: disabled.clone(),
    },
  };
  let managed = baseline.is_some_and(BaselineFile::is_managed);
  let restore_whole = managed
    && context
      .ignores
      .files
      .get(path)
      .is_some_and(|entry| entry.whole);
  let replace_added = !managed && context.ignores.ignores_added(path);
  let restored_added = replace_added
    && ship
      .as_ref()
      .is_some_and(|ship| actual_local.key().is_some_and(|key| *key != ship.key));
  let restored = restore_whole || restored_local || restored_added;
  let decision = decide(
    path,
    &DecisionInput {
      policy,
      remote: ship.as_ref(),
      base,
      local: local_decision,
      restore_whole,
      replace_added,
    },
  );
  let local_key = local.key().cloned();
  let local_size = actual_local.key().map(|key| key.size);
  match &decision.action {
    Action::WriteRemote { key, variant } => {
      let kind = match baseline {
        Some(entry) if entry.is_managed() || entry.key().is_some() => ChangeKind::Update,
        _ => ChangeKind::Add,
      };
      diff.changes.push(FileChange {
        path: path.to_string(),
        kind,
        remote: Some(key.clone()),
        local_size,
        restored,
      });
      variants.insert(path.to_string(), variant.disabled());
    }
    Action::Rename { variant, .. } => {
      if restored_local {
        let remote = ship.as_ref().expect("a restored text file is shipped");
        diff.changes.push(FileChange {
          path: path.to_string(),
          kind: ChangeKind::Update,
          remote: Some(remote.key.clone()),
          local_size,
          restored: true,
        });
        restored_writes.insert(path.to_string());
      } else {
        diff.changes.push(FileChange {
          path: path.to_string(),
          kind: match variant {
            super::decide::Variant::Disabled => ChangeKind::Disable,
            super::decide::Variant::Enabled => ChangeKind::Enable,
          },
          remote: None,
          local_size,
          restored,
        });
      }
      variants.insert(path.to_string(), variant.disabled());
    }
    Action::Delete => {
      diff.changes.push(FileChange {
        path: path.to_string(),
        kind: ChangeKind::Delete,
        remote: None,
        local_size,
        restored: false,
      });
      if policy == Policy::Delete {
        let dirs: Vec<String> = delete_dirs
          .iter()
          .filter(|rule| {
            path
              .to_lowercase()
              .starts_with(&format!("{}/", rule.path.to_lowercase()))
          })
          .map(|rule| rule.path.clone())
          .collect();
        if !dirs.is_empty() {
          prune_dirs.insert(path.to_string(), dirs);
        }
      }
    }
    Action::Retire => {
      diff.changes.push(FileChange {
        path: path.to_string(),
        kind: ChangeKind::Retire,
        remote: None,
        local_size,
        restored: false,
      });
    }
    Action::Nothing => {
      if restored_local && decision.conflict.is_none() && policy == Policy::Ship {
        let remote = ship.as_ref().expect("a restored text file is shipped");
        let disabled = disabled_outcome(
          remote.disabled,
          baseline.and_then(|entry| entry.key().map(|_| entry.disabled)),
          local.variant_disabled(),
        );
        diff.changes.push(FileChange {
          path: path.to_string(),
          kind: ChangeKind::Update,
          remote: Some(remote.key.clone()),
          local_size,
          restored: true,
        });
        variants.insert(path.to_string(), disabled);
        restored_writes.insert(path.to_string());
      }
    }
  }
  if let Some(conflict) = &decision.conflict {
    let kind = match conflict {
      DecisionConflict::UnmanagedFileInTheWay => ConflictKind::UnmanagedFileInTheWay,
      DecisionConflict::Remanage => ConflictKind::Remanage,
      DecisionConflict::ModifiedRemovedRemotely => ConflictKind::ModifiedLocallyRemovedRemotely,
      DecisionConflict::DeletedChangedRemotely => ConflictKind::DeletedLocallyChangedRemotely,
      DecisionConflict::ModifiedChangedRemotely => ConflictKind::ModifiedLocallyChangedRemotely,
    };
    let baseline_key = baseline.and_then(BaselineFile::key);
    // The variant the path's file ends up at, however the conflict is
    // answered: "take remote" writes the new file there, and a kept-local
    // file sitting at the other variant is renamed (§5.2: the disabled state
    // is decided separately from the content, a content conflict does not
    // suspend it). `None` when the path has no disabled state to settle.
    // A file in the way never had a recorded state to compare against, so
    // its local variant wins; every other conflict takes the three-way.
    let remote_disabled = ship.as_ref().map(|ship| {
      if matches!(conflict, DecisionConflict::UnmanagedFileInTheWay) {
        local
          .variant_disabled()
          .unwrap_or_else(|| ship.disabled.unwrap_or(false))
      } else {
        disabled_outcome(
          ship.disabled,
          baseline.and_then(|entry| entry.key().map(|_| entry.disabled)),
          local.variant_disabled(),
        )
      }
    });
    diff.conflicts.push(Conflict {
      path: path.to_string(),
      kind,
      baseline: baseline_key,
      local: local_key,
      remote: ship.as_ref().map(|ship| ship.key.clone()),
      remote_disabled,
      local_disabled: local.variant_disabled(),
      hunks: Vec::new(),
    });
  }
  match decision.next {
    NextBaseline::Unchanged => {
      if let Some(entry) = baseline {
        next_baseline.insert(path.to_string(), entry.clone());
      }
    }
    NextBaseline::Remove => {}
    NextBaseline::Set(entry) => {
      next_baseline.insert(path.to_string(), entry);
    }
  }
}

/// Hash the local files both versions care about once, then run the decision
/// over every candidate path. Merging needs the remote bytes, which the
/// caller fetches after this first look.
pub async fn compare(
  root: &Path,
  baseline: &ModpackBaseline,
  remote: &RemoteModpack,
) -> USTBLResult<Compared> {
  let baseline_map = baseline_map(baseline);
  let (paths, delete_dirs) = candidate_paths(root, &baseline_map, remote)?;
  let baseline_map = align_baseline(baseline_map, &paths);
  let root = root.to_path_buf();
  let local_root = root.clone();
  let scan_paths = paths.clone();
  let local = tokio::task::spawn_blocking(move || collect_local_states(&local_root, &scan_paths))
    .await
    .map_err(|e| USTBLError(e.to_string()))??;
  record_states(scan_cache(), &root, &local);
  // The baseline's or the manifest's spelling may not be the disk's on a
  // case-insensitive file system; a path with nothing at its own spelling
  // falls back to the file whose name only differs in case (§3).
  let mut local = local;
  let folded_root = root.clone();
  let folded_paths = paths.clone();
  let folded_states = local.clone();
  let folded = tokio::task::spawn_blocking(move || {
    find_folded_matches(&folded_root, &folded_paths, &folded_states)
  })
  .await
  .map_err(|e| USTBLError(e.to_string()))?;
  for (path, spelling, state) in folded {
    record_states(
      scan_cache(),
      &root,
      &BTreeMap::from([(spelling, state.clone())]),
    );
    local.insert(path, state);
  }
  // A local file that only differs in normalized-away noise counts as the
  // recorded content. This folds the key before the decision sees it, for
  // managed entries and dormant ones carrying content alike (§5.1: ≡B means
  // the update fires without a remanage prompt).
  for (path, entry) in &baseline_map {
    let Some(baseline_key) = entry.key() else {
      continue;
    };
    let Some(state) = local.get(path) else {
      continue;
    };
    let Some(local_key) = state.key() else {
      continue;
    };
    if *local_key == baseline_key {
      continue;
    }
    let variant_path = match state.variant_disabled() {
      Some(true) => format!("{path}{DISABLED_SUFFIX}"),
      _ => path.clone(),
    };
    let equivalent = base_store::load(&root, &baseline_key.sha1)
      .ok()
      .flatten()
      .and_then(|base| {
        let local_bytes = std::fs::read(root.join(&variant_path)).ok()?;
        Some(text::normalize_text(path, &base)? == text::normalize_text(path, &local_bytes)?)
      })
      .unwrap_or(false);
    if equivalent {
      local.insert(
        path.clone(),
        match state.variant_disabled() {
          Some(true) => LocalState::Disabled(baseline_key),
          _ => LocalState::Present(baseline_key),
        },
      );
    }
  }
  let ignores_on_disk = ignores::read(&root);
  let ignores = ignores_on_disk.validated(baseline);
  let actual_local = local.clone();
  let mut restored_locals = BTreeMap::new();
  for (path, entry) in &ignores.files {
    let Some(state) = local.get(path).cloned() else {
      continue;
    };
    let Some(bytes) = ignores::restored_local(&root, path, entry, &state) else {
      continue;
    };
    let mut restored_key = FileKey {
      sha1: hex::encode(Sha1::digest(&bytes)),
      size: bytes.len() as u64,
    };
    if let Some(base_key) = baseline_map.get(path).and_then(BaselineFile::key) {
      let equivalent = base_store::load(&root, &base_key.sha1)
        .ok()
        .flatten()
        .and_then(|base| {
          Some(text::normalize_text(path, &base)? == text::normalize_text(path, &bytes)?)
        })
        .unwrap_or(false);
      if equivalent {
        restored_key = base_key;
      }
    }
    local.insert(
      path.clone(),
      match state.variant_disabled() {
        Some(true) => LocalState::Disabled(restored_key),
        _ => LocalState::Present(restored_key),
      },
    );
    restored_locals.insert(path.clone(), bytes);
  }
  let context = DecisionContext {
    remote,
    ignores: &ignores,
  };
  let mut diff = Diff::default();
  let mut next_baseline = BTreeMap::new();
  let mut variants = BTreeMap::new();
  let mut prune_dirs = BTreeMap::new();
  let mut restored_writes = BTreeSet::new();
  let mut both_variants = Vec::new();
  for path in &paths {
    let entry = baseline_map.get(path);
    let state = local.get(path).cloned().unwrap_or(LocalState::Absent);
    let actual_state = actual_local
      .get(path)
      .cloned()
      .unwrap_or(LocalState::Absent);
    // Both variants on disk refuses the plan when the path is in play; a
    // delete rule clears both without asking.
    if let LocalState::Both(..) = &state {
      let policy = remote.policy_of(path);
      let involves = policy != Policy::Delete
        && (policy == Policy::Ship || entry.is_some_and(|e| e.is_managed()));
      if involves {
        both_variants.push(path.clone());
        continue;
      }
    }
    decide_path(
      path,
      &context,
      entry,
      &state,
      &actual_state,
      restored_locals.contains_key(path),
      &delete_dirs,
      &mut diff,
      &mut next_baseline,
      &mut variants,
      &mut prune_dirs,
      &mut restored_writes,
    );
  }
  Ok(Compared {
    diff,
    next_baseline: next_baseline.into_values().collect(),
    variants,
    both_variants,
    prune_dirs,
    restored_locals,
    restored_writes,
    ignores,
    ignores_on_disk,
    restore_components: components_changed(baseline, remote),
  })
}

/// The steps the apply runs, from the prepared plan and the player's answers.
/// Unanswered conflicts take the new version; a kept-local file that needs a
/// variant flip is renamed instead of written.
pub fn resolve(prepared: &Prepared, choices: &BTreeMap<String, ConflictChoice>) -> Vec<Operation> {
  let mut operations = Vec::new();
  for change in prepared
    .diff
    .changes
    .iter()
    .chain(&prepared.diff.auto_merged)
  {
    match change.kind {
      ChangeKind::Add | ChangeKind::Update => operations.push(Operation {
        path: change.path.clone(),
        write: change.remote.clone(),
        final_disabled: prepared
          .variants
          .get(&change.path)
          .copied()
          .unwrap_or(false),
        rename: false,
        write_local: false,
        prune_dirs: Vec::new(),
      }),
      ChangeKind::Delete => operations.push(Operation {
        path: change.path.clone(),
        write: None,
        final_disabled: false,
        rename: false,
        write_local: false,
        prune_dirs: prepared
          .prune_dirs
          .get(&change.path)
          .cloned()
          .unwrap_or_default(),
      }),
      ChangeKind::Disable | ChangeKind::Enable => {
        // Rename-only: the content is the local file's; the apply moves it
        // out of its current variant into the other.
        operations.push(Operation {
          path: change.path.clone(),
          write: None,
          final_disabled: change.kind == ChangeKind::Disable,
          rename: true,
          write_local: false,
          prune_dirs: Vec::new(),
        });
      }
      ChangeKind::Retire => {}
    }
  }
  for conflict in &prepared.diff.conflicts {
    let take_remote =
      choices.get(&conflict.path).copied().unwrap_or_default() == ConflictChoice::TakeRemote;
    if take_remote {
      operations.push(Operation {
        path: conflict.path.clone(),
        write: conflict.remote.clone(),
        final_disabled: conflict.remote_disabled.unwrap_or(false),
        rename: false,
        write_local: false,
        prune_dirs: Vec::new(),
      });
    } else if prepared.restored_locals.contains_key(&conflict.path) {
      operations.push(Operation {
        path: conflict.path.clone(),
        write: conflict.remote.clone(),
        final_disabled: conflict
          .remote_disabled
          .or(conflict.local_disabled)
          .unwrap_or(false),
        rename: false,
        write_local: true,
        prune_dirs: Vec::new(),
      });
    } else if let (true, Some(outcome)) = (
      conflict.remote.is_some() && conflict.local.is_some(),
      conflict.remote_disabled,
    ) {
      // Keeping the local content does not keep the variant: the file still
      // moves to the outcome the disabled three-way settled (§5.2), so the
      // baseline entry and the disk agree. Already there, it simply stays.
      if conflict.local_disabled != Some(outcome) {
        operations.push(Operation {
          path: conflict.path.clone(),
          write: None,
          final_disabled: outcome,
          rename: true,
          write_local: false,
          prune_dirs: Vec::new(),
        });
      }
    }
  }
  operations.sort_by(|a, b| a.path.cmp(&b.path));
  operations
}

/// Say in the log why a conflict of a text extension has no line blocks.
fn log_missing_blocks(root: &Path, conflict: &Conflict, remote: Option<&Vec<u8>>) {
  if !text::is_text_path(&conflict.path, &[]) {
    return;
  }
  let reason = match (conflict.kind, &conflict.baseline) {
    (ConflictKind::ModifiedLocallyChangedRemotely, Some(base)) => {
      if base_store::load(root, &base.sha1).ok().flatten().is_none() {
        "the installed text was not kept"
      } else if remote.is_none() {
        "the new text was not read (not UTF-8 text, or over the size limit)"
      } else {
        "the local, installed or new text is not valid UTF-8 text"
      }
    }
    (ConflictKind::ModifiedLocallyChangedRemotely, None) => "no installed content is recorded",
    _ => "this kind of conflict has no installed text to merge from",
  };
  log::info!(
    "modpack update: no text blocks for {} ({:?}): {reason}",
    conflict.path,
    conflict.kind
  );
}

/// Finish a comparison after the remote bytes of conflicting text files were
/// fetched: merge what merges itself and give the rest its line conflicts.
pub fn finish(
  compared: Compared,
  root: &Path,
  remote: &RemoteModpack,
  remote_contents: &BTreeMap<String, Vec<u8>>,
) -> USTBLResult<Prepared> {
  let Compared {
    mut diff,
    next_baseline,
    variants,
    prune_dirs,
    restored_locals,
    restored_writes,
    ignores,
    ignores_on_disk,
    restore_components,
    ..
  } = compared;
  let mut merged_contents = BTreeMap::new();
  for path in &restored_writes {
    if let Some(bytes) = restored_locals.get(path) {
      merged_contents.insert(path.clone(), bytes.clone());
    }
  }
  let mut conflict_sources = BTreeMap::new();
  let local_content = |path: &str| {
    restored_locals
      .get(path)
      .cloned()
      .or_else(|| std::fs::read(root.join(path)).ok())
  };
  let mut remaining = Vec::new();
  for conflict in diff.conflicts {
    let merged = match (
      conflict.kind,
      conflict.baseline.as_ref(),
      conflict.local.as_ref(),
      conflict.remote.as_ref(),
      remote_contents.get(&conflict.path),
    ) {
      (
        super::diff::ConflictKind::ModifiedLocallyChangedRemotely,
        Some(base),
        Some(_local_key),
        Some(remote_key),
        Some(remote_bytes),
      ) => {
        let base_bytes = base_store::load(root, &base.sha1).ok().flatten();
        let local_bytes = local_content(&conflict.path);
        base_bytes.and_then(|base_bytes| {
          local_bytes.and_then(|local_bytes| {
            match merge_text(&conflict.path, &base_bytes, &local_bytes, remote_bytes) {
              Ok(bytes) => Some((remote_key.clone(), bytes)),
              Err(TextMergeError::Conflict(_))
              | Err(TextMergeError::InvalidText)
              | Err(TextMergeError::InvalidMergedFormat) => None,
            }
          })
        })
      }
      _ => None,
    };
    if let Some((remote_key, bytes)) = merged {
      merged_contents.insert(conflict.path.clone(), bytes);
      diff.auto_merged.push(super::diff::FileChange {
        path: conflict.path.clone(),
        kind: super::diff::ChangeKind::Update,
        remote: Some(remote_key),
        local_size: conflict.local.map(|key| key.size),
        restored: restored_locals.contains_key(&conflict.path),
      });
    } else {
      if let (
        super::diff::ConflictKind::ModifiedLocallyChangedRemotely,
        Some(base),
        Some(_),
        Some(_),
        Some(remote_bytes),
      ) = (
        conflict.kind,
        conflict.baseline.as_ref(),
        conflict.local.as_ref(),
        conflict.remote.as_ref(),
        remote_contents.get(&conflict.path),
      ) {
        if let (Some(base_bytes), Some(local_bytes)) = (
          base_store::load(root, &base.sha1).ok().flatten(),
          local_content(&conflict.path),
        ) {
          if let Ok(hunks) = text_conflicts(&conflict.path, &base_bytes, &local_bytes, remote_bytes)
          {
            let mut conflict = conflict;
            conflict.hunks = hunks;
            conflict_sources.insert(
              conflict.path.clone(),
              (base_bytes, local_bytes, remote_bytes.clone()),
            );
            remaining.push(conflict);
            continue;
          }
        }
      }
      log_missing_blocks(root, &conflict, remote_contents.get(&conflict.path));
      remaining.push(conflict);
    }
  }
  diff.conflicts = remaining;
  let plan_hash = plan_hash(remote, &diff, &next_baseline, &ignores, restore_components);
  Ok(Prepared {
    diff,
    plan_hash,
    restore_components,
    ignores,
    ignores_on_disk,
    merged_contents,
    conflict_sources,
    restored_locals,
    next_baseline,
    variants,
    prune_dirs,
  })
}

#[cfg(test)]
mod tests;
