//! Applying a modpack update to an instance directory.
//!
//! Nothing in the instance is touched until every new file has been fetched
//! into a staging area and verified. Before the first move a journal is
//! written, and everything that is replaced or removed is moved into a backup
//! folder instead of being deleted. If anything fails, or the launcher dies
//! half way, the journal is enough to put every file back.

use super::diff::{FileKey, Operation, DISABLED_SUFFIX};
use super::packs::{FetchGroup, PackFetch, PackSession};
use super::remote::{ComponentPack, FileSource, RemoteFile, RemoteModpack, UPDATE_DIR};
use crate::error::USTBLResult;
use crate::file_error::{tag, AtPath};
use crate::instance::models::misc::{Instance, InstanceError, InstanceOrigin};
use crate::instance::modpack::components::snapshot::{COMPONENTS_FILE_NAME, SNAPSHOT_FILE_NAME};
use crate::instance::modpack::core::base_store;
use crate::instance::modpack::core::baseline::{
  hash_file, BaselineLoader, ComponentRef, ModpackBaseline, BASELINE_FILE_NAME,
};
use crate::storage::{write_atomic, Durability};
use crate::tasks::download::DownloadParam;
use crate::tasks::streams::reporter::TransferRate;
use crate::tasks::streams::DownloadCounters;
use crate::utils::fs::ensure_no_reparse_point;
use async_trait::async_trait;
use futures::stream::{FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const JOURNAL_FILE: &str = "journal.json";
const JOURNAL_SCHEMA: u32 = 1;
const INSTANCE_CONFIG_FILE: &str = "ustblcfg.json";
const FETCH_CONCURRENCY: usize = 8;
const STAGING_META: &str = "manifest.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StagingMeta {
  version_id: String,
  plan_hash: String,
}

fn update_dir(root: &Path) -> PathBuf {
  root.join(UPDATE_DIR)
}

fn staging_dir(root: &Path) -> PathBuf {
  update_dir(root).join("staging")
}

/// Where the files of a component pack are fetched to.
fn components_dir(root: &Path) -> PathBuf {
  update_dir(root).join("components")
}

fn backup_dir(root: &Path) -> PathBuf {
  update_dir(root).join("backup")
}

/// The previous update's backup, kept until the next update replaces it.
const LAST_JOURNAL_NAME: &str = "journal.json";

fn last_backup_dir(root: &Path) -> PathBuf {
  update_dir(root).join("last-backup")
}

fn journal_path(root: &Path) -> PathBuf {
  update_dir(root).join(JOURNAL_FILE)
}

fn staging_meta_path(root: &Path) -> PathBuf {
  // Keep bookkeeping outside the payload namespace (a pack may legitimately
  // ship a root-level manifest.json).
  update_dir(root).join(format!("staging-{STAGING_META}"))
}

fn read_staging_meta(root: &Path) -> io::Result<Option<StagingMeta>> {
  let path = staging_meta_path(root);
  match fs::read(&path) {
    Ok(bytes) => {
      Ok(Some(serde_json::from_slice(&bytes).map_err(|error| {
        io::Error::new(io::ErrorKind::InvalidData, error)
      })?))
    }
    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
    Err(error) => Err(tag(error, &path, Some(root))),
  }
}

fn write_staging_meta(root: &Path, meta: &StagingMeta) -> io::Result<()> {
  let staging = staging_dir(root);
  let path = staging_meta_path(root);
  super::ensure_path(root, &path)?;
  super::ensure_path(root, &staging)?;
  fs::create_dir_all(&staging).at_in(&staging, root)?;
  write_atomic(&path, &serde_json::to_vec_pretty(meta)?, Durability::NoSync).at_in(&path, root)
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum JournalState {
  /// Files are being moved; a crash here is undone.
  Committing,
  /// Everything is in place; only cleanup is left.
  Committed,
}

#[derive(Debug, PartialEq, Eq, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct JournalOp {
  path: String,
  /// A regular file sat at `path` before the update.
  had_original: bool,
  /// `<path>.disabled` existed and is moved aside too.
  moves_disabled: bool,
  /// The update put a file at the enabled slot. Journals from before the
  /// field existed wrote there unless the op was a removal; they never
  /// distinguish, and the old rollback behaved the same either way.
  #[serde(default)]
  writes_enabled: Option<bool>,
  /// The update left a file at the disabled slot (a disabled ship, or a
  /// variant flip); a rollback removes it. Missing from old journals, which
  /// never wrote there without moving the local file aside first.
  #[serde(default)]
  writes_disabled: bool,
  /// Directories this op's deletion emptied, walked up to and including the
  /// rule's directory; recreated on rollback.
  #[serde(default)]
  pruned_dirs: Vec<String>,
}

