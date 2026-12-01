//! Tauri commands for following a modpack: check, plan, apply, recover.

use super::apply::{
  apply, can_roll_back_last, ensure_unlink_safe, materialize_remote_file, pack_wanted,
  prepare_packs, read_remote_files, recover_checked, roll_back_last_checked, wrap_locate, Progress,
  Recovery, Stage, UpdateEnv, UpdateGuard, UpdateRequest,
};
use super::diff::{Conflict, ConflictChoice, Diff, FileChange};
use super::file_diff::{self, FileDiffUnavailable, ModpackFileDiff};
use super::local_update;
use super::merge::merge_with_choices;
use super::notice::{read_update_notice, write_update_notice, UpdateNotice};
use super::optional::{self, OptionalFile};
use super::plan::{
  compare, component_action, component_changes, count_local_changes, finish, invalidate_scan_cache,
  next_component_fingerprint, requires_reinstall, resolve, ComponentAction, ComponentChange,
  Prepared,
};
use super::plan_cache::{self, PlanCache};
use super::release;
use super::remote::{ComponentPack, RemoteModpack};
use super::restore::restore_component_profile;
use super::sources::{download_param, latest_version, resolve_remote, LatestVersion, Payload};
use crate::error::USTBLResult;
use crate::file_error::AtPath;
use crate::instance::commands::{remove_instance_blocking, switch_mod_loader};
use crate::instance::helpers::client_json::McClientInfo;
use crate::instance::helpers::identity::{dedup_instance_ids, read_or_assign_id, reassign_id};
use crate::instance::helpers::loader::common::installer_task_group;
use crate::instance::helpers::misc::{
  get_instance_game_config, get_instance_subdir_paths, refresh_and_update_instances,
};
use crate::instance::helpers::modpack::baseline::{
  hash_file, BaselineLoader, ModpackBaseline, BASELINE_FILE_NAME,
};
use crate::instance::helpers::modpack::text;
use crate::instance::models::misc::{
  Instance, InstanceError, InstanceOrigin, ModLoader, ModLoaderStatus, ModLoaderType,
  OriginPlatform, PackFormat,
};
use crate::launch::helpers::file_validator::{get_invalid_assets, get_invalid_library_files};
use crate::launch::models::LaunchingState;
use crate::launcher_config::commands::retrieve_launcher_config;
use crate::resource::helpers::misc::{download_source_candidates, get_source_priority_list};
use crate::resource::models::{ModLoaderResourceInfo, ResourceType};
use crate::storage::{read_json, write_atomic, Durability, JsonRead};
use crate::tasks::download::DownloadParam;
use crate::tasks::download::DownloadTransferOptions;
use crate::tasks::events::TauriEventSink;
use crate::tasks::monitor::TaskMonitor;
use crate::tasks::streams::desc::PDesc;
use crate::tasks::streams::reporter::Sink;
use crate::tasks::streams::PHandle;
use crate::tasks::upload::upload_handle;
use crate::tasks::PTaskParam;
use crate::utils::fs::{ensure_no_reparse_point, validate_sha1};
use async_trait::async_trait;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_opener::reveal_item_in_dir;

const PROGRESS_EVENT: &str = "modpack-update:progress";

fn ensure_update_path(root: &Path, path: &Path) -> USTBLResult<()> {
  ensure_no_reparse_point(root, path).map_err(|error| {
    crate::error::USTBLError::from(crate::file_error::tag(error, path, Some(root)))
  })
}

/// A missing release record is repaired at most twice per process for one
/// instance/version: the initial lookup and one retry. This keeps an offline
/// instance usable without retrying a failed request on every render.
static RELEASE_FETCH_ATTEMPTS: std::sync::LazyLock<Mutex<HashMap<String, u8>>> =
  std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn release_fetch_allowed(root: &Path, version_id: &str) -> bool {
  let key = format!("{}\0{version_id}", root.to_string_lossy());
  let mut attempts = RELEASE_FETCH_ATTEMPTS
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner());
  let attempt = attempts.entry(key).or_default();
  if *attempt >= 2 {
    return false;
  }
  *attempt += 1;
  true
}