#[derive(Debug, PartialEq, Eq, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Journal {
  schema: u32,
  state: JournalState,
  from_version: String,
  to_version: String,
  ops: Vec<JournalOp>,
  /// Instance files rewritten by the update, saved under `backup/meta`.
  meta_present: Vec<String>,
  meta_absent: Vec<String>,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Stage {
  WaitingClient,
  /// Fetching the version detail and comparing it with the instance.
  Preparing,
  /// Asking the platform where the needed files sit in its packs.
  Locating,
  Fetching,
  Applying,
  Finalizing,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Preparation {
  Manifest,
  Archive,
  Comparing,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
  pub stage: Stage,
  pub done: usize,
  pub total: usize,
  pub bytes_done: u64,
  pub bytes_total: u64,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub detail: Option<Preparation>,
  /// Network payload only, never locally staged or extracted bytes.
  #[serde(default)]
  pub speed: u64,
}

impl Progress {
  pub(super) fn stage(stage: Stage, total: usize) -> Self {
    Self {
      stage,
      done: 0,
      total,
      bytes_done: 0,
      bytes_total: 0,
      detail: None,
      speed: 0,
    }
  }

  pub(super) fn preparing(detail: Preparation) -> Self {
    Self {
      detail: Some(detail),
      ..Self::stage(Stage::Preparing, 0)
    }
  }
}

/// Everything the update needs from the outside world.
#[async_trait]
pub trait UpdateEnv: Send + Sync {
  /// Refuse when the game is starting or running. Called after the update
  /// guard is held, so a launch cannot slip in after the check.
  fn ensure_not_running(&self) -> USTBLResult<()> {
    Ok(())
  }
  /// How many downloads may run side by side while fetching files.
  fn download_concurrency(&self) -> usize {
    FETCH_CONCURRENCY
  }
  /// Download `param.src` to `param.dest`. When `param.sha1` is set the
  /// download must verify it and fail otherwise (`DownloadTask` does); the
  /// engine then only checks the size.
  async fn fetch(
    &self,
    param: DownloadParam,
    counters: Option<Arc<DownloadCounters>>,
  ) -> USTBLResult<()>;
  /// Switch the instance to another loader version. Runs after the journal is
  /// written, so the instance files it rewrites are restored on failure.
  async fn switch_loader(&self, loader: &BaselineLoader) -> USTBLResult<()>;
  /// Rebuild the component profile (client json, libraries, launch arguments)
  /// from the pack files fetched into `staged`. Same journal guarantee as
  /// `switch_loader`: the instance files it rewrites are restored on failure.
  async fn restore_components(&self, pack: &ComponentPack, staged: &Path) -> USTBLResult<()>;
  /// Point the instance at the new version once its files are in place.
  async fn commit_origin(&self, version_id: &str) -> USTBLResult<()>;
  fn report(&self, progress: Progress);
  /// Whether the caller asked to abandon the run. Only honoured until
  /// `begin_commit` succeeds.
  fn cancel_requested(&self) -> bool {
    false
  }
  /// Resolves once the caller asks to abandon the run; never, by default.
  async fn cancelled(&self) {
    std::future::pending::<()>().await
  }
  /// Called once everything is staged and nothing has been written to the
  /// instance yet, right before `begin_commit`. The caller may wait here for
  /// what the commit needs (a first install waits for the game client). The
  /// run can still be cancelled while it waits; an error ends the run like any
  /// other failure before the journal, so the staged files stay for a retry.
  async fn before_commit(&self) -> USTBLResult<()> {
    Ok(())
  }
  /// Called once, right before the journal is written. Fails when the run was
  /// cancelled; otherwise the run can no longer be cancelled.
  fn begin_commit(&self) -> USTBLResult<()> {
    Ok(())
  }
}

fn cancelled_error() -> crate::error::USTBLError {
  InstanceError::ModpackInstallInterrupted.into()
}

pub struct UpdateRequest {
  pub root: PathBuf,
  pub instance_name: String,
  pub operations: Vec<Operation>,
  pub remote: RemoteModpack,
  pub origin: InstanceOrigin,
  pub previous_loader: BaselineLoader,
  /// Component chain recorded in the new baseline.
  pub components: Option<Vec<ComponentRef>>,
  /// Fingerprint of the component pack the instance holds after the update,
  /// recorded in the new baseline.
  pub component_fingerprint: Option<String>,
  /// Rebuild the component profile from the remote version's pack: into an
  /// instance that has none, or over one whose pack differs. Takes the place
  /// of the loader switch.
  pub restore_components: bool,
  /// Content for automatically merged text files. Other operations fetch the
  /// remote file through its normal source.
  pub merged_contents: BTreeMap<String, Vec<u8>>,
  /// New-version text bytes the caller already has, keyed by relative path.
  /// Cached as the baseline copy after the update so a locally edited file
  /// keeps a base to diff against.
  pub base_texts: BTreeMap<String, Vec<u8>>,
  /// The baseline entries the update records when it commits, as the decision
  /// computed them (dormant entries included).
  pub next_baseline: Vec<crate::instance::modpack::core::baseline::BaselineFile>,
  /// The local ignores as the plan saw them and as the update leaves them;
  /// `None` leaves the file alone. Written inside the transaction.
  pub ignores: Option<super::ignores::IgnoresUpdate>,
  /// The optional files the instance holds after the update and which of them
  /// the player chose; `None` leaves the record alone. Written inside the
  /// transaction.
  pub optional: Option<super::optional::OptionalRecord>,
  /// Identifies the plan whose staged files may be reused after a failure.
  pub plan_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LocalFileState {
  occupied: bool,
  key: Option<FileKey>,
}

type OperationStates = BTreeMap<String, (LocalFileState, LocalFileState)>;

fn local_file_state(path: &Path) -> io::Result<LocalFileState> {
  let metadata = match fs::metadata(path) {
    Ok(metadata) => metadata,
    Err(error) if error.kind() == io::ErrorKind::NotFound => {
      return Ok(LocalFileState {
        occupied: false,
        key: None,
      });
    }
    Err(error) => return Err(tag(error, path, None)),
  };
  let key = if metadata.is_file() {
    let (sha1, size) = hash_file(path)?;
    Some(FileKey { sha1, size })
  } else {
    None
  };
  Ok(LocalFileState {
    occupied: true,
    key,
  })
}

fn operation_states(root: &Path, operations: &[Operation]) -> io::Result<OperationStates> {
  let mut states = BTreeMap::new();
  for operation in operations {
    states.insert(
      operation.path.clone(),
      (
        local_file_state(&root.join(&operation.path))?,
        local_file_state(&root.join(disabled_path(&operation.path)))?,
      ),
    );
  }
  Ok(states)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Recovery {
  Nothing,
  RolledBack,
  CleanedUp,
}

fn active_updates() -> &'static Mutex<HashSet<PathBuf>> {
  static ACTIVE: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
  ACTIVE.get_or_init(Default::default)
}

/// Holds the right to modify one instance; at most one update runs at a time.
#[derive(Debug)]
pub struct UpdateGuard(PathBuf);

impl UpdateGuard {
  /// Run `action` only while no update holds `root`; the registry stays locked
  /// for the duration, so no update can start in between.
  pub fn while_idle<T>(root: &Path, action: impl FnOnce() -> T) -> USTBLResult<T> {
    let active = active_updates().lock()?;
    if active.contains(root) {
      return Err(InstanceError::ModpackUpdateBusy.into());
    }
    Ok(action())
  }
  pub fn acquire(root: &Path) -> USTBLResult<Self> {
    let mut active = active_updates().lock()?;
    if !active.insert(root.to_path_buf()) {
      return Err(InstanceError::ModpackUpdateBusy.into());
    }
    Ok(Self(root.to_path_buf()))
  }
}

impl Drop for UpdateGuard {
  fn drop(&mut self) {
    if let Ok(mut active) = active_updates().lock() {
      active.remove(&self.0);
    }
  }
}

fn io_error(error: io::Error) -> crate::error::USTBLError {
  crate::error::USTBLError(error.to_string())
}

fn write_journal(root: &Path, journal: &Journal) -> io::Result<()> {
  let path = journal_path(root);
  super::ensure_path(root, &path)?;
  write_atomic(
    &path,
    &serde_json::to_vec_pretty(journal)?,
    Durability::Sync,
  )
  .at_in(&path, root)
}

fn read_journal(root: &Path) -> io::Result<Option<Journal>> {
  let path = journal_path(root);
  match fs::read(&path) {
    Ok(bytes) => {
      Ok(Some(serde_json::from_slice(&bytes).map_err(|e| {
        io::Error::new(io::ErrorKind::InvalidData, e)
      })?))
    }
    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
    Err(error) => Err(tag(error, &path, Some(root))),
  }
}

fn current_origin_version(root: &Path) -> Option<String> {
  let bytes = fs::read(root.join(INSTANCE_CONFIG_FILE)).ok()?;
  let instance = serde_json::from_slice::<Instance>(&bytes).ok()?;
  instance.origin.map(|origin| origin.version_id)
}

fn origin_has_committed(root: &Path, journal: &Journal) -> bool {
  current_origin_version(root).as_deref() == Some(journal.to_version.as_str())
}

/// Rename `from` to `to`. A failure names `from`: that is the file a scanner
/// or another program holds on to.
fn move_file(root: &Path, from: &Path, to: &Path) -> io::Result<()> {
  if let Some(parent) = to.parent() {
    fs::create_dir_all(parent).at_in(parent, root)?;
  }
  fs::rename(from, to).at_in(from, root)
}

fn remove_file_if_exists(root: &Path, path: &Path) -> io::Result<()> {
  match fs::remove_file(path) {
    Err(error) if error.kind() != io::ErrorKind::NotFound => Err(tag(error, path, Some(root))),
    _ => Ok(()),
  }
}

fn meta_files(instance_name: &str, restoring_components: bool) -> Vec<String> {
  let mut names = vec![
    BASELINE_FILE_NAME.to_string(),
    INSTANCE_CONFIG_FILE.to_string(),
    format!("{instance_name}.json"),
    super::ignores::meta_name(),
    super::release::meta_name(),
    super::optional::meta_name(),
  ];
  if restoring_components {
    names.extend([
      format!("{instance_name}.jar"),
      COMPONENTS_FILE_NAME.to_string(),
      SNAPSHOT_FILE_NAME.to_string(),
    ]);
  }
  names
}

fn disabled_path(path: &str) -> String {
  format!("{path}{DISABLED_SUFFIX}")
}

/// Undo a journal that never reached `Committed`. Safe to run repeatedly.
fn roll_back(root: &Path, journal: &Journal) -> io::Result<()> {
  roll_back_from(root, &backup_dir(root), journal)
}

/// Whether `path` is a relative path with `/` separators that stays inside the
/// instance. Stricter than a host needs: a drive letter, a backslash or a `..`
/// could name a file outside the instance once joined to the root.
fn is_inside_instance(path: &str) -> bool {
  !path.is_empty()
    && !path.starts_with('/')
    && !path.contains(['\\', ':', '\0'])
    && path
      .split('/')
      .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
    && Path::new(path)
      .components()
      .all(|component| matches!(component, std::path::Component::Normal(_)))
}

/// [`is_inside_instance`] and not inside the update directory. Windows ignores
/// trailing dots and spaces, so `.ustbl-update.` counts as that directory.
fn journal_path_is_safe(path: &str) -> bool {
  is_inside_instance(path)
    && !path.split('/').next().is_some_and(|first| {
      first
        .trim_end_matches(['.', ' '])
        .eq_ignore_ascii_case(UPDATE_DIR)
    })
}

/// A meta name is a bare file name in the instance root, or one of the files
/// the engine keeps in the update directory.
fn journal_meta_name_is_safe(name: &str) -> bool {
  let in_update_dir = [
    super::ignores::meta_name(),
    super::release::meta_name(),
    super::optional::meta_name(),
  ]
  .iter()
  .any(|known| known == name);
  in_update_dir || (!name.contains('/') && journal_path_is_safe(name))
}

/// A journal is read back from the instance folder, which a modpack could have
/// written to, so nothing in it is trusted before a rollback deletes or writes.
/// Every path must stay inside the instance and out of the update directory.
/// Nothing is touched when any entry is refused.
fn validate_journal(journal: &Journal) -> io::Result<()> {
  let refuse = |kind: &str, value: &str| {
    log::warn!("Refused to roll back a modpack update: unsafe {kind} in the journal: {value:?}");
    Err(io::Error::new(
      io::ErrorKind::InvalidData,
      format!("unsafe {kind} in the update journal"),
    ))
  };
  for op in &journal.ops {
    if !journal_path_is_safe(&op.path) {
      return refuse("path", &op.path);
    }
    if let Some(dir) = op.pruned_dirs.iter().find(|dir| !journal_path_is_safe(dir)) {
      return refuse("pruned directory", dir);
    }
  }
  for name in journal.meta_present.iter().chain(&journal.meta_absent) {
    if !journal_meta_name_is_safe(name) {
      return refuse("meta file name", name);
    }
  }
  Ok(())
}

/// Preflight every path a rollback may touch. Runs before the first write or
/// delete so a refusal still leaves the instance untouched, keeping the
/// all-or-nothing guarantee of [`validate_journal`].
fn ensure_rollback_paths_safe(root: &Path, backup: &Path, journal: &Journal) -> io::Result<()> {
  for op in &journal.ops {
    ensure_no_reparse_point(root, &root.join(&op.path))?;
    ensure_no_reparse_point(root, &root.join(disabled_path(&op.path)))?;
    ensure_no_reparse_point(root, &backup.join("files").join(&op.path))?;
    ensure_no_reparse_point(root, &backup.join("files").join(disabled_path(&op.path)))?;
    for dir in &op.pruned_dirs {
      ensure_no_reparse_point(root, &root.join(dir))?;
    }
  }
  for name in journal.meta_present.iter().chain(&journal.meta_absent) {
    ensure_no_reparse_point(root, &root.join(name))?;
    ensure_no_reparse_point(root, &backup.join("meta").join(name))?;
  }
  Ok(())
}

fn roll_back_from(root: &Path, backup: &Path, journal: &Journal) -> io::Result<()> {
  validate_journal(journal)?;
  ensure_rollback_paths_safe(root, backup, journal)?;
  for op in journal.ops.iter().rev() {
    let target = root.join(&op.path);
    let saved = backup.join("files").join(&op.path);
    // Restore or clear the enabled slot. Journals from before the field
    // existed always wrote there unless the op was a removal; the old
    // rollback behaved the same for both, so `unwrap_or(!had_original)`.
    let wrote_enabled = op.writes_enabled.unwrap_or(!op.had_original);
    if op.had_original && saved.is_file() {
      remove_file_if_exists(root, &target)?;
      move_file(root, &saved, &target)?;
    } else if wrote_enabled {
      remove_file_if_exists(root, &target)?;
    }
    let disabled = disabled_path(&op.path);
    if op.moves_disabled {
      let saved = backup.join("files").join(&disabled);
      remove_file_if_exists(root, &root.join(&disabled))?;
      if saved.is_file() {
        move_file(root, &saved, &root.join(&disabled))?;
      }
    } else if op.writes_disabled {
      remove_file_if_exists(root, &root.join(&disabled))?;
    }
  }
  for name in &journal.meta_present {
    let saved = backup.join("meta").join(name);
    if saved.is_file() {
      fs::copy(&saved, root.join(name)).at_in(&root.join(name), root)?;
    }
  }
  for name in &journal.meta_absent {
    remove_file_if_exists(root, &root.join(name))?;
  }
  // Recreate the directories the update pruned, deepest first.
  let mut dirs: Vec<&String> = journal
    .ops
    .iter()
    .flat_map(|op| op.pruned_dirs.iter())
    .collect();
  dirs.sort_by_key(|dir| std::cmp::Reverse(dir.matches('/').count()));
  dirs.dedup();
  for dir in dirs {
    fs::create_dir_all(root.join(dir)).at_in(&root.join(dir), root)?;
  }
  Ok(())
}

/// Best-effort cleanup never changes an already committed update into a failure.
fn note_cleanup(action: &str, result: io::Result<()>) -> bool {
  match result {
    Ok(()) => true,
    Err(error) if error.kind() == io::ErrorKind::NotFound => true,
    Err(error) => {
      log::warn!("modpack update cleanup failed ({action}): {error}");
      false
    }
  }
}

/// Drop temporary files and keep this update's backup only with its journal.
fn finish_cleanup(root: &Path, keep_backup: bool) {
  for path in [
    staging_dir(root),
    components_dir(root),
    update_dir(root).join("remote"),
  ] {
    if path.exists() {
      let _ = note_cleanup("remove temporary directory", fs::remove_dir_all(&path));
    }
  }
  let _ = note_cleanup(
    "remove staging metadata",
    fs::remove_file(staging_meta_path(root)),
  );

  let trash = update_dir(root).join("trash");
  if trash.exists() {
    let _ = note_cleanup(
      "remove an earlier trash directory",
      fs::remove_dir_all(&trash),
    );
  }
  let backup = backup_dir(root);
  let last = last_backup_dir(root);
  let journal = journal_path(root);
  if keep_backup && backup.exists() {
    // Move an older backup out of the way instead of deleting it before the
    // current backup is known to fit. A failed rotation gives up one rollback.
    let ready = if last.exists() {
      let destination = trash.join(uuid::Uuid::new_v4().to_string());
      note_cleanup("create the trash directory", fs::create_dir_all(&trash))
        && note_cleanup("retire the previous backup", fs::rename(&last, destination))
    } else {
      true
    };
    let moved = ready && note_cleanup("keep the current backup", fs::rename(&backup, &last));
    if moved {
      if !note_cleanup(
        "attach the current journal to its backup",
        fs::rename(&journal, last.join(LAST_JOURNAL_NAME)),
      ) {
        let _ = note_cleanup(
          "discard an unattached current journal",
          fs::remove_file(&journal),
        );
      }
    } else {
      // Never offer files from one update with another update's journal.
      if last.exists() {
        let _ = note_cleanup(
          "invalidate an unmatched previous backup",
          fs::remove_file(last.join(LAST_JOURNAL_NAME)),
        );
      }
      let _ = note_cleanup(
        "finish without a rollback backup",
        fs::remove_file(&journal),
      );
    }
  } else {
    if backup.exists() {
      let _ = note_cleanup("remove a rolled-back backup", fs::remove_dir_all(backup));
    }
    let _ = note_cleanup("remove the completed journal", fs::remove_file(journal));
  }
}

/// Whether the previous update can still be rolled back.
pub(super) fn can_roll_back_last(root: &Path) -> bool {
  fs::read(last_backup_dir(root).join(LAST_JOURNAL_NAME))
    .ok()
    .and_then(|bytes| serde_json::from_slice::<Journal>(&bytes).ok())
    .is_some_and(|journal| origin_has_committed(root, &journal))
}

/// Put the instance back the way it was before the last update. Files the
/// player changed since then are overwritten, so callers confirm first. The
/// backup is spent afterwards; returns whether there was one.
#[cfg_attr(not(test), allow(dead_code))]
fn roll_back_last(root: &Path) -> USTBLResult<bool> {
  roll_back_last_checked(root, || Ok(()))
}

/// [`roll_back_last`], running `check` once the update guard is held.
pub(super) fn roll_back_last_checked(
  root: &Path,
  check: impl FnOnce() -> USTBLResult<()>,
) -> USTBLResult<bool> {
  let _guard = UpdateGuard::acquire(root)?;
  check()?;
  recover_locked(root)?;
  let backup = last_backup_dir(root);
  let journal_file = backup.join(LAST_JOURNAL_NAME);
  let journal: Journal = match fs::read(&journal_file) {
    Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| io_error(e.into()))?,
    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
    Err(error) => return Err(io_error(tag(error, &journal_file, Some(root)))),
  };
  if !origin_has_committed(root, &journal) {
    return Ok(false);
  }
  roll_back_from(root, &backup, &journal).map_err(io_error)?;
  fs::remove_dir_all(&backup)
    .at_in(&backup, root)
    .map_err(io_error)?;
  Ok(true)
}

/// Hold the update guard for the whole unlink. Committed journals never block it;
/// a mid-flight journal without the target origin does.
pub(super) fn ensure_unlink_safe(root: &Path) -> USTBLResult<UpdateGuard> {
  let guard = UpdateGuard::acquire(root)?;
  if let Some(journal) = read_journal(root).map_err(io_error)? {
    if journal.state == JournalState::Committing && !origin_has_committed(root, &journal) {
      return Err(InstanceError::ModpackUpdateUnlinkPending.into());
    }
  }
  Ok(guard)
}

/// Finish or undo whatever an interrupted update left behind.
pub fn recover(root: &Path) -> USTBLResult<Recovery> {
  recover_checked(root, || Ok(()))
}

/// [`recover`], running `check` once the update guard is held.
pub(super) fn recover_checked(
  root: &Path,
  check: impl FnOnce() -> USTBLResult<()>,
) -> USTBLResult<Recovery> {
  let _guard = UpdateGuard::acquire(root)?;
  check()?;
  recover_locked(root)
}

fn recover_locked(root: &Path) -> USTBLResult<Recovery> {
  let Some(journal) = read_journal(root).map_err(io_error)? else {
    // Pre-transaction downloads belong to the next apply attempt. `run`
    // checks their target and hashes before using them; recovery must not
    // erase them merely because no transaction has started yet.
    return Ok(Recovery::Nothing);
  };
  match journal.state {
    JournalState::Committing if origin_has_committed(root, &journal) => {
      // The origin is the commit point. A failed `Committed` journal write must
      // not turn a finished update into a rollback on the next launch.
      finish_cleanup(root, true);
      Ok(Recovery::CleanedUp)
    }
    JournalState::Committing => {
      roll_back(root, &journal).map_err(io_error)?;
      finish_cleanup(root, false);
      Ok(Recovery::RolledBack)
    }
    JournalState::Committed => {
      finish_cleanup(root, true);
      Ok(Recovery::CleanedUp)
    }
  }
}

/// Writes through to `inner` while hashing what passes.
struct HashingWriter<W> {
  inner: W,
  hasher: Sha1,
  size: u64,
}

impl<W: io::Write> io::Write for HashingWriter<W> {
  fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
    let written = self.inner.write(buf)?;
    self.hasher.update(&buf[..written]);
    self.size += written as u64;
    Ok(written)
  }

  fn flush(&mut self) -> io::Result<()> {
    self.inner.flush()
  }
}

/// Extract `entry` to `dest`, hashing it on the way out. A file that does not
/// match `key` is removed and rejected.
fn extract_entry(archive: &Path, entry: &str, dest: &Path, key: &FileKey) -> USTBLResult<()> {
  let mut zip = zip::ZipArchive::new(fs::File::open(archive).at(archive).map_err(io_error)?)?;
  extract_entry_from(&mut zip, entry, dest, key)
}

fn extract_entry_from(
  zip: &mut zip::ZipArchive<fs::File>,
  entry: &str,
  dest: &Path,
  key: &FileKey,
) -> USTBLResult<()> {
  let mut source = zip.by_name(entry)?;
  if let Some(parent) = dest.parent() {
    fs::create_dir_all(parent).at(parent).map_err(io_error)?;
  }
  let mut out = HashingWriter {
    inner: fs::File::create(dest).at(dest).map_err(io_error)?,
    hasher: Sha1::new(),
    size: 0,
  };
  io::copy(&mut source, &mut out).at(dest).map_err(io_error)?;
  let HashingWriter { hasher, size, .. } = out;
  if hex::encode(hasher.finalize()) != key.sha1 || size != key.size {
    let _ = fs::remove_file(dest);
    return Err(InstanceError::ModpackUpdateVerifyFailed.into());
  }
  Ok(())
}