fn release_fetch_succeeded(root: &Path, version_id: &str) {
  let key = format!("{}\0{version_id}", root.to_string_lossy());
  RELEASE_FETCH_ATTEMPTS
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
    .remove(&key);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CheckStatus {
  /// The instance has no followable identity.
  NotFollowing,
  /// The player paused following; nothing is checked.
  Paused,
  /// Version isolation is off or the baseline is unusable, so the instance
  /// cannot be compared safely. `reason` says which.
  NeedsRepair,
  /// The loader of the instance is not installed yet (a first install or an
  /// update is still finishing it), so nothing is compared.
  WaitingLoader,
  /// A persisted campus installation must be resumed or discarded first.
  Installing,
  UpToDate,
  /// Up to date, but managed files were changed here. Only reported when the
  /// caller asked for the local scan.
  LocalChanges,
  Available,
  /// The platform could not be asked; `reason` carries the error code.
  Unknown,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheck {
  pub status: CheckStatus,
  /// The player paused following; updates are shown but never forced.
  pub follow: bool,
  pub current_label: Option<String>,
  pub latest_version_id: Option<String>,
  pub latest_label: Option<String>,
  /// Error code explaining `Unknown` or `NeedsRepair`.
  pub reason: Option<String>,
  /// The previous update left a backup that can still be rolled back.
  pub can_roll_back: bool,
  /// Counted local changes against the last release; set by the local scan.
  pub local_changes: Option<usize>,
  /// The platform confirmed the followed project is gone, so this check
  /// detached the instance from it. Only set on the check that unlinked.
  pub unlinked: bool,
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

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateOutcome {
  pub version_id: String,
  /// Forge-family loaders still need `finish_mod_loader_install` before the
  /// instance can start.
  pub loader_install_pending: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampusInstallStarted {
  pub group: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStarted {
  pub group: String,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CampusUnfinishedInstall {
  pub instance_id: String,
  pub instance_name: String,
  pub label: String,
  pub phase: String,
  pub error: Option<String>,
  pub resumable: bool,
  pub group: Option<String>,
  pub progress: Option<Progress>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CampusInstallFinished {
  instance_id: String,
  group: String,
  error: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ModpackUpdateFinished {
  instance_id: String,
  instance_name: String,
  group: String,
  plan_hash: String,
  outcome: Option<UpdateOutcome>,
  error: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstallTarget {
  pub version_id: String,
  pub label: String,
  pub url: String,
  pub sha1: String,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct CampusInstallRecord {
  instance_id: String,
  instance_name: String,
  label: String,
  phase: String,
  error: Option<String>,
  #[serde(default)]
  group: Option<String>,
  #[serde(default)]
  progress: Option<Progress>,
  #[serde(default)]
  client_group: Option<String>,
  #[serde(default)]
  target: Option<InstallTarget>,
}

pub(crate) fn install_target_from_origin(
  input: Option<&crate::instance::models::misc::ModpackOriginInput>,
) -> Option<InstallTarget> {
  let input = input?;
  matches!(
    input.platform,
    OriginPlatform::Modrinth | OriginPlatform::CurseForge
  )
  .then(|| InstallTarget {
    version_id: input.version_id.clone(),
    label: input.label.clone().unwrap_or_default(),
    url: input.url.clone().unwrap_or_default(),
    sha1: input.expected_sha1.clone(),
  })
}

/// Campus installs and platform first installs use the same resumable record.
fn is_campus_install(origin: &InstanceOrigin, record: Option<&CampusInstallRecord>) -> bool {
  origin.platform == OriginPlatform::Campus
    || matches!(
      origin.platform,
      OriginPlatform::Modrinth | OriginPlatform::CurseForge | OriginPlatform::Local
    ) && record.is_some_and(|record| record.target.is_some())
}

fn latest_from_install_target(target: InstallTarget) -> LatestVersion {
  LatestVersion {
    version_id: target.version_id,
    label: target.label,
    payload: Some(Payload::Archive {
      url: target.url,
      sha1: target.sha1,
    }),
  }
}

fn rewrite_install_record(
  instance_id: String,
  instance_name: String,
  label: String,
  old_record: Option<CampusInstallRecord>,
) -> CampusInstallRecord {
  CampusInstallRecord {
    instance_id,
    instance_name,
    label,
    phase: "waitingClient".into(),
    error: None,
    group: None,
    progress: None,
    client_group: old_record
      .as_ref()
      .and_then(|record| record.client_group.clone()),
    target: old_record.and_then(|record| record.target),
  }
}

fn campus_install_record(root: &Path) -> PathBuf {
  root
    .join(super::remote::UPDATE_DIR)
    .join("campus-install.json")
}

fn save_campus_install_record(root: &Path, record: &CampusInstallRecord) -> USTBLResult<()> {
  let path = campus_install_record(root);
  let bytes = serde_json::to_vec_pretty(record)?;
  ensure_update_path(root, path.parent().unwrap())?;
  ensure_update_path(root, &path)?;
  fs::create_dir_all(path.parent().unwrap()).at_in(path.parent().unwrap(), root)?;
  write_atomic(&path, &bytes, Durability::Sync).at_in(&path, root)?;
  Ok(())
}

fn read_campus_install_record(root: &Path) -> JsonRead<CampusInstallRecord> {
  read_json(&campus_install_record(root))
}

fn load_campus_install_record(root: &Path) -> Option<CampusInstallRecord> {
  match read_campus_install_record(root) {
    JsonRead::Value(record) => Some(record),
    JsonRead::Missing | JsonRead::Corrupt(_) | JsonRead::Unreadable(_) => None,
  }
}

pub fn has_campus_install(root: &Path) -> bool {
  // Presence, not parseability, decides whether a half-written install blocks launch.
  campus_install_record(root).exists()
}

pub fn pending_campus_instances(app: &AppHandle) -> HashMap<String, Instance> {
  campus_instances_on_disk(app)
    .into_iter()
    .filter(|(_, instance)| has_campus_install(&instance.version_path))
    .collect()
}

fn remove_campus_install_record(root: &Path) {
  let path = campus_install_record(root);
  if ensure_update_path(root, &path).is_ok() {
    let _ = fs::remove_file(path);
  }
}

/// Persist the pending install before instance creation reports success. The
/// entry may subsequently replace the instance name with the project label.
pub(crate) fn register_created_campus_instance(
  instance: &Instance,
  client_group: String,
  target: Option<InstallTarget>,
) -> USTBLResult<()> {
  let record = CampusInstallRecord {
    instance_id: instance.id.clone(),
    instance_name: instance.name.clone(),
    label: instance.name.clone(),
    phase: "waitingClient".into(),
    error: None,
    group: None,
    progress: None,
    client_group: Some(client_group),
    target,
  };
  if instance
    .origin
    .as_ref()
    .is_some_and(|origin| is_campus_install(origin, Some(&record)) && is_fresh(origin))
  {
    save_campus_install_record(&instance.version_path, &record)?;
  }
  Ok(())
}

fn campus_install_records(app: &AppHandle) -> Vec<CampusUnfinishedInstall> {
  let instances = campus_instances_on_disk(app);
  instances
    .values()
    .filter_map(unfinished_campus_install)
    .collect()
}

fn unfinished_campus_install(instance: &Instance) -> Option<CampusUnfinishedInstall> {
  let record = match read_campus_install_record(&instance.version_path) {
    JsonRead::Value(record) => record,
    JsonRead::Missing => return None,
    JsonRead::Corrupt(_) | JsonRead::Unreadable(_) => {
      return Some(CampusUnfinishedInstall {
        instance_id: instance.id.clone(),
        instance_name: instance.shown_name().to_string(),
        label: instance.shown_name().to_string(),
        phase: "failed".into(),
        error: Some(InstanceError::ModpackInstallInterrupted.to_string()),
        resumable: true,
        group: None,
        progress: None,
      });
    }
  };
  if active_plans()
    .lock()
    .ok()?
    .contains_key(&instance.version_path)
  {
    return None;
  }
  let interrupted = record.phase == "installing";
  Some(CampusUnfinishedInstall {
    instance_id: instance.id.clone(),
    instance_name: instance.shown_name().to_string(),
    label: record.label,
    resumable: true,
    phase: if interrupted {
      "failed".into()
    } else {
      record.phase
    },
    error: if interrupted {
      Some(InstanceError::ModpackInstallInterrupted.to_string())
    } else {
      record.error
    },
    group: record.group,
    progress: record.progress,
  })
}

fn fail_campus_install_record(root: &Path, error: &str) -> USTBLResult<()> {
  if let Some(mut record) = load_campus_install_record(root) {
    record.phase = "failed".into();
    record.error = Some(error.to_string());
    save_campus_install_record(root, &record)?;
  }
  Ok(())
}

fn campus_install_group_belongs_to(group: &str, instance_id: &str) -> bool {
  let suffix = format!(" [{}]", instance_id.replace(['?', '@', '\n', '\r'], " "));
  group.starts_with("modpack-install?")
    && group
      .rsplit_once('@')
      .is_some_and(|(name, _)| name.ends_with(&suffix))
}

fn remove_campus_install_groups(app: &AppHandle, instance_id: &str, recorded: Option<&str>) {
  let monitor = app.state::<Pin<Box<TaskMonitor>>>();
  let mut groups: Vec<String> = monitor
    .state_list()
    .into_iter()
    .map(|group| group.task_group)
    .filter(|group| campus_install_group_belongs_to(group, instance_id))
    .collect();
  if let Some(group) = recorded {
    if !groups.iter().any(|name| name == group) {
      groups.push(group.to_string());
    }
  }
  monitor.remove_job_groups(&groups);
  let _ = app.emit_to("main", "modpack-install:groups-removed", groups);
}

#[tauri::command]
pub fn list_campus_modpack_install_jobs(app: AppHandle) -> Vec<CampusUnfinishedInstall> {
  campus_install_records(&app)
}

#[tauri::command]
pub async fn register_campus_modpack_install(
  app: AppHandle,
  instance_id: String,
  label: String,
  optional_selected: Option<Vec<String>>,
) -> USTBLResult<()> {
  let target = target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  let old_record = load_campus_install_record(&target.root);
  if !is_campus_install(&target.origin, old_record.as_ref()) || !is_fresh(&target.origin) {
    return Err(InstanceError::ModpackUpdateUnsupported.into());
  }
  let _guard = PlanGuard::acquire(&target.root)?;
  save_campus_install_record(
    &target.root,
    &rewrite_install_record(instance_id, target.instance.name, label, old_record),
  )?;
  // The install reads the picks back when it plans; they outlive a restart.
  if let Some(selected) = optional_selected {
    optional::write_picks(&target.root, &selected)
      .map_err(|error| crate::error::USTBLError(error.to_string()))?;
  }
  Ok(())
}

#[tauri::command]
pub async fn discard_campus_modpack_install(
  app: AppHandle,
  instance_id: String,
) -> USTBLResult<()> {
  let instance = current_instance(&app, &instance_id)?;
  let root = instance.version_path;
  let _guard = match PlanGuard::acquire(&root) {
    Ok(guard) => guard,
    Err(busy) => {
      // Only a running first install can be abandoned. The job stops at its
      // next safe point and releases the guard; past the commit point the
      // request is refused with `ModpackUpdateBusy`.
      let Some(control) = install_control(&instance_id) else {
        return Err(busy);
      };
      control.request_cancel()?;
      wait_for_plan_guard(&root).await?
    }
  };
  let record = match read_campus_install_record(&root) {
    JsonRead::Value(record) => Some(record),
    JsonRead::Missing | JsonRead::Corrupt(_) | JsonRead::Unreadable(_) => None,
  };
  let recovery = recover_checked(&root, || ensure_not_running(&app, &instance_id))?;
  if recovery != Recovery::Nothing {
    refresh_and_update_instances(&app, false).await;
  }
  // Recovery may have committed the first version; only then is it not fresh.
  let instance = current_instance(&app, &instance_id)?;
  if instance.origin.as_ref().is_some_and(is_fresh) {
    // The guard is held, so no install job of this instance is running. The
    // client and loader downloads are separate groups and still have to stop.
    cancel_pending_install_downloads(&app, &instance, record.as_ref()).await?;
    plan_cache::clear_plan_cache(&root);
    remove_campus_install_groups(
      &app,
      &instance_id,
      record.as_ref().and_then(|record| record.group.as_deref()),
    );
    let app_for_delete = app.clone();
    let id_for_delete = instance_id.clone();
    let root_for_delete = root.clone();
    tauri::async_runtime::spawn_blocking(move || {
      remove_instance_blocking(&app_for_delete, &id_for_delete, &root_for_delete, |_| {})
    })
    .await??;
    return Ok(());
  }
  let update_root = root.join(super::remote::UPDATE_DIR);
  ensure_update_path(&root, &update_root)?;
  for name in [
    "staging",
    "components",
    "remote",
    "staging-manifest.json",
    "staging-manifest.json.tmp",
    "campus-install.json.tmp",
    "campus-install.json",
  ] {
    ensure_update_path(&root, &update_root.join(name))?;
  }
  for name in ["staging", "components", "remote"] {
    match fs::remove_dir_all(update_root.join(name)) {
      Ok(()) => {}
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
      Err(error) => return Err(error.into()),
    }
  }
  for name in [
    "staging-manifest.json",
    "staging-manifest.json.tmp",
    "campus-install.json.tmp",
    "campus-install.json",
  ] {
    match fs::remove_file(update_root.join(name)) {
      Ok(()) => {}
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
      Err(error) => return Err(error.into()),
    }
  }
  plan_cache::clear_plan_cache(&root);
  remove_campus_install_groups(
    &app,
    &instance_id,
    record.as_ref().and_then(|record| record.group.as_deref()),
  );
  Ok(())
}

fn unfinished_download(desc: &PDesc<PTaskParam>) -> bool {
  desc.status.is_in_progress() || desc.status.is_waiting() || desc.status.is_stopped()
}

fn writes_into(desc: &PDesc<PTaskParam>, root: &Path) -> bool {
  matches!(&desc.payload, PTaskParam::Download(param) if param.dest.starts_with(root))
}

/// Groups that download for a pending install: the client (including its
/// retries) and the loader installers. Descriptors outlive their group, so
/// they are read from the descriptor list.
fn pending_install_groups(
  descriptors: Vec<PDesc<PTaskParam>>,
  instance: &Instance,
  linked_group: Option<&str>,
) -> Vec<String> {
  let installers = [
    installer_task_group(&instance.id, false),
    installer_task_group(&instance.id, true),
  ];
  let mut groups: Vec<String> = linked_group.map(str::to_owned).into_iter().collect();
  let mut add = |group: &str| {
    if !groups.iter().any(|name| name == group) {
      groups.push(group.to_owned());
    }
  };
  for task in &descriptors {
    let Some(group) = task.task_group.as_deref() else {
      continue;
    };
    let raw = group.rsplit_once('@').map_or(group, |(raw, _)| raw);
    if installers.iter().any(|name| name == raw) {
      add(group);
    }
  }
  for task in campus_client_tasks(descriptors, instance, linked_group) {
    if let Some(group) = task.task_group.as_deref() {
      add(group);
    }
  }
  groups
}

fn belongs_to_pending_install(desc: &PDesc<PTaskParam>, root: &Path, groups: &[String]) -> bool {
  writes_into(desc, root)
    || desc
      .task_group
      .as_ref()
      .is_some_and(|group| groups.contains(group))
}

/// Stop every download that could still write into a first install about to
/// be deleted, and wait for their jobs to end. Fails, so that nothing is
/// deleted, when a task is still unfinished afterwards.
async fn cancel_pending_install_downloads(
  app: &AppHandle,
  instance: &Instance,
  record: Option<&CampusInstallRecord>,
) -> USTBLResult<()> {
  let monitor = app.state::<Pin<Box<TaskMonitor>>>();
  let root = instance.version_path.clone();
  let groups = pending_install_groups(
    monitor.task_descriptors(),
    instance,
    record.and_then(|record| record.client_group.as_deref()),
  );
  let jobs = monitor.cancel_tasks_where(|desc| belongs_to_pending_install(desc, &root, &groups));
  for job in jobs {
    let _ = job.await;
  }
  for group in &groups {
    monitor.cancel_progressive_task_group(group.clone());
  }
  if monitor
    .task_descriptors()
    .iter()
    .any(|desc| unfinished_download(desc) && belongs_to_pending_install(desc, &root, &groups))
  {
    return Err(InstanceError::ModpackUpdateBusy.into());
  }
  Ok(())
}

#[tauri::command]
pub async fn resume_campus_modpack_install(
  app: AppHandle,
  instance_id: String,
) -> USTBLResult<CampusInstallStarted> {
  start_campus_modpack_install(app, instance_id, true).await
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProgressEvent {
  instance_id: String,
  group: Option<String>,
  #[serde(flatten)]
  progress: Progress,
}

struct Target {
  instance: Instance,
  origin: InstanceOrigin,
  root: PathBuf,
}

pub async fn recover_publish_base(
  app: &AppHandle,
  instance: &Instance,
  project: &str,
  version_id: &str,
  path: &str,
  sha1: &str,
) -> USTBLResult<Option<()>> {
  if !text::is_text_path(path, &[]) || sha1.len() != 40 {
    return Ok(None);
  }
  let mut origin = instance.origin.clone().unwrap_or(InstanceOrigin {
    platform: OriginPlatform::Campus,
    project_id: project.to_string(),
    version_id: version_id.to_string(),
    game_version: instance.version.clone(),
    loader_type: instance.mod_loader.loader_type,
    follow: false,
    pack_format: None,
  });
  origin.project_id = project.to_string();
  origin.version_id = version_id.to_string();
  let remote =
    super::sources::campus_base_remote(app, &origin, &instance.version_path, &instance.name)
      .await?;
  let local_size = [
    instance.version_path.join(path),
    instance
      .version_path
      .join(format!("{path}{}", super::diff::DISABLED_SUFFIX)),
  ]
  .iter()
  .find_map(|file| std::fs::metadata(file).ok().map(|meta| meta.len()));
  let candidates: Vec<_> = remote
    .files
    .iter()
    .map(
      |file| super::super::modpack_publish::changes::PublishBaseCandidate {
        path: file.path.clone(),
        sha1: file.key.sha1.clone(),
        size: file.key.size,
      },
    )
    .collect();
  let Some(index) = super::super::modpack_publish::changes::select_publish_base(
    false,
    path,
    sha1,
    local_size,
    &candidates,
  ) else {
    return Ok(None);
  };
  let file = &remote.files[index];
  let env = AppEnv::preparing(
    app,
    &Target {
      instance: instance.clone(),
      origin,
      root: instance.version_path.clone(),
    },
  );
  prepare_packs(std::slice::from_ref(&file)).await?;
  let preview = instance
    .version_path
    .join(super::remote::UPDATE_DIR)
    .join(format!("publish-diff-{}", uuid::Uuid::new_v4()));
  ensure_update_path(&instance.version_path, &preview)?;
  let dest = preview.join(path);
  let result = materialize_remote_file(&env, dest.clone(), file).await;
  if result.is_ok() {
    let bytes = tokio::fs::read(&dest)
      .await
      .at_in(&dest, &instance.version_path)
      .map_err(crate::error::USTBLError::from)?;
    let baseline = crate::instance::helpers::modpack::baseline::BaselineFile::managed(
      path,
      file.key.clone(),
      file.disabled,
    );
    crate::instance::helpers::modpack::base_store::store(&instance.version_path, &baseline, &bytes)
      .map_err(crate::error::USTBLError::from)?;
  }
  if ensure_update_path(&instance.version_path, &preview).is_ok() {
    let _ = tokio::fs::remove_dir_all(preview).await;
  }
  result.map(|_| Some(()))
}

fn current_instance(app: &AppHandle, instance_id: &str) -> USTBLResult<Instance> {
  let binding = app.state::<Mutex<HashMap<String, Instance>>>();
  let state = binding.lock()?;
  if let Some(instance) = state.get(instance_id) {
    return Ok(instance.clone());
  }
  drop(state);
  // A pending client has no jar yet, so the normal instance scanner omits it.
  // Read only configs inside configured game directories, never an ID as a path.
  campus_instances_on_disk(app)
    .remove(instance_id)
    .ok_or_else(|| InstanceError::InstanceNotFoundByID.into())
}

fn campus_instances_on_disk(app: &AppHandle) -> HashMap<String, Instance> {
  let binding = app.state::<Mutex<crate::launcher_config::models::LauncherConfig>>();
  let directories = match binding.lock() {
    Ok(config) => config.local_game_directories.clone(),
    Err(_) => return HashMap::new(),
  };
  // The same instance can sit in both tables; only another folder with the same
  // id counts as taken.
  let main_table: HashMap<String, PathBuf> = {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    let table = binding.lock();
    table
      .map(|table| {
        table
          .iter()
          .map(|(id, instance)| (id.clone(), instance.version_path.clone()))
          .collect()
      })
      .unwrap_or_default()
  };
  scan_campus_instances(&directories, &main_table)
}

/// Reads the instances that have not been through the normal refresh yet. Ids come
/// from the same function as the refresh uses, so both tables agree on them.
fn scan_campus_instances(
  directories: &[crate::launcher_config::models::GameDirectory],
  main_table: &HashMap<String, PathBuf>,
) -> HashMap<String, Instance> {
  let mut found = Vec::new();
  for directory in directories {
    let Ok(entries) = fs::read_dir(directory.dir.join("versions")) else {
      continue;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
      let root = entry.path();
      let Ok(bytes) = fs::read(root.join(crate::instance::constants::INSTANCE_CFG_FILE_NAME))
      else {
        continue;
      };
      let Ok(mut instance) = serde_json::from_slice::<Instance>(&bytes) else {
        continue;
      };
      if instance
        .origin
        .as_ref()
        .is_none_or(|origin| !is_campus_install(origin, load_campus_install_record(&root).as_ref()))
      {
        continue;
      }
      let Some(name) = entry.file_name().to_str().map(str::to_string) else {
        continue;
      };
      instance.name = name;
      instance.game_dir = directory.name.clone();
      instance.version_path = root;
      instance.id = read_or_assign_id(&instance.version_path, &instance.id);
      found.push(instance);
    }
  }
  // An id the main table gives to another folder is not ours to keep.
  for instance in &mut found {
    if main_table
      .get(&instance.id)
      .is_some_and(|path| *path != instance.version_path)
    {
      instance.id = reassign_id(&instance.version_path);
    }
  }
  dedup_instance_ids(found.iter_mut(), &HashSet::new());
  found
    .into_iter()
    .map(|instance| (instance.id.clone(), instance))
    .collect()
}

/// A local import is handled by the engine only while it installs. Afterwards
/// it has no source to check, update, roll back to or unlink from, so the
/// engine treats it as an instance without an origin.
fn is_settled_local(origin: &InstanceOrigin, installing: bool) -> bool {
  origin.platform == OriginPlatform::Local && !is_fresh(origin) && !installing
}

/// Whether the engine handles an instance with this origin. A settled local
/// import is left out, unless the caller works on an update and an archive
/// picked for it is staged.
fn engine_handles(
  origin: &InstanceOrigin,
  root: &Path,
  installing: bool,
  with_picked_archive: bool,
) -> bool {
  !is_settled_local(origin, installing)
    || (with_picked_archive && local_update::pending_target(root, origin).is_some())
}

fn target(app: &AppHandle, instance_id: &str) -> USTBLResult<Option<Target>> {
  target_with(app, instance_id, false)
}

/// [`target`] for the commands that compare and apply an update: a settled
/// local import is theirs too while an archive picked to update it is staged.
fn update_target(app: &AppHandle, instance_id: &str) -> USTBLResult<Option<Target>> {
  target_with(app, instance_id, true)
}

/// [`target`] for the local-changes commands. They only read the files and the
/// baseline, so a settled local import is theirs too.
fn changes_target(app: &AppHandle, instance_id: &str) -> USTBLResult<Option<Target>> {
  if let Some(target) = target(app, instance_id)? {
    return Ok(Some(target));
  }
  let instance = current_instance(app, instance_id)?;
  let Some(origin) = instance.origin.clone() else {
    return Ok(None);
  };
  let root = instance.version_path.clone();
  Ok(Some(Target {
    instance,
    origin,
    root,
  }))
}

fn target_with(
  app: &AppHandle,
  instance_id: &str,
  with_picked_archive: bool,
) -> USTBLResult<Option<Target>> {
  let instance = current_instance(app, instance_id)?;
  let Some(origin) = instance.origin.clone() else {
    return Ok(None);
  };
  let root = instance.version_path.clone();
  if !engine_handles(
    &origin,
    &root,
    has_campus_install(&root),
    with_picked_archive,
  ) {
    return Ok(None);
  }
  Ok(Some(Target {
    instance,
    origin,
    root,
  }))
}

fn ensure_not_running(app: &AppHandle, instance_id: &str) -> USTBLResult<()> {
  let binding = app.state::<Mutex<Vec<LaunchingState>>>();
  let queue = binding.lock()?;
  let now = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|elapsed| elapsed.as_secs())
    .unwrap_or(0);
  if queue.iter().enumerate().any(|(index, launching)| {
    launching.selected_instance.id == instance_id
      && launch_is_live(launching, index + 1 == queue.len(), now, process_alive)
  }) {
    return Err(InstanceError::ModpackUpdateRunning.into());
  }
  Ok(())
}

/// How long a launch may sit between its steps before it counts as abandoned.
const LAUNCH_STEPS_WINDOW_SECS: u64 = 15 * 60;

/// Whether a queued launch still has a game running or starting. An entry
/// outlives its game when the game crashed (the error window reads it) and
/// when a launch step failed before the game started, so being queued alone
/// does not say it runs. Once the game started its process decides; before
/// that only the newest entry can be in its steps (they work on the last
/// one), and only for a while. `id` is the launch's start in Unix seconds.
fn launch_is_live(
  launching: &LaunchingState,
  is_newest: bool,
  now: u64,
  alive: impl Fn(u32) -> bool,
) -> bool {
  if launching.pid != 0 {
    return alive(launching.pid);
  }
  is_newest && now.saturating_sub(launching.id) < LAUNCH_STEPS_WINDOW_SECS
}

fn process_alive(pid: u32) -> bool {
  use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
  let pid = Pid::from_u32(pid);
  let mut system = System::new();
  system.refresh_processes_specifics(
    ProcessesToUpdate::Some(&[pid]),
    true,
    ProcessRefreshKind::nothing(),
  );
  system.process(pid).is_some()
}

/// Instances an install or an update is being planned or applied to, from
/// the command's first step (prepare included) until it answers. The
/// `UpdateGuard` only covers the transaction on disk; this one covers the
/// whole run, so a second request is told busy instead of re-planning.
///
/// The value tells whether the holder is only a preview, which a newer request
/// for the same instance may cancel (see [`acquire_over_preview`]).
fn active_plans() -> &'static Mutex<HashMap<PathBuf, bool>> {
  static ACTIVE: OnceLock<Mutex<HashMap<PathBuf, bool>>> = OnceLock::new();
  ACTIVE.get_or_init(Default::default)
}

pub(crate) struct PlanGuard(PathBuf);

impl PlanGuard {
  pub(crate) fn acquire(root: &Path) -> USTBLResult<Self> {
    Self::claim(root, false)
  }

  fn claim(root: &Path, preview: bool) -> USTBLResult<Self> {
    Self::try_claim(root, preview)?.map_err(|_| InstanceError::ModpackUpdateBusy.into())
  }

  /// Claim `root`, or say in the same locked step whether its holder is a
  /// preview.
  fn try_claim(root: &Path, preview: bool) -> USTBLResult<Result<Self, bool>> {
    let mut active = active_plans().lock()?;
    if let Some(holder_is_preview) = active.get(root) {
      return Ok(Err(*holder_is_preview));
    }
    active.insert(root.to_path_buf(), preview);
    Ok(Ok(Self(root.to_path_buf())))
  }
}

impl Drop for PlanGuard {
  fn drop(&mut self) {
    if let Ok(mut active) = active_plans().lock() {
      active.remove(&self.0);
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallPhase {
  Running,
  CancelRequested,
  /// The operation exceeded its overall deadline; safe pre-commit work stops.
  TimedOut,
  /// `apply` is about to write its journal; the operation can only finish.
  Committing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallKind {
  CampusInstall,
  UpdateApply,
}

/// Overall watchdog for a first install or an update apply. Network requests
/// already have idle timeouts; this bounds waits and CPU-heavy local work that
/// are otherwise unbounded.
const MODPACK_OPERATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

/// Cooperative cancellation of one running first install or update apply. A
/// cancel request, a timeout and the move into the commit are decided under one
/// lock, so exactly one wins and the commit is never interrupted.
struct InstallControl {
  kind: InstallKind,
  phase: Mutex<InstallPhase>,
  wake: tokio::sync::Notify,
}

impl InstallControl {
  fn new(kind: InstallKind) -> Arc<Self> {
    Arc::new(Self {
      kind,
      phase: Mutex::new(InstallPhase::Running),
      wake: tokio::sync::Notify::new(),
    })
  }

  /// Refused with `ModpackUpdateBusy` once the operation passed the point where
  /// it can still be abandoned. A timeout has the same safe cancellation path.
  fn request_cancel(&self) -> USTBLResult<()> {
    let mut phase = self.phase.lock()?;
    if *phase == InstallPhase::Committing {
      return Err(InstanceError::ModpackUpdateBusy.into());
    }
    if *phase == InstallPhase::Running {
      *phase = InstallPhase::CancelRequested;
    }
    drop(phase);
    self.wake.notify_waiters();
    Ok(())
  }

  fn request_timeout(&self) {
    if let Ok(mut phase) = self.phase.lock() {
      if *phase == InstallPhase::Running {
        *phase = InstallPhase::TimedOut;
      }
    }
    self.wake.notify_waiters();
  }

  fn begin_commit(&self) -> USTBLResult<()> {
    let mut phase = self.phase.lock()?;
    if matches!(
      *phase,
      InstallPhase::CancelRequested | InstallPhase::TimedOut
    ) {
      return Err(InstanceError::ModpackInstallInterrupted.into());
    }
    *phase = InstallPhase::Committing;
    Ok(())
  }

  fn cancel_requested(&self) -> bool {
    self.phase.lock().is_ok_and(|phase| {
      matches!(
        *phase,
        InstallPhase::CancelRequested | InstallPhase::TimedOut
      )
    })
  }

  fn user_cancel_requested(&self) -> bool {
    self
      .phase
      .lock()
      .is_ok_and(|phase| *phase == InstallPhase::CancelRequested)
  }

  fn timed_out(&self) -> bool {
    self
      .phase
      .lock()
      .is_ok_and(|phase| *phase == InstallPhase::TimedOut)
  }

  async fn cancelled(&self) {
    loop {
      let notified = self.wake.notified();
      if self.cancel_requested() {
        return;
      }
      notified.await;
    }
  }
}

fn install_controls() -> &'static Mutex<HashMap<String, Arc<InstallControl>>> {
  static CONTROLS: OnceLock<Mutex<HashMap<String, Arc<InstallControl>>>> = OnceLock::new();
  CONTROLS.get_or_init(Default::default)
}

fn install_control(instance_id: &str) -> Option<Arc<InstallControl>> {
  install_controls().lock().ok()?.get(instance_id).cloned()
}

/// Keeps an install's control registered while its job runs.
struct InstallControlGuard {
  instance_id: String,
  control: Arc<InstallControl>,
  watchdog: tauri::async_runtime::JoinHandle<()>,
}

impl InstallControlGuard {
  fn register(instance_id: &str) -> Self {
    Self::register_with_timeout(
      instance_id,
      InstallKind::CampusInstall,
      MODPACK_OPERATION_TIMEOUT,
    )
  }

  fn register_update(instance_id: &str) -> Self {
    Self::register_with_timeout(
      instance_id,
      InstallKind::UpdateApply,
      MODPACK_OPERATION_TIMEOUT,
    )
  }

  fn register_with_timeout(
    instance_id: &str,
    kind: InstallKind,
    timeout: std::time::Duration,
  ) -> Self {
    let control = InstallControl::new(kind);
    if let Ok(mut controls) = install_controls().lock() {
      controls.insert(instance_id.to_string(), control.clone());
    }
    let watchdog_control = control.clone();
    let watchdog = tauri::async_runtime::spawn(async move {
      tokio::time::sleep(timeout).await;
      log::warn!("modpack operation timed out after {timeout:?}");
      watchdog_control.request_timeout();
    });
    Self {
      instance_id: instance_id.to_string(),
      control,
      watchdog,
    }
  }
}

impl Drop for InstallControlGuard {
  fn drop(&mut self) {
    self.watchdog.abort();
    if let Ok(mut controls) = install_controls().lock() {
      // A resumed install may have registered its own control already.
      if controls
        .get(&self.instance_id)
        .is_some_and(|control| Arc::ptr_eq(control, &self.control))
      {
        controls.remove(&self.instance_id);
      }
    }
  }
}

/// Stop at a safe point when the player abandoned the install.
fn ensure_install_not_cancelled(instance_id: &str) -> USTBLResult<()> {
  if install_control(instance_id).is_some_and(|control| control.cancel_requested()) {
    return Err(InstanceError::ModpackInstallInterrupted.into());
  }
  Ok(())
}

/// A deadline is reported as the existing generic task failure. User
/// cancellation keeps the interrupted wording, and a timeout after the commit
/// point leaves the result alone because no cancellation was accepted there.
fn map_operation_timeout<T>(
  control: &InstallControl,
  timeout_error: InstanceError,
  result: USTBLResult<T>,
) -> USTBLResult<T> {
  if control.timed_out()
    && matches!(
      &result,
      Err(error) if error.0 == InstanceError::ModpackInstallInterrupted.to_string()
    )
  {
    Err(timeout_error.into())
  } else {
    result
  }
}

/// Run `work` until it ends or the player abandons the install. `work` is
/// dropped on cancel, so it may only write into the instance's own directory.
async fn until_install_cancelled<T>(
  instance_id: &str,
  work: impl std::future::Future<Output = USTBLResult<T>>,
) -> USTBLResult<T> {
  let Some(control) = install_control(instance_id) else {
    return work.await;
  };
  tokio::select! {
    biased;
    result = work => result,
    () = control.cancelled() => Err(InstanceError::ModpackInstallInterrupted.into()),
  }
}

/// After asking a running install to stop: wait for its job to release the
/// plan guard, which is its last act.
async fn wait_for_plan_guard(root: &Path) -> USTBLResult<PlanGuard> {
  for _ in 0..300 {
    match PlanGuard::acquire(root) {
      Ok(guard) => return Ok(guard),
      Err(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
    }
  }
  Err(InstanceError::ModpackUpdateBusy.into())
}

/// Whether the plan guard of `root` is held by a preview, not by an apply or an
/// install.
#[cfg(test)]
fn held_by_preview(root: &Path) -> bool {
  active_plans()
    .lock()
    .is_ok_and(|active| active.get(root) == Some(&true))
}

/// Take the plan guard while a preview of the same instance may still hold it:
/// an aborted preview lets go only when its task is dropped, a moment after
/// the abort. A guard held by anything but a preview stays busy. With
/// `supersede` the preview of that instance is cancelled here; a preview
/// waiting for its predecessor passes `None`, its own handle is registered
/// under the same id.
async fn acquire_over_preview(
  root: &Path,
  supersede: Option<&str>,
  preview: bool,
) -> USTBLResult<PlanGuard> {
  for _ in 0..PREVIEW_RELEASE_POLLS {
    match PlanGuard::try_claim(root, preview)? {
      Ok(guard) => return Ok(guard),
      // Only a holder seen as a non-preview in the very step that failed to
      // claim is final; a preview that let go meanwhile is simply retried.
      Err(false) => return Err(InstanceError::ModpackUpdateBusy.into()),
      Err(true) => {
        if let Some(instance_id) = supersede {
          cancel_prepare(instance_id);
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
      }
    }
  }
  Err(InstanceError::ModpackUpdateBusy.into())
}

/// Polls (10 ms apart) before a cancelled preview is given up on.
const PREVIEW_RELEASE_POLLS: usize = 500;

/// The baseline is the record of what the modpack installed. Without a
/// matching one the instance cannot be compared safely.
async fn load_baseline(target: &Target) -> USTBLResult<ModpackBaseline> {
  let baseline = ModpackBaseline::load(&target.root)
    .await
    .map_err(|_| InstanceError::ModpackUpdateBaselineMissing)?;
  if !baseline.is_consistent_with(&target.origin) {
    return Err(InstanceError::ModpackUpdateBaselineMissing.into());
  }
  Ok(baseline)
}

/// Change an instance's saved config (identity, shown version) and keep the
/// in-memory copy in step. Starts from the file on disk, because the loader
/// switch and the importer write the instance file on their own.
///
/// The whole read, change, save and publish runs under LOADER_LIFECYCLE, like
/// the instance list scans and the loader claims and completions, so none of
/// them can save an older copy over this change (or the other way round). The
/// lock is not reentrant: never call this from code that already holds it.
pub async fn store_instance(
  app: &AppHandle,
  instance_id: &str,
  change: impl FnOnce(&mut Instance),
) -> USTBLResult<()> {
  crate::instance::helpers::loader_lifecycle::LOADER_LIFECYCLE
    .run(async {
      let at = current_instance(app, instance_id)?;
      let instance = crate::instance::helpers::loader_lifecycle::edit_config(&at, change).await?;
      let binding = app.state::<Mutex<HashMap<String, Instance>>>();
      binding.lock()?.insert(instance_id.to_string(), instance);
      Ok(())
    })
    .await
}

struct AppEnv {
  app: AppHandle,
  instance_id: String,
  label: String,
  /// The loader of the version being installed.
  loader: BaselineLoader,
  loader_install_pending: AtomicBool,
  started: Instant,
  tasks: Option<CampusInstallTasks>,
}

type ModpackTaskHandle<S> = Arc<RwLock<PHandle<S, PTaskParam>>>;

/// Shared stage handles for campus installs and existing-instance updates.
struct CampusInstallTasks<S: Sink = TauriEventSink> {
  group: String,
  is_update: bool,
  waiting_client: ModpackTaskHandle<S>,
  preparing: ModpackTaskHandle<S>,
  locating: ModpackTaskHandle<S>,
  fetching: ModpackTaskHandle<S>,
  applying: ModpackTaskHandle<S>,
}

impl<S: Sink> Clone for CampusInstallTasks<S> {
  fn clone(&self) -> Self {
    Self {
      group: self.group.clone(),
      is_update: self.is_update,
      waiting_client: self.waiting_client.clone(),
      preparing: self.preparing.clone(),
      locating: self.locating.clone(),
      fetching: self.fetching.clone(),
      applying: self.applying.clone(),
    }
  }
}

impl<S: Sink> CampusInstallTasks<S> {
  fn all(&self) -> Vec<&ModpackTaskHandle<S>> {
    let mut handles = vec![&self.preparing, &self.locating, &self.fetching];
    if !self.is_update {
      handles.push(&self.waiting_client);
    }
    handles.push(&self.applying);
    handles
  }

  fn with_handles(
    group: String,
    is_update: bool,
    mut make: impl FnMut(&str, i64) -> ModpackTaskHandle<S>,
  ) -> Self {
    let preparing = make("Preparing", 1);
    // Updates have no waiting-client phase; this unused alias is not registered.
    let locating = make("Locating", 1);
    let fetching = make("Fetching", 0);
    let waiting_client = if is_update {
      preparing.clone()
    } else {
      make("WaitingClient", 1)
    };
    let applying = make("Applying", 1);
    Self {
      group,
      is_update,
      waiting_client,
      preparing,
      locating,
      fetching,
      applying,
    }
  }

  fn finish(&self, error: Option<&str>) {
    if let Some(error) = error {
      self.fail(error);
    } else {
      for handle in self.all() {
        Self::complete(handle);
      }
    }
  }

  fn complete(handle: &ModpackTaskHandle<S>) {
    let mut handle = handle.write().unwrap();
    handle.desc.current = handle.desc.total;
    handle.mark_completed();
  }

  fn start(handle: &ModpackTaskHandle<S>) {
    handle.write().unwrap().mark_started();
  }

  fn fail(&self, error: &str) {
    let handles = self.all();
    let current = handles
      .iter()
      .find(|handle| handle.read().unwrap().status().is_in_progress())
      .or_else(|| {
        handles
          .iter()
          .find(|handle| !handle.read().unwrap().status().is_completed())
      });
    if let Some(handle) = current {
      handle.write().unwrap().mark_failed(error.to_string());
    }
  }
}

impl CampusInstallTasks {
  fn register(app: &AppHandle, instance_id: &str, label: &str) -> Self {
    Self::register_kind(app, instance_id, label, false)
  }

  fn register_kind(app: &AppHandle, instance_id: &str, label: &str, is_update: bool) -> Self {
    let monitor = app.state::<Pin<Box<TaskMonitor>>>();
    let kind = if is_update {
      "modpack-update"
    } else {
      "modpack-install"
    };
    let group = format!(
      "{kind}?{} [{}]@{}",
      label.replace(['?', '@', '\n', '\r'], " "),
      instance_id.replace(['?', '@', '\n', '\r'], " "),
      chrono::Utc::now().timestamp_millis()
    );
    Self::with_handles(group.clone(), is_update, |filename, total| {
      upload_handle(app, monitor.get_new_id(), &group, filename.into(), total)
    })
  }
}

impl AppEnv {
  fn preparing(app: &AppHandle, target: &Target) -> Self {
    let reporter = Self {
      app: app.clone(),
      instance_id: target.instance.id.clone(),
      label: String::new(),
      loader: BaselineLoader {
        loader_type: target.instance.mod_loader.loader_type,
        version: target.instance.mod_loader.version.clone(),
      }
      .canonical(),
      loader_install_pending: AtomicBool::new(false),
      started: Instant::now(),
      tasks: None,
    };
    reporter.progress(Stage::Preparing);
    reporter
  }

  /// The format of the archive a local import is being installed from, read
  /// while the archive is still staged. Other origins have none.
  fn local_pack_format(&self, version_id: &str) -> Option<PackFormat> {
    let instance = current_instance(&self.app, &self.instance_id).ok()?;
    if instance.origin.as_ref()?.platform != OriginPlatform::Local {
      return None;
    }
    super::sources::detect_pack_format(&super::sources::archive_path(
      &instance.version_path,
      version_id,
    ))
  }

  fn progress(&self, stage: Stage) {
    self.report(Progress {
      stage,
      done: 0,
      total: 1,
      bytes_done: 0,
      bytes_total: 0,
    });
  }
}

#[async_trait]
impl UpdateEnv for AppEnv {
  fn ensure_not_running(&self) -> USTBLResult<()> {
    ensure_not_running(&self.app, &self.instance_id)
  }
  fn download_concurrency(&self) -> usize {
    retrieve_launcher_config(self.app.clone()).map_or(8, |config| {
      let transmission = config.download.transmission;
      crate::tasks::monitor::download_concurrency(
        transmission.auto_concurrent,
        transmission.concurrent_count,
      )
    })
  }

  async fn fetch(&self, param: DownloadParam) -> USTBLResult<()> {
    until_install_cancelled(&self.instance_id, download_param(&self.app, param)).await
  }

  fn cancel_requested(&self) -> bool {
    ensure_install_not_cancelled(&self.instance_id).is_err()
  }

  async fn cancelled(&self) {
    match install_control(&self.instance_id) {
      Some(control) => control.cancelled().await,
      None => std::future::pending::<()>().await,
    }
  }

  fn begin_commit(&self) -> USTBLResult<()> {
    match install_control(&self.instance_id) {
      Some(control) => control.begin_commit(),
      None => Ok(()),
    }
  }

  async fn switch_loader(&self, loader: &BaselineLoader) -> USTBLResult<()> {
    let loader = loader.canonical();
    let instance = current_instance(&self.app, &self.instance_id)?;
    let needs_branch = matches!(
      loader.loader_type,
      ModLoaderType::Forge | ModLoaderType::LegacyForge | ModLoaderType::NeoForge
    );
    let branch = if needs_branch {
      ModLoader {
        loader_type: loader.loader_type,
        version: loader.version.clone(),
        status: ModLoaderStatus::NotDownloaded,
        branch: None,
      }
      .with_branch(&self.app, instance.version.clone())
      .await?
      .branch
    } else {
      None
    };
    switch_mod_loader(
      self.app.clone(),
      self.instance_id.clone(),
      ModLoaderResourceInfo {
        loader_type: loader.loader_type,
        version: loader.version.clone(),
        description: String::new(),
        stable: true,
        branch,
      },
      Some(false),
      true,
    )
    .await?;
    self
      .loader_install_pending
      .store(needs_branch, Ordering::SeqCst);
    Ok(())
  }

  async fn restore_components(&self, pack: &ComponentPack, staged: &Path) -> USTBLResult<()> {
    let instance = current_instance(&self.app, &self.instance_id)?;
    restore_component_profile(&self.app, &instance, &self.loader, pack, staged).await?;
    // The chain carries the loader, so the instance counts as installed.
    let loader = self.loader.clone();
    store_instance(&self.app, &self.instance_id, |instance| {
      instance.mod_loader = ModLoader {
        loader_type: loader.loader_type,
        version: loader.version,
        status: ModLoaderStatus::Installed,
        branch: None,
      };
    })
    .await
  }

  async fn commit_origin(&self, version_id: &str) -> USTBLResult<()> {
    let pack_format = self.local_pack_format(version_id);
    store_instance(&self.app, &self.instance_id, |instance| {
      if let Some(origin) = instance.origin.as_mut() {
        if origin.version_id.is_empty() {
          origin.loader_type = self.loader.loader_type;
        }
        origin.version_id = version_id.to_string();
        if origin.platform == OriginPlatform::Local && pack_format.is_some() {
          origin.pack_format = pack_format;
        }
      }
      instance.modpack_version = Some(self.label.clone());
    })
    .await
  }

  fn report(&self, progress: Progress) {
    if progress.done == 0 {
      log::info!(
        "modpack progress: instance={} stage={:?} elapsed_ms={}",
        self.instance_id,
        progress.stage,
        self.started.elapsed().as_millis()
      );
    }
    if let Some(tasks) = &self.tasks {
      if !tasks.is_update {
        if let Ok(instance) = current_instance(&self.app, &self.instance_id) {
          if let Some(mut record) = load_campus_install_record(&instance.version_path) {
            record.progress = Some(progress);
            if let Err(error) = save_campus_install_record(&instance.version_path, &record) {
              log::warn!("cannot save campus install progress: {error:?}");
            }
          }
        }
      }
      let (current, next) = match progress.stage {
        Stage::Preparing => (&tasks.preparing, None),
        Stage::Locating => (&tasks.locating, Some(&tasks.preparing)),
        Stage::Fetching => (&tasks.fetching, Some(&tasks.locating)),
        Stage::WaitingClient => (&tasks.waiting_client, Some(&tasks.fetching)),
        Stage::Applying | Stage::Finalizing => {
          if !tasks.is_update && !tasks.waiting_client.read().unwrap().status().is_completed() {
            CampusInstallTasks::complete(&tasks.waiting_client);
          }
          (&tasks.applying, Some(&tasks.fetching))
        }
      };
      if let Some(previous) = next {
        if !previous.read().unwrap().status().is_completed() {
          CampusInstallTasks::complete(previous);
        }
      }
      if progress.stage == Stage::Fetching {
        let mut current = current.write().unwrap();
        current.set_total(progress.bytes_total as i64);
        if current.status().is_waiting() {
          current.mark_started();
        }
        current.set_current(progress.bytes_done as i64);
      } else {
        if progress.stage != Stage::Finalizing && progress.total > 0 {
          current.write().unwrap().set_total(progress.total as i64);
        }
        if current.read().unwrap().status().is_waiting() {
          CampusInstallTasks::start(current);
        }
        if progress.stage != Stage::Finalizing && progress.total > 0 {
          current.write().unwrap().set_current(progress.done as i64);
        }
      }
    }
    let _ = self.app.emit_to(
      "main",
      PROGRESS_EVENT,
      ProgressEvent {
        instance_id: self.instance_id.clone(),
        group: self.tasks.as_ref().map(|tasks| tasks.group.clone()),
        progress,
      },
    );
  }
}

fn check_of(status: CheckStatus, target: &Target) -> UpdateCheck {
  UpdateCheck {
    status,
    follow: target.origin.follow,
    current_label: target.instance.modpack_version.clone(),
    latest_version_id: None,
    latest_label: None,
    reason: None,
    can_roll_back: can_roll_back_last(&target.root),
    local_changes: None,
    unlinked: false,
  }
}

#[tauri::command]
pub async fn check_modpack_update(
  app: AppHandle,
  instance_id: String,
  scan_local: Option<bool>,
) -> USTBLResult<UpdateCheck> {
  let Some(target) = target(&app, &instance_id)? else {
    let staged = update_target(&app, &instance_id)?;
    let mut check = match &staged {
      Some(target) => picked_archive_check(target),
      None => settled_local_check(None),
    };
    if scan_local == Some(true) {
      check.local_changes = count_settled_local(&app, &instance_id).await;
    }
    return Ok(check);
  };
  check_unless_installing(&target, check_installed_modpack(&app, &target, scan_local)).await
}

/// Fetch the campus project listing once, so the startup check of every
/// followed campus instance is answered from it instead of one request each.
/// Never fails: without a listing the checks ask per project as before.
#[tauri::command]
pub async fn prime_campus_listing(app: AppHandle) {
  super::sources::prime_campus_listing(&app).await;
}

/// Drop the listing primed for the startup check, so later checks are fresh.
#[tauri::command]
pub fn clear_campus_listing() {
  super::sources::campus_listing().clear();
}

/// The check of an instance the engine does not follow (a settled local
/// import, or none with an origin). `local_changes` is set only by a scan.
fn settled_local_check(local_changes: Option<usize>) -> UpdateCheck {
  UpdateCheck {
    status: CheckStatus::NotFollowing,
    follow: false,
    current_label: None,
    latest_version_id: None,
    latest_label: None,
    reason: None,
    can_roll_back: false,
    local_changes,
    unlinked: false,
  }
}

/// The local-change count of a local import against its baseline. `None`
/// when the instance is not a local import or has no matching baseline, so
/// there is nothing to compare.
async fn count_settled_local(app: &AppHandle, instance_id: &str) -> Option<usize> {
  let target = changes_target(app, instance_id).ok()??;
  if target.origin.platform != OriginPlatform::Local || has_campus_install(&target.root) {
    return None;
  }
  let baseline = load_baseline(&target).await.ok()?;
  count_local_changes(&target.root, &baseline).await.ok()
}

/// The check of a local import with an archive picked to update it: the
/// archive is the update. Nothing is asked of a platform. Rolling back is not
/// offered: `rollback_modpack_update` does not serve local imports.
fn picked_archive_check(target: &Target) -> UpdateCheck {
  let picked = local_update::pending_target(&target.root, &target.origin);
  UpdateCheck {
    latest_version_id: picked.as_ref().map(|picked| picked.sha1.clone()),
    latest_label: picked.map(|picked| picked.label),
    can_roll_back: false,
    ..check_of(CheckStatus::Available, target)
  }
}

async fn check_installed_modpack(
  app: &AppHandle,
  target: &Target,
  scan_local: Option<bool>,
) -> USTBLResult<UpdateCheck> {
  if !target.origin.follow {
    return Ok(check_of(CheckStatus::Paused, target));
  }
  if !get_instance_game_config(app, &target.instance).version_isolation {
    return Ok(UpdateCheck {
      reason: Some(InstanceError::ModpackUpdateNotIsolated.to_string()),
      ..check_of(CheckStatus::NeedsRepair, target)
    });
  }
  let baseline = match load_baseline(target).await {
    Ok(baseline) => baseline,
    Err(err) => {
      return Ok(UpdateCheck {
        reason: Some(err.0),
        ..check_of(CheckStatus::NeedsRepair, target)
      })
    }
  };
  if target.instance.mod_loader.status != ModLoaderStatus::Installed {
    return Ok(check_of(CheckStatus::WaitingLoader, target));
  }
  match light_check(app, target).await {
    // The status stays `Available`; the count rides along so the local
    // edits can be shown next to the update.
    Ok(LightCheck::Available {
      latest_version_id,
      latest_label,
    }) => Ok(UpdateCheck {
      latest_version_id: Some(latest_version_id),
      latest_label: Some(latest_label),
      local_changes: if scan_local == Some(true) {
        Some(count_local_changes(&target.root, &baseline).await?)
      } else {
        None
      },
      ..check_of(CheckStatus::Available, target)
    }),
    Ok(LightCheck::UpToDate) => {
      let mut check = check_of(CheckStatus::UpToDate, target);
      if scan_local == Some(true) {
        let changed = count_local_changes(&target.root, &baseline).await?;
        check.local_changes = Some(changed);
        if changed > 0 {
          check.status = CheckStatus::LocalChanges;
        }
      }
      Ok(check)
    }
    Ok(LightCheck::LineGone) => Ok(UpdateCheck {
      reason: Some(InstanceError::ModpackUpdateLineGone.to_string()),
      ..check_of(CheckStatus::Unknown, target)
    }),
    Ok(LightCheck::ProjectGone) => {
      // The project listing already confirmed the deletion, so the identity
      // is dropped on this same check.
      match unlink_origin(app, &target.instance.id, target).await {
        Ok(()) => {
          // The ledger groups rows by the origin in the instance list, so it
          // has to hear about the lost identity right away.
          refresh_and_update_instances(app, false).await;
          Ok(UpdateCheck {
            unlinked: true,
            ..check_of(CheckStatus::NotFollowing, target)
          })
        }
        Err(error) => Ok(UpdateCheck {
          reason: Some(error.0),
          ..check_of(CheckStatus::Unknown, target)
        }),
      }
    }
    Err(err) => Ok(UpdateCheck {
      reason: Some(err.0),
      ..check_of(CheckStatus::Unknown, target)
    }),
  }
}

async fn check_unless_installing(
  target: &Target,
  check: impl std::future::Future<Output = USTBLResult<UpdateCheck>>,
) -> USTBLResult<UpdateCheck> {
  if has_campus_install(&target.root) {
    return Ok(check_of(CheckStatus::Installing, target));
  }
  check.await
}

/// What a light check found: whether there is a newer version, or why that
/// cannot be said. It never downloads a manifest.
enum LightCheck {
  UpToDate,
  Available {
    latest_version_id: String,
    latest_label: String,
  },
  LineGone,
  ProjectGone,
}

/// Ask the platform what the newest version is, cheaply. Campus instances are
/// answered from the project listing (`GET /projects/{ref}`), which also
/// carries the deletion proof on its 404; the other platforms query their
/// version lists as before.
async fn light_check(app: &AppHandle, target: &Target) -> USTBLResult<LightCheck> {
  if target.origin.platform != OriginPlatform::Campus {
    return match newest_version(app, target).await? {
      Some(latest) => Ok(LightCheck::Available {
        latest_version_id: latest.version_id,
        latest_label: latest.label,
      }),
      None => Ok(LightCheck::UpToDate),
    };
  }
  let Some(project) =
    super::sources::campus_project_for_light_check(app, &target.origin.project_id).await?
  else {
    return Ok(LightCheck::ProjectGone);
  };
  Ok(
    match super::sources::campus_line_status(&project.lines, &target.origin) {
      super::sources::CampusLineStatus::Current => LightCheck::UpToDate,
      super::sources::CampusLineStatus::Newer { id, version_number } => LightCheck::Available {
        latest_version_id: id.to_string(),
        latest_label: version_number,
      },
      super::sources::CampusLineStatus::LineGone => LightCheck::LineGone,
    },
  )
}

/// Drop the identity and baseline; the game files and isolation stay.
async fn unlink_origin(app: &AppHandle, instance_id: &str, target: &Target) -> USTBLResult<()> {
  let _guard = ensure_unlink_safe(&target.root)?;
  let baseline_path = target.root.join(BASELINE_FILE_NAME);
  ensure_update_path(&target.root, &baseline_path)?;
  ensure_update_path(
    &target.root,
    &target
      .root
      .join(crate::instance::constants::INSTANCE_CFG_FILE_NAME),
  )?;
  // Clear stored identity before removing local metadata files so a crash
  // mid-unlink cannot leave an instance pointing at deleted baseline data.
  store_instance(app, instance_id, |instance| {
    instance.origin = None;
    instance.modpack_version = None;
  })
  .await?;
  match fs::remove_file(&baseline_path) {
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
    result => result?,
  }
  release::remove(&target.root)?;
  super::ignores::remove(&target.root);
  plan_cache::clear_plan_cache(&target.root);
  invalidate_scan_cache(&target.root);
  Ok(())
}

/// Detach the instance from its modpack: identity and baseline go, the game
/// files stay. Refused while an update transaction is unfinished.
#[tauri::command]
pub async fn unlink_modpack_origin(app: AppHandle, instance_id: String) -> USTBLResult<()> {
  let target = target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  crate::instance::modpack_publish::commands::settle_adoption(&app, &instance_id).await?;
  unlink_origin(&app, &instance_id, &target).await?;
  refresh_and_update_instances(&app, false).await;
  Ok(())
}

/// Take back the previous update. Returns whether there was one to take back.
#[tauri::command]
pub async fn rollback_modpack_update(app: AppHandle, instance_id: String) -> USTBLResult<bool> {
  let target = target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  ensure_not_running(&app, &instance_id)?;
  let root = target.root.clone();
  let check_app = app.clone();
  let done = tokio::task::spawn_blocking({
    let root = root.clone();
    move || roll_back_last_checked(&root, || ensure_not_running(&check_app, &instance_id))
  })
  .await
  .map_err(|e| crate::error::USTBLError(e.to_string()))??;
  if done {
    plan_cache::clear_plan_cache(&root);
    refresh_and_update_instances(&app, false).await;
  }
  Ok(done)
}

/// The preview task of each instance. A new preview aborts the previous one.
fn prepare_handles() -> &'static Mutex<HashMap<String, tokio::task::AbortHandle>> {
  static HANDLES: OnceLock<Mutex<HashMap<String, tokio::task::AbortHandle>>> = OnceLock::new();
  HANDLES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cancel_prepare(instance_id: &str) {
  if let Ok(mut handles) = prepare_handles().lock() {
    if let Some(handle) = handles.remove(instance_id) {
      handle.abort();
    }
  }
}

/// Cancel the preview of this instance, if any. The preview answers with
/// `ModpackUpdatePrepareCancelled`, which the dialog ignores.
#[tauri::command]
pub async fn cancel_modpack_update_prepare(instance_id: String) -> USTBLResult<()> {
  cancel_prepare(&instance_id);
  Ok(())
}

/// Ask a running update apply to stop before its commit point. This is the
/// backend half of cancellation; TaskMonitor deliberately refuses to abort the
/// transaction itself. A first install owns a different control kind and is
/// cancelled through its discard command.
#[tauri::command]
pub async fn cancel_modpack_update_apply(instance_id: String) -> USTBLResult<()> {
  let Some(control) =
    install_control(&instance_id).filter(|control| control.kind == InstallKind::UpdateApply)
  else {
    return Err(InstanceError::ModpackUpdateBusy.into());
  };
  control.request_cancel()
}

/// Pause or resume following. A paused instance is never checked; its identity
/// and baseline stay, so resuming picks up where it left off.
#[tauri::command]
pub async fn set_modpack_follow(
  app: AppHandle,
  instance_id: String,
  follow: bool,
) -> USTBLResult<()> {
  target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  store_instance(&app, &instance_id, |instance| {
    if let Some(origin) = instance.origin.as_mut() {
      origin.follow = follow;
    }
  })
  .await
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModpackChangeDetail {
  pub version_id: String,
  pub label: String,
  pub incomplete: bool,
  pub entries: Vec<super::changes::ChangeDetailEntry>,
}

/// The local changes against the release the instance last matched, with line
/// diffs for modified text files. Works offline; a campus instance without a
/// saved release record fetches it once (see `incomplete`).
#[tauri::command]
pub async fn list_modpack_change_detail(
  app: AppHandle,
  instance_id: String,
) -> USTBLResult<ModpackChangeDetail> {
  let target =
    changes_target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  let baseline = load_baseline(&target).await?;
  let (mut release, fallback) = release::release_for(&target.root, &baseline);
  let mut incomplete = false;
  if fallback && target.origin.platform == OriginPlatform::Campus {
    let version_id = baseline.origin.version_id.clone();
    let mut origin = target.origin.clone();
    origin.version_id = version_id.clone();
    // Not while an update runs, and not on every render after a failure. The
    // lock is held until the record is written.
    let fetched = match UpdateGuard::acquire(&target.root) {
      Ok(guard) if release_fetch_allowed(&target.root, &version_id) => {
        super::sources::campus_base_remote(&app, &origin, &target.root, &target.instance.name)
          .await
          .ok()
          .map(|remote| (guard, remote))
      }
      _ => None,
    };
    match fetched {
      Some((_guard, remote)) => {
        release = release::Release::from_remote(&remote);
        if let Err(error) = release::write(&target.root, &release).await {
          log::warn!("cannot save local release record: {error}");
        } else {
          release_fetch_succeeded(&target.root, &version_id);
        }
      }
      None => incomplete = true,
    }
  }
  let listed = tokio::task::spawn_blocking({
    let instance = target.instance.clone();
    move || crate::instance::helpers::modpack::export::list_files(&instance)
  })
  .await
  .map_err(|error| crate::error::USTBLError(error.to_string()))??;
  if target.origin.platform == OriginPlatform::Local && fallback {
    // The fallback label is the archive's SHA-1; show the version the player knows.
    if let Some(version) = target
      .instance
      .modpack_version
      .clone()
      .filter(|v| !v.is_empty())
    {
      release.label = version;
    }
  }
  let entries = super::changes::classify(&target.root, &baseline, &release, &listed).await?;
  Ok(ModpackChangeDetail {
    version_id: release.version_id,
    label: release.label,
    incomplete,
    entries,
  })
}

/// Map the ignore store's refusals onto the update errors: a request that no
/// longer matches the files is a stale one.
fn ignore_error(error: super::ignores::IgnoreError) -> crate::error::USTBLError {
  match error {
    super::ignores::IgnoreError::Mismatch => InstanceError::ModpackUpdateStale.into(),
    super::ignores::IgnoreError::Io(message) => crate::error::USTBLError(message),
  }
}

/// Keep a local change as the player's own: one spot of a text file (`range`,
/// as the local-change list gave it) or the whole file (`None`). Takes the
/// update lock, so it never runs inside an update.
#[tauri::command]
pub async fn ignore_modpack_local_change(
  app: AppHandle,
  instance_id: String,
  path: String,
  baseline_sha1: String,
  range: Option<super::ignores::Region>,
) -> USTBLResult<()> {
  let target =
    changes_target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  let _guard = UpdateGuard::acquire(&target.root)?;
  let baseline = load_baseline(&target).await?;
  let root = target.root.clone();
  tokio::task::spawn_blocking(move || {
    super::ignores::add(&root, &baseline, &path, &baseline_sha1, range)
  })
  .await
  .map_err(|e| crate::error::USTBLError(e.to_string()))?
  .map_err(ignore_error)?;
  plan_cache::clear_plan_cache(&target.root);
  Ok(())
}

#[tauri::command]
pub async fn ignore_modpack_added_file(
  app: AppHandle,
  instance_id: String,
  path: String,
) -> USTBLResult<()> {
  let target =
    changes_target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  let _guard = UpdateGuard::acquire(&target.root)?;
  let baseline = load_baseline(&target).await?;
  let (release, _) = release::release_for(&target.root, &baseline);
  let listed = tokio::task::spawn_blocking({
    let instance = target.instance.clone();
    move || crate::instance::helpers::modpack::export::list_files(&instance)
  })
  .await
  .map_err(|error| crate::error::USTBLError(error.to_string()))??;
  super::changes::ignore_added_file(&target.root, &baseline, &release, &listed, &path)
    .await
    .map_err(ignore_error)?;
  plan_cache::clear_plan_cache(&target.root);
  Ok(())
}

/// The ignored spots and files of this instance, for the undo list.
#[tauri::command]
pub async fn list_modpack_ignores(
  app: AppHandle,
  instance_id: String,
) -> USTBLResult<Vec<super::ignores::IgnoredItem>> {
  let target =
    changes_target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  let baseline = load_baseline(&target).await?;
  let (release, _) = release::release_for(&target.root, &baseline);
  let root = target.root.clone();
  tokio::task::spawn_blocking(move || super::ignores::list_for_release(&root, &baseline, &release))
    .await
    .map_err(|e| crate::error::USTBLError(e.to_string()))
}

/// Take an ignore back: one spot (`range`) or everything recorded for the
/// file (`None`).
#[tauri::command]
pub async fn unignore_modpack_local_change(
  app: AppHandle,
  instance_id: String,
  path: String,
  range: Option<super::ignores::Region>,
) -> USTBLResult<()> {
  let target =
    changes_target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  let _guard = UpdateGuard::acquire(&target.root)?;
  let baseline = load_baseline(&target).await?;
  let root = target.root.clone();
  let undo_path = path.clone();
  tokio::task::spawn_blocking(move || super::ignores::undo(&root, &baseline, &undo_path, range))
    .await
    .map_err(|e| crate::error::USTBLError(e.to_string()))?
    .map_err(ignore_error)?;
  plan_cache::clear_plan_cache(&target.root);
  Ok(())
}

/// Reveal a managed file in the system file manager for external editing.
#[tauri::command]
pub fn reveal_modpack_conflict_file(
  app: AppHandle,
  instance_id: String,
  relative_path: String,
) -> USTBLResult<()> {
  let instance = current_instance(&app, &instance_id)?;
  let relative = super::remote::safe_relative_path(&relative_path)?;
  reveal_item_in_dir(instance.version_path.join(relative)).map_err(crate::error::USTBLError::from)
}

/// Fetch the new version and compare it with the instance. Changes nothing
/// except downloading the modpack archive into the update folder. The work
/// runs as a registered task so the dialog can cancel it; a new preview of
/// the same instance cancels the previous one.
#[tauri::command]
pub async fn prepare_modpack_update(
  app: AppHandle,
  instance_id: String,
  optional_choice: Option<Vec<String>>,
) -> USTBLResult<UpdatePlan> {
  // A new preview supersedes a previous one of this instance.
  cancel_prepare(&instance_id);
  let app_clone = app.clone();
  let id = instance_id.clone();
  let choice = normalized_choice(optional_choice);
  let spawned = tokio::spawn(async move { prepare_inner(&app_clone, &id, &choice).await });
  let abort_id = spawned.abort_handle().id();
  if let Ok(mut handles) = prepare_handles().lock() {
    handles.insert(instance_id.clone(), spawned.abort_handle());
  }
  let result = spawned.await;
  // Only remove the handle if it is still this task's: a newer preview may
  // have replaced it while this one was being cancelled or awaited.
  if let Ok(mut handles) = prepare_handles().lock() {
    if handles
      .get(&instance_id)
      .is_some_and(|held| held.id() == abort_id)
    {
      handles.remove(&instance_id);
    }
  }
  match result {
    Ok(result) => result,
    Err(join_error) => Err(if join_error.is_cancelled() {
      InstanceError::ModpackUpdatePrepareCancelled.into()
    } else {
      crate::error::USTBLError(join_error.to_string())
    }),
  }
}

/// Compare the newest version with the instance, hitting the cache when the
/// baseline and the local files are unchanged since the last plan.
async fn prepare_inner(
  app: &AppHandle,
  instance_id: &str,
  optional_choice: &[String],
) -> USTBLResult<UpdatePlan> {
  crate::instance::modpack_publish::commands::settle_adoption(app, instance_id).await?;
  let target = update_target(app, instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  // The preview this one replaces was cancelled by the caller and may not have
  // dropped its guard yet.
  let _guard = acquire_over_preview(&target.root, None, true).await?;
  if has_campus_install(&target.root) {
    return Err(InstanceError::ModpackInstallInterrupted.into());
  }
  prepare_target(app, instance_id, &target, optional_choice).await
}

/// The keys the player picked among the new optional files, sorted and
/// without repeats, so equal picks compare equal.
fn normalized_choice(choice: Option<Vec<String>>) -> Vec<String> {
  let mut choice = choice.unwrap_or_default();
  choice.sort();
  choice.dedup();
  choice
}

async fn prepare_target(
  app: &AppHandle,
  instance_id: &str,
  target: &Target,
  optional_choice: &[String],
) -> USTBLResult<UpdatePlan> {
  ensure_not_running(app, instance_id)?;
  let _reporter = AppEnv::preparing(app, target);
  let baseline = load_baseline(target).await?;
  if recover_checked(&target.root, || ensure_not_running(app, instance_id))? != Recovery::Nothing {
    // Recovery moved the files, so any cached plan describes another state.
    plan_cache::clear_plan_cache(&target.root);
  }
  let latest = match light_check(app, target).await? {
    LightCheck::Available {
      latest_version_id,
      latest_label,
    } => LatestVersion {
      version_id: latest_version_id,
      label: latest_label,
      // Only the id and label are carried over; the manifest is fetched
      // below, and the version the line answers with wins.
      payload: None,
    },
    LightCheck::UpToDate => return Err(InstanceError::ModpackUpdateStale.into()),
    LightCheck::LineGone => return Err(InstanceError::ModpackUpdateLineGone.into()),
    LightCheck::ProjectGone => return Err(InstanceError::ModpackUpdateLineGone.into()),
  };

  // Hit: version, install record and on-disk stat fingerprint all match.
  let from_version_id = target.origin.version_id.clone();
  let baseline_sha1 = plan_cache::baseline_sha1(&baseline);
  if let Some(cache) = plan_cache::load_plan_cache(&target.root) {
    if cache.to_version_id == latest.version_id
      && cache.from_version_id == from_version_id
      && cache.baseline_sha1 == baseline_sha1
      && cache.optional_choice == optional_choice
    {
      let root = target.root.clone();
      let paths = cache.paths.clone();
      let fingerprint =
        tokio::task::spawn_blocking(move || plan_cache::fingerprint_paths(&root, &paths))
          .await
          .map_err(|e| crate::error::USTBLError(e.to_string()))??;
      if fingerprint == cache.fingerprint {
        return Ok(cache.plan);
      }
    }
  }

  // Drop leftovers of an interrupted previous run before hashing anything.
  cleanup_preview_leftovers(&target.root);

  // The line answers the manifest; its version is authoritative for the plan
  // even when it is newer than what the check just saw.
  let latest = resolve_latest_for_plan(app, target).await?;
  let prepared = plan_prepared(app, target, &baseline, &latest, optional_choice).await?;
  // The fingerprint is taken over the same paths the plan covers.
  let paths = plan_cache::plan_paths(&baseline, &prepared.remote);
  let diff_sources = prepared.diff_sources.clone();
  let plan = plan_of(&target.origin, prepared);
  let fingerprint = {
    let root = target.root.clone();
    let paths = paths.clone();
    tokio::task::spawn_blocking(move || plan_cache::fingerprint_paths(&root, &paths))
      .await
      .map_err(|e| crate::error::USTBLError(e.to_string()))??
  };
  let cache = PlanCache::new(
    from_version_id,
    baseline_sha1,
    paths,
    fingerprint,
    optional_choice.to_vec(),
    plan.clone(),
    diff_sources,
  );
  if let Err(error) = plan_cache::write_plan_cache(&target.root, &cache) {
    log::warn!("cannot write modpack plan cache: {error:?}");
  }
  Ok(plan)
}

/// Run one comparison: hash the local files once, then reuse those hashes for
/// the conflict setup and the merge step.
async fn plan_prepared(
  app: &AppHandle,
  target: &Target,
  baseline: &ModpackBaseline,
  latest: &LatestVersion,
  optional_choice: &[String],
) -> USTBLResult<PlannedRun> {
  // A platform pack is previewed through byte ranges of its archive when it
  // can be; the archive itself is only downloaded when the update is confirmed.
  let range = super::preview_fetch::range_target(
    &target.origin,
    &target.root,
    latest,
    is_fresh(&target.origin),
  )
  .map(|(url, sha1)| super::file_diff::RangeArchive {
    platform: target.origin.platform,
    version_id: latest.version_id.clone(),
    url,
    sha1,
  });
  if let Some(run) = super::preview_fetch::plan_by_ranges(
    app,
    &target.origin,
    &target.root,
    &target.instance.name,
    baseline,
    latest,
    is_fresh(&target.origin),
    optional_choice,
  )
  .await
  {
    let new_optional = optional::resolve(
      &target.root,
      baseline,
      optional_choice,
      &run.remote.optional,
    )
    .new;
    let diff_sources = super::file_diff::collect_sources(&run.prepared.diff, &run.remote, range);
    return Ok(PlannedRun {
      diff_sources,
      new_optional,
      version_id: run.remote.version_id.clone(),
      label: run.remote.label.clone(),
      diff: run.prepared.diff,
      plan_hash: run.prepared.plan_hash,
      loader_change: run.loader_change,
      component_changes: component_changes(baseline, &run.remote),
      reinstall_required: false,
      restore_components: run.prepared.restore_components,
      remote: run.remote,
    });
  }
  let mut remote = resolve_remote(
    app,
    &target.origin,
    &target.root,
    &target.instance.name,
    latest,
  )
  .await?;
  let new_optional = optional::select(&mut remote, &target.root, baseline, optional_choice).new;
  if requires_reinstall(baseline, &remote, is_fresh(&target.origin)) {
    return Ok(PlannedRun {
      diff_sources: Default::default(),
      new_optional,
      version_id: remote.version_id.clone(),
      label: remote.label.clone(),
      diff: Default::default(),
      plan_hash: String::new(),
      loader_change: None,
      component_changes: component_changes(baseline, &remote),
      reinstall_required: true,
      restore_components: false,
      remote,
    });
  }
  let loader_change = compute_loader_change(&baseline.loader, &remote.loader);
  let compared = compare(&target.root, baseline, &remote).await?;
  if !compared.both_variants.is_empty() {
    log::info!(
      "modpack update plan refused: instance={} both variants on disk: {}",
      target.instance.id,
      compared.both_variants.join(", "),
    );
    return Err(InstanceError::ModpackUpdateBothVariants.into());
  }
  // Missing text bases are best effort; if any came back, the normalized
  // comparison and the merge blocks change, so compare once more.
  let compared = if recover_base_copies(app, target, baseline, &compared.diff.conflicts).await {
    let again = compare(&target.root, baseline, &remote).await?;
    if !again.both_variants.is_empty() {
      return Err(InstanceError::ModpackUpdateBothVariants.into());
    }
    again
  } else {
    compared
  };
  let remote_contents =
    materialize_text_candidates(app, target, &remote, &compared.diff.conflicts).await?;
  let prepared = finish(compared, &target.root, &remote, &remote_contents)?;
  let diff_sources = super::file_diff::collect_sources(&prepared.diff, &remote, None);
  Ok(PlannedRun {
    diff_sources,
    new_optional,
    version_id: remote.version_id.clone(),
    label: remote.label.clone(),
    diff: prepared.diff,
    plan_hash: prepared.plan_hash,
    loader_change,
    component_changes: component_changes(baseline, &remote),
    reinstall_required: false,
    restore_components: prepared.restore_components,
    remote,
  })
}

/// A full comparison run: the diff and everything applying the plan needs.
struct PlannedRun {
  version_id: String,
  label: String,
  diff: super::diff::Diff,
  plan_hash: String,
  loader_change: Option<LoaderChange>,
  component_changes: Vec<ComponentChange>,
  reinstall_required: bool,
  restore_components: bool,
  remote: super::remote::RemoteModpack,
  new_optional: Vec<OptionalFile>,
  diff_sources: super::file_diff::DiffSources,
}

/// Drop files an interrupted preview could have left behind.
fn cleanup_preview_leftovers(root: &Path) {
  let update = root.join(super::remote::UPDATE_DIR);
  if ensure_update_path(root, &update).is_err() {
    return;
  }
  let preview = update.join("remote-preview");
  if ensure_update_path(root, &preview).is_ok() {
    let _ = fs::remove_dir_all(preview);
  }
  if let Ok(entries) = fs::read_dir(&update) {
    for entry in entries.flatten() {
      if entry
        .file_name()
        .to_string_lossy()
        .starts_with("base-recovery-")
        && ensure_update_path(root, &entry.path()).is_ok()
      {
        let _ = fs::remove_dir_all(entry.path());
      }
    }
  }
}

/// Ask the line for the manifest of the newest version; the plan is computed
/// against whatever the line answers, not against the check's answer.
async fn resolve_latest_for_plan(app: &AppHandle, target: &Target) -> USTBLResult<LatestVersion> {
  newest_version(app, target)
    .await?
    .ok_or(InstanceError::ModpackUpdateStale.into())
}

/// The newest version of the instance's line, or the archive picked to update
/// a local import, which has no line.
async fn newest_version(app: &AppHandle, target: &Target) -> USTBLResult<Option<LatestVersion>> {
  if let Some(picked) = local_update::pending_target(&target.root, &target.origin) {
    return Ok(Some(picked.latest()));
  }
  latest_version(app, &target.origin).await
}

/// An instance created for a modpack that has not installed a version yet.
fn is_fresh(origin: &InstanceOrigin) -> bool {
  origin.version_id.is_empty()
}

fn fresh_identity_loader(
  origin: &InstanceOrigin,
  game_version: &str,
  loader_type: ModLoaderType,
) -> USTBLResult<Option<ModLoaderType>> {
  if game_version != origin.game_version {
    return Err(InstanceError::ModpackUpdateLineMismatch.into());
  }
  Ok(
    (loader_type != origin.loader_type || origin.loader_type == ModLoaderType::Unknown)
      .then_some(loader_type),
  )
}

/// A plan fast-forwards when nothing but the baseline moves. A `Retire`
/// change only rewrites the entry (the file itself stays), so it does not
/// count; everything else, a conflict or a loader change does.
pub(crate) fn fast_forward<'a>(
  mut changes: impl Iterator<Item = &'a super::diff::FileChange>,
  conflicts: usize,
  loader_change: bool,
) -> bool {
  !changes.any(|change| change.restored || change.kind != super::diff::ChangeKind::Retire)
    && conflicts == 0
    && !loader_change
}

/// The plan the dialog shows and the cache stores. A plan that needs a
/// reinstall is never a fast forward.
fn plan_of(origin: &InstanceOrigin, prepared: PlannedRun) -> UpdatePlan {
  UpdatePlan {
    from_version_id: origin.version_id.clone(),
    to_version_id: prepared.version_id.clone(),
    to_label: prepared.label.clone(),
    fast_forward: !prepared.reinstall_required
      && !prepared.restore_components
      && fast_forward(
        prepared
          .diff
          .changes
          .iter()
          .chain(&prepared.diff.auto_merged),
        prepared.diff.conflicts.len(),
        prepared.loader_change.is_some(),
      ),
    changes: prepared.diff.changes,
    conflicts: prepared.diff.conflicts,
    auto_merged: prepared.diff.auto_merged,
    loader_change: prepared.loader_change,
    component_changes: prepared.component_changes,
    reinstall_required: prepared.reinstall_required,
    restore_components: prepared.restore_components,
    plan_hash: prepared.plan_hash,
    new_optional: prepared.new_optional,
  }
}

/// Everything `install_campus_modpack` needs from one fetch of the version
/// detail: the plan it shows in the log, and the plan the apply runs. An
/// install answers every conflict with the remote side, so the plan the
/// dialog would show is never built; both are computed once, from the same
/// remote, and the apply below never asks the platform again.
struct InstallPlan {
  resolution: optional::Resolution,
  plan: UpdatePlan,
  prepared: Prepared,
  remote: RemoteModpack,
}

/// Compare the newest version against the fresh instance and compute the
/// apply's plan in one pass. The baseline is empty, so every shipped file is
/// an addition and every file in the way is answered with the remote side;
/// the conflict and merge steps of `plan_prepared` can never fire, which is
/// what makes one comparison enough. Locating the shipped files in the packs
/// starts the moment the manifest arrives and runs while the instance is
/// hashed; `apply` reuses what it located.
async fn plan_fresh_install(
  app: &AppHandle,
  target: &Target,
  reporter: &AppEnv,
) -> USTBLResult<InstallPlan> {
  debug_assert!(is_fresh(&target.origin));
  let details_started = Instant::now();
  let install_target = load_campus_install_record(&target.root)
    .and_then(|record| record.target)
    .filter(|_| {
      matches!(
        target.origin.platform,
        OriginPlatform::Modrinth | OriginPlatform::CurseForge | OriginPlatform::Local
      )
    });
  let latest = if let Some(install_target) = install_target {
    latest_from_install_target(install_target)
  } else {
    // The listing answers first, so a line that disappeared between the
    // install click and here says so before the version detail is fetched.
    match light_check(app, target).await? {
      LightCheck::Available { .. } => {}
      LightCheck::UpToDate => return Err(InstanceError::ModpackUpdateStale.into()),
      LightCheck::LineGone | LightCheck::ProjectGone => {
        return Err(InstanceError::ModpackUpdateLineGone.into());
      }
    }
    resolve_latest_for_plan(app, target).await?
  };
  log::info!(
    "modpack install version located: instance={} elapsed_ms={}",
    target.instance.id,
    details_started.elapsed().as_millis()
  );
  let baseline = ModpackBaseline::build(
    &target.origin,
    BaselineLoader {
      loader_type: target.instance.mod_loader.loader_type,
      version: target.instance.mod_loader.version.clone(),
    },
    Vec::new(),
  );
  let mut remote = resolve_remote(
    app,
    &target.origin,
    &target.root,
    &target.instance.name,
    &latest,
  )
  .await?;
  // What the player picked in the install dialog was stored with the install.
  let resolution = optional::select(&mut remote, &target.root, &baseline, &[]);
  log::info!(
    "modpack install details: instance={} version={} elapsed_ms={}",
    target.instance.id,
    remote.version_id,
    details_started.elapsed().as_millis()
  );
  if requires_reinstall(&baseline, &remote, true) {
    let plan = UpdatePlan {
      from_version_id: target.origin.version_id.clone(),
      to_version_id: remote.version_id.clone(),
      to_label: remote.label.clone(),
      changes: Vec::new(),
      conflicts: Vec::new(),
      auto_merged: Vec::new(),
      loader_change: None,
      component_changes: component_changes(&baseline, &remote),
      reinstall_required: true,
      restore_components: false,
      fast_forward: false,
      plan_hash: String::new(),
      new_optional: Vec::new(),
    };
    return Ok(InstallPlan {
      resolution,
      plan,
      prepared: Prepared {
        diff: Diff::default(),
        plan_hash: String::new(),
        merged_contents: BTreeMap::new(),
        conflict_sources: BTreeMap::new(),
        restored_locals: BTreeMap::new(),
        next_baseline: Vec::new(),
        variants: BTreeMap::new(),
        prune_dirs: BTreeMap::new(),
        ignores: super::ignores::Ignores::default(),
        ignores_on_disk: super::ignores::Ignores::default(),
        restore_components: false,
      },
      remote,
    });
  }
  // The manifest names every file the install writes; locating them can run
  // while the instance is hashed and compared. The fetch reuses what the
  // sessions located here. When the comparison wins, the wait for the locate
  // is the locating stage.
  let wanted = {
    let shipped: Vec<&super::remote::RemoteFile> = remote
      .files
      .iter()
      .chain(
        remote
          .component_pack
          .as_ref()
          .into_iter()
          .flat_map(|pack| pack.files.iter()),
      )
      .collect();
    pack_wanted(&shipped)
  };
  let locating = async move {
    for (session, wanted) in wanted {
      session.prepare(&wanted).await.map_err(wrap_locate)?;
    }
    Ok::<_, crate::error::USTBLError>(())
  };
  let planning = async {
    let started = Instant::now();
    let compared = compare(&target.root, &baseline, &remote).await?;
    if !compared.both_variants.is_empty() {
      log::info!(
        "modpack install refused: instance={} both variants on disk: {}",
        target.instance.id,
        compared.both_variants.join(", "),
      );
      return Err(InstanceError::ModpackUpdateBothVariants.into());
    }
    let prepared = finish(compared, &target.root, &remote, &BTreeMap::new())?;
    log::info!(
      "modpack install compare: instance={} elapsed_ms={}",
      target.instance.id,
      started.elapsed().as_millis()
    );
    reporter.progress(Stage::Locating);
    Ok::<_, crate::error::USTBLError>(prepared)
  };
  let (prepared, ()) = tokio::try_join!(planning, locating)?;
  let loader_change = compute_loader_change(&baseline.loader, &remote.loader);
  let plan = UpdatePlan {
    from_version_id: target.origin.version_id.clone(),
    to_version_id: remote.version_id.clone(),
    to_label: remote.label.clone(),
    fast_forward: !prepared.restore_components
      && fast_forward(
        prepared
          .diff
          .changes
          .iter()
          .chain(&prepared.diff.auto_merged),
        prepared.diff.conflicts.len(),
        loader_change.is_some(),
      ),
    changes: prepared.diff.changes.clone(),
    conflicts: prepared.diff.conflicts.clone(),
    auto_merged: prepared.diff.auto_merged.clone(),
    loader_change,
    component_changes: component_changes(&baseline, &remote),
    reinstall_required: false,
    restore_components: prepared.restore_components,
    plan_hash: prepared.plan_hash.clone(),
    new_optional: Vec::new(),
  };
  Ok(InstallPlan {
    resolution,
    plan,
    prepared,
    remote,
  })
}

/// Fetch the installed version's copy of conflicting text files whose cached
/// base is missing, so the conflict can be resolved block by block. Campus
/// packs only; best effort, a failure leaves whole-file choices. Returns
/// whether anything was actually recovered.
async fn recover_base_copies(
  app: &AppHandle,
  target: &Target,
  baseline: &ModpackBaseline,
  conflicts: &[Conflict],
) -> bool {
  use crate::instance::helpers::modpack::base_store;
  use crate::instance::models::misc::OriginPlatform;
  if target.origin.platform != OriginPlatform::Campus || is_fresh(&target.origin) {
    return false;
  }
  let wanted: Vec<_> = baseline
    .files
    .iter()
    .filter(|file| {
      text::is_text_path(&file.path, &[])
        && conflicts.iter().any(|c| c.path == file.path)
        && base_store::load(&target.root, &file.sha1)
          .ok()
          .flatten()
          .is_none()
    })
    .collect();
  if wanted.is_empty() {
    return false;
  }
  let attempt = async {
    let remote =
      super::sources::campus_base_remote(app, &target.origin, &target.root, &target.instance.name)
        .await?;
    let env = AppEnv {
      app: app.clone(),
      instance_id: target.instance.id.clone(),
      label: remote.label.clone(),
      loader: remote.loader.clone(),
      loader_install_pending: AtomicBool::new(false),
      started: Instant::now(),
      tasks: None,
    };
    let preview = target
      .root
      .join(super::remote::UPDATE_DIR)
      .join(format!("base-recovery-{}", uuid::Uuid::new_v4()));
    let files: Vec<_> = remote
      .files
      .iter()
      .filter(|f| {
        wanted
          .iter()
          .any(|b| b.path == f.path && b.sha1 == f.key.sha1)
      })
      .collect();
    let recovered = async {
      let mut recovered = false;
      ensure_update_path(&target.root, &preview)?;
      env.progress(Stage::Locating);
      prepare_packs(&files).await?;
      let contents = read_remote_files(&env, &preview, &files).await?;
      for (file, bytes) in files.into_iter().zip(contents) {
        if let Some(base) = wanted.iter().find(|b| b.path == file.path) {
          base_store::store(&target.root, base, &bytes)?;
          recovered = true;
        }
      }
      Ok::<_, crate::error::USTBLError>(recovered)
    }
    .await;
    if ensure_update_path(&target.root, &preview).is_ok() {
      let _ = tokio::fs::remove_dir_all(preview).await;
    }
    recovered
  }
  .await;
  match attempt {
    Ok(recovered) => recovered,
    Err(error) => {
      log::warn!("cannot recover modpack text baseline: {error:?}");
      false
    }
  }
}

/// A merge keeps the local line endings. When nothing of the local side is
/// left, write the published bytes instead: the file then matches the new
/// baseline and the local scan does not report it as changed.
fn remote_if_equivalent(path: &str, merged: Vec<u8>, remote: &[u8]) -> Vec<u8> {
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
  diff: &super::diff::Diff,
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
  prepared: &super::plan::Prepared,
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

async fn materialize_text_candidates(
  app: &AppHandle,
  target: &Target,
  remote: &super::remote::RemoteModpack,
  conflicts: &[Conflict],
) -> USTBLResult<BTreeMap<String, Vec<u8>>> {
  let wanted: BTreeMap<_, _> = conflicts
    .iter()
    .filter(|conflict| {
      conflict.kind == super::diff::ConflictKind::ModifiedLocallyChangedRemotely
        && text::is_text_path(&conflict.path, &[])
    })
    .map(|conflict| (conflict.path.as_str(), conflict))
    .collect();
  if wanted.is_empty() {
    return Ok(BTreeMap::new());
  }
  let env = AppEnv {
    app: app.clone(),
    instance_id: target.instance.id.clone(),
    label: remote.label.clone(),
    loader: remote.loader.clone(),
    loader_install_pending: AtomicBool::new(false),
    started: Instant::now(),
    tasks: None,
  };
  let preview = target
    .root
    .join(super::remote::UPDATE_DIR)
    .join("remote-preview");
  ensure_update_path(&target.root, &preview)?;
  let _ = tokio::fs::remove_dir_all(&preview).await;
  let mut result = BTreeMap::new();
  let candidates: Vec<_> = remote
    .files
    .iter()
    .filter(|file| wanted.contains_key(file.path.as_str()))
    .collect();
  env.progress(Stage::Locating);
  prepare_packs(&candidates).await?;
  // A file over the text limit never qualifies, so it is not fetched at all.
  let fetchable: Vec<_> = candidates
    .into_iter()
    .filter(|file| file.key.size <= text::MAX_TEXT_SIZE as u64)
    .collect();
  ensure_update_path(&target.root, &preview)?;
  let contents = read_remote_files(&env, &preview, &fetchable).await;
  if ensure_update_path(&target.root, &preview).is_ok() {
    let _ = tokio::fs::remove_dir_all(&preview).await;
  }
  for (file, bytes) in fetchable.into_iter().zip(contents?) {
    if text::is_text_path(&file.path, &bytes) {
      result.insert(file.path.clone(), bytes);
    }
  }
  Ok(result)
}

/// The line diff of one file of the plan the dialog shows, made when the
/// player opens it. The plan carries no contents; the new text is read again
/// from where the plan found it (the preview archive's byte ranges, one
/// download, or the campus packs), the local text from disk.
#[tauri::command]
pub async fn modpack_update_file_diff(
  app: AppHandle,
  instance_id: String,
  plan_hash: String,
  path: String,
) -> USTBLResult<ModpackFileDiff> {
  let target = update_target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  let cache = {
    let root = target.root.clone();
    tokio::task::spawn_blocking(move || file_diff::load_current(&root, &plan_hash))
      .await
      .map_err(|e| crate::error::USTBLError(e.to_string()))??
  };
  let unavailable = || {
    Ok(ModpackFileDiff::unavailable(
      FileDiffUnavailable::Unavailable,
    ))
  };
  // Only paths of the cached plan are read, so the path needs no further check.
  let (Some(side), Some(stored)) = (
    file_diff::side_of(&cache.plan, &path),
    cache.diff_sources.find(&path).cloned(),
  ) else {
    return unavailable();
  };
  let Some(local) = read_local_text(&target.root, &path).await else {
    return unavailable();
  };
  let remote = match fetch_diff_remote(&app, &target, &cache, stored).await {
    Ok(bytes) => bytes,
    Err(error) => {
      log::warn!("modpack file diff: cannot read the new {path}: {error:?}");
      return unavailable();
    }
  };
  Ok(match side {
    file_diff::Side::Update => file_diff::diff_bytes(&path, &local, &remote),
    file_diff::Side::Merged => {
      let baseline = load_baseline(&target).await?;
      let base = baseline
        .files
        .iter()
        .find(|file| file.path == path)
        .and_then(|file| {
          crate::instance::helpers::modpack::base_store::load(&target.root, &file.sha1)
            .ok()
            .flatten()
        });
      match base {
        Some(base) => file_diff::merged_diff(&path, &base, &local, &remote),
        None => return unavailable(),
      }
    }
  })
}

/// The local file's bytes, under its enabled or `.disabled` name.
async fn read_local_text(root: &Path, path: &str) -> Option<Vec<u8>> {
  let enabled = root.join(path);
  match tokio::fs::read(&enabled).await {
    Ok(bytes) => Some(bytes),
    Err(_) => tokio::fs::read(root.join(format!("{path}.disabled")))
      .await
      .ok(),
  }
}

/// The new version's bytes of one file the plan remembered a source for.
async fn fetch_diff_remote(
  app: &AppHandle,
  target: &Target,
  cache: &PlanCache,
  stored: super::remote::StoredRemoteFile,
) -> USTBLResult<Vec<u8>> {
  let max = text::MAX_TEXT_SIZE as u64;
  if let super::remote::StoredFileSource::Listed { entry, .. } = &stored.source {
    let range = cache
      .diff_sources
      .range
      .as_ref()
      .ok_or(InstanceError::ModpackUpdateStale)?;
    return super::preview_fetch::read_listed_entry(app, &target.root, range, entry, max).await;
  }
  let file = super::remote::RemoteFile::from_stored(stored, |version_id| {
    super::packs::PackSession::new(super::packs::AppTransport::new(app.clone()), version_id)
  });
  let baseline = load_baseline(target).await?;
  let env = AppEnv {
    app: app.clone(),
    instance_id: target.instance.id.clone(),
    label: cache.plan.to_label.clone(),
    loader: baseline.loader,
    loader_install_pending: AtomicBool::new(false),
    started: Instant::now(),
    tasks: None,
  };
  let scratch = target
    .root
    .join(super::remote::UPDATE_DIR)
    .join("file-diff")
    .join(uuid::Uuid::new_v4().to_string());
  let candidates = [&file];
  ensure_update_path(&target.root, &scratch)?;
  let result = match prepare_packs(&candidates).await {
    Ok(()) => read_remote_files(&env, &scratch, &candidates).await,
    Err(error) => Err(error),
  };
  if ensure_update_path(&target.root, &scratch).is_ok() {
    let _ = tokio::fs::remove_dir_all(&scratch).await;
  }
  result?
    .into_iter()
    .next()
    .ok_or_else(|| crate::error::USTBLError("no content".into()))
}
/// Apply the plan the player confirmed. `choices` answers conflicts by path;
/// anything unanswered takes the new version.
#[tauri::command]
pub async fn apply_modpack_update(
  app: AppHandle,
  instance_id: String,
  plan_hash: String,
  choices: BTreeMap<String, ConflictChoice>,
  optional_choice: Option<Vec<String>>,
) -> USTBLResult<UpdateStarted> {
  let optional_choice = normalized_choice(optional_choice);
  let target = update_target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  let guard = PlanGuard::acquire(&target.root)?;
  let control = InstallControlGuard::register_update(&instance_id);
  if has_campus_install(&target.root) {
    return Err(InstanceError::ModpackInstallInterrupted.into());
  }
  ensure_not_running(&app, &instance_id)?;
  let tasks =
    CampusInstallTasks::register_kind(&app, &instance_id, target.instance.shown_name(), true);
  let monitor = app.state::<Pin<Box<TaskMonitor>>>();
  monitor.register_modpack_update_group(
    &instance_id,
    &tasks.group,
    &tasks.all().into_iter().cloned().collect::<Vec<_>>(),
  );
  let group = tasks.group.clone();
  let anchor = tasks.applying.read().unwrap().desc.task_id;
  let app_for_job = app.clone();
  let group_for_job = group.clone();
  let (start, ready) = tokio::sync::oneshot::channel::<()>();
  let job = tauri::async_runtime::spawn(async move {
    let _guard = guard;
    if ready.await.is_err() {
      return;
    }
    let mut result = map_operation_timeout(
      &control.control,
      InstanceError::ModpackUpdateTaskFailed,
      run_modpack_update_task(apply_modpack_update_inner(
        app_for_job.clone(),
        instance_id.clone(),
        plan_hash.clone(),
        choices,
        optional_choice,
        tasks.clone(),
      ))
      .await,
    );
    if result.is_err() {
      log::warn!("modpack update failed: {:?}", result.as_ref().err());
      // An unwound worker may have left a journal. Recover it before releasing
      // the plan claim, just as the next opening of the dialog would do.
      if let Err(error) = recover_checked(&target.root, || {
        ensure_not_running(&app_for_job, &instance_id)
      }) {
        log::warn!("modpack update recovery failed: {error:?}");
        result = Err(error);
      }
      refresh_and_update_instances(&app_for_job, false).await;
    }
    plan_cache::clear_plan_cache(&target.root);
    tasks.finish(result.as_ref().err().map(|error| error.0.as_str()));
    app_for_job
      .state::<Pin<Box<TaskMonitor>>>()
      .finish_job_group(&group_for_job, anchor, result.is_ok());
    drop(_guard);
    let (outcome, error) = match result {
      Ok(outcome) => (Some(outcome), None),
      Err(error) => (None, Some(error.0)),
    };
    let _ = app_for_job.emit_to(
      "main",
      "modpack-update:finished",
      ModpackUpdateFinished {
        instance_id,
        instance_name: target.instance.shown_name().to_string(),
        group: group_for_job,
        plan_hash,
        outcome,
        error,
      },
    );
  });
  monitor.bind_job(anchor, job);
  let _ = start.send(());
  Ok(UpdateStarted { group })
}

async fn run_modpack_update_task(
  task: impl std::future::Future<Output = USTBLResult<UpdateOutcome>> + Send + 'static,
) -> USTBLResult<UpdateOutcome> {
  tokio::spawn(task).await.map_err(|error| {
    log::warn!("modpack update task terminated: {error:?}");
    crate::error::USTBLError::from(InstanceError::ModpackUpdateTaskFailed)
  })?
}

async fn apply_modpack_update_inner(
  app: AppHandle,
  instance_id: String,
  plan_hash: String,
  choices: BTreeMap<String, ConflictChoice>,
  optional_choice: Vec<String>,
  tasks: CampusInstallTasks,
) -> USTBLResult<UpdateOutcome> {
  // What the player answered, before anything is checked: a Stale answer
  // below must not take the record of the choices with it. Paths, hunk
  // indexes and sides only; never file contents.
  {
    let received: Vec<String> = choices
      .iter()
      .map(|(key, choice)| format!("{key}={choice:?}"))
      .collect();
    log::info!(
      "modpack update apply: instance={instance_id} plan_hash={plan_hash} choices=[{}]",
      received.join(","),
    );
  }
  crate::instance::modpack_publish::commands::settle_adoption(&app, &instance_id).await?;
  let target = update_target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  ensure_not_running(&app, &instance_id)?;
  let mut reporter = AppEnv::preparing(&app, &target);
  reporter.tasks = Some(tasks);
  reporter.progress(Stage::Preparing);
  let baseline = load_baseline(&target).await?;
  recover_checked(&target.root, || ensure_not_running(&app, &instance_id))?;
  let latest = until_install_cancelled(&instance_id, newest_version(&app, &target))
    .await?
    .ok_or(InstanceError::ModpackUpdateStale)?;
  let mut remote = until_install_cancelled(
    &instance_id,
    resolve_remote(
      &app,
      &target.origin,
      &target.root,
      &target.instance.name,
      &latest,
    ),
  )
  .await?;
  let resolution = optional::select(&mut remote, &target.root, &baseline, &optional_choice);
  let fresh = is_fresh(&target.origin);
  let action = component_action(&baseline, &remote, fresh);
  if action == ComponentAction::Reinstall {
    return Err(InstanceError::ModpackUpdateReinstallRequired.into());
  }
  // A fresh instance has no chain yet, and a version whose component pack
  // differs from the recorded one changes it: the engine rebuilds the profile
  // from the version's own pack instead of switching the loader.
  let restore_components = action == ComponentAction::Restore;
  let component_fingerprint = next_component_fingerprint(&baseline, &remote, action);
  let components = if restore_components {
    remote.components.clone()
  } else {
    baseline.component_refs()
  };
  let compared =
    until_install_cancelled(&instance_id, compare(&target.root, &baseline, &remote)).await?;
  if !compared.both_variants.is_empty() {
    log::info!(
      "modpack update apply refused: instance={instance_id} both variants on disk: {}",
      compared.both_variants.join(", "),
    );
    return Err(InstanceError::ModpackUpdateBothVariants.into());
  }
  let recovered_bases = until_install_cancelled(&instance_id, async {
    Ok::<_, crate::error::USTBLError>(
      recover_base_copies(&app, &target, &baseline, &compared.diff.conflicts).await,
    )
  })
  .await?;
  let compared = if recovered_bases {
    let again =
      until_install_cancelled(&instance_id, compare(&target.root, &baseline, &remote)).await?;
    if !again.both_variants.is_empty() {
      return Err(InstanceError::ModpackUpdateBothVariants.into());
    }
    again
  } else {
    compared
  };
  let remote_contents = until_install_cancelled(
    &instance_id,
    materialize_text_candidates(&app, &target, &remote, &compared.diff.conflicts),
  )
  .await?;
  // The new text bytes fetched for the merge; `apply` caches them so a file
  // that ends up differing from the new version (merged, or kept local) still
  // has a base to diff against. Text files only; `store` re-validates.
  let base_texts = remote_contents.clone();
  let prepared = finish(compared, &target.root, &remote, &remote_contents)?;
  if prepared.plan_hash != plan_hash {
    let confirmed = until_install_cancelled(&instance_id, async {
      Ok::<_, crate::error::USTBLError>(
        preview_was_confirmed(
          &app,
          &target,
          &baseline,
          &latest,
          &prepared,
          &plan_hash,
          fresh,
          &optional_choice,
        )
        .await,
      )
    })
    .await?;
    if !confirmed {
      // The cached plan the player looked at describes another state; drop it
      // so a retry re-plans instead of serving it again.
      plan_cache::clear_plan_cache(&target.root);
      log::info!(
        "modpack update apply stale: instance={instance_id} confirmed plan_hash={plan_hash} current plan_hash={}",
        prepared.plan_hash,
      );
      return Err(InstanceError::ModpackUpdateStale.into());
    }
  }

  let env = AppEnv {
    app: app.clone(),
    instance_id: instance_id.clone(),
    label: remote.label.clone(),
    loader: remote.loader.clone(),
    loader_install_pending: AtomicBool::new(false),
    started: reporter.started,
    tasks: reporter.tasks,
  };
  let version_id = remote.version_id.clone();
  let mut apply_choices = choices.clone();
  let merged_contents = selected_hunk_contents(&prepared, &mut apply_choices)?;
  // How every conflict was settled. Paths, hunk indexes and sides only.
  log::info!(
    "modpack update apply resolutions: instance={instance_id} plan_hash={plan_hash} resolutions=[{}]",
    describe_conflict_resolutions(&prepared.diff, &apply_choices).join(","),
  );
  let ignores = super::ignores::plan_update(&target.root, &prepared, &remote);
  let recommendation = super::memory::Recommendation::of(&remote);
  let remote_optional = remote.optional.clone();
  let result = apply(
    &env,
    UpdateRequest {
      root: target.root.clone(),
      instance_name: target.instance.name.clone(),
      operations: resolve(&prepared, &apply_choices),
      remote,
      origin: target.origin.clone(),
      previous_loader: baseline.loader.clone(),
      components,
      component_fingerprint,
      restore_components,
      merged_contents,
      base_texts,
      next_baseline: prepared.next_baseline.clone(),
      ignores,
      optional: Some(resolution.record(&remote_optional)),
      // The staging record carries the hash of the plan that is applied; for a
      // confirmed preview that is the full plan's, not the previewed one.
      plan_hash: prepared.plan_hash.clone(),
    },
  )
  .await;
  // The supervisor refreshes memory on every error, including preparation and
  // panic failures, and consumes the preview while it still holds PlanGuard.
  result?;
  local_update::clear_target(&target.root);
  recommendation.record(&target.root, &target.instance.name);
  Ok(UpdateOutcome {
    version_id,
    loader_install_pending: env.loader_install_pending.load(Ordering::SeqCst),
  })
}

/// Whether a plan hash that differs from the full plan's is the hash of a
/// preview of this very state: a preview names the files it did not read with
/// stand-in keys, so its hash can never equal the full plan's. Only a platform
/// archive already on disk can settle it.
async fn preview_was_confirmed(
  app: &AppHandle,
  target: &Target,
  baseline: &ModpackBaseline,
  latest: &LatestVersion,
  full: &super::plan::Prepared,
  confirmed: &str,
  fresh: bool,
  optional_choice: &[String],
) -> bool {
  if fresh {
    return false;
  }
  let Some(archive) = super::sources::downloaded_archive(&target.root, latest) else {
    return false;
  };
  let facts = async {
    let file = std::fs::File::open(&archive)?;
    let manifest = crate::instance::helpers::modpack::misc::parse_platform_manifest(&file)?;
    super::sources::archive_facts(app, &manifest, &target.root, &target.origin).await
  };
  let facts = match facts.await {
    Ok(facts) => facts,
    Err(error) => {
      log::info!("modpack update: archive facts unavailable for the preview check: {error:?}");
      return false;
    }
  };
  let full_loader_change = compute_loader_change(&baseline.loader, &facts.loader);
  super::preview::accepts(
    facts,
    latest,
    &archive,
    &target.root,
    &target.instance.name,
    baseline,
    fresh,
    optional_choice,
    confirmed,
    full,
    &full_loader_change,
  )
  .await
}

/// The modpack version the launcher already announced for this instance.
/// `None` when no version was announced yet or the record is unreadable.
#[tauri::command]
pub async fn get_modpack_update_notice(
  app: AppHandle,
  instance_id: String,
) -> USTBLResult<Option<String>> {
  let instance = current_instance(&app, &instance_id)?;
  let notice = read_update_notice(&instance.version_path);
  Ok(notice.map(|n| n.version_id))
}

/// Remember that the launcher announced `version_id` for this instance, so a
/// later startup check does not announce the same version again.
#[tauri::command]
pub async fn set_modpack_update_notice(
  app: AppHandle,
  instance_id: String,
  version_id: String,
) -> USTBLResult<()> {
  let instance = current_instance(&app, &instance_id)?;
  write_update_notice(&instance.version_path, &UpdateNotice { version_id })
}

/// Install the files of a campus modpack into the empty instance created for it.
///
/// Installing is the degenerate update: the baseline is empty, so everything the
/// version lists is an addition. Files the instance already holds (such as an
/// options file written at creation) are replaced by the modpack's own, because
/// a fresh install should reproduce the published content.
#[tauri::command]
pub async fn install_campus_modpack(
  app: AppHandle,
  instance_id: String,
) -> USTBLResult<CampusInstallStarted> {
  start_campus_modpack_install(app, instance_id, false).await
}

async fn start_campus_modpack_install(
  app: AppHandle,
  instance_id: String,
  retry_client: bool,
) -> USTBLResult<CampusInstallStarted> {
  let instance = current_instance(&app, &instance_id)?;
  let guard = PlanGuard::acquire(&instance.version_path)?;
  let control = InstallControlGuard::register(&instance_id);
  let read_record = read_campus_install_record(&instance.version_path);
  let unreadable = matches!(read_record, JsonRead::Corrupt(_) | JsonRead::Unreadable(_));
  let old_record = match read_record {
    JsonRead::Value(record) => Some(record),
    JsonRead::Missing | JsonRead::Corrupt(_) | JsonRead::Unreadable(_) => None,
  };
  if instance.origin.as_ref().is_none_or(|origin| {
    if unreadable {
      // A fresh install can be rebuilt from origin even when its record cannot
      // be parsed. Non-fresh instances must not turn this into a false update.
      !is_fresh(origin)
    } else {
      !is_campus_install(origin, old_record.as_ref()) || (old_record.is_none() && !is_fresh(origin))
    }
  }) {
    return Err(InstanceError::ModpackUpdateUnsupported.into());
  }
  let label = old_record
    .as_ref()
    .map(|record| record.label.clone())
    .unwrap_or_else(|| instance.shown_name().to_string());
  let tasks = CampusInstallTasks::register(&app, &instance_id, &label);
  save_campus_install_record(
    &instance.version_path,
    &CampusInstallRecord {
      instance_id: instance_id.clone(),
      instance_name: instance.name.clone(),
      label: label.clone(),
      phase: "installing".into(),
      error: None,
      group: Some(tasks.group.clone()),
      progress: old_record.as_ref().and_then(|record| record.progress),
      client_group: old_record
        .as_ref()
        .and_then(|record| record.client_group.clone()),
      target: old_record.as_ref().and_then(|record| record.target.clone()),
    },
  )?;
  remove_campus_install_groups(
    &app,
    &instance_id,
    old_record
      .as_ref()
      .and_then(|record| record.group.as_deref()),
  );
  app.state::<Pin<Box<TaskMonitor>>>().register_job_group(
    &tasks.group,
    &tasks.all().into_iter().cloned().collect::<Vec<_>>(),
  );
  let task_handles = tasks.clone();
  let group = tasks.group.clone();
  let anchor = tasks.applying.read().unwrap().desc.task_id;
  let app_for_job = app.clone();
  let root_for_job = instance.version_path.clone();
  let instance_for_job = instance_id.clone();
  let instance_for_error = instance_for_job.clone();
  let group_for_job = group.clone();
  let (start, ready) = tokio::sync::oneshot::channel::<()>();
  let job = tauri::async_runtime::spawn(async move {
    let _guard = guard;
    if ready.await.is_err() {
      return;
    }
    // Keep the plan guard in the supervisor: unwinding the inner task must
    // still persist the failure and publish the card's final result.
    let result = map_operation_timeout(
      &control.control,
      InstanceError::ModpackInstallTaskFailed,
      run_campus_install_task(install_campus_modpack_inner(
        app_for_job.clone(),
        instance_for_job,
        tasks,
        retry_client,
      ))
      .await,
    );
    if result.is_err() && control.control.user_cancel_requested() {
      // The player abandoned the install: no failure record and no result
      // event. The discard command removes the groups and the instance. The
      // card is closed here so it cannot stay running if that fails.
      log::info!("campus install cancelled: instance={instance_for_error}");
      task_handles.fail(&InstanceError::ModpackInstallInterrupted.to_string());
      app_for_job
        .state::<Pin<Box<TaskMonitor>>>()
        .finish_job_group(&group_for_job, anchor, false);
      drop(control);
      drop(_guard);
      return;
    }
    if let Err(error) = &result {
      log::warn!("campus install failed: {error:?}");
      task_handles.fail(&error.0);
      if let Err(save_error) = fail_campus_install_record(&root_for_job, &error.0) {
        log::warn!("cannot save campus install failure: {save_error:?}");
      }
      app_for_job
        .state::<Pin<Box<TaskMonitor>>>()
        .finish_job_group(&group_for_job, anchor, false);
    } else {
      for handle in task_handles.all() {
        CampusInstallTasks::complete(handle);
      }
      remove_campus_install_record(&root_for_job);
      app_for_job
        .state::<Pin<Box<TaskMonitor>>>()
        .finish_job_group(&group_for_job, anchor, true);
    }
    drop(control);
    drop(_guard);
    let _ = app_for_job.emit_to(
      "main",
      "modpack-install:finished",
      CampusInstallFinished {
        instance_id: instance_for_error,
        group: group_for_job,
        error: result.err().map(|error| error.0),
      },
    );
  });
  app.state::<Pin<Box<TaskMonitor>>>().bind_job(anchor, job);
  let _ = start.send(());
  Ok(CampusInstallStarted { group })
}

async fn run_campus_install_task(
  task: impl std::future::Future<Output = USTBLResult<UpdateOutcome>> + Send + 'static,
) -> USTBLResult<UpdateOutcome> {
  tokio::spawn(task).await.map_err(|error| {
    log::warn!("campus install task terminated: {error:?}");
    crate::error::USTBLError::from(InstanceError::ModpackInstallTaskFailed)
  })?
}

/// History and cancelled groups may no longer be in the monitor's group queue.
/// Select from all descriptors, matching the jar path to isolate game directories.
fn campus_client_tasks(
  descriptors: Vec<PDesc<PTaskParam>>,
  instance: &Instance,
  linked_group: Option<&str>,
) -> Vec<PDesc<PTaskParam>> {
  let jar = instance.version_path.join(format!("{}.jar", instance.name));
  let client_name = format!("game-client?{}", instance.name);
  let group = descriptors
    .iter()
    .filter_map(|task| {
      let group = task.task_group.as_deref()?;
      let raw = group.rsplit_once('@').map_or(group, |(raw, _)| raw);
      let matches_jar = matches!(&task.payload, crate::tasks::PTaskParam::Download(param)
        if param.dest == jar);
      (linked_group == Some(group)
        || (raw.trim_start_matches("retry-") == client_name && matches_jar))
        .then_some(group)
    })
    .max_by_key(|group| {
      group
        .rsplit_once('@')
        .and_then(|(_, time)| time.parse::<i64>().ok())
        .unwrap_or(0)
    })
    .map(str::to_owned);
  descriptors
    .into_iter()
    .filter(|task| group.is_some() && task.task_group == group)
    .collect()
}

/// How the game client download of a first install stands.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ClientState {
  Pending,
  Ready,
  Failed(String),
}

/// Shared by the task that follows the game client download and the install
/// that must not write into the instance before the client is in place.
struct ClientGate {
  state: Mutex<ClientState>,
  changed: tokio::sync::Notify,
  stop: AtomicBool,
}

impl ClientGate {
  fn new() -> Arc<Self> {
    Arc::new(Self {
      state: Mutex::new(ClientState::Pending),
      changed: tokio::sync::Notify::new(),
      stop: AtomicBool::new(false),
    })
  }

  fn set(&self, state: ClientState) {
    if let Ok(mut current) = self.state.lock() {
      *current = state;
    }
    self.changed.notify_waiters();
  }

  fn state(&self) -> ClientState {
    self
      .state
      .lock()
      .map_or(ClientState::Pending, |state| state.clone())
  }

  fn failure(&self) -> Option<crate::error::USTBLError> {
    match self.state() {
      ClientState::Failed(error) => Some(crate::error::USTBLError(error)),
      _ => None,
    }
  }

  /// Resolves with `Ready` or `Failed`, whichever the client download ends in.
  async fn settled(&self) -> ClientState {
    loop {
      let changed = self.changed.notified();
      let state = self.state();
      if state != ClientState::Pending {
        return state;
      }
      changed.await;
    }
  }

  /// Resolves once the client download has failed; never when it succeeds.
  async fn failed(&self) {
    loop {
      let changed = self.changed.notified();
      if matches!(self.state(), ClientState::Failed(_)) {
        return;
      }
      changed.await;
    }
  }
}

/// Follows the client download in a task of its own while the install plans
/// and stages its files. Stopping waits for the task, so it cannot touch the
/// install record after the install has written its final result.
struct ClientFollower {
  gate: Arc<ClientGate>,
  task: Option<tokio::task::JoinHandle<()>>,
}

impl ClientFollower {
  fn start(app: &AppHandle, instance: &Instance, instance_id: &str, retry_client: bool) -> Self {
    let gate = ClientGate::new();
    let (app, instance, follow_gate) = (app.clone(), instance.clone(), gate.clone());
    let instance_id = instance_id.to_string();
    let task = tokio::spawn(async move {
      let inner_gate = follow_gate.clone();
      let outcome = tokio::spawn(async move {
        wait_for_client(&app, &instance, &instance_id, retry_client, &inner_gate).await
      })
      .await;
      follow_gate.set(match outcome {
        Ok(Ok(())) => ClientState::Ready,
        Ok(Err(error)) => ClientState::Failed(error.0),
        Err(error) => {
          log::warn!("campus client follower terminated: {error:?}");
          ClientState::Failed(InstanceError::ModpackInstallTaskFailed.to_string())
        }
      });
    });
    Self {
      gate,
      task: Some(task),
    }
  }

  async fn stop(mut self) {
    self.gate.stop.store(true, Ordering::SeqCst);
    if let Some(task) = self.task.take() {
      let _ = task.await;
    }
  }
}

impl Drop for ClientFollower {
  fn drop(&mut self) {
    self.gate.stop.store(true, Ordering::SeqCst);
  }
}

/// The env of a first install. The game client downloads next to it, so the
/// run may fetch and stage everything first; it waits for the client right
/// before it writes into the instance, and stops early when the client fails.
struct FirstInstallEnv {
  env: AppEnv,
  client: Arc<ClientGate>,
  /// Loader type to record on the instance once its client is in place.
  identity_loader: Option<ModLoaderType>,
}

#[async_trait]
impl UpdateEnv for FirstInstallEnv {
  fn ensure_not_running(&self) -> USTBLResult<()> {
    self.env.ensure_not_running()
  }

  fn download_concurrency(&self) -> usize {
    self.env.download_concurrency()
  }

  async fn fetch(&self, param: DownloadParam) -> USTBLResult<()> {
    self.env.fetch(param).await
  }

  async fn switch_loader(&self, loader: &BaselineLoader) -> USTBLResult<()> {
    self.env.switch_loader(loader).await
  }

  async fn restore_components(&self, pack: &ComponentPack, staged: &Path) -> USTBLResult<()> {
    self.env.restore_components(pack, staged).await
  }

  async fn commit_origin(&self, version_id: &str) -> USTBLResult<()> {
    self.env.commit_origin(version_id).await
  }

  fn report(&self, progress: Progress) {
    self.env.report(progress)
  }

  fn cancel_requested(&self) -> bool {
    self.env.cancel_requested() || matches!(self.client.state(), ClientState::Failed(_))
  }

  async fn cancelled(&self) {
    tokio::select! {
      () = self.env.cancelled() => {}
      () = self.client.failed() => {}
    }
  }

  async fn before_commit(&self) -> USTBLResult<()> {
    let waiting = Instant::now();
    if self.client.state() == ClientState::Pending {
      self.env.progress(Stage::WaitingClient);
    }
    let state = tokio::select! {
      biased;
      state = self.client.settled() => state,
      () = self.env.cancelled() => return Err(InstanceError::ModpackInstallInterrupted.into()),
    };
    if let ClientState::Failed(error) = state {
      return Err(crate::error::USTBLError(error));
    }
    log::info!(
      "modpack install client ready: instance={} waited_ms={} elapsed_ms={}",
      self.env.instance_id,
      waiting.elapsed().as_millis(),
      self.env.started.elapsed().as_millis()
    );
    // The client is in place: record the resolved loader, then let the app see
    // the instance (and start its loader libraries) before anything is written.
    if let Some(loader_type) = self.identity_loader {
      store_instance(&self.env.app, &self.env.instance_id, |instance| {
        if let Some(origin) = instance.origin.as_mut() {
          origin.loader_type = loader_type;
        }
      })
      .await?;
    }
    refresh_and_update_instances(&self.env.app, false).await;
    ensure_not_running(&self.env.app, &self.env.instance_id)
  }

  fn begin_commit(&self) -> USTBLResult<()> {
    self.env.begin_commit()
  }
}

/// Follow the client download of a first install until its jar is in place.
async fn wait_for_client(
  app: &AppHandle,
  instance: &Instance,
  instance_id: &str,
  mut retry_client: bool,
  gate: &ClientGate,
) -> USTBLResult<()> {
  let mut client_group =
    load_campus_install_record(&instance.version_path).and_then(|record| record.client_group);
  let mut client_requeued = false;
  // Pending installs may be resumed while their client download is still
  // active (including restored download tasks after a launcher restart).
  loop {
    ensure_install_not_cancelled(instance_id)?;
    if gate.stop.load(Ordering::SeqCst) {
      return Err(InstanceError::ModpackInstallInterrupted.into());
    }
    let descriptors = campus_client_tasks(
      app.state::<Pin<Box<TaskMonitor>>>().task_descriptors(),
      instance,
      client_group.as_deref(),
    );
    if descriptors.is_empty() && !client_requeued {
      client_requeued = true;
      if let Some(group) = resume_campus_client(app, instance).await? {
        client_group = Some(group);
        if let Some(mut record) = load_campus_install_record(&instance.version_path) {
          record.client_group = client_group.clone();
          save_campus_install_record(&instance.version_path, &record)?;
        }
        continue;
      }
    }
    if let Some(client) = descriptors.first() {
      if client_group != client.task_group {
        client_group = client.task_group.clone();
        if let Some(mut record) = load_campus_install_record(&instance.version_path) {
          record.client_group = client_group.clone();
          save_campus_install_record(&instance.version_path, &record)?;
        }
      }
      if descriptors.iter().any(|task| {
        task.status == crate::tasks::streams::desc::PStatus::Failed || task.status.is_cancelled()
      }) {
        if retry_client {
          if descriptors.iter().any(|task| {
            task.status.is_in_progress() || task.status.is_waiting() || task.status.is_stopped()
          }) {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            continue;
          }
          retry_client = false;
          let params = descriptors
            .into_iter()
            .filter(|task| !task.status.is_completed())
            .map(|task| task.payload)
            .collect::<Vec<_>>();
          if !params.is_empty() {
            let retried = crate::tasks::commands::schedule_progressive_task_group(
              app.clone(),
              format!("retry-game-client?{}", instance.name),
              params,
              true,
            )
            .await?;
            client_group = Some(retried.task_group);
            if let Some(mut record) = load_campus_install_record(&instance.version_path) {
              record.client_group = client_group.clone();
              save_campus_install_record(&instance.version_path, &record)?;
            }
            continue;
          }
        }
        return Err(InstanceError::ModpackInstallInterrupted.into());
      }
      if descriptors.iter().any(|task| !task.status.is_completed()) {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        continue;
      }
    }
    if !instance
      .version_path
      .join(format!("{}.jar", instance.name))
      .is_file()
    {
      return Err(InstanceError::ModpackInstallInterrupted.into());
    }
    return Ok(());
  }
}

async fn install_campus_modpack_inner(
  app: AppHandle,
  instance_id: String,
  tasks: CampusInstallTasks,
  retry_client: bool,
) -> USTBLResult<UpdateOutcome> {
  let started = Instant::now();
  log::info!("modpack install start: instance={instance_id}");
  let instance = current_instance(&app, &instance_id)?;
  if recover_checked(&instance.version_path, || {
    ensure_not_running(&app, &instance_id)
  })?
    != Recovery::Nothing
  {
    plan_cache::clear_plan_cache(&instance.version_path);
  }
  // The game client downloads in its own task group. Planning and staging the
  // modpack's files do not need it; only writing into the instance does.
  let target = target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  ensure_not_running(&app, &instance_id)?;
  let reporter = AppEnv {
    app: app.clone(),
    instance_id: instance_id.clone(),
    label: String::new(),
    loader: BaselineLoader {
      loader_type: target.instance.mod_loader.loader_type,
      version: target.instance.mod_loader.version.clone(),
    }
    .canonical(),
    loader_install_pending: AtomicBool::new(false),
    started,
    tasks: Some(tasks),
  };
  reporter.progress(Stage::Preparing);
  let install_record = load_campus_install_record(&target.root);
  if !is_campus_install(&target.origin, install_record.as_ref()) {
    return Err(InstanceError::ModpackUpdateUnsupported.into());
  }
  if !is_fresh(&target.origin) {
    // Recovery kept a committed transaction; only the final task result was
    // interrupted. Do not apply a second time or report a spurious stale plan.
    return Ok(UpdateOutcome {
      version_id: target.origin.version_id,
      loader_install_pending: target.instance.mod_loader.status != ModLoaderStatus::Installed,
    });
  }
  let follower = ClientFollower::start(&app, &instance, &instance_id, retry_client);
  let result = install_beside_client(
    app,
    instance_id,
    target,
    reporter,
    follower.gate.clone(),
    started,
  )
  .await;
  follower.stop().await;
  result
}

async fn install_beside_client(
  app: AppHandle,
  instance_id: String,
  target: Target,
  reporter: AppEnv,
  client: Arc<ClientGate>,
  started: Instant,
) -> USTBLResult<UpdateOutcome> {
  let planning_started = Instant::now();
  let InstallPlan {
    resolution,
    plan,
    prepared,
    remote,
  } = until_install_cancelled(&instance_id, plan_fresh_install(&app, &target, &reporter)).await?;
  ensure_install_not_cancelled(&instance_id)?;
  let identity_loader = fresh_identity_loader(
    &target.origin,
    &remote.game_version,
    remote.loader.loader_type,
  )?;
  if plan.reinstall_required {
    return Err(InstanceError::ModpackUpdateReinstallRequired.into());
  }
  log::info!(
    "modpack install planned: instance={instance_id} version={} changes={} conflicts={} plan_hash={} {:?} elapsed",
    plan.to_version_id,
    plan.changes.len(),
    plan.conflicts.len(),
    plan.plan_hash,
    planning_started.elapsed(),
  );
  let choices: BTreeMap<String, ConflictChoice> = plan
    .conflicts
    .iter()
    .map(|conflict| (conflict.path.clone(), ConflictChoice::TakeRemote))
    .collect();
  let env = FirstInstallEnv {
    env: AppEnv {
      app: app.clone(),
      instance_id: instance_id.clone(),
      label: remote.label.clone(),
      loader: remote.loader.clone(),
      loader_install_pending: AtomicBool::new(false),
      started,
      tasks: reporter.tasks,
    },
    client,
    identity_loader,
  };
  let version_id = remote.version_id.clone();
  let mut apply_choices = choices.clone();
  let merged_contents = selected_hunk_contents(&prepared, &mut apply_choices)?;
  log::info!(
    "modpack install resolutions: instance={instance_id} plan_hash={} resolutions=[{}]",
    plan.plan_hash,
    describe_conflict_resolutions(&prepared.diff, &apply_choices).join(","),
  );
  let restore_components = remote.component_pack.is_some();
  let components = if restore_components {
    remote.components.clone()
  } else {
    None
  };
  let component_fingerprint = remote
    .component_pack
    .as_ref()
    .map(|pack| pack.fingerprint());
  let ignores = super::ignores::plan_update(&target.root, &prepared, &remote);
  let result = apply(
    &env,
    UpdateRequest {
      root: target.root.clone(),
      instance_name: target.instance.name.clone(),
      operations: resolve(&prepared, &apply_choices),
      remote: remote.clone(),
      origin: target.origin.clone(),
      previous_loader: BaselineLoader {
        loader_type: target.instance.mod_loader.loader_type,
        version: target.instance.mod_loader.version.clone(),
      }
      .canonical(),
      components,
      component_fingerprint,
      restore_components,
      merged_contents,
      base_texts: BTreeMap::new(),
      next_baseline: prepared.next_baseline.clone(),
      ignores,
      optional: Some(resolution.record(&remote.optional)),
      plan_hash: plan.plan_hash.clone(),
    },
  )
  .await;
  // A run that stopped because the client download failed reports that error.
  let result = match (result, env.client.failure()) {
    (Err(error), Some(client_error))
      if error.0 == InstanceError::ModpackInstallInterrupted.to_string() =>
    {
      Err(client_error)
    }
    (result, _) => result,
  };
  if result.is_err() {
    // A rolled back update restored the files on disk; drop stale memory.
    refresh_and_update_instances(&app, false).await;
  }
  plan_cache::clear_plan_cache(&target.root);
  result?;
  super::memory::Recommendation::of(&remote).record(&target.root, &target.instance.name);
  remove_campus_install_record(&target.root);
  Ok(UpdateOutcome {
    version_id,
    loader_install_pending: env.env.loader_install_pending.load(Ordering::SeqCst),
  })
}

async fn resume_campus_client(app: &AppHandle, instance: &Instance) -> USTBLResult<Option<String>> {
  let json_path = instance
    .version_path
    .join(format!("{}.json", instance.name));
  let client: McClientInfo = crate::storage::load_json_async(&json_path).await?;
  let priority = {
    let config = app.state::<Mutex<crate::launcher_config::models::LauncherConfig>>();
    let snapshot = config.lock()?.clone();
    get_source_priority_list(&snapshot)
  };
  let dirs = get_instance_subdir_paths(
    app,
    instance,
    &[
      &crate::instance::models::misc::InstanceSubdirType::Libraries,
      &crate::instance::models::misc::InstanceSubdirType::Assets,
    ],
  )
  .ok_or(InstanceError::InvalidSourcePath)?;
  let [libraries, assets] = dirs.as_slice() else {
    return Err(InstanceError::InvalidSourcePath.into());
  };
  let mut params = get_invalid_library_files(&priority, libraries, &client, true).await?;
  params.extend(get_invalid_assets(app, &client, &priority, assets, true).await?);
  let jar = instance.version_path.join(format!("{}.jar", instance.name));
  let Some(download) = client.downloads.get("client") else {
    return Err(InstanceError::ClientJsonParseError.into());
  };
  let jar_valid = jar.is_file()
    && (download.sha1.is_empty() || validate_sha1(jar.clone(), download.sha1.clone()).is_ok());
  if !jar_valid {
    let sources = download_source_candidates(
      &url::Url::parse(&download.url)?,
      &[ResourceType::Launcher],
      &priority,
    )?;
    let mut sources = sources.into_iter();
    let src = sources.next().ok_or(InstanceError::ClientJsonParseError)?;
    params.push(PTaskParam::Download(DownloadParam {
      src,
      dest: jar,
      filename: None,
      sha1: (!download.sha1.is_empty()).then(|| download.sha1.clone()),
      custom_headers: None,
      transfer_options: DownloadTransferOptions::resumable(sources.collect(), 10),
    }));
  }
  if params.is_empty() {
    return Ok(None);
  }
  let group = crate::tasks::commands::schedule_progressive_task_group(
    app.clone(),
    format!("retry-game-client?{}", instance.name),
    params,
    true,
  )
  .await?;
  Ok(Some(group.task_group))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalUpdateStaged {
  /// The picked file is the version already installed: nothing was staged.
  pub unchanged: bool,
}

/// Pick an archive from disk to update a local import with. The archive must
/// be in the same format and for the same Minecraft version as the import.
/// Once it is staged the update dialog takes over, like for any other update.
/// `label` names the version; a blank one falls back to the file name.
#[tauri::command]
pub async fn stage_local_modpack_update(
  app: AppHandle,
  instance_id: String,
  path: String,
  label: String,
) -> USTBLResult<LocalUpdateStaged> {
  let instance = current_instance(&app, &instance_id)?;
  let root = instance.version_path.clone();
  let origin = instance
    .origin
    .clone()
    .filter(|origin| is_settled_local(origin, has_campus_install(&root)))
    .ok_or(InstanceError::ModpackUpdateUnsupported)?;
  ensure_not_running(&app, &instance_id)?;
  // A preview of an earlier pick is cancelled, not reported as busy.
  let _guard = acquire_over_preview(&root, Some(&instance_id), false).await?;

  let source = PathBuf::from(&path);
  let (sha1, _) = tokio::task::spawn_blocking({
    let source = source.clone();
    move || hash_file(&source)
  })
  .await
  .map_err(|e| crate::error::USTBLError(e.to_string()))??;
  if sha1 == origin.version_id {
    return Ok(LocalUpdateStaged { unchanged: true });
  }

  let facts = super::sources::local_pack_facts(&source).await?;
  // Only the baseline of an import from before the format was recorded is
  // needed, to tell a component chain from a platform pack.
  let has_components = match origin.pack_format {
    Some(_) => false,
    None => ModpackBaseline::load(&root)
      .await
      .is_ok_and(|baseline| baseline.component_refs().is_some()),
  };
  local_update::check_compatible(
    origin.pack_format,
    has_components,
    &origin,
    facts.format,
    &facts.game_version,
  )?;

  let previous = local_update::load_target(&root);
  tokio::task::spawn_blocking({
    let (root, sha1) = (root.clone(), sha1.clone());
    move || local_update::stage_archive(&source, &root, &sha1)
  })
  .await
  .map_err(|e| crate::error::USTBLError(e.to_string()))??;
  // Replacing an earlier pick: its archive is not needed any more.
  if let Some(previous) = previous.filter(|previous| previous.sha1 != sha1) {
    let previous_archive = super::sources::archive_path(&root, &previous.sha1);
    if ensure_update_path(&root, &previous_archive).is_ok() {
      let _ = fs::remove_file(previous_archive);
    }
  }
  let label = Some(label.trim().to_string())
    .filter(|label| !label.is_empty())
    .or_else(|| {
      Path::new(&path)
        .file_stem()
        .map(|name| name.to_string_lossy().into_owned())
    })
    .unwrap_or_else(|| sha1.clone());
  local_update::save_target(&root, &local_update::LocalTarget { sha1, label })?;
  plan_cache::clear_plan_cache(&root);
  Ok(LocalUpdateStaged { unchanged: false })
}

/// Drop the archive picked to update a local import, when the player leaves
/// the update dialog without applying it. Does nothing while an update runs.
#[tauri::command]
pub async fn discard_local_modpack_update(app: AppHandle, instance_id: String) -> USTBLResult<()> {
  let instance = current_instance(&app, &instance_id)?;
  let root = instance.version_path;
  if local_update::load_target(&root).is_none() {
    return Ok(());
  }
  let Ok(_guard) = acquire_over_preview(&root, Some(&instance_id), false).await else {
    return Ok(());
  };
  local_update::discard_target(&root);
  plan_cache::clear_plan_cache(&root);
  Ok(())
}

/// Undo or finish an update that was interrupted. Returns whether anything
/// had to be done.
#[tauri::command]
pub async fn recover_modpack_update(app: AppHandle, instance_id: String) -> USTBLResult<bool> {
  let instance = current_instance(&app, &instance_id)?;
  let root = instance.version_path.clone();
  // A preview left running by a closed dialog is cancelled, not reported as
  // busy: the dialog is about to start a new one.
  let guard = acquire_over_preview(&root, Some(&instance_id), false).await?;
  let check_app = app.clone();
  let outcome = tokio::task::spawn_blocking({
    let root = root.clone();
    move || {
      let _guard = guard;
      recover_checked(&root, || ensure_not_running(&check_app, &instance_id))
    }
  })
  .await
  .map_err(|e| crate::error::USTBLError(e.to_string()))??;
  if outcome == Recovery::RolledBack {
    refresh_and_update_instances(&app, false).await;
  }
  if outcome != Recovery::Nothing {
    plan_cache::clear_plan_cache(&root);
  }
  Ok(outcome != Recovery::Nothing)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::instance::models::misc::InstanceError;

  #[derive(Clone, Default)]
  struct StageSink(Arc<Mutex<Vec<String>>>);

  fn platform_origin(loader_type: ModLoaderType) -> InstanceOrigin {
    InstanceOrigin {
      platform: OriginPlatform::Modrinth,
      project_id: "project".into(),
      version_id: String::new(),
      game_version: "1.21.1".into(),
      loader_type,
      follow: true,
      pack_format: None,
    }
  }

  #[test]
  fn install_record_supports_old_json_and_serializes_a_target() {
    let old: CampusInstallRecord = serde_json::from_value(serde_json::json!({
      "instanceId": "games:pack",
      "instanceName": "pack",
      "label": "Pack",
      "phase": "waitingClient",
      "error": null
    }))
    .unwrap();
    assert!(old.target.is_none());

    let target = InstallTarget {
      version_id: "v1".into(),
      label: "1.0".into(),
      url: "https://example.test/pack.mrpack".into(),
      sha1: "abc".into(),
    };
    let record = CampusInstallRecord {
      target: Some(target.clone()),
      ..old
    };
    assert_eq!(
      serde_json::to_value(record).unwrap()["target"]["versionId"],
      "v1"
    );
  }

  #[test]
  fn install_support_predicate_covers_campus_and_fixed_platform_targets() {
    let campus = InstanceOrigin {
      platform: OriginPlatform::Campus,
      ..platform_origin(ModLoaderType::Forge)
    };
    let target = CampusInstallRecord {
      target: Some(InstallTarget {
        version_id: "v1".into(),
        label: "Pack".into(),
        url: "https://example.test/pack".into(),
        sha1: "abc".into(),
      }),
      ..serde_json::from_value(serde_json::json!({
        "instanceId": "i",
        "instanceName": "i",
        "label": "i",
        "phase": "waitingClient",
        "error": null
      }))
      .unwrap()
    };
    let no_target = CampusInstallRecord {
      target: None,
      ..target.clone()
    };
    assert!(is_campus_install(&campus, None));
    assert!(is_campus_install(
      &platform_origin(ModLoaderType::Fabric),
      Some(&target)
    ));
    assert!(!is_campus_install(
      &platform_origin(ModLoaderType::Fabric),
      None
    ));
    assert!(!is_campus_install(
      &platform_origin(ModLoaderType::Fabric),
      Some(&no_target)
    ));
    let local = InstanceOrigin {
      platform: OriginPlatform::Local,
      ..platform_origin(ModLoaderType::Unknown)
    };
    assert!(is_campus_install(&local, Some(&target)));
    assert!(!is_campus_install(&local, None));
    assert!(!is_campus_install(&local, Some(&no_target)));
  }

  #[test]
  fn a_local_import_is_the_engines_only_while_it_installs() {
    let local = |version_id: &str| InstanceOrigin {
      platform: OriginPlatform::Local,
      version_id: version_id.into(),
      ..platform_origin(ModLoaderType::Unknown)
    };
    // Waiting for its install, or failed and kept for a retry.
    assert!(!is_settled_local(&local(""), false));
    assert!(!is_settled_local(&local(""), true));
    // Committed but the install record is still being cleaned up.
    assert!(!is_settled_local(&local("abc"), true));
    // Done: nothing to check, update or roll back.
    assert!(is_settled_local(&local("abc"), false));
    // Other platforms are never settled this way.
    let campus = InstanceOrigin {
      platform: OriginPlatform::Campus,
      version_id: "1".into(),
      ..local("")
    };
    assert!(!is_settled_local(&campus, false));
  }

  fn picked_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!("ustbl-picked-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    root
  }

  fn stage_picked(root: &Path, sha1: &str) {
    local_update::save_target(
      root,
      &local_update::LocalTarget {
        sha1: sha1.into(),
        label: "2.9.0".into(),
      },
    )
    .unwrap();
    let source = root.join("source.zip");
    fs::write(&source, b"zip").unwrap();
    local_update::stage_archive(&source, root, sha1).unwrap();
  }

  #[test]
  fn a_settled_local_import_is_the_engines_only_with_a_picked_archive() {
    let root = picked_root();
    let local = InstanceOrigin {
      platform: OriginPlatform::Local,
      version_id: "old".into(),
      ..platform_origin(ModLoaderType::Unknown)
    };
    // Without a pick it stays out of every command, update or not.
    assert!(!engine_handles(&local, &root, false, false));
    assert!(!engine_handles(&local, &root, false, true));

    stage_picked(&root, "new");
    // The pick opens it to the update commands only.
    assert!(!engine_handles(&local, &root, false, false));
    assert!(engine_handles(&local, &root, false, true));

    // Other origins do not depend on the pick; an installing import neither.
    let modrinth = platform_origin(ModLoaderType::Unknown);
    assert!(engine_handles(&modrinth, &root, false, false));
    let installing = InstanceOrigin {
      version_id: String::new(),
      ..local.clone()
    };
    assert!(engine_handles(&installing, &root, true, false));

    // Applied or discarded: the instance is out of the engine again.
    local_update::clear_target(&root);
    assert!(!engine_handles(&local, &root, false, true));
    let _ = fs::remove_dir_all(root);
  }

  #[test]
  fn the_check_of_a_settled_local_import_carries_only_the_scan_count() {
    let unscanned = settled_local_check(None);
    assert_eq!(unscanned.status, CheckStatus::NotFollowing);
    assert_eq!(unscanned.local_changes, None);
    assert!(!unscanned.follow);

    // A count of 0 still means the comparison ran.
    let scanned = settled_local_check(Some(0));
    assert_eq!(scanned.status, CheckStatus::NotFollowing);
    assert_eq!(scanned.local_changes, Some(0));
  }

  #[test]
  fn the_check_of_a_picked_archive_offers_it_as_the_update() {
    let root = picked_root();
    stage_picked(&root, "new");
    let origin = InstanceOrigin {
      platform: OriginPlatform::Local,
      version_id: "old".into(),
      follow: false,
      ..platform_origin(ModLoaderType::Unknown)
    };
    let target = Target {
      instance: Instance {
        modpack_version: Some("2.8.4".into()),
        ..Default::default()
      },
      origin,
      root: root.clone(),
    };
    let check = picked_archive_check(&target);
    assert_eq!(check.status, CheckStatus::Available);
    assert!(!check.follow);
    assert!(!check.can_roll_back);
    assert_eq!(check.current_label.as_deref(), Some("2.8.4"));
    assert_eq!(check.latest_version_id.as_deref(), Some("new"));
    assert_eq!(check.latest_label.as_deref(), Some("2.9.0"));
    let _ = fs::remove_dir_all(root);
  }

  #[test]
  fn a_queued_launch_blocks_updates_only_while_its_game_runs_or_starts() {
    let launch = |id: u64, pid: u32| LaunchingState {
      id,
      pid,
      ..LaunchingState::default()
    };
    let now = 10_000;
    // Started: the process decides, however old the entry is.
    assert!(launch_is_live(&launch(1, 42), false, now, |pid| pid == 42));
    assert!(!launch_is_live(&launch(now, 42), true, now, |_| false));
    // Still in its steps: only the newest entry, and not forever.
    assert!(launch_is_live(&launch(now - 60, 0), true, now, |_| true));
    assert!(!launch_is_live(&launch(now - 60, 0), false, now, |_| true));
    assert!(!launch_is_live(
      &launch(now - LAUNCH_STEPS_WINDOW_SECS, 0),
      true,
      now,
      |_| true
    ));
  }

  #[test]
  fn this_process_is_alive() {
    assert!(process_alive(std::process::id()));
  }

  #[test]
  fn fixed_target_builds_an_archive_latest_without_a_platform_check() {
    let latest = latest_from_install_target(InstallTarget {
      version_id: "file-42".into(),
      label: "Release 42".into(),
      url: "https://example.test/pack.mrpack".into(),
      sha1: "abc".into(),
    });
    assert_eq!(latest.version_id, "file-42");
    assert_eq!(latest.label, "Release 42");
    assert_eq!(
      latest.archive_ref(),
      Some(("abc", "https://example.test/pack.mrpack"))
    );
  }

  #[test]
  fn registration_rewrite_preserves_the_fixed_target() {
    let old = CampusInstallRecord {
      instance_id: "i".into(),
      instance_name: "old".into(),
      label: "old".into(),
      phase: "failed".into(),
      error: Some("error".into()),
      group: None,
      progress: None,
      client_group: Some("client".into()),
      target: Some(InstallTarget {
        version_id: "v1".into(),
        label: "Pack 1".into(),
        url: "https://example.test/pack".into(),
        sha1: "abc".into(),
      }),
    };
    let rewritten = rewrite_install_record("i".into(), "new".into(), "New".into(), Some(old));
    assert_eq!(rewritten.target.as_ref().unwrap().version_id, "v1");
    assert_eq!(rewritten.client_group.as_deref(), Some("client"));
  }

  #[test]
  fn fresh_identity_accepts_loader_changes_and_rejects_game_version_changes() {
    let origin = platform_origin(ModLoaderType::Unknown);
    assert_eq!(
      fresh_identity_loader(&origin, "1.21.1", ModLoaderType::Fabric).unwrap(),
      Some(ModLoaderType::Fabric)
    );
    assert_eq!(
      fresh_identity_loader(
        &platform_origin(ModLoaderType::Fabric),
        "1.21.1",
        ModLoaderType::Fabric
      )
      .unwrap(),
      None
    );
    assert_eq!(
      fresh_identity_loader(&origin, "1.20.1", ModLoaderType::Fabric)
        .unwrap_err()
        .0,
      "MODPACK_UPDATE_LINE_MISMATCH"
    );
  }

  #[test]
  fn vanilla_placeholder_plan_reports_loader_change() {
    let baseline = BaselineLoader {
      loader_type: ModLoaderType::Unknown,
      version: String::new(),
    };
    let remote = BaselineLoader {
      loader_type: ModLoaderType::Fabric,
      version: "0.16.9".into(),
    };
    let change = compute_loader_change(&baseline, &remote).unwrap();
    assert_eq!(change.from, baseline);
    assert_eq!(change.to, remote);
  }

  impl Sink for StageSink {
    fn report_progress(
      &self,
      _: u32,
      _: Option<&str>,
      _: i64,
      _: i64,
      _: u32,
      _: Option<f64>,
      _: f64,
    ) {
    }
    fn report_completion(&self, _: u32, _: Option<&str>) {
      self.0.lock().unwrap().push("completed".into());
    }
    fn report_stopped(&self, _: u32, _: Option<&str>) {}
    fn report_cancelled(&self, _: u32, _: Option<&str>) {}
    fn report_started(&self, _: u32, _: Option<&str>, _: i64) {}
    fn report_failed(&self, _: u32, _: Option<&str>, reason: String) {
      self.0.lock().unwrap().push(reason);
    }
  }

  #[tokio::test]
  async fn update_groups_register_four_stages_and_finish_success_or_readable_failure() {
    use crate::tasks::streams::desc::PStatus;
    use crate::tasks::streams::reporter::Reporter;
    use crate::tasks::upload::UploadParam;
    let root = std::env::temp_dir().join(format!("ustbl-update-card-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    for failure in [None, Some("MODPACK_UPDATE_VERIFY_FAILED")] {
      let sink = StageSink::default();
      let mut id = 0;
      let mut created = Vec::new();
      let tasks =
        CampusInstallTasks::with_handles("modpack-update?test@1".into(), true, |name, total| {
          created.push(name.to_owned());
          id += 1;
          Arc::new(RwLock::new(PHandle::new(
            PDesc::new(
              id,
              Some("modpack-update?test@1".into()),
              total,
              PTaskParam::Upload(UploadParam {
                filename: name.into(),
              }),
              PStatus::Waiting,
            ),
            std::time::Duration::from_secs(1),
            root.join(format!("{id}.json")),
            Reporter::new(total, std::time::Duration::from_secs(1), sink.clone()),
          )))
        });
      assert_eq!(created, ["Preparing", "Locating", "Fetching", "Applying"]);
      assert_eq!(tasks.all().len(), 4);
      CampusInstallTasks::complete(&tasks.preparing);
      CampusInstallTasks::complete(&tasks.locating);
      CampusInstallTasks::start(&tasks.fetching);
      tasks.finish(failure);
      if let Some(reason) = failure {
        assert!(matches!(
          tasks.fetching.read().unwrap().status(),
          PStatus::Failed
        ));
        assert!(sink.0.lock().unwrap().contains(&reason.to_string()));
        assert!(tasks.applying.read().unwrap().status().is_waiting());
      } else {
        assert!(tasks
          .all()
          .iter()
          .all(|task| task.read().unwrap().status().is_completed()));
      }
    }
    fs::remove_dir_all(root).unwrap();
  }

  #[tokio::test]
  async fn install_groups_wait_for_the_client_after_fetching_and_before_applying() {
    use crate::tasks::streams::desc::PStatus;
    use crate::tasks::streams::reporter::Reporter;
    use crate::tasks::upload::UploadParam;
    let root = std::env::temp_dir().join(format!("ustbl-install-card-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let sink = StageSink::default();
    let mut id = 0;
    let mut created = Vec::new();
    let tasks =
      CampusInstallTasks::with_handles("modpack-install?test@1".into(), false, |name, total| {
        created.push(name.to_owned());
        id += 1;
        Arc::new(RwLock::new(PHandle::new(
          PDesc::new(
            id,
            Some("modpack-install?test@1".into()),
            total,
            PTaskParam::Upload(UploadParam {
              filename: name.into(),
            }),
            PStatus::Waiting,
          ),
          std::time::Duration::from_secs(1),
          root.join(format!("{id}.json")),
          Reporter::new(total, std::time::Duration::from_secs(1), sink.clone()),
        )))
      });
    assert_eq!(
      created,
      [
        "Preparing",
        "Locating",
        "Fetching",
        "WaitingClient",
        "Applying"
      ]
    );
    let order: Vec<_> = tasks
      .all()
      .iter()
      .map(|task| task.read().unwrap().desc.task_id)
      .collect();
    assert_eq!(order, [1, 2, 3, 4, 5]);
    fs::remove_dir_all(root).unwrap();
  }

  #[tokio::test]
  async fn client_gate_settles_on_ready_or_failure_and_reports_failure_early() {
    let gate = ClientGate::new();
    assert_eq!(gate.state(), ClientState::Pending);
    assert!(gate.failure().is_none());
    assert!(
      tokio::time::timeout(std::time::Duration::from_millis(50), gate.settled())
        .await
        .is_err()
    );

    let waiter = {
      let gate = gate.clone();
      tokio::spawn(async move { gate.settled().await })
    };
    let failure_watcher = {
      let gate = gate.clone();
      tokio::spawn(async move { gate.failed().await })
    };
    tokio::task::yield_now().await;
    gate.set(ClientState::Failed("MODPACK_INSTALL_CLIENT_FAILED".into()));
    assert_eq!(
      waiter.await.unwrap(),
      ClientState::Failed("MODPACK_INSTALL_CLIENT_FAILED".into())
    );
    failure_watcher.await.unwrap();
    assert_eq!(gate.failure().unwrap().0, "MODPACK_INSTALL_CLIENT_FAILED");

    let ready = ClientGate::new();
    ready.set(ClientState::Ready);
    assert_eq!(ready.settled().await, ClientState::Ready);
    assert!(ready.failure().is_none());
    assert!(
      tokio::time::timeout(std::time::Duration::from_millis(50), ready.failed())
        .await
        .is_err()
    );
  }

  #[tokio::test]
  async fn update_supervisor_catches_panic_and_holds_instance_claim_through_final_result() {
    let root = std::env::temp_dir().join(format!("ustbl-update-panic-{}", uuid::Uuid::new_v4()));
    let guard = PlanGuard::acquire(&root).unwrap();
    let error = run_modpack_update_task(async { panic!("simulated update panic") })
      .await
      .unwrap_err();
    assert_eq!(error.0, "MODPACK_UPDATE_TASK_FAILED");
    assert!(PlanGuard::acquire(&root).is_err());
    let event = ModpackUpdateFinished {
      instance_id: "test".into(),
      instance_name: "test".into(),
      group: "modpack-update?test@1".into(),
      plan_hash: "hash".into(),
      outcome: None,
      error: Some(error.0),
    };
    assert_eq!(
      serde_json::to_value(event).unwrap()["error"],
      "MODPACK_UPDATE_TASK_FAILED"
    );
    drop(guard);
    assert!(PlanGuard::acquire(&root).is_ok());
  }

  #[tokio::test]
  async fn update_supervisor_preserves_outcome_and_normal_failure() {
    let outcome = run_modpack_update_task(async {
      Ok(UpdateOutcome {
        version_id: "next".into(),
        loader_install_pending: true,
      })
    })
    .await
    .unwrap();
    assert!(outcome.loader_install_pending);
    assert_eq!(outcome.version_id, "next");
    let error = run_modpack_update_task(async { Err(InstanceError::ModpackUpdateStale.into()) })
      .await
      .unwrap_err();
    assert_eq!(error.0, "MODPACK_UPDATE_STALE");
  }

  #[tokio::test]
  async fn persisted_installs_skip_the_entire_update_check_including_the_platform() {
    let root = std::env::temp_dir().join(format!("ustbl-check-install-{}", uuid::Uuid::new_v4()));
    let target = Target {
      instance: Instance {
        version_path: root.clone(),
        ..Default::default()
      },
      origin: InstanceOrigin {
        platform: OriginPlatform::Campus,
        project_id: "test".into(),
        version_id: String::new(),
        game_version: "1.21".into(),
        loader_type: ModLoaderType::Unknown,
        follow: true,
        pack_format: None,
      },
      root: root.clone(),
    };
    for phase in ["pending", "waitingClient", "installing", "failed"] {
      save_campus_install_record(
        &root,
        &CampusInstallRecord {
          instance_id: "test:pending".into(),
          instance_name: "pending".into(),
          label: "test".into(),
          phase: phase.into(),
          error: None,
          group: None,
          progress: None,
          client_group: None,
          target: None,
        },
      )
      .unwrap();
      let called = std::cell::Cell::new(false);
      let check = check_unless_installing(&target, async {
        called.set(true);
        panic!("baseline, platform and comparison must not be called");
      })
      .await
      .unwrap();
      assert_eq!(check.status, CheckStatus::Installing);
      assert_eq!(serde_json::to_value(check).unwrap()["status"], "installing");
      assert!(!called.get());
    }
    remove_campus_install_record(&root);
    let called = std::cell::Cell::new(false);
    let check = check_unless_installing(&target, async {
      called.set(true);
      Ok(check_of(CheckStatus::WaitingLoader, &target))
    })
    .await
    .unwrap();
    assert!(called.get());
    assert_eq!(check.status, CheckStatus::WaitingLoader);
    fs::remove_dir_all(root).unwrap();
  }

  #[test]
  fn install_group_cleanup_matches_the_instance_not_the_human_label() {
    assert!(campus_install_group_belongs_to(
      "modpack-install?航空学 [APP_DATA_SUBDIR:a]@1",
      "APP_DATA_SUBDIR:a"
    ));
    assert!(campus_install_group_belongs_to(
      "modpack-install?旧标题 [APP_DATA_SUBDIR:a]@2",
      "APP_DATA_SUBDIR:a"
    ));
    assert!(!campus_install_group_belongs_to(
      "modpack-install?航空学 [APP_DATA_SUBDIR:ab]@1",
      "APP_DATA_SUBDIR:a"
    ));
    assert!(!campus_install_group_belongs_to(
      "modpack-publish?航空学 [APP_DATA_SUBDIR:a]@1",
      "APP_DATA_SUBDIR:a"
    ));
  }

  #[tokio::test]
  async fn an_install_panic_is_a_localized_failure_and_persists_as_failed() {
    let root = std::env::temp_dir().join(format!("ustbl-panic-{}", uuid::Uuid::new_v4()));
    let instance = Instance {
      id: "games:panic".into(),
      name: "panic".into(),
      version_path: root.clone(),
      ..Default::default()
    };
    let progress = Progress {
      stage: Stage::Locating,
      done: 0,
      total: 1,
      bytes_done: 0,
      bytes_total: 0,
    };
    save_campus_install_record(
      &root,
      &CampusInstallRecord {
        instance_id: instance.id.clone(),
        instance_name: instance.name.clone(),
        label: "测试安装".into(),
        phase: "installing".into(),
        error: None,
        group: Some("modpack-install?panic@1".into()),
        progress: Some(progress),
        client_group: None,
        target: None,
      },
    )
    .unwrap();
    let guard = PlanGuard::acquire(&root).unwrap();
    let result = run_campus_install_task(async {
      panic!("simulated plan_groups panic");
    })
    .await;
    let error = result.unwrap_err();
    assert_eq!(error.0, "MODPACK_INSTALL_TASK_FAILED");
    fail_campus_install_record(&root, &error.0).unwrap();
    let record = load_campus_install_record(&root).unwrap();
    assert_eq!(record.phase, "failed");
    assert_eq!(record.error.as_deref(), Some("MODPACK_INSTALL_TASK_FAILED"));
    assert_eq!(record.progress, Some(progress));
    // The supervisor keeps the claim until failure handling has finished.
    assert!(unfinished_campus_install(&instance).is_none());
    drop(guard);
    let listed = unfinished_campus_install(&instance).unwrap();
    assert!(listed.resumable);
    assert_eq!(listed.error, record.error);
    assert!(PlanGuard::acquire(&root).is_ok());
    fs::remove_dir_all(root).unwrap();
  }

  #[tokio::test]
  async fn a_supervised_install_preserves_success_and_normal_errors() {
    let outcome = run_campus_install_task(async {
      Ok(UpdateOutcome {
        version_id: "35".into(),
        loader_install_pending: false,
      })
    })
    .await
    .unwrap();
    assert_eq!(outcome.version_id, "35");
    let error =
      run_campus_install_task(async { Err(InstanceError::ModpackUpdateVerifyFailed.into()) })
        .await
        .unwrap_err();
    assert_eq!(error.0, "MODPACK_UPDATE_VERIFY_FAILED");
  }

  #[test]
  fn an_installing_record_without_a_live_task_is_listed_as_resumable_after_restart() {
    let root = std::env::temp_dir().join(format!("ustbl-restart-{}", uuid::Uuid::new_v4()));
    let instance = Instance {
      id: "games:interrupted".into(),
      name: "interrupted".into(),
      version_path: root.clone(),
      ..Default::default()
    };
    save_campus_install_record(
      &root,
      &CampusInstallRecord {
        instance_id: instance.id.clone(),
        instance_name: instance.name.clone(),
        label: "测试安装".into(),
        phase: "installing".into(),
        error: None,
        group: Some("modpack-install?interrupted@1".into()),
        progress: None,
        client_group: None,
        target: None,
      },
    )
    .unwrap();
    let listed = unfinished_campus_install(&instance).unwrap();
    assert_eq!(listed.phase, "failed");
    assert_eq!(listed.error.as_deref(), Some("MODPACK_INSTALL_INTERRUPTED"));
    assert!(listed.resumable);
    assert!(PlanGuard::acquire(&root).is_ok());
    fs::remove_dir_all(root).unwrap();
  }

  #[test]
  fn client_wait_uses_retained_descriptors_and_never_links_another_game_directory() {
    use crate::tasks::streams::desc::PStatus;
    let instance = Instance {
      name: "same-name".into(),
      version_path: PathBuf::from("games-a/versions/same-name"),
      ..Default::default()
    };
    let task = |group: &str, path: PathBuf, status| {
      PDesc::new(
        0,
        Some(group.into()),
        10,
        PTaskParam::Download(DownloadParam {
          src: "https://example.com/client".parse().unwrap(),
          dest: path,
          filename: None,
          sha1: None,
          custom_headers: None,
          transfer_options: Default::default(),
        }),
        status,
      )
    };
    let original = "game-client?same-name@1";
    let retry = "retry-game-client?same-name@2";
    let other = "game-client?same-name@3";
    let jar = instance.version_path.join("same-name.jar");
    let descriptors = vec![
      task(original, jar.clone(), PStatus::Completed),
      task(
        original,
        instance.version_path.join("library.jar"),
        PStatus::Failed,
      ),
      task(retry, jar, PStatus::Completed),
      task(
        retry,
        instance.version_path.join("library.jar"),
        PStatus::Cancelled,
      ),
      task(
        other,
        PathBuf::from("games-b/versions/same-name/same-name.jar"),
        PStatus::Waiting,
      ),
    ];
    let selected = campus_client_tasks(descriptors, &instance, Some(original));
    assert_eq!(selected.len(), 2);
    assert!(selected
      .iter()
      .all(|task| task.task_group.as_deref() == Some(retry)));
    assert!(selected.iter().any(|task| task.status.is_cancelled()));
    // After restart a completed jar's descriptor may be gone; the persisted
    // association still finds the remaining library download.
    let selected = campus_client_tasks(
      vec![task(
        retry,
        instance.version_path.join("library.jar"),
        PStatus::Waiting,
      )],
      &instance,
      Some(retry),
    );
    assert_eq!(selected.len(), 1);
  }

  fn download_task(
    group: &str,
    path: impl Into<PathBuf>,
    status: crate::tasks::streams::desc::PStatus,
  ) -> PDesc<PTaskParam> {
    PDesc::new(
      0,
      Some(group.into()),
      10,
      PTaskParam::Download(DownloadParam {
        src: "https://example.com/file".parse().unwrap(),
        dest: path.into(),
        filename: None,
        sha1: None,
        custom_headers: None,
        transfer_options: Default::default(),
      }),
      status,
    )
  }

  #[test]
  fn discarding_selects_only_downloads_that_write_for_this_instance() {
    use crate::tasks::streams::desc::PStatus::{Failed, InProgress, Stopped, Waiting};
    let instance = Instance {
      id: "games:a".into(),
      name: "pack".into(),
      version_path: PathBuf::from("games/versions/pack"),
      ..Default::default()
    };
    let root = instance.version_path.clone();
    let client = "game-client?pack@1";
    let retry = "retry-game-client?pack@2";
    let installer = "loader-installer?games:a@3";
    let descriptors = vec![
      download_task(client, "games/libraries/lib.jar", Failed),
      download_task(retry, "games/libraries/lib2.jar", InProgress),
      download_task(retry, root.join("pack.jar"), Waiting),
      download_task(installer, "games/libraries/forge.jar", Stopped),
      download_task("mod-update", root.join("mods/x.jar"), InProgress),
      download_task("mod-update", "games/versions/other/mods/y.jar", InProgress),
      download_task("game-client?other@4", "other/o.jar", InProgress),
      download_task("loader-installer?games:ab@5", "z.jar", InProgress),
    ];
    let groups = pending_install_groups(descriptors.clone(), &instance, Some(client));
    assert_eq!(groups, [client, installer, retry]);
    let mine: Vec<_> = descriptors
      .iter()
      .enumerate()
      .filter(|(_, desc)| belongs_to_pending_install(desc, &root, &groups))
      .collect();
    // Other instances' tasks and the same-prefix installer group are left
    // alone; the failed library belongs but is not unfinished.
    let indexes: Vec<_> = mine.iter().map(|(index, _)| *index).collect();
    assert_eq!(indexes, [0, 1, 2, 3, 4]);
    let unfinished = mine.iter().filter(|(_, d)| unfinished_download(d));
    assert_eq!(unfinished.count(), 4);
  }

  #[test]
  fn only_a_first_install_is_deleted_on_discard() {
    let mut origin = InstanceOrigin {
      platform: OriginPlatform::Modrinth,
      project_id: "p".into(),
      version_id: String::new(),
      game_version: "1.21.1".into(),
      loader_type: ModLoaderType::Fabric,
      follow: true,
      pack_format: None,
    };
    assert!(is_fresh(&origin));
    origin.version_id = "v1".into();
    assert!(!is_fresh(&origin));
  }

  #[test]
  fn pending_campus_configs_are_found_without_a_client_jar_after_restart() {
    use crate::launcher_config::models::GameDirectory;
    let root = std::env::temp_dir().join(format!("ustbl-pending-{}", uuid::Uuid::new_v4()));
    let version = root.join("versions/pending");
    fs::create_dir_all(&version).unwrap();
    let instance = Instance {
      name: "stale-name".into(),
      id: "stale-id".into(),
      version_path: "stale-path".into(),
      origin: Some(InstanceOrigin {
        platform: OriginPlatform::Campus,
        project_id: "p".into(),
        version_id: String::new(),
        game_version: "1.21.1".into(),
        loader_type: ModLoaderType::Fabric,
        follow: true,
        pack_format: None,
      }),
      ..Default::default()
    };
    fs::write(
      version.join(crate::instance::constants::INSTANCE_CFG_FILE_NAME),
      serde_json::to_vec(&instance).unwrap(),
    )
    .unwrap();
    register_created_campus_instance(
      &Instance {
        version_path: version.clone(),
        ..instance
      },
      "game-client?pending@1".into(),
      None,
    )
    .unwrap();
    assert_eq!(
      load_campus_install_record(&version)
        .unwrap()
        .client_group
        .as_deref(),
      Some("game-client?pending@1")
    );
    let record = CampusInstallRecord {
      instance_id: "stale-id".into(),
      instance_name: "stale-name".into(),
      label: "测试整合包".into(),
      phase: "waitingClient".into(),
      error: None,
      group: None,
      progress: None,
      client_group: None,
      target: None,
    };
    save_campus_install_record(&version, &record).unwrap();
    save_campus_install_record(&version, &record).unwrap();
    let directories = [GameDirectory {
      name: "games".into(),
      dir: root.clone(),
    }];
    let scanned = scan_campus_instances(&directories, &HashMap::new());
    let (id, found) = scanned.iter().next().unwrap();
    assert!(crate::instance::helpers::identity::is_instance_id(id));
    assert_eq!(found.id, *id);
    assert_eq!(found.name, "pending");
    assert_eq!(found.game_dir, "games");
    assert_eq!(found.version_path, version);
    // The id is written back, so the next scan and the main refresh agree on it.
    assert_eq!(
      crate::instance::helpers::identity::read_or_assign_id(&version, "games:pending"),
      *id
    );
    assert!(scan_campus_instances(&directories, &HashMap::new()).contains_key(id));
    // The same folder in the main table keeps its id.
    let same = HashMap::from([(id.clone(), version.clone())]);
    assert!(scan_campus_instances(&directories, &same).contains_key(id));
    // Another folder in the main table already holds this id: the pending one gets a new id.
    let other = HashMap::from([(id.clone(), root.join("versions").join("elsewhere"))]);
    let rescanned = scan_campus_instances(&directories, &other);
    assert!(!rescanned.contains_key(id) && rescanned.len() == 1);
    assert_eq!(
      load_campus_install_record(&found.version_path)
        .unwrap()
        .phase,
      "waitingClient"
    );
    fs::remove_dir_all(root).unwrap();
  }

  #[test]
  fn scan_finds_platform_instances_only_when_the_install_record_has_a_target() {
    use crate::launcher_config::models::GameDirectory;
    let root = std::env::temp_dir().join(format!("ustbl-platform-scan-{}", uuid::Uuid::new_v4()));
    let versions = root.join("versions");
    let with_target = versions.join("with-target");
    let without_record = versions.join("without-record");
    fs::create_dir_all(&with_target).unwrap();
    fs::create_dir_all(&without_record).unwrap();
    let write_instance = |path: &Path| {
      fs::write(
        path.join(crate::instance::constants::INSTANCE_CFG_FILE_NAME),
        serde_json::to_vec(&Instance {
          origin: Some(platform_origin(ModLoaderType::Fabric)),
          ..Default::default()
        })
        .unwrap(),
      )
      .unwrap();
    };
    write_instance(&with_target);
    write_instance(&without_record);
    let record = CampusInstallRecord {
      instance_id: "games:with-target".into(),
      instance_name: "with-target".into(),
      label: "Pack".into(),
      phase: "waitingClient".into(),
      error: None,
      group: None,
      progress: None,
      client_group: None,
      target: Some(InstallTarget {
        version_id: "v1".into(),
        label: "Pack".into(),
        url: "https://example.test/pack".into(),
        sha1: "abc".into(),
      }),
    };
    save_campus_install_record(&with_target, &record).unwrap();
    let scanned = scan_campus_instances(
      &[GameDirectory {
        name: "games".into(),
        dir: root.clone(),
      }],
      &HashMap::new(),
    );
    let names: Vec<_> = scanned
      .values()
      .map(|instance| instance.name.as_str())
      .collect();
    assert_eq!(names, ["with-target"]);
    fs::remove_dir_all(root).unwrap();
  }

  #[test]
  fn a_plan_guard_rejects_duplicates_and_moves_to_the_apply_without_relocking() {
    let root = PathBuf::from(format!("campus-plan-{}", uuid::Uuid::new_v4()));
    let held = PlanGuard::acquire(&root).unwrap();
    assert_eq!(
      PlanGuard::acquire(&root).err().unwrap().0,
      "MODPACK_UPDATE_BUSY"
    );
    let apply = |guard: PlanGuard| {
      assert!(PlanGuard::acquire(&root).is_err());
      drop(guard);
    };
    apply(held);
    assert!(PlanGuard::acquire(&root).is_ok());
  }

  #[test]
  fn a_cancelled_preview_answers_with_the_cancelled_error() {
    let join_error = tokio::runtime::Runtime::new().unwrap().block_on(async {
      let spawned = tokio::spawn(async {
        std::future::pending::<()>().await;
      });
      spawned.abort();
      spawned.await.unwrap_err()
    });
    assert!(join_error.is_cancelled());
    let mapped: crate::error::USTBLError = InstanceError::ModpackUpdatePrepareCancelled.into();
    assert_eq!(mapped.0, "MODPACK_UPDATE_PREPARE_CANCELLED");
  }

  fn spawn_preview_holding(root: &Path, instance_id: &str, release_after_ms: Option<u64>) {
    let guard = PlanGuard::claim(root, true).unwrap();
    let task = tokio::spawn(async move {
      let _guard = guard;
      match release_after_ms {
        Some(ms) => tokio::time::sleep(std::time::Duration::from_millis(ms)).await,
        None => std::future::pending::<()>().await,
      }
    });
    prepare_handles()
      .lock()
      .unwrap()
      .insert(instance_id.to_string(), task.abort_handle());
  }

  #[tokio::test]
  async fn a_command_cancels_the_running_preview_instead_of_reporting_busy() {
    let root = PathBuf::from(format!("preview-over-{}", uuid::Uuid::new_v4()));
    let id = format!("games:{}", uuid::Uuid::new_v4());
    spawn_preview_holding(&root, &id, None);
    assert!(held_by_preview(&root));
    let guard = acquire_over_preview(&root, Some(&id), false).await.unwrap();
    // The guard of the command is not a preview's: a second command is busy.
    assert!(!held_by_preview(&root));
    assert_eq!(
      acquire_over_preview(&root, Some(&id), false)
        .await
        .err()
        .unwrap()
        .0,
      "MODPACK_UPDATE_BUSY"
    );
    drop(guard);
    assert!(PlanGuard::acquire(&root).is_ok());
  }

  #[test]
  fn a_failed_claim_reports_its_holder_in_the_same_step() {
    let root = PathBuf::from(format!("claim-holder-{}", uuid::Uuid::new_v4()));
    let preview = PlanGuard::try_claim(&root, true).unwrap().ok().unwrap();
    assert_eq!(
      PlanGuard::try_claim(&root, false).unwrap().err(),
      Some(true)
    );
    drop(preview);
    // Released: the claim succeeds instead of reporting a holder, so a
    // preview that lets go between two polls is never taken for an apply.
    let apply = PlanGuard::try_claim(&root, false).unwrap().ok().unwrap();
    assert_eq!(
      PlanGuard::try_claim(&root, true).unwrap().err(),
      Some(false)
    );
    drop(apply);
    assert!(PlanGuard::try_claim(&root, true).unwrap().is_ok());
  }

  #[tokio::test]
  async fn an_apply_or_install_is_never_cancelled_for_a_command() {
    let root = PathBuf::from(format!("apply-over-{}", uuid::Uuid::new_v4()));
    let id = format!("games:{}", uuid::Uuid::new_v4());
    let apply = PlanGuard::acquire(&root).unwrap();
    let preview = tokio::spawn(std::future::pending::<()>());
    prepare_handles()
      .lock()
      .unwrap()
      .insert(id.clone(), preview.abort_handle());
    let error = acquire_over_preview(&root, Some(&id), false)
      .await
      .err()
      .unwrap();
    assert_eq!(error.0, "MODPACK_UPDATE_BUSY");
    // A busy answer leaves the registered preview alone.
    assert!(prepare_handles().lock().unwrap().contains_key(&id));
    cancel_prepare(&id);
    drop(apply);
  }

  #[tokio::test]
  async fn a_new_preview_waits_for_the_one_it_replaced_to_let_go() {
    let root = PathBuf::from(format!("preview-next-{}", uuid::Uuid::new_v4()));
    let id = format!("games:{}", uuid::Uuid::new_v4());
    spawn_preview_holding(&root, &id, Some(60));
    // Without waiting, the replacement would have answered busy here.
    assert!(PlanGuard::claim(&root, true).is_err());
    let guard = acquire_over_preview(&root, None, true).await.unwrap();
    assert!(held_by_preview(&root));
    drop(guard);
    cancel_prepare(&id);
  }

  #[test]
  fn a_merge_that_kept_nothing_local_writes_the_published_bytes() {
    let remote = b"x = 3\ny = 1\n";
    // Only the line endings are local: the published file is written.
    let merged = b"x = 3\r\ny = 1\r\n".to_vec();
    assert_eq!(
      remote_if_equivalent("config/c.toml", merged, remote),
      remote
    );
    // A kept local line stays, with the local line endings.
    let merged = b"x = 2\r\ny = 1\r\n".to_vec();
    assert_eq!(
      remote_if_equivalent("config/c.toml", merged.clone(), remote),
      merged
    );
  }

  #[test]
  fn only_a_plan_with_nothing_to_do_fast_forwards() {
    use super::super::diff::{ChangeKind, FileChange};
    let change = |kind| FileChange {
      path: "mods/a.jar".into(),
      kind,
      remote: None,
      local_size: None,
      restored: false,
    };
    let none: &[FileChange] = &[];
    assert!(fast_forward(none.iter(), 0, false));
    assert!(!fast_forward([change(ChangeKind::Update)].iter(), 0, false));
    assert!(!fast_forward(none.iter(), 1, false));
    assert!(!fast_forward(none.iter(), 0, true));
    // A plan that only retires entries has no file action: it fast-forwards,
    // and the retirements still write the baseline when applied.
    assert!(fast_forward([change(ChangeKind::Retire)].iter(), 0, false));
    let mut restored = change(ChangeKind::Retire);
    restored.restored = true;
    assert!(!fast_forward([restored].iter(), 0, false));
  }

  /// The JSON the update dialog sends for "use the new version on the first
  /// conflict block of config/fadeless.json" must land in the choices map
  /// exactly as `path#index -> TakeRemote`.
  #[test]
  fn the_dialogs_block_choice_deserializes_as_a_hunk_key() {
    let choices: BTreeMap<String, ConflictChoice> = serde_json::from_str(
      r#"{"config/fadeless.json#0":"takeRemote","config/other.json":"keepLocal"}"#,
    )
    .unwrap();
    assert_eq!(
      choices.get("config/fadeless.json#0"),
      Some(&ConflictChoice::TakeRemote)
    );
    assert_eq!(
      choices.get("config/other.json"),
      Some(&ConflictChoice::KeepLocal)
    );
    // A whole-file key never matches a hunk key and vice versa.
    assert!(!choices.contains_key("config/fadeless.json"));
    assert!(!choices.contains_key("config/other.json#0"));
    // Round trip: the keys come back exactly as the dialog built them.
    let bytes = serde_json::to_vec(&choices).unwrap();
    let back: BTreeMap<String, ConflictChoice> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(back, choices);
  }

  #[test]
  fn conflict_resolutions_describe_every_conflict_without_contents() {
    use crate::instance::modpack_update::diff::{ConflictKind, FileKey};
    let key = |tag: &str| FileKey {
      sha1: tag.into(),
      size: tag.len() as u64,
    };
    let hunk = |start: usize| crate::instance::modpack_update::merge::MergeConflict {
      base_start: start,
      base_end: start + 1,
      base: vec!["b".into()],
      local: vec!["l".into()],
      remote: vec!["r".into()],
    };
    let diff = super::super::diff::Diff {
      conflicts: vec![
        super::super::diff::Conflict {
          path: "config/a.json".into(),
          kind: ConflictKind::ModifiedLocallyChangedRemotely,
          baseline: Some(key("a1")),
          local: Some(key("al")),
          remote: Some(key("a2")),
          remote_disabled: None,
          local_disabled: Some(false),
          hunks: vec![hunk(0), hunk(4)],
        },
        super::super::diff::Conflict {
          path: "mods/b.jar".into(),
          kind: ConflictKind::ModifiedLocallyChangedRemotely,
          baseline: Some(key("b1")),
          local: Some(key("bl")),
          remote: Some(key("b2")),
          remote_disabled: None,
          local_disabled: Some(false),
          hunks: Vec::new(),
        },
      ],
      ..Default::default()
    };
    let mut choices = BTreeMap::new();
    choices.insert("config/a.json#0".to_string(), ConflictChoice::TakeRemote);
    choices.insert("mods/b.jar".to_string(), ConflictChoice::TakeRemote);

    assert_eq!(
      describe_conflict_resolutions(&diff, &choices),
      vec![
        "config/a.json:hunks[#0=TakeRemote,#1=TakeRemote]".to_string(),
        "mods/b.jar:file=TakeRemote".to_string(),
      ]
    );
    // Unanswered conflicts are reported as the take-remote default.
    assert_eq!(
      describe_conflict_resolutions(&diff, &BTreeMap::new()),
      vec![
        "config/a.json:hunks[#0=TakeRemote,#1=TakeRemote]".to_string(),
        "mods/b.jar:file=TakeRemote".to_string(),
      ]
    );
  }

  #[test]
  fn a_reinstall_plan_never_fast_forwards() {
    let origin = InstanceOrigin {
      platform: OriginPlatform::Campus,
      project_id: "p".into(),
      version_id: "1".into(),
      game_version: "1.21.1".into(),
      loader_type: ModLoaderType::Fabric,
      follow: true,
      pack_format: None,
    };
    let run = PlannedRun {
      version_id: "2".into(),
      label: "2.0".into(),
      diff: Default::default(),
      plan_hash: "hh".into(),
      loader_change: None,
      component_changes: Vec::new(),
      reinstall_required: true,
      restore_components: false,
      new_optional: Vec::new(),
      diff_sources: Default::default(),
      remote: crate::instance::modpack_update::remote::RemoteModpack {
        version_id: "2".into(),
        label: "2.0".into(),
        game_version: "1.21.1".into(),
        loader: BaselineLoader {
          loader_type: ModLoaderType::Fabric,
          version: "0.16.0".into(),
        },
        components: None,
        component_pack: None,
        recommended_memory_mb: None,
        files: Vec::new(),
        rules: Vec::new(),
        rules_manifest: false,
        disabled_authoritative: false,
        optional: Vec::new(),
        path_index: std::sync::Arc::new(std::sync::OnceLock::new()),
      },
    };
    let plan = plan_of(&origin, run);
    assert!(plan.reinstall_required);
    assert!(!plan.fast_forward);
    assert!(plan.changes.is_empty());
    assert_eq!(plan.plan_hash, "hh");
  }

  #[test]
  fn a_plan_that_rebuilds_the_components_is_not_a_fast_forward() {
    let origin = InstanceOrigin {
      platform: OriginPlatform::Campus,
      project_id: "p".into(),
      version_id: "1".into(),
      game_version: "1.7.10".into(),
      loader_type: ModLoaderType::Forge,
      follow: true,
      pack_format: None,
    };
    let run = |restore_components| PlannedRun {
      version_id: "2".into(),
      label: "2.0".into(),
      diff: Default::default(),
      plan_hash: "hh".into(),
      loader_change: None,
      component_changes: Vec::new(),
      reinstall_required: false,
      restore_components,
      new_optional: Vec::new(),
      diff_sources: Default::default(),
      remote: crate::instance::modpack_update::remote::RemoteModpack {
        version_id: "2".into(),
        label: "2.0".into(),
        game_version: "1.7.10".into(),
        loader: BaselineLoader {
          loader_type: ModLoaderType::Forge,
          version: "10.13.4.1614".into(),
        },
        components: None,
        component_pack: None,
        recommended_memory_mb: None,
        files: Vec::new(),
        rules: Vec::new(),
        rules_manifest: true,
        disabled_authoritative: true,
        optional: Vec::new(),
        path_index: std::sync::Arc::new(std::sync::OnceLock::new()),
      },
    };
    // No file differs. Without a rebuild that is a fast forward.
    let idle = plan_of(&origin, run(false));
    assert!(idle.fast_forward && !idle.restore_components);
    let rebuilding = plan_of(&origin, run(true));
    assert!(!rebuilding.fast_forward);
    assert!(rebuilding.restore_components);
    assert!(!rebuilding.reinstall_required);
  }
  #[test]
  fn a_cancelled_install_cannot_enter_the_commit() {
    let control = InstallControl::new(InstallKind::CampusInstall);
    control.request_cancel().unwrap();
    assert!(control.cancel_requested());
    assert_eq!(
      control.begin_commit().unwrap_err().0,
      InstanceError::ModpackInstallInterrupted.to_string()
    );
  }

  #[test]
  fn an_install_past_the_commit_point_refuses_to_be_cancelled() {
    let control = InstallControl::new(InstallKind::CampusInstall);
    control.begin_commit().unwrap();
    assert_eq!(
      control.request_cancel().unwrap_err().0,
      InstanceError::ModpackUpdateBusy.to_string()
    );
    assert!(!control.cancel_requested());
    assert!(control.begin_commit().is_ok());
  }

  #[test]
  fn a_cancel_and_the_commit_race_has_exactly_one_winner() {
    for _ in 0..200 {
      let control = InstallControl::new(InstallKind::CampusInstall);
      let (a, b) = (control.clone(), control.clone());
      let cancel = std::thread::spawn(move || a.request_cancel().is_ok());
      let commit = std::thread::spawn(move || b.begin_commit().is_ok());
      let (cancelled, committed) = (cancel.join().unwrap(), commit.join().unwrap());
      assert_ne!(cancelled, committed);
      assert_eq!(control.cancel_requested(), cancelled);
    }
  }

  #[tokio::test]
  async fn waiting_for_a_cancel_wakes_up_when_it_is_requested() {
    let control = InstallControl::new(InstallKind::CampusInstall);
    let waiting = {
      let control = control.clone();
      tokio::spawn(async move { control.cancelled().await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(!waiting.is_finished());
    control.request_cancel().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
      .await
      .unwrap()
      .unwrap();
    // A request made before anyone waits is seen at once.
    control.cancelled().await;
  }

  #[tokio::test]
  async fn work_is_dropped_when_the_install_is_cancelled() {
    let id = format!("games:cancel-{}", uuid::Uuid::new_v4());
    let registered = InstallControlGuard::register(&id);
    let control = registered.control.clone();
    let canceller = tokio::spawn(async move {
      tokio::time::sleep(std::time::Duration::from_millis(20)).await;
      control.request_cancel().unwrap();
    });
    let result: USTBLResult<()> = until_install_cancelled(&id, async {
      tokio::time::sleep(std::time::Duration::from_secs(30)).await;
      Ok(())
    })
    .await;
    canceller.await.unwrap();
    assert_eq!(
      result.unwrap_err().0,
      InstanceError::ModpackInstallInterrupted.to_string()
    );
    assert!(ensure_install_not_cancelled(&id).is_err());
    drop(registered);
    assert!(ensure_install_not_cancelled(&id).is_ok());
  }

  #[tokio::test]
  async fn the_overall_watchdog_stops_precommit_work_and_reports_a_task_failure() {
    let id = format!("games:timeout-{}", uuid::Uuid::new_v4());
    let registered = InstallControlGuard::register_with_timeout(
      &id,
      InstallKind::CampusInstall,
      std::time::Duration::from_millis(20),
    );
    let result: USTBLResult<()> = until_install_cancelled(&id, async {
      std::future::pending::<USTBLResult<()>>().await
    })
    .await;
    let result = map_operation_timeout(
      &registered.control,
      InstanceError::ModpackInstallTaskFailed,
      result,
    );

    assert_eq!(
      result.unwrap_err().0,
      InstanceError::ModpackInstallTaskFailed.to_string()
    );
    assert!(registered.control.timed_out());
    assert!(!registered.control.user_cancel_requested());
    drop(registered);
    assert!(install_control(&id).is_none());
  }

  #[test]
  fn a_timeout_after_the_commit_point_does_not_cancel_the_transaction() {
    let control = InstallControl::new(InstallKind::UpdateApply);
    control.begin_commit().unwrap();

    control.request_timeout();

    assert!(!control.timed_out());
    assert!(!control.cancel_requested());
    assert!(control.begin_commit().is_ok());
  }

  #[tokio::test]
  async fn the_update_cancel_command_only_cancels_an_update_apply() {
    let id = format!("games:update-cancel-{}", uuid::Uuid::new_v4());
    let registered = InstallControlGuard::register_update(&id);

    cancel_modpack_update_apply(id.clone()).await.unwrap();

    assert!(registered.control.user_cancel_requested());
    assert_eq!(
      registered.control.begin_commit().unwrap_err().0,
      InstanceError::ModpackInstallInterrupted.to_string()
    );
    drop(registered);

    let registered = InstallControlGuard::register(&id);
    assert_eq!(
      cancel_modpack_update_apply(id.clone()).await.unwrap_err().0,
      InstanceError::ModpackUpdateBusy.to_string()
    );
    assert!(!registered.control.cancel_requested());
  }

  #[test]
  fn a_resumed_install_keeps_its_control_when_the_old_one_is_dropped() {
    let id = format!("games:resume-{}", uuid::Uuid::new_v4());
    let old = InstallControlGuard::register(&id);
    let new = InstallControlGuard::register(&id);
    drop(old);
    assert!(Arc::ptr_eq(&install_control(&id).unwrap(), &new.control));
    drop(new);
    assert!(install_control(&id).is_none());
  }

  #[tokio::test]
  async fn a_discard_waits_until_the_install_job_releases_the_guard() {
    let root = std::env::temp_dir().join(format!("ustbl-wait-guard-{}", uuid::Uuid::new_v4()));
    let guard = PlanGuard::acquire(&root).unwrap();
    let release = tokio::spawn(async move {
      tokio::time::sleep(std::time::Duration::from_millis(250)).await;
      drop(guard);
    });
    let taken = wait_for_plan_guard(&root).await.unwrap();
    release.await.unwrap();
    assert!(PlanGuard::acquire(&root).is_err());
    drop(taken);
    assert!(PlanGuard::acquire(&root).is_ok());
  }
}

#[cfg(test)]
mod campus_install_record_tests {
  use super::*;

  fn instance_with(root: &Path) -> Instance {
    Instance {
      id: "cloud".into(),
      name: "Pack".into(),
      version_path: root.to_path_buf(),
      ..Default::default()
    }
  }

  #[test]
  fn a_corrupt_install_record_blocks_launch_but_offers_a_recovery_card() {
    let dir = crate::storage::test_support::TempDir::new("campus-record-corrupt");
    let path = campus_install_record(&dir.0);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"corrupt marker").unwrap();

    assert!(has_campus_install(&dir.0));
    let entry = unfinished_campus_install(&instance_with(&dir.0)).unwrap();
    assert_eq!(entry.phase, "failed");
    assert!(entry.resumable);
    assert_eq!(entry.label, "Pack");
    assert_eq!(entry.instance_name, "Pack");
  }

  #[test]
  fn a_missing_install_record_does_not_block_or_create_a_card() {
    let dir = crate::storage::test_support::TempDir::new("campus-record-missing");
    assert!(!has_campus_install(&dir.0));
    assert!(unfinished_campus_install(&instance_with(&dir.0)).is_none());
  }
}