/// How many override files one archive unit extracts at most, and how many
/// bytes. Bounds how long a unit runs without reporting progress or noticing a
/// cancel.
const ARCHIVE_UNIT_FILES: usize = 64;
const ARCHIVE_UNIT_BYTES: u64 = 64 * 1024 * 1024;

/// Extract `entries` of one archive through a single open `ZipArchive`,
/// checking `stop` before each file.
fn extract_entries(
  archive: &Path,
  entries: Vec<(String, PathBuf, FileKey)>,
  stop: &AtomicBool,
) -> USTBLResult<()> {
  let mut zip = zip::ZipArchive::new(fs::File::open(archive).at(archive).map_err(io_error)?)?;
  for (entry, dest, key) in entries {
    if stop.load(Ordering::SeqCst) {
      return Err(cancelled_error());
    }
    extract_entry_from(&mut zip, &entry, &dest, &key)?;
  }
  Ok(())
}

/// Run [`extract_entries`] on the blocking pool. A cancel stops it before the
/// next file; the unit is still awaited, because a blocking extractor cannot be
/// aborted while a retry or discard starts using the staging.
async fn extract_archive_unit(
  env: &dyn UpdateEnv,
  archive: &Path,
  files: &[(&RemoteFile, PathBuf)],
) -> USTBLResult<()> {
  let entries: Vec<(String, PathBuf, FileKey)> = files
    .iter()
    .filter_map(|(file, dest)| match &file.source {
      FileSource::ArchiveEntry { entry, .. } => {
        Some((entry.clone(), dest.clone(), file.key.clone()))
      }
      _ => None,
    })
    .collect();
  let archive = archive.to_path_buf();
  run_blocking_cancellable(env, move |stop| extract_entries(&archive, entries, stop)).await
}

/// Run `work` on the blocking pool with a stop flag that a cancel sets. The
/// work is always awaited, see [`extract_archive_unit`].
async fn run_blocking_cancellable<T: Send + 'static>(
  env: &dyn UpdateEnv,
  work: impl FnOnce(&AtomicBool) -> USTBLResult<T> + Send + 'static,
) -> USTBLResult<T> {
  let stop = Arc::new(AtomicBool::new(false));
  let worker = tokio::task::spawn_blocking({
    let stop = stop.clone();
    move || work(&stop)
  });
  tokio::pin!(worker);
  let joined = tokio::select! {
    joined = &mut worker => joined,
    () = env.cancelled() => {
      stop.store(true, Ordering::SeqCst);
      worker.await
    }
  };
  joined.map_err(|e| crate::error::USTBLError(e.to_string()))?
}

/// Read `entries` of one archive into memory through a single open
/// `ZipArchive`, in order. Each entry is read at most its declared size plus
/// one byte, and rejected unless sha1 and size match.
fn read_entries(
  archive: &Path,
  entries: Vec<(String, FileKey)>,
  stop: &AtomicBool,
) -> USTBLResult<Vec<Vec<u8>>> {
  use io::Read;
  let mut zip = zip::ZipArchive::new(fs::File::open(archive).at(archive).map_err(io_error)?)?;
  let mut contents = Vec::with_capacity(entries.len());
  for (entry, key) in entries {
    if stop.load(Ordering::SeqCst) {
      return Err(cancelled_error());
    }
    let source = zip.by_name(&entry)?;
    let mut bytes = Vec::new();
    source
      .take(key.size.saturating_add(1))
      .read_to_end(&mut bytes)
      .at(archive)
      .map_err(io_error)?;
    if bytes.len() as u64 != key.size || hex::encode(Sha1::digest(&bytes)) != key.sha1 {
      return Err(InstanceError::ModpackUpdateVerifyFailed.into());
    }
    contents.push(bytes);
  }
  Ok(contents)
}

/// The bytes of `files`, in order, verified against their keys. Entries of one
/// archive are read through a single open archive and never touch the disk;
/// other sources are staged under `scratch` and read back, which the caller
/// cleans up.
pub(super) async fn read_remote_files(
  env: &dyn UpdateEnv,
  scratch: &Path,
  files: &[&RemoteFile],
) -> USTBLResult<Vec<Vec<u8>>> {
  let mut contents: Vec<Option<Vec<u8>>> = vec![None; files.len()];
  let mut per_archive: Vec<(PathBuf, Vec<usize>)> = Vec::new();
  for (index, file) in files.iter().enumerate() {
    match &file.source {
      FileSource::ArchiveEntry { archive, .. } => {
        match per_archive.iter_mut().find(|(known, _)| known == archive) {
          Some((_, indexes)) => indexes.push(index),
          None => per_archive.push((archive.clone(), vec![index])),
        }
      }
      _ => {
        let dest = scratch.join(&file.path);
        stage_file(env, dest.clone(), file, None).await?;
        contents[index] = Some(fs::read(&dest).at(&dest).map_err(io_error)?);
      }
    }
  }
  for (archive, indexes) in per_archive {
    let mut batch: Vec<usize> = Vec::new();
    let mut bytes = 0u64;
    let mut batches = Vec::new();
    for index in indexes {
      let size = files[index].key.size;
      if !batch.is_empty()
        && (batch.len() >= ARCHIVE_UNIT_FILES || bytes + size > ARCHIVE_UNIT_BYTES)
      {
        batches.push(std::mem::take(&mut batch));
        bytes = 0;
      }
      bytes += size;
      batch.push(index);
    }
    if !batch.is_empty() {
      batches.push(batch);
    }
    for batch in batches {
      let entries: Vec<(String, FileKey)> = batch
        .iter()
        .filter_map(|&index| match &files[index].source {
          FileSource::ArchiveEntry { entry, .. } => Some((entry.clone(), files[index].key.clone())),
          _ => None,
        })
        .collect();
      let path = archive.clone();
      let read =
        run_blocking_cancellable(env, move |stop| read_entries(&path, entries, stop)).await?;
      for (index, bytes) in batch.into_iter().zip(read) {
        contents[index] = Some(bytes);
      }
    }
  }
  Ok(contents.into_iter().flatten().collect())
}

/// Tell every pack session which of its files are about to be fetched, so it
/// can locate just those.
pub(super) async fn prepare_packs(files: &[&RemoteFile]) -> USTBLResult<()> {
  for (session, wanted) in pack_wanted(files) {
    let locating = Instant::now();
    let result = session.prepare(&wanted).await;
    log::info!(
      "modpack pack locate: version {}, {} sha1s, {:?} elapsed",
      session.version_id(),
      wanted.len(),
      locating.elapsed()
    );
    result?;
  }
  Ok(())
}

/// The sha1s of `files` per pack session, sorted and deduplicated. Owned, so
/// a locate can start before the hashing it runs next to finishes.
pub(super) fn pack_wanted(
  files: &[&RemoteFile],
) -> Vec<(std::sync::Arc<PackSession>, Vec<String>)> {
  let mut packs = pack_sessions(files);
  for (_, wanted) in &mut packs {
    wanted.sort();
    wanted.dedup();
  }
  packs
}

/// Mark the locate's own failure: a locate that runs next to the hashing and
/// comparison has to tell its error apart from theirs.
pub(super) fn wrap_locate(error: crate::error::USTBLError) -> crate::error::USTBLError {
  log::warn!("modpack pack locate failed: {error:?}");
  // Preserve actionable domain errors (not latest, missing packs, etc.).
  if error.0.starts_with("MODPACK_UPDATE_") {
    return error;
  }
  InstanceError::ModpackUpdateLocateLocating.into()
}

/// The pack sessions behind `files`, each with the sha1s it has to fetch.
fn pack_sessions(files: &[&RemoteFile]) -> Vec<(Arc<PackSession>, Vec<String>)> {
  let mut sessions: Vec<(Arc<PackSession>, Vec<String>)> = Vec::new();
  for file in files {
    let FileSource::Pack(session) = &file.source else {
      continue;
    };
    match sessions
      .iter_mut()
      .find(|(known, _)| Arc::ptr_eq(known, session))
    {
      Some((_, wanted)) => wanted.push(file.key.sha1.clone()),
      None => sessions.push((session.clone(), vec![file.key.sha1.clone()])),
    }
  }
  sessions
}

async fn stage_file(
  env: &dyn UpdateEnv,
  dest: PathBuf,
  file: &RemoteFile,
  counters: Option<Arc<DownloadCounters>>,
) -> USTBLResult<()> {
  match &file.source {
    FileSource::Download(param) => {
      let mut param = (**param).clone();
      param.dest = dest.clone();
      param.sha1 = Some(file.key.sha1.clone());
      env.fetch(param, counters).await?;
      // The download already checked the sha1; hashing again would read the
      // whole file for nothing.
      let size = fs::metadata(&dest).at(&dest).map_err(io_error)?.len();
      if size != file.key.size {
        let _ = fs::remove_file(&dest);
        return Err(InstanceError::ModpackUpdateVerifyFailed.into());
      }
      return Ok(());
    }
    FileSource::ArchiveEntry { archive, entry } => {
      // Hashed while extracting.
      let (archive, entry, dest, key) = (
        archive.clone(),
        entry.clone(),
        dest.clone(),
        file.key.clone(),
      );
      return tokio::task::spawn_blocking(move || extract_entry(&archive, &entry, &dest, &key))
        .await
        .map_err(|e| crate::error::USTBLError(e.to_string()))?;
    }
    FileSource::Cached { path } => {
      let (path, copy_to) = (path.clone(), dest.clone());
      tokio::task::spawn_blocking(move || {
        if let Some(parent) = copy_to.parent() {
          fs::create_dir_all(parent).at(parent).map_err(io_error)?;
        }
        fs::copy(&path, &copy_to)
          .at(&path)
          .map(|_| ())
          .map_err(io_error)
      })
      .await
      .map_err(|e| crate::error::USTBLError(e.to_string()))??;
    }
    FileSource::Pack(session) => session.fetch(&file.key.sha1, &dest).await?,
    // A preview has no bytes to stage.
    FileSource::Listed { .. } => return Err(InstanceError::ModpackUpdateRemoteInvalid.into()),
  }
  let check = dest.clone();
  let actual = tokio::task::spawn_blocking(move || hash_file(&check))
    .await
    .map_err(|e| crate::error::USTBLError(e.to_string()))?
    .map_err(io_error)?;
  if actual.0 != file.key.sha1 || actual.1 != file.key.size {
    let _ = fs::remove_file(&dest);
    return Err(InstanceError::ModpackUpdateVerifyFailed.into());
  }
  Ok(())
}

pub(super) async fn materialize_remote_file(
  env: &dyn UpdateEnv,
  dest: PathBuf,
  file: &RemoteFile,
) -> USTBLResult<()> {
  stage_file(env, dest, file, None).await
}

/// One unit of fetch work: a single downloaded file, a batch of entries of one
/// archive (extracted with a single open archive), or one group of pack
/// entries a single merged Range request can cover. A group of one file is
/// read on its own.
enum FetchUnit<'a> {
  Single(&'a RemoteFile, PathBuf),
  Archive(PathBuf, Vec<(&'a RemoteFile, PathBuf)>),
  Group(Arc<PackSession>, FetchGroup),
}

impl FetchUnit<'_> {
  fn file_count(&self) -> usize {
    match self {
      FetchUnit::Single(..) => 1,
      FetchUnit::Archive(_, files) => files.len(),
      FetchUnit::Group(_, group) => group.file_count(),
    }
  }
}

/// The archive entries of `to_fetch`, batched per archive in order of
/// appearance and cut at [`ARCHIVE_UNIT_FILES`] files or [`ARCHIVE_UNIT_BYTES`]
/// bytes.
fn archive_units<'a>(to_fetch: &[(&'a RemoteFile, PathBuf)]) -> Vec<FetchUnit<'a>> {
  let mut per_archive: Vec<(PathBuf, Vec<(&'a RemoteFile, PathBuf)>)> = Vec::new();
  for (file, dest) in to_fetch {
    let FileSource::ArchiveEntry { archive, .. } = &file.source else {
      continue;
    };
    match per_archive.iter_mut().find(|(known, _)| known == archive) {
      Some((_, files)) => files.push((file, dest.clone())),
      None => per_archive.push((archive.clone(), vec![(file, dest.clone())])),
    }
  }
  let mut units = Vec::new();
  for (archive, files) in per_archive {
    let mut batch: Vec<(&'a RemoteFile, PathBuf)> = Vec::new();
    let mut bytes = 0u64;
    for item in files {
      if !batch.is_empty()
        && (batch.len() >= ARCHIVE_UNIT_FILES || bytes + item.0.key.size > ARCHIVE_UNIT_BYTES)
      {
        units.push(FetchUnit::Archive(
          archive.clone(),
          std::mem::take(&mut batch),
        ));
        bytes = 0;
      }
      bytes += item.0.key.size;
      batch.push(item);
    }
    if !batch.is_empty() {
      units.push(FetchUnit::Archive(archive, batch));
    }
  }
  units
}

/// Group `to_fetch` into fetch units. Every pack file goes to its session's
/// batch (wherever it sits in `to_fetch`), which the session splits into
/// merged groups by pack offset; everything else is a single file. The
/// groups are independent of each other and can run concurrently.
fn fetch_units<'a>(
  to_fetch: &[(&'a RemoteFile, PathBuf)],
  planned: Vec<(Arc<PackSession>, Vec<FetchGroup>)>,
) -> Vec<FetchUnit<'a>> {
  let mut units: Vec<FetchUnit<'a>> = Vec::new();
  for (file, dest) in to_fetch {
    if matches!(
      file.source,
      FileSource::Download(_) | FileSource::Cached { .. }
    ) {
      units.push(FetchUnit::Single(file, dest.clone()));
    }
  }
  units.extend(archive_units(to_fetch));
  for (session, groups) in planned {
    for group in groups {
      units.push(FetchUnit::Group(session.clone(), group));
    }
  }
  units
}

/// Move originals aside and put the staged files in place.
fn commit_files(
  root: &Path,
  operations: &[Operation],
  journal: &Journal,
  completed: &AtomicUsize,
) -> io::Result<()> {
  let backup = backup_dir(root);
  // Refuse before the first move: a junction or symlink inside the instance
  // (or in the update dir) could redirect a write or a delete outside it.
  for op in &journal.ops {
    let disabled = disabled_path(&op.path);
    for path in [
      root.join(&op.path),
      root.join(&disabled),
      staging_dir(root).join(&op.path),
      backup.join("files").join(&op.path),
      backup.join("files").join(&disabled),
    ] {
      ensure_no_reparse_point(root, &path)?;
    }
  }
  for (operation, op) in operations.iter().zip(&journal.ops) {
    let target = root.join(&op.path);
    let disabled = disabled_path(&op.path);
    if operation.rename {
      // A variant flip without a content write: the source slot's file moves
      // to the other name. The backup keeps a copy so a rollback can restore
      // the slot in place.
      let (source, dest, backed) = if operation.final_disabled {
        (target.clone(), root.join(&disabled), &op.path)
      } else {
        (root.join(&disabled), target.clone(), &disabled)
      };
      let saved = backup.join("files").join(backed);
      if let Some(parent) = saved.parent() {
        fs::create_dir_all(parent).at_in(parent, root)?;
      }
      fs::copy(&source, &saved).at_in(&source, root)?;
      move_file(root, &source, &dest)?;
      completed.fetch_add(1, Ordering::Relaxed);
      continue;
    }
    if op.had_original {
      move_file(root, &target, &backup.join("files").join(&op.path))?;
    }
    if op.moves_disabled {
      move_file(
        root,
        &root.join(&disabled),
        &backup.join("files").join(&disabled),
      )?;
    }
    if operation.write.is_some() || operation.write_local {
      let staged = staging_dir(root).join(&op.path);
      if operation.final_disabled {
        move_file(root, &staged, &root.join(&disabled))?;
      } else {
        move_file(root, &staged, &target)?;
      }
    }
    completed.fetch_add(1, Ordering::Relaxed);
  }
  Ok(())
}

/// Remove the directories a delete rule emptied: from each deleted file up
/// to and including the rule's own directory, whenever nothing else remains.
fn prune_empty_dirs(root: &Path, operations: &[Operation]) {
  for operation in operations {
    for rule_dir in &operation.prune_dirs {
      let mut dir = PathBuf::from(&operation.path);
      while let Some(parent) = dir.parent().map(Path::to_path_buf) {
        // Never climb past the rule's own directory.
        if parent.components().count() < PathBuf::from(rule_dir).components().count() {
          break;
        }
        match fs::remove_dir(root.join(&parent)) {
          Ok(()) => {}
          // Not empty, gone already, or not ours: stop walking this branch.
          Err(_) => break,
        }
        dir = parent;
      }
    }
  }
}

fn save_meta_backup(root: &Path, names: &[String]) -> io::Result<(Vec<String>, Vec<String>)> {
  let meta = backup_dir(root).join("meta");
  fs::create_dir_all(&meta).at_in(&meta, root)?;
  let (mut present, mut absent) = (Vec::new(), Vec::new());
  for name in names {
    let file = root.join(name);
    let saved = meta.join(name);
    ensure_no_reparse_point(root, &file)?;
    ensure_no_reparse_point(root, &saved)?;
    if file.is_file() {
      if let Some(parent) = saved.parent() {
        fs::create_dir_all(parent).at_in(parent, root)?;
      }
      fs::copy(&file, saved).at_in(&file, root)?;
      present.push(name.clone());
    } else {
      absent.push(name.clone());
    }
  }
  Ok((present, absent))
}

/// Run an update. On any failure the instance is left exactly as it was.
pub async fn apply(env: &dyn UpdateEnv, request: UpdateRequest) -> USTBLResult<()> {
  let root = request.root.clone();
  let _guard = UpdateGuard::acquire(&root)?;
  env.ensure_not_running()?;
  recover_locked(&root)?;
  request.remote.validate(&request.instance_name)?;
  if request.remote.has_listed_files() {
    return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
  }

  match run(env, &request).await {
    Ok(()) => Ok(()),
    Err(error) => {
      // `run` rolls back after the journal exists. Before that the verified
      // staging files remain available for a retry. Keep the backup if the
      // journal cannot be read so an unreadable journal never wipes recovery data.
      if matches!(read_journal(&root), Ok(None)) {
        let _ = fs::remove_dir_all(backup_dir(&root));
      }
      Err(error)
    }
  }
}

async fn run(env: &dyn UpdateEnv, request: &UpdateRequest) -> USTBLResult<()> {
  let root = &request.root;
  if env.cancel_requested() {
    return Err(cancelled_error());
  }
  // Before the first download or journal write: a junction or symlink in the
  // update dir could redirect staging, the journal or the backup outside the
  // instance. Per-file checks follow in `commit_files` and `save_meta_backup`.
  for dir in [
    update_dir(root),
    staging_dir(root),
    components_dir(root),
    backup_dir(root),
    last_backup_dir(root),
  ] {
    ensure_no_reparse_point(root, &dir).map_err(io_error)?;
  }
  // The plan was made against these ignores; others on disk mean it is stale.
  if let Some(update) = &request.ignores {
    if super::ignores::read(root) != update.from {
      return Err(InstanceError::ModpackUpdateStale.into());
    }
  }
  let remote_files: BTreeMap<&str, &RemoteFile> = request
    .remote
    .files
    .iter()
    .map(|file| (file.path.as_str(), file))
    .collect();
  if request.operations.iter().any(|operation| {
    operation.write_local && !request.merged_contents.contains_key(&operation.path)
  }) {
    return Err(InstanceError::ModpackUpdateStale.into());
  }
  // Snapshot the plan's local inputs before fetching. The same paths are hashed
  // again after `before_commit`, so an edit made while waiting is not overwritten.
  let expected_states = {
    let root = root.clone();
    let operations = request.operations.clone();
    tokio::task::spawn_blocking(move || operation_states(&root, &operations))
      .await
      .map_err(|error| crate::error::USTBLError(error.to_string()))?
      .map_err(io_error)?
  };

  // Phase 1: fetch and verify everything into staging. A matching manifest is
  // deliberately kept across pre-journal failures so a retry can reuse files.
  let reusable = match read_staging_meta(root).ok().flatten() {
    Some(meta)
      if meta.version_id == request.remote.version_id && meta.plan_hash == request.plan_hash =>
    {
      true
    }
    Some(meta) => {
      log::info!(
        "modpack install staging mismatch: version={} plan_hash={} expected_version={} expected_plan_hash={} code={}",
        meta.version_id,
        meta.plan_hash,
        request.remote.version_id,
        request.plan_hash,
        InstanceError::ModpackInstallStagingMismatch,
      );
      false
    }
    None => false,
  };
  if !reusable {
    for path in [staging_dir(root), components_dir(root)] {
      match fs::remove_dir_all(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(tag(error, &path, Some(root)))),
      }
    }
  }
  let to_fetch: Vec<&RemoteFile> = request
    .operations
    .iter()
    .filter(|operation| operation.write.is_some())
    .map(|operation| {
      remote_files
        .get(operation.path.as_str())
        .copied()
        .ok_or(InstanceError::ModpackUpdateRemoteInvalid)
    })
    .collect::<Result<_, _>>()?;
  for (operation, file) in request
    .operations
    .iter()
    .filter(|operation| operation.write.is_some())
    .zip(&to_fetch)
  {
    if operation.write.as_ref() != Some(&file.key) {
      return Err(InstanceError::ModpackUpdateStale.into());
    }
  }
  let mut to_fetch: Vec<(&RemoteFile, PathBuf)> = to_fetch
    .into_iter()
    .filter(|file| !request.merged_contents.contains_key(&file.path))
    .map(|file| (file, staging_dir(root).join(&file.path)))
    .collect();
  let pack = if request.restore_components {
    Some(
      request
        .remote
        .component_pack
        .as_ref()
        .ok_or(InstanceError::ModpackUpdateRemoteInvalid)?,
    )
  } else {
    None
  };
  if let Some(pack) = pack {
    to_fetch.extend(
      pack
        .files
        .iter()
        .map(|file| (file, components_dir(root).join(&file.path))),
    );
  }
  let total = to_fetch.len();
  let bytes_total = to_fetch.iter().map(|(file, _)| file.key.size).sum();
  let mut done = 0;
  let mut bytes_done = 0;
  if reusable {
    let checks: Vec<_> = to_fetch
      .iter()
      .map(|(file, dest)| (file.key.clone(), dest.clone()))
      .collect();
    let verified = tokio::task::spawn_blocking(move || {
      checks
        .into_iter()
        .map(|(key, dest)| {
          hash_file(&dest).is_ok_and(|(sha1, size)| sha1 == key.sha1 && size == key.size)
        })
        .collect::<Vec<_>>()
    })
    .await
    .map_err(|error| crate::error::USTBLError(error.to_string()))?;
    let mut verified = verified.into_iter();
    to_fetch.retain(|(file, dest)| {
      if verified.next().unwrap_or(false) {
        done += 1;
        bytes_done += file.key.size;
        false
      } else {
        let _ = fs::remove_file(dest);
        true
      }
    });
  }
  write_staging_meta(
    root,
    &StagingMeta {
      version_id: request.remote.version_id.clone(),
      plan_hash: request.plan_hash.clone(),
    },
  )
  .map_err(io_error)?;
  let wanted: Vec<&RemoteFile> = to_fetch.iter().map(|(file, _)| *file).collect();
  env.report(Progress::stage(Stage::Locating, 0));
  tokio::select! {
    biased;
    result = prepare_packs(&wanted) => result?,
    () = env.cancelled() => return Err(cancelled_error()),
  }
  // Plan every session's merged groups up front: all of its files, wherever
  // they sit in `to_fetch`, are grouped by pack offset. Each group becomes
  // one unit of fetch work, so the groups run concurrently.
  let mut planned: Vec<(Arc<PackSession>, Vec<FetchGroup>)> = Vec::new();
  let mut batches: Vec<(Arc<PackSession>, Vec<PackFetch>)> = Vec::new();
  for (file, dest) in &to_fetch {
    let FileSource::Pack(session) = &file.source else {
      continue;
    };
    match batches
      .iter_mut()
      .find(|(known, _)| Arc::ptr_eq(known, session))
    {
      Some((_, batch)) => batch.push(PackFetch {
        sha1: file.key.sha1.clone(),
        dest: dest.clone(),
      }),
      None => batches.push((
        session.clone(),
        vec![PackFetch {
          sha1: file.key.sha1.clone(),
          dest: dest.clone(),
        }],
      )),
    }
  }
  for (session, batch) in batches {
    let (located, generation) = session.located().await?;
    let groups = session.plan_groups(&located, generation, &batch)?;
    planned.push((session, groups));
  }
  let sessions: Vec<Arc<PackSession>> =
    planned.iter().map(|(session, _)| session.clone()).collect();
  let mut progress = Progress {
    done,
    bytes_done,
    bytes_total,
    ..Progress::stage(Stage::Fetching, total)
  };
  env.report(progress);
  let counters = Arc::new(DownloadCounters::default());
  let network_bytes = || {
    counters.received.load(Ordering::Relaxed) + sessions.iter().map(|s| s.received()).sum::<u64>()
  };
  let mut rate = TransferRate::new(network_bytes());
  let mut tick = tokio::time::interval(Duration::from_millis(250));
  tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
  tick.reset();
  let fetching = Instant::now();
  // Driven by hand rather than with `buffer_unordered`: the combinator's
  // closure makes the future fail the `Send` check of the command handler.
  // Downloads follow the download settings. Archive extraction and pack
  // requests keep their own fixed limit, so a campus pack never opens more
  // pack connections than before.
  let download_limit = env.download_concurrency().max(1);
  let (mut pending_downloads, mut pending_other): (VecDeque<_>, VecDeque<_>) =
    fetch_units(&to_fetch, planned)
      .into_iter()
      .partition(|unit| matches!(unit, FetchUnit::Single(..)));
  let (mut downloads_running, mut others_running) = (0usize, 0usize);
  let (mut downloaded_files, mut downloaded_bytes) = (0usize, 0u64);
  let mut downloads_finished = None;
  let mut running = FuturesUnordered::new();
  let mut first_error = None;
  let fetching_result: USTBLResult<()> = loop {
    if first_error.is_none() && env.cancel_requested() {
      first_error = Some(cancelled_error());
    }
    while first_error.is_none() {
      let is_download = downloads_running < download_limit && !pending_downloads.is_empty();
      let unit = if is_download {
        pending_downloads.pop_front()
      } else if others_running < FETCH_CONCURRENCY {
        pending_other.pop_front()
      } else {
        None
      };
      let Some(unit) = unit else {
        break;
      };
      let is_download = matches!(unit, FetchUnit::Single(..));
      if is_download {
        downloads_running += 1;
      } else {
        others_running += 1;
      }
      let files = unit.file_count();
      let bytes = match &unit {
        FetchUnit::Single(file, _) => file.key.size,
        FetchUnit::Archive(_, files) => files.iter().map(|(file, _)| file.key.size).sum(),
        FetchUnit::Group(_, group) => group.entries.iter().map(|file| file.entry.size).sum(),
      };
      let counters = counters.clone();
      running.push(async move {
        let result: USTBLResult<()> = async {
          match &unit {
            FetchUnit::Single(file, dest) => {
              stage_file(env, dest.clone(), file, Some(counters)).await
            }
            FetchUnit::Archive(archive, files) => extract_archive_unit(env, archive, files).await,
            FetchUnit::Group(session, group) => {
              session.fetch_group(group).await?;
              let entries = group.entries.clone();
              tokio::task::spawn_blocking(move || {
                for entry in entries {
                  let (sha1, size) = hash_file(&entry.dest).map_err(io_error)?;
                  if sha1 != entry.sha1 || size != entry.entry.size {
                    let _ = fs::remove_file(&entry.dest);
                    return Err(InstanceError::ModpackUpdateVerifyFailed.into());
                  }
                }
                Ok(())
              })
              .await
              .map_err(|error| crate::error::USTBLError(error.to_string()))?
            }
          }
        }
        .await;
        (is_download, result.map(|()| (files, bytes)))
      });
    }
    let next = tokio::select! {
      biased;
      _ = tick.tick() => {
        let partial = counters.in_flight.load(Ordering::Relaxed);
        env.report(Progress {
          bytes_done: progress.bytes_done.saturating_add(partial).min(bytes_total),
          speed: rate.sample(Instant::now(), network_bytes()),
          ..progress
        });
        continue;
      }
      next = running.next() => next,
      // Stop scheduling and drain what is in flight; `fetch` ends promptly.
      () = env.cancelled(), if first_error.is_none() => {
        first_error = Some(cancelled_error());
        continue;
      }
    };
    let Some((was_download, result)) = next else {
      break first_error.map_or(Ok(()), Err);
    };
    if was_download {
      downloads_running -= 1;
    } else {
      others_running -= 1;
    }
    match result {
      Ok((files, bytes)) => {
        if was_download {
          downloaded_files += files;
          downloaded_bytes += bytes;
          downloads_finished = Some(fetching.elapsed());
        }
        progress.done += files;
        progress.bytes_done += bytes;
      }
      Err(error) => {
        // Stop scheduling, but drain in-flight work: blocking extractors cannot
        // be aborted safely while a retry or discard starts using the staging.
        if first_error.is_none() {
          first_error = Some(error);
        }
      }
    }
  };
  env.report(progress);
  drop(running);
  if let Some(elapsed) = downloads_finished {
    log::info!(
      "modpack download fetch: {downloaded_files} files, {downloaded_bytes} bytes, \
       {download_limit} concurrent, {elapsed:?} elapsed"
    );
  }
  // The measurement behind the "merged or not" comparison, per pack session.
  for session in sessions {
    let stats = session.stats();
    let requests = stats.requests.load(Ordering::Relaxed);
    if requests > 0 {
      log::info!(
        "modpack pack fetch: {requests} requests, {} bytes, {} merged batches, {:?} elapsed",
        stats.bytes.load(Ordering::Relaxed),
        stats.merged.load(Ordering::Relaxed),
        fetching.elapsed()
      );
    }
  }
  fetching_result?;
  for (path, bytes) in &request.merged_contents {
    let dest = staging_dir(root).join(path);
    if let Some(parent) = dest.parent() {
      fs::create_dir_all(parent)
        .at_in(parent, root)
        .map_err(io_error)?;
    }
    fs::write(&dest, bytes)
      .at_in(&dest, root)
      .map_err(io_error)?;
    if !crate::instance::modpack::core::text::is_text_path(path, bytes) {
      return Err(InstanceError::ModpackUpdateVerifyFailed.into());
    }
  }

  env.before_commit().await?;

  // Phase 2: write the journal and save the files the update rewrites. From
  // here on the run cannot be cancelled.
  env.begin_commit()?;
  {
    let root = root.clone();
    let operations = request.operations.clone();
    let current = tokio::task::spawn_blocking(move || operation_states(&root, &operations))
      .await
      .map_err(|error| crate::error::USTBLError(error.to_string()))?
      .map_err(io_error)?;
    if current != expected_states {
      return Err(InstanceError::ModpackUpdateStale.into());
    }
  }
  let mut applying = Progress::stage(Stage::Applying, request.operations.len());
  env.report(applying);
  let ops: Vec<JournalOp> = request
    .operations
    .iter()
    .map(|operation| {
      let has_enabled = root.join(&operation.path).is_file();
      let has_disabled = root.join(disabled_path(&operation.path)).is_file();
      if operation.rename {
        // A flip copies its source slot into the backup; the rollback
        // restores that slot from there and clears the slot the flip wrote.
        // The source slot is the occupied one: enabled for a flip to
        // disabled, the disabled variant for a flip back.
        return JournalOp {
          path: operation.path.clone(),
          had_original: has_enabled,
          moves_disabled: has_disabled,
          writes_enabled: Some(!operation.final_disabled),
          writes_disabled: operation.final_disabled,
          pruned_dirs: Vec::new(),
        };
      }
      JournalOp {
        path: operation.path.clone(),
        had_original: has_enabled,
        moves_disabled: has_disabled,
        writes_enabled: Some(
          (operation.write.is_some() || operation.write_local) && !operation.final_disabled,
        ),
        writes_disabled: (operation.write.is_some() || operation.write_local)
          && operation.final_disabled,
        pruned_dirs: operation.prune_dirs.clone(),
      }
    })
    .collect();
  fs::create_dir_all(backup_dir(root))
    .at_in(&backup_dir(root), root)
    .map_err(io_error)?;
  let (meta_present, meta_absent) = save_meta_backup(
    root,
    &meta_files(&request.instance_name, request.restore_components),
  )
  .map_err(io_error)?;
  let mut journal = Journal {
    schema: JOURNAL_SCHEMA,
    state: JournalState::Committing,
    from_version: request.origin.version_id.clone(),
    to_version: request.remote.version_id.clone(),
    ops,
    meta_present,
    meta_absent,
  };
  write_journal(root, &journal).map_err(io_error)?;

  // Phase 3: loader, files, baseline, identity. Any failure undoes all of it.
  let outcome = async {
    if let Some(pack) = pack {
      // The chain carries the loader, so there is no separate switch.
      env.restore_components(pack, &components_dir(root)).await?;
    } else if request.remote.loader.canonical() != request.previous_loader.canonical() {
      env
        .switch_loader(&request.remote.loader.canonical())
        .await?;
    }
    let (root_owned, operations, snapshot) =
      (root.clone(), request.operations.clone(), journal.clone());
    let completed = Arc::new(AtomicUsize::new(0));
    let counter = completed.clone();
    let mut commit = tokio::task::spawn_blocking(move || {
      commit_files(&root_owned, &operations, &snapshot, &counter)?;
      prune_empty_dirs(&root_owned, &operations);
      Ok::<_, io::Error>(())
    });
    // Keep the writer synchronous and the transaction non-cancellable.
    // Sample it here so large updates don't emit one IPC event per file.
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
      let result = tokio::select! {
        result = &mut commit => Some(result),
        _ = tick.tick() => None,
      };
      let done = completed.load(Ordering::Relaxed);
      if applying.done != done {
        applying.done = done;
        env.report(applying);
      }
      if let Some(result) = result {
        result
          .map_err(|e| crate::error::USTBLError(e.to_string()))?
          .map_err(io_error)?;
        break;
      }
    }

    env.report(Progress::stage(Stage::Finalizing, 1));
    let mut origin = request.origin.clone();
    if origin.version_id.is_empty() {
      origin.loader_type = request.remote.loader.loader_type;
    }
    origin.version_id = request.remote.version_id.clone();
    let mut baseline = ModpackBaseline::build(
      &origin,
      request.remote.loader.clone(),
      request.next_baseline.clone(),
    );
    if let Some(chain) = &request.components {
      baseline = baseline.with_components(chain.clone());
    }
    baseline = baseline.with_component_fingerprint(request.component_fingerprint.clone());
    baseline.save(root).await.map_err(io_error)?;
    super::release::write(root, &super::release::Release::from_remote(&request.remote))
      .await
      .map_err(io_error)?;
    if let Some(update) = &request.ignores {
      super::ignores::write(root, &update.to).map_err(io_error)?;
    }
    if let Some(record) = &request.optional {
      super::optional::write(root, record).map_err(io_error)?;
    }
    // Cache the new text bases fetched during planning. Merged or kept-local
    // files do not match the new baseline on disk, so `sync` below would not
    // pick them up. A failed validation is only logged.
    for (path, bytes) in &request.base_texts {
      if let Some(file) = baseline.files.iter().find(|file| &file.path == path) {
        if let Err(error) = base_store::store(root, file, bytes) {
          log::warn!("cannot store modpack text baseline for {path}: {error:?}");
        }
      }
    }
    tokio::task::spawn_blocking({
      let root = root.clone();
      let files = baseline.files.clone();
      move || base_store::cache(&root, &files)
    })
    .await
    .map_err(|e| crate::error::USTBLError(e.to_string()))?
    .map_err(io_error)?;
    env.commit_origin(&request.remote.version_id).await
  }
  .await;

  match outcome {
    Ok(()) => {
      // Old text-base copies are disposable only after the origin commit.
      let root_for_prune = root.clone();
      let files = request.next_baseline.clone();
      match tokio::task::spawn_blocking(move || base_store::prune(&root_for_prune, &files)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => log::warn!("cannot prune old modpack text baselines: {error}"),
        Err(error) => log::warn!("cannot join modpack text baseline cleanup: {error}"),
      }
      journal.state = JournalState::Committed;
      // The origin is already committed. A journal write failure is a cleanup
      // problem, not a reason to roll back the files the player now uses.
      if let Err(error) = write_journal(root, &journal) {
        log::warn!("cannot mark the committed modpack journal: {error}");
      }
      finish_cleanup(root, true);
      env.report(Progress {
        done: 1,
        ..Progress::stage(Stage::Finalizing, 1)
      });
      Ok(())
    }
    Err(error) => {
      let root_owned = root.clone();
      let snapshot = journal.clone();
      let undone = tokio::task::spawn_blocking(move || roll_back(&root_owned, &snapshot))
        .await
        .map_err(|e| crate::error::USTBLError(e.to_string()))?;
      match undone {
        // Keep the journal so the next start can retry the rollback.
        Err(rollback_error) => Err(crate::error::USTBLError(format!(
          "{}; rollback failed: {rollback_error}",
          error.0
        ))),
        Ok(()) => {
          finish_cleanup(root, false);
          Err(error)
        }
      }
    }
  }
}

#[cfg(test)]
mod tests;
