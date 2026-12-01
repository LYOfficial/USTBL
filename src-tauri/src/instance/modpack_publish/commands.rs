//! Publishing an instance to the campus modpack platform.

use super::cancel::{apply_cancel, cancel_remote, CancelOutcome};
use super::components::plan_components;
use super::job::{begin_discard, is_running, start_monitor, CancellingToken, PublishJob};
use super::manifest::{
  disabled_state_allowed, disk_path, partition_publishable, plan_files, LocalFile, PublishFile,
};
use super::pack::{build_pack, mark_verified, verify_pack};
use super::record::{
  jobs_dir, paths, JobRecord, Phase, RecordedFile, RecordedObject, RecordedPack, RecordedUpload,
  RECORD_SCHEMA,
};
use crate::account::helpers::vustb;
use crate::account::models::AccountInfo;
use crate::error::{USTBLError, USTBLResult};
use crate::file_error::{tag, AtPath};
use crate::instance::helpers::misc::{get_instance_game_config, get_instance_subdir_paths};
use crate::instance::helpers::modpack::base_store;
use crate::instance::helpers::modpack::baseline::{
  canonical_loader_version, hash_file, BaselineLoader, ModpackBaseline, BASELINE_FILE_NAME,
};
use crate::instance::helpers::modpack::multimc::profile::safe_relative;
use crate::instance::helpers::modpack::multimc::snapshot::load_required_snapshot;
use crate::instance::helpers::modpack::text;
use crate::instance::models::misc::{
  Instance, InstanceError, InstanceOrigin, InstanceSubdirType, OriginPlatform,
};
use crate::instance::modpack_update::commands::store_instance;
use crate::instance::modpack_update::commands::{fast_forward, PlanGuard};
use crate::instance::modpack_update::decide::Policy;
use crate::instance::modpack_update::diff::FileKey;
use crate::instance::modpack_update::plan::{compare, scan_cache, Compared};
use crate::instance::modpack_update::release;
use crate::instance::modpack_update::remote::RemoteRule;
use crate::instance::modpack_update::sources::{
  campus_base_remote, campus_client, loader_slug, CAMPUS_API,
};
use crate::storage::{save_json_async, write_json_atomic};
use crate::utils::fs::ensure_no_reparse_point;
use crate::utils::web::build_part_upload_client;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager};

/// Hashes sent per request when asking which the platform lacks.
const MISSING_BATCH: usize = 5000;
/// Hash a few files at once without making a large instance saturate the disk.
const HASH_CONCURRENCY: usize = 4;
/// Part concurrency used on resume, when the record (§9.1) carries none and
/// there is no fresh `POST /versions` response to read it from (§14.1).
pub(super) const DEFAULT_PART_CONCURRENCY: usize = 3;

fn can_publish_modpacks(user_group: &str, modpack_publish_enabled: bool) -> bool {
  modpack_publish_enabled
    || matches!(
      user_group,
      "super_admin" | "admin" | "platform_manager" | "server_manager"
    )
}

/// The UI hides publishing from other accounts, but the permission is checked
/// here too; the platform authenticates the bearer token again.
fn ensure_manager(app: &AppHandle) -> USTBLResult<()> {
  let binding = app.state::<Mutex<AccountInfo>>();
  let account_state = binding.lock()?;
  let account = account_state
    .vustb_account
    .as_ref()
    .ok_or_else(|| USTBLError("请先登录像素北科账号".to_string()))?;
  if can_publish_modpacks(&account.user_group, account.modpack_publish_enabled) {
    Ok(())
  } else {
    Err(USTBLError("当前像素北科账号没有整合包发布权限".to_string()))
  }
}

/// Deleting a whole modpack is for administrators; the platform checks again.
fn ensure_admin(app: &AppHandle) -> USTBLResult<()> {
  let binding = app.state::<Mutex<AccountInfo>>();
  let account_state = binding.lock()?;
  let user_group = account_state
    .vustb_account
    .as_ref()
    .map(|account| account.user_group.as_str())
    .ok_or_else(|| USTBLError("请先登录像素北科账号".to_string()))?;
  if matches!(user_group, "super_admin" | "admin") {
    Ok(())
  } else {
    Err(USTBLError("只有管理员可以删除校内整合包".to_string()))
  }
}

const PROGRESS_EVENT: &str = "modpack-publish:progress";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct CampusLine {
  pub id: i64,
  pub game_version: String,
  pub loader_type: String,
  pub loader_version: String,
  pub version_number: String,
  /// Changelog of the line's newest version. Older platforms leave it out.
  #[serde(default)]
  pub changelog: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct CampusProject {
  pub id: i64,
  pub slug: String,
  pub name: String,
  pub summary: String,
  pub lines: Vec<CampusLine>,
}

fn campus_platform() -> String {
  "campus".into()
}

/// What a recommend slot currently points at: a campus line, or a project on
/// another platform (then only `project_ref` is set).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct CampusRecommendation {
  pub slot: String,
  #[serde(default = "campus_platform")]
  pub platform: String,
  #[serde(default)]
  pub project: Option<CampusProject>,
  #[serde(default, rename(serialize = "line"))]
  pub version: Option<CampusLine>,
  #[serde(default)]
  pub project_ref: Option<String>,
  /// The line of that project the launcher installs.
  #[serde(default)]
  pub game_version: Option<String>,
  #[serde(default)]
  pub loader_type: Option<String>,
}

/// The upload is under way; the task group shows how it goes.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishStarted {
  pub group: String,
  pub job_id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishOutcome {
  pub version_id: i64,
  /// Paths left out on purpose (disabled mods, launcher files).
  pub skipped: Vec<String>,
  /// What happened to the instance's own record of the modpack.
  pub adoption: Adoption,
  /// Files removed locally because the published version deletes them.
  pub locally_deleted: usize,
}

/// Whether the published version became the instance's own baseline. The
/// instance only follows what it provably matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Adoption {
  /// The instance now follows the published version.
  Followed,
  /// The instance follows another modpack and is left that way.
  KeptOther,
  /// The instance shares its game directory, so it cannot own the files.
  NotIsolated,
  /// Files changed while publishing; the next check shows the difference.
  LocalChanged,
  /// The release went out but writing the instance's record failed.
  RecordFailed,
  /// The published version was not adopted because a local deletion failed.
  DeleteFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum AdoptionPhase {
  Deleting,
  Finalizing,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AdoptionPending {
  schema: u32,
  phase: AdoptionPhase,
  paths: Vec<String>,
  origin: InstanceOrigin,
  label: String,
}

const ADOPTION_PENDING_SCHEMA: u32 = 1;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
enum Stage {
  Hashing,
  Packing,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Progress {
  instance_id: String,
  stage: Stage,
  done: usize,
  total: usize,
}

fn report(app: &AppHandle, instance_id: &str, stage: Stage, done: usize, total: usize) {
  let _ = app.emit_to(
    "main",
    PROGRESS_EVENT,
    Progress {
      instance_id: instance_id.to_string(),
      stage,
      done,
      total,
    },
  );
}

/// The server explains refusals in `detail`; pass that on instead of a bare
/// status code. Conflicts also carry a machine readable `code`, and some
/// (such as `UPLOAD_RESTARTED`) carry further fields next to `code`/`message`.
pub(super) async fn failure_detail(response: reqwest::Response) -> (Option<Value>, USTBLError) {
  let status = response.status();
  let body = response.json::<Value>().await.ok();
  let detail = body.and_then(|body| body.get("detail").cloned());
  let message = match &detail {
    Some(Value::String(text)) => Some(text.clone()),
    Some(other) => other
      .get("message")
      .and_then(Value::as_str)
      .map(str::to_string),
    None => None,
  };
  (
    detail,
    USTBLError(message.unwrap_or_else(|| format!("HTTP {status}"))),
  )
}

pub(super) async fn failure_code(response: reqwest::Response) -> (Option<String>, USTBLError) {
  let (detail, error) = failure_detail(response).await;
  let code = detail
    .as_ref()
    .and_then(|detail| detail.get("code"))
    .and_then(Value::as_str)
    .map(str::to_string);
  (code, error)
}

pub(super) async fn failure(response: reqwest::Response) -> USTBLError {
  failure_code(response).await.1
}

pub(super) async fn authed_json(
  app: &AppHandle,
  method: reqwest::Method,
  path: &str,
  body: Option<Value>,
) -> USTBLResult<reqwest::Response> {
  let url = format!("{CAMPUS_API}{path}");
  let client = campus_client(app);
  vustb::send_authenticated_with(app, &client, |client, token| {
    let request = client.request(method.clone(), &url).bearer_auth(token);
    match &body {
      Some(body) => request.json(body),
      None => request,
    }
  })
  .await
}

pub(super) fn instance_of(app: &AppHandle, instance_id: &str) -> USTBLResult<Instance> {
  let binding = app.state::<Mutex<HashMap<String, Instance>>>();
  let state = binding.lock()?;
  Ok(
    state
      .get(instance_id)
      .ok_or(InstanceError::InstanceNotFoundByID)?
      .clone(),
  )
}

/// The publish dialog's gate on open: a component instance whose snapshot is
/// missing or from an older importer fails with `ModpackExportProfileMissing`.
/// Cheap on purpose (no hashing), so it is not part of the instance summary.
#[tauri::command]
pub async fn check_campus_modpack_publishable(
  app: AppHandle,
  instance_id: String,
) -> USTBLResult<()> {
  let instance = instance_of(&app, &instance_id)?;
  load_required_snapshot(&instance.version_path).await?;
  Ok(())
}

#[tauri::command]
pub async fn list_campus_modpack_projects(app: AppHandle) -> USTBLResult<Vec<CampusProject>> {
  let client = campus_client(&app);
  let response = client.get(format!("{CAMPUS_API}/projects")).send().await?;
  if !response.status().is_success() {
    return Err(failure(response).await);
  }
  Ok(response.json().await?)
}

/// Remove a campus modpack with every line and version from the platform.
/// Local instances keep their files; their next update check reports the line
/// as gone.
#[tauri::command]
pub async fn delete_campus_modpack_project(app: AppHandle, project: String) -> USTBLResult<()> {
  ensure_admin(&app)?;
  let response = authed_json(
    &app,
    reqwest::Method::DELETE,
    &format!("/projects/{}", urlencoding::encode(&project)),
    None,
  )
  .await?;
  if !response.status().is_success() {
    return Err(failure(response).await);
  }
  Ok(())
}

/// The file a ticked entry is read from. A mod is listed under its enabled
/// name whichever way it sits on disk; the other variant existing as well would
/// make the choice ambiguous, so that is refused instead of picking one.
fn checked_disk_path(root: &Path, picked: &PublishFile) -> USTBLResult<String> {
  safe_relative(&picked.path)?;
  if !disabled_state_allowed(&picked.path, picked.disabled) {
    return Err(USTBLError(format!(
      "只有 mods 目录下的文件可以以禁用状态发布：{}",
      picked.path
    )));
  }
  if disabled_state_allowed(&picked.path, true)
    && root
      .join(disk_path(&picked.path, !picked.disabled))
      .exists()
  {
    return Err(USTBLError(format!(
      "{} 的启用和禁用文件同时存在，请删掉其中一个再发布",
      picked.path
    )));
  }
  Ok(disk_path(&picked.path, picked.disabled))
}

/// Keep the result in selection order, but report each file as soon as it finishes.
async fn hash_selection<F>(
  root: &Path,
  selected: &[PublishFile],
  mut on_file: F,
) -> USTBLResult<Vec<LocalFile>>
where
  F: FnMut(usize),
{
  let mut pending =
    futures::stream::iter(selected.iter().cloned().enumerate().map(|(index, picked)| {
      let root = root.to_path_buf();
      async move {
        let file = tokio::task::spawn_blocking(move || {
          let on_disk = checked_disk_path(&root, &picked)?;
          let path = root.join(on_disk);
          ensure_no_reparse_point(&root, &path).rooted(&root)?;
          let (sha1, size) = hash_file(&path).rooted(&root)?;
          Ok::<LocalFile, USTBLError>(LocalFile {
            path: picked.path,
            key: FileKey { sha1, size },
            disabled: picked.disabled,
            once: picked.once,
          })
        })
        .await
        .map_err(|e| USTBLError(e.to_string()))??;
        Ok::<(usize, LocalFile), USTBLError>((index, file))
      }
    }))
    .buffer_unordered(HASH_CONCURRENCY);
  let mut indexed = Vec::with_capacity(selected.len());
  let mut completed = 0;
  while let Some(result) = pending.next().await {
    let (index, file) = result?;
    indexed.push((index, file));
    completed += 1;
    on_file(completed);
  }
  indexed.sort_unstable_by_key(|(index, _)| *index);
  Ok(indexed.into_iter().map(|(_, file)| file).collect())
}

/// A file of the line's current release, as the publish tree needs it.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviousFile {
  pub path: String,
  #[serde(default)]
  pub sha1: String,
  #[serde(default)]
  pub size: u64,
  #[serde(default)]
  pub disabled: bool,
  #[serde(default)]
  pub once: bool,
}

/// What the line's current release lists: the starting point of the publish
/// tree. Rules come back exactly as published.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviousRelease {
  #[serde(default)]
  pub files: Vec<PreviousFile>,
  #[serde(default)]
  pub rules: Vec<RemoteRule>,
  #[serde(default)]
  pub rules_manifest: bool,
  #[serde(default)]
  pub version_id: Option<String>,
  #[serde(default)]
  pub project_id: Option<String>,
}

/// The files and rules the line's current release lists, so the publish dialog
/// starts from them. `None` when the project has no release on this line; any
/// other failure is an error, since publishing on top of a guess would lose rules.
pub async fn fetch_campus_modpack_previous_release(
  app: AppHandle,
  instance_id: String,
  project: String,
) -> USTBLResult<Option<PreviousRelease>> {
  if !is_project_slug(&project) {
    return Err(InstanceError::ModpackUpdateUnsupported.into());
  }
  let instance = instance_of(&app, &instance_id)?;
  let loader_type =
    loader_slug(instance.mod_loader.loader_type).ok_or(InstanceError::ModpackUpdateUnsupported)?;
  let response = campus_client(&app)
    .get(format!(
      "{CAMPUS_API}/projects/{project}/lines/{}/{loader_type}",
      instance.version
    ))
    .send()
    .await?;
  if response.status() == reqwest::StatusCode::NOT_FOUND {
    return Ok(None);
  }
  if !response.status().is_success() {
    return Err(failure(response).await);
  }
  let body: Value = response.json().await?;
  let mut release = previous_release_of(&body["manifest"])?;
  release.version_id = body["id"].as_i64().map(|id| id.to_string());
  Ok(Some(release))
}

fn previous_release_of(manifest: &Value) -> USTBLResult<PreviousRelease> {
  serde_json::from_value(manifest.clone())
    .map_err(|_| InstanceError::ModpackUpdateRemoteInvalid.into())
}

/// The publish tree's starting state, and what the files differ in from the
/// line's current release (`previous`, `None` for a new project or a line
/// without a release; then every file is an addition).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishTree {
  #[serde(flatten)]
  pub defaults: super::defaults::PublishDefaults,
  pub changes: Vec<super::changes::PublishChange>,
  pub previous: Option<PreviousRelease>,
}

#[tauri::command]
pub async fn prepare_campus_modpack_publish_tree(
  app: AppHandle,
  instance_id: String,
  project: Option<String>,
) -> USTBLResult<PublishTree> {
  let instance = instance_of(&app, &instance_id)?;
  let root = instance.version_path.clone();
  let previous = match project {
    Some(project) => {
      fetch_campus_modpack_previous_release(app.clone(), instance_id, project.clone())
        .await?
        .map(|mut release| {
          release.project_id = Some(project);
          release
        })
    }
    None => None,
  };
  let list = tokio::task::spawn_blocking(move || {
    crate::instance::helpers::modpack::export::list_files(&instance)
  })
  .await
  .map_err(|error| USTBLError(error.to_string()))??;
  let suggested = list
    .suggested
    .iter()
    .filter_map(|entry| {
      Some(super::defaults::SuggestedEntry {
        path: entry.path.clone(),
        kind: match entry.kind.as_str() {
          "file" => crate::instance::modpack_update::remote::RuleKind::File,
          "dir" => crate::instance::modpack_update::remote::RuleKind::Dir,
          _ => return None,
        },
      })
    })
    .collect::<Vec<_>>();
  let defaults = super::defaults::create_initial_model(&list.all, previous.as_ref(), &suggested);
  let baseline = ModpackBaseline::load(&root).await.ok();
  let files = defaults.files.clone();
  let listed = previous.clone();
  let changes = tokio::task::spawn_blocking(move || {
    let ignored = super::changes::locally_ignored(&root, baseline.as_ref());
    super::changes::classify(&root, scan_cache(), &files, listed.as_ref(), &ignored)
  })
  .await
  .map_err(|error| USTBLError(error.to_string()))??;
  Ok(PublishTree {
    defaults,
    changes,
    previous,
  })
}

/// The line diff of one file from the previous release's text to the file on
/// disk. Without hunks, `unavailable` says why; the tree then only says the
/// content differs.
#[tauri::command]
pub async fn diff_campus_modpack_publish_file(
  app: AppHandle,
  instance_id: String,
  path: String,
  previous_sha1: String,
  previous_version_id: String,
  previous_project_id: String,
) -> USTBLResult<super::changes::PublishFileDiff> {
  if !valid_publish_diff_inputs(
    &path,
    &previous_sha1,
    &previous_version_id,
    &previous_project_id,
  ) {
    return Err(InstanceError::ModpackUpdateUnsupported.into());
  }
  let instance = instance_of(&app, &instance_id)?;
  let root = instance.version_path.clone();
  let local_path = root.join(&path);
  let disabled_path = root.join(format!(
    "{path}{}",
    crate::instance::modpack_update::diff::DISABLED_SUFFIX
  ));
  let size = [local_path, disabled_path]
    .iter()
    .find_map(|file| std::fs::metadata(file).ok().map(|meta| meta.len()));
  if !text::is_text_path(&path, &[]) || size.is_none_or(|size| size > text::MAX_TEXT_SIZE as u64) {
    return tokio::task::spawn_blocking(move || {
      super::changes::file_diff(&root, &path, &previous_sha1)
    })
    .await
    .map_err(|error| USTBLError(error.to_string()))?;
  }
  if crate::instance::helpers::modpack::base_store::load(&root, &previous_sha1.to_lowercase())?
    .is_none()
  {
    match crate::instance::modpack_update::commands::recover_publish_base(
      &app,
      &instance,
      &previous_project_id,
      &previous_version_id,
      &path,
      &previous_sha1,
    )
    .await
    {
      Ok(Some(())) | Ok(None) => {}
      Err(_) => return Err(InstanceError::ModpackPublishPreviousUnavailable.into()),
    }
  }
  tokio::task::spawn_blocking(move || super::changes::file_diff(&root, &path, &previous_sha1))
    .await
    .map_err(|error| USTBLError(error.to_string()))?
}

fn is_sha1(value: &str) -> bool {
  value.len() == 40 && value.chars().all(|c| c.is_ascii_hexdigit())
}

fn is_project_slug(value: &str) -> bool {
  !value.is_empty()
    && value
      .chars()
      .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn valid_publish_diff_inputs(path: &str, sha1: &str, version_id: &str, project_id: &str) -> bool {
  safe_relative(path).is_ok()
    && is_sha1(sha1)
    && !version_id.is_empty()
    && version_id.chars().all(|c| c.is_ascii_digit())
    && is_project_slug(project_id)
}

#[derive(Debug, Clone, Deserialize)]
pub struct NewProject {
  pub name: String,
  #[serde(default)]
  pub summary: String,
}

/// `None` when nothing is recommended in the slot (or the slot does not exist).
#[tauri::command]
pub async fn fetch_campus_modpack_recommendation(
  app: AppHandle,
  slot: String,
) -> USTBLResult<Option<CampusRecommendation>> {
  let client = campus_client(&app);
  let response = client
    .get(format!("{CAMPUS_API}/recommend/{slot}"))
    .send()
    .await?;
  if response.status() == reqwest::StatusCode::NOT_FOUND {
    return Ok(None);
  }
  if !response.status().is_success() {
    return Err(failure(response).await);
  }
  Ok(Some(response.json().await?))
}

/// The hashes among `hashes` the platform holds no content for.
async fn find_missing(app: &AppHandle, hashes: &[String]) -> USTBLResult<HashSet<String>> {
  let mut missing = HashSet::new();
  for batch in hashes.chunks(MISSING_BATCH) {
    let response = authed_json(
      app,
      reqwest::Method::POST,
      "/missing",
      Some(json!({ "sha1s": batch })),
    )
    .await?;
    if !response.status().is_success() {
      return Err(failure(response).await);
    }
    let body: Value = response.json().await?;
    missing.extend(
      body["missing"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(str::to_string)),
    );
  }
  Ok(missing)
}

/// Publish the selected files of an instance as the new version of its line:
/// either of an existing project or of a new one the platform names.
#[tauri::command]
pub async fn publish_campus_modpack(
  app: AppHandle,
  instance_id: String,
  project: Option<String>,
  new_project: Option<NewProject>,
  version_number: String,
  changelog: String,
  files: Vec<PublishFile>,
  rules: Vec<RemoteRule>,
) -> USTBLResult<PublishStarted> {
  ensure_manager(&app)?;
  if project.is_some() == new_project.is_some() {
    return Err(InstanceError::ModpackUpdateUnsupported.into());
  }
  if let Some(project) = &project {
    if !is_slug(project) {
      return Err(InstanceError::ModpackUpdateUnsupported.into());
    }
  }
  let job_id = uuid::Uuid::new_v4().simple().to_string();
  let dir = jobs_dir();
  let prepared = prepare(
    &app,
    &instance_id,
    &job_id,
    &dir,
    project,
    new_project,
    version_number,
    changelog,
    files,
    rules,
  )
  .await;
  let (record, concurrency) = match prepared {
    Ok(result) => result,
    Err(error) => {
      JobRecord::remove(&dir, &job_id);
      return Err(error);
    }
  };

  // A client of its own, with none of the launcher's auth or redirect
  // behavior, since it talks straight to the cloud drive's signed URLs.
  let uploader = build_part_upload_client(&app);
  let version_id = record.version_id;
  // From here on the upload runs in the background, on the task list.
  let started = PublishJob {
    app: app.clone(),
    uploader,
    record,
    // §14.1: a fresh publish's first upload round uses `POST /versions`'s
    // own concurrency; `upload_pack` takes it for that round and falls
    // back to `GET /uploads/{id}`'s value on every later one, same as a
    // resumed job does from its very first round.
    concurrency: Some(concurrency),
  }
  .start();
  match started {
    Ok(group) => Ok(PublishStarted { group, job_id }),
    Err(error) => {
      let _ = authed_json(
        &app,
        reqwest::Method::DELETE,
        &format!("/versions/{version_id}"),
        None,
      )
      .await;
      JobRecord::remove(&dir, &job_id);
      Err(error)
    }
  }
}

/// Two ticked entries for one path (case folded) would leave the manifest to
/// whichever the sort kept, so they are refused instead.
fn reject_duplicates(files: &[PublishFile]) -> USTBLResult<()> {
  let mut seen = HashSet::new();
  for file in files {
    if !seen.insert(file.path.to_lowercase()) {
      return Err(USTBLError(format!("{} 被重复选择", file.path)));
    }
  }
  Ok(())
}

fn is_slug(value: &str) -> bool {
  !value.is_empty()
    && value
      .chars()
      .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Everything before the background part: scan, ask what the platform lacks,
/// build the delta pack and open the version. Leaves the record on disk.
#[allow(clippy::too_many_arguments)]
async fn prepare(
  app: &AppHandle,
  instance_id: &str,
  job_id: &str,
  dir: &Path,
  project: Option<String>,
  new_project: Option<NewProject>,
  version_number: String,
  changelog: String,
  files: Vec<PublishFile>,
  rules: Vec<RemoteRule>,
) -> USTBLResult<(JobRecord, usize)> {
  let instance = instance_of(app, instance_id)?;
  let root = instance.version_path.clone();
  let loader_type =
    loader_slug(instance.mod_loader.loader_type).ok_or(InstanceError::ModpackUpdateUnsupported)?;
  let job_paths = paths(dir, job_id)?;

  // A component instance without a usable snapshot cannot be published; fail
  // before hashing every selected file (the publish dialog checks this on open
  // with `check_campus_modpack_publishable`, this guard is the backstop).
  let snapshot = load_required_snapshot(&root).await?;

  reject_duplicates(&files)?;
  for rule in &rules {
    safe_relative(&rule.path)?;
  }
  let (files, skipped) = partition_publishable(files, &instance.name);
  let total = files.len();
  report(app, instance_id, Stage::Hashing, 0, total);
  let hashed = hash_selection(&root, &files, |done| {
    report(app, instance_id, Stage::Hashing, done, total);
  })
  .await?;
  report(app, instance_id, Stage::Hashing, total, total);
  let mut plan = plan_files(hashed, rules, &instance.name);
  plan.skipped.extend(skipped);
  plan.skipped.sort();
  // A version may list no file at all when it only deletes or ignores.
  if plan.files.is_empty() && plan.rules.is_empty() {
    return Err(USTBLError("没有可发布的文件".into()));
  }
  if let Some(snapshot) = snapshot {
    let libraries_dir =
      get_instance_subdir_paths(app, &instance, &[&InstanceSubdirType::Libraries])
        .ok_or(InstanceError::InstanceNotFoundByID)?
        .remove(0);
    // The patches are written here and stay until the job is over.
    let work = job_paths.work.clone();
    plan.components = Some(
      tokio::task::spawn_blocking(move || plan_components(&snapshot, &libraries_dir, &work))
        .await
        .map_err(|e| USTBLError(e.to_string()))??,
    );
  }

  // The published version of this line the new one replaces.
  let parent_version_id = match &project {
    None => None,
    Some(project) => {
      let current = campus_client(app)
        .get(format!(
          "{CAMPUS_API}/projects/{project}/lines/{}/{loader_type}",
          instance.version
        ))
        .send()
        .await?;
      match current.status() {
        reqwest::StatusCode::NOT_FOUND => None,
        status if status.is_success() => current.json::<Value>().await?["id"].as_i64(),
        _ => return Err(failure(current).await),
      }
    }
  };

  // Only what the platform does not hold goes into the pack.
  let all_objects = plan.objects(&root);
  let hashes: Vec<String> = all_objects.keys().cloned().collect();
  let missing = find_missing(app, &hashes).await?;
  let needed: Vec<_> = all_objects
    .values()
    .filter(|object| missing.contains(&object.sha1))
    .cloned()
    .collect();
  let pack = if needed.is_empty() {
    None
  } else {
    report(app, instance_id, Stage::Packing, 0, 1);
    fs::create_dir_all(dir).at(dir)?;
    let (objects, target, pack_root) = (needed.clone(), job_paths.pack.clone(), root.clone());
    tokio::task::spawn_blocking(move || build_pack(&objects, &target, &pack_root))
      .await
      .map_err(|e| USTBLError(e.to_string()))??;
    // §13.2: the self-check runs before anything is sent to the platform, so
    // a bad local pack never opens a version or an upload session that would
    // then need to be torn down again (no `POST /versions` has happened yet
    // at this point, so there is nothing on the platform to clean up). The
    // pack is new, so its sha1 is whatever this read finds.
    let check_path = job_paths.pack.clone();
    let built = tokio::task::spawn_blocking(move || verify_pack(&check_path, None))
      .await
      .map_err(|e| USTBLError(e.to_string()))??;
    // This process just verified these bytes; the upload's ensure_pack can
    // skip reading the pack back while the file is untouched.
    if let Ok(meta) = tokio::fs::metadata(&job_paths.pack).await {
      if let Ok(modified) = meta.modified() {
        mark_verified(&job_paths.pack, meta.len(), modified);
      }
    }
    report(app, instance_id, Stage::Packing, 1, 1);
    Some(RecordedPack {
      sha1: built.sha1,
      size: built.size,
    })
  };

  let created = authed_json(
    app,
    reqwest::Method::POST,
    "/versions",
    Some(json!({
      "project": project,
      "new_project": new_project.as_ref().map(|new| json!({ "name": new.name, "summary": new.summary })),
      "game_version": instance.version,
      "loader_type": loader_type,
      "loader_version": canonical_loader_version(
        instance.mod_loader.loader_type,
        &instance.mod_loader.version
      ),
      "version_number": version_number,
      "changelog": changelog,
      "parent_version_id": parent_version_id,
      "manifest": plan.manifest(),
      "pack": pack.as_ref().map(|pack| json!({ "sha1": pack.sha1, "size": pack.size })),
    })),
  )
  .await?;
  if !created.status().is_success() {
    let (code, error) = failure_code(created).await;
    return Err(if code.as_deref() == Some("PARENT_MISMATCH") {
      InstanceError::ModpackPublishStale.into()
    } else {
      error
    });
  }
  let body: Value = created.json().await?;
  let version_id = body["id"]
    .as_i64()
    .ok_or_else(|| USTBLError("平台返回了无法识别的版本".into()))?;
  let upload = body["upload"].as_object().and_then(|upload| {
    Some(RecordedUpload {
      id: upload.get("id")?.as_str()?.to_string(),
      part_size: upload.get("part_size")?.as_u64()?,
      part_count: u32::try_from(upload.get("part_count")?.as_u64()?).ok()?,
      generation: u32::try_from(upload.get("generation")?.as_u64()?).ok()?,
    })
  });
  if let (Some(pack), Some(upload)) = (&pack, &upload) {
    super::job::validate_upload_parts(pack.size, upload.part_size, upload.part_count)?;
  }
  // §14.1: the server's call, fresh for this run; not part of the persisted
  // record (§9.1), so a resumed job falls back to the suggested default.
  let concurrency = body["upload"]["concurrency"]
    .as_u64()
    .map_or(DEFAULT_PART_CONCURRENCY, |n| n as usize);
  let slug = body["project_slug"]
    .as_str()
    .or(project.as_deref())
    .unwrap_or_default()
    .to_string();
  // The task card shows the project's display name, not the generated slug.
  let project_name = match &new_project {
    Some(new) => Some(new.name.clone()),
    None => {
      let mut name = None;
      if let Some(project) = &project {
        if let Ok(response) = campus_client(app)
          .get(format!("{CAMPUS_API}/projects/{project}"))
          .send()
          .await
        {
          if response.status().is_success() {
            name = response
              .json::<Value>()
              .await
              .ok()
              .and_then(|body| body["name"].as_str().map(str::to_string));
          }
        }
      }
      Some(name.unwrap_or_else(|| slug.clone()))
    }
  };

  let record = JobRecord {
    schema: RECORD_SCHEMA,
    id: job_id.to_string(),
    phase: Phase::Uploading,
    error: None,
    created_at: chrono::Utc::now().timestamp_millis(),
    instance_id: instance_id.to_string(),
    instance_name: instance.shown_name().to_string(),
    project_slug: slug,
    project_name,
    version_id,
    version_number,
    files: plan
      .files
      .iter()
      .map(|file| RecordedFile {
        path: file.path.clone(),
        sha1: file.key.sha1.clone(),
        size: file.key.size,
      })
      .collect(),
    mmc_pack: plan.components.as_ref().map(|c| c.mmc_pack.clone()),
    skipped: plan.skipped.clone(),
    objects: needed.iter().map(RecordedObject::from).collect(),
    pack,
    upload,
  };
  if pack_without_upload(&record) {
    let _ = authed_json(
      app,
      reqwest::Method::DELETE,
      &format!("/versions/{version_id}"),
      None,
    )
    .await;
    return Err(USTBLError("平台没有为增量包开启上传".into()));
  }
  if let Err(error) = record.save(dir) {
    let _ = authed_json(
      app,
      reqwest::Method::DELETE,
      &format!("/versions/{version_id}"),
      None,
    )
    .await;
    return Err(error);
  }
  Ok((record, concurrency))
}

/// A pack was promised but the platform opened no session for it.
fn pack_without_upload(record: &JobRecord) -> bool {
  record.pack.is_some() && record.upload.is_none()
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnfinishedPublish {
  pub job_id: String,
  pub instance_id: String,
  pub instance_name: String,
  pub project_slug: String,
  pub version_number: String,
  pub phase: Phase,
  pub error: Option<String>,
  /// §3.2.3: whether "继续" may be offered; a terminal failure only gets
  /// "放弃" (v3 §8.4).
  pub resumable: bool,
  pub created_at: i64,
}

/// Local publish records that need the user's attention (§3.2.3): an
/// interrupted upload, a failed publish, or a platform-side publish whose
/// watch is not on the task list right now. A record with a task group
/// running shows there instead and never appears here.
#[tauri::command]
pub fn list_campus_modpack_publish_jobs() -> Vec<UnfinishedPublish> {
  JobRecord::list(&jobs_dir())
    .into_iter()
    .filter(|record| !is_running(&record.id))
    .map(|record| UnfinishedPublish {
      resumable: record.resumable(),
      job_id: record.id,
      instance_id: record.instance_id,
      instance_name: record.instance_name,
      project_slug: record.project_slug,
      version_number: record.version_number,
      phase: record.phase,
      error: record.error,
      created_at: record.created_at,
    })
    .collect()
}

/// Continue an interrupted publish with what the platform already has.
#[tauri::command]
pub async fn resume_campus_modpack_publish(
  app: AppHandle,
  job_id: String,
) -> USTBLResult<PublishStarted> {
  ensure_manager(&app)?;
  // Held from before the record is read until the task group is running:
  // a cancel cleanup that is still on the wire (or a discard in flight)
  // must never interleave with this start. Once the group runs, `ACTIVE`
  // takes over the duplicate protection and the token may go.
  let _cancelling = CancellingToken::take(&job_id)
    .ok_or_else(|| USTBLError("取消处理尚未完成，请稍后再试".into()))?;
  let record = JobRecord::load(&jobs_dir(), &job_id)?;
  let uploader = build_part_upload_client(&app);
  let group = PublishJob {
    app,
    uploader,
    record,
    // §9.1: the record never carries a concurrency; `upload_pack`
    // reconciles and takes `GET /uploads/{id}`'s value for every round of
    // a resumed job instead.
    concurrency: None,
  }
  .start()?;
  Ok(PublishStarted { group, job_id })
}

/// Give an unfinished publish up: the version is dropped on the platform and
/// the local leftovers are removed — but only once the platform confirms the
/// version is gone. The decision is the shared one in `cancel.rs`, the same
/// the task card's cancel makes (§3.2): a version the platform still owns
/// keeps its record and gets its watch back instead of being abandoned.
#[tauri::command]
pub async fn discard_campus_modpack_publish(app: AppHandle, job_id: String) -> USTBLResult<()> {
  ensure_manager(&app)?;
  // Held from before the remote request until the action — and the watch
  // it may start — is fully done: a second discard, a resume, or the
  // guard's own cleanup can never slip in while this one is on the wire
  // and race the record or the restarted task.
  let _cancelling = begin_discard(&job_id)?;
  let dir = jobs_dir();
  let version_id = JobRecord::load(&dir, &job_id)?.version_id;
  let remote = cancel_remote(&app, version_id).await;
  // The shared action, identical to the one the task card's cancel runs:
  // the record it applies to is re-read from disk now that the remote
  // answer is in, and the watch — when the platform turns out to own the
  // version — only ever starts from the freshly saved one.
  match apply_cancel(&dir, &job_id, remote, |record| start_monitor(&app, record)) {
    CancelOutcome::Removed | CancelOutcome::Watching => Ok(()),
    CancelOutcome::Kept(reason) | CancelOutcome::RecordKept(reason) => Err(reason),
  }
}

/// After publishing, the instance follows the new version when the update
/// side would call it a fast forward: the same decision, run against the
/// version the platform now lists. When that holds, record it as the
/// instance's baseline, so the first check does not offer the publisher their
/// own release.
pub(super) async fn adopt_published(
  app: &AppHandle,
  instance: &Instance,
  project: &str,
  version_id: i64,
  version_number: &str,
) -> (Adoption, usize) {
  let result = async {
    if read_adoption_pending(&instance.version_path)?.is_some() {
      settle_adoption(app, &instance.id).await?;
    }
    let current = {
      let binding = app.state::<Mutex<HashMap<String, Instance>>>();
      let state = binding.lock()?;
      state
        .get(&instance.id)
        .cloned()
        .ok_or(InstanceError::InstanceNotFoundByID)?
    };
    try_adopt(app, &current, project, version_id, version_number).await
  }
  .await;
  match result {
    Ok(result) => result,
    Err(error) => {
      // The release itself succeeded; a failed record only means the next
      // check compares the instance with it the ordinary way.
      log::warn!("Could not record the published version: {error:?}");
      (Adoption::RecordFailed, 0)
    }
  }
}
fn may_follow(
  origin: Option<&InstanceOrigin>,
  project: &str,
  game_version: &str,
  loader_type: crate::instance::models::misc::ModLoaderType,
) -> bool {
  match origin {
    None => true,
    // A local import follows nothing, so it has no identity to keep.
    Some(origin) if origin.platform == OriginPlatform::Local => true,
    Some(origin) => {
      origin.platform == OriginPlatform::Campus
        && origin.project_id == project
        && origin.game_version == game_version
        && origin.loader_type == loader_type
    }
  }
}

/// Where publishing leaves the instance's identity, given what followed before
/// and whether the platform confirmed the previous project is gone. This is the
/// whole decision of [`try_adopt`] that does not touch the disk.
fn adopt_action(
  origin: Option<&InstanceOrigin>,
  project: &str,
  game_version: &str,
  loader_type: crate::instance::models::misc::ModLoaderType,
  previous_project_gone: bool,
) -> Adoption {
  if !may_follow(origin, project, game_version, loader_type) {
    let stale_campus = matches!(origin, Some(o) if o.platform == OriginPlatform::Campus);
    if !(stale_campus && previous_project_gone) {
      return Adoption::KeptOther;
    }
  }
  Adoption::Followed
}

/// A publish can adopt a version while applying only its explicit delete rules
/// to the publisher's disk. Other local changes must still prevent adoption.
fn is_fast_forward_after_delete_rules(
  compared: &Compared,
  remote: &crate::instance::modpack_update::remote::RemoteModpack,
) -> bool {
  compared.both_variants.is_empty()
    && fast_forward(
      compared
        .diff
        .changes
        .iter()
        .chain(&compared.diff.auto_merged)
        .filter(|change| {
          !(change.kind == crate::instance::modpack_update::diff::ChangeKind::Delete
            && remote.policy_of(&change.path) == Policy::Delete)
        }),
      compared.diff.conflicts.len(),
      false,
    )
}

#[cfg(test)]
fn is_fast_forward(compared: &Compared) -> bool {
  compared.both_variants.is_empty()
    && fast_forward(
      compared
        .diff
        .changes
        .iter()
        .chain(&compared.diff.auto_merged),
      compared.diff.conflicts.len(),
      false,
    )
}

fn publish_delete_paths(
  root: &Path,
  compared: &Compared,
  remote: &crate::instance::modpack_update::remote::RemoteModpack,
) -> USTBLResult<Vec<String>> {
  let mut paths = Vec::new();
  for change in compared.diff.changes.iter().filter(|change| {
    change.kind == crate::instance::modpack_update::diff::ChangeKind::Delete
      && remote.policy_of(&change.path) == Policy::Delete
  }) {
    safe_relative(&change.path)?;
    for path in [
      change.path.clone(),
      format!(
        "{}{}",
        change.path,
        crate::instance::modpack_update::diff::DISABLED_SUFFIX
      ),
    ] {
      if root.join(&path).is_file() {
        paths.push(path);
      }
    }
  }
  Ok(paths)
}

fn adopt_pending_path(root: &Path) -> PathBuf {
  root.join(".ustbl-update").join("adopt-pending.json")
}

fn staged_adopt_baseline(root: &Path) -> PathBuf {
  root.join(".ustbl-update").join("adopt-baseline.json")
}

fn staged_adopt_release(root: &Path) -> PathBuf {
  root.join(".ustbl-update").join("adopt-release.json")
}

fn ensure_publish_path(root: &Path, path: &Path) -> USTBLResult<()> {
  ensure_no_reparse_point(root, path).map_err(|error| tag(error, path, Some(root)).into())
}

fn read_adoption_pending(root: &Path) -> USTBLResult<Option<AdoptionPending>> {
  let path = adopt_pending_path(root);
  ensure_publish_path(root, &path)?;
  match fs::read(&path) {
    Ok(bytes) => {
      let pending = serde_json::from_slice::<AdoptionPending>(&bytes)
        .map_err(|error| io_invalid_data(error, &path, root))?;
      if pending.schema != ADOPTION_PENDING_SCHEMA {
        return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
      }
      Ok(Some(pending))
    }
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
    Err(error) => Err(tag(error, &path, Some(root)).into()),
  }
}

fn io_invalid_data(error: serde_json::Error, path: &Path, root: &Path) -> USTBLError {
  tag(
    std::io::Error::new(std::io::ErrorKind::InvalidData, error),
    path,
    Some(root),
  )
  .into()
}

fn write_adoption_pending(root: &Path, pending: &AdoptionPending) -> USTBLResult<()> {
  let path = adopt_pending_path(root);
  ensure_publish_path(root, &path)?;
  write_json_atomic(&path, pending)?;
  Ok(())
}

fn clear_adoption_pending(root: &Path) {
  for path in [
    staged_adopt_baseline(root),
    staged_adopt_release(root),
    adopt_pending_path(root),
  ] {
    if ensure_publish_path(root, &path).is_err() {
      continue;
    }
    if let Err(error) = fs::remove_file(&path) {
      if error.kind() != std::io::ErrorKind::NotFound {
        log::warn!("Could not clear publish adoption staging {path:?}: {error}");
      }
    }
  }
}

fn restore_publish_deletes(root: &Path, paths: &[String]) -> USTBLResult<()> {
  let backup = root.join(".ustbl-update").join("publish-deleted");
  ensure_publish_path(root, &backup)?;
  for path in paths.iter().rev() {
    safe_relative(path)?;
    let source = root.join(path);
    let saved = backup.join(path);
    ensure_publish_path(root, &source)?;
    ensure_publish_path(root, &saved)?;
    if source.exists() {
      continue;
    }
    if let Some(parent) = source.parent() {
      ensure_publish_path(root, parent)?;
      fs::create_dir_all(parent).at_in(parent, root)?;
    }
    fs::copy(&saved, &source)
      .at_in(&saved, root)
      .map_err(USTBLError::from)?;
  }
  Ok(())
}

fn install_staged_record(staged: &Path, target: &Path, root: &Path) -> USTBLResult<()> {
  ensure_publish_path(root, staged)?;
  ensure_publish_path(root, target)?;
  if staged.exists() {
    fs::rename(staged, target).at_in(staged, root)?;
  }
  if !target.is_file() {
    return Err(
      tag(
        std::io::Error::new(std::io::ErrorKind::NotFound, "adoption record is missing"),
        target,
        Some(root),
      )
      .into(),
    );
  }
  Ok(())
}

async fn commit_adoption_identity<F, Fut>(
  root: &Path,
  pending: &AdoptionPending,
  write_identity: F,
) -> USTBLResult<()>
where
  F: FnOnce(InstanceOrigin, String) -> Fut,
  Fut: std::future::Future<Output = USTBLResult<()>>,
{
  write_identity(pending.origin.clone(), pending.label.clone()).await?;
  clear_adoption_pending(root);
  Ok(())
}

/// Converge an interrupted adoption. Deletion is undone only while the marker
/// says `Deleting`; once finalization starts, the identity write is the commit.
pub(crate) async fn settle_adoption(app: &AppHandle, instance_id: &str) -> USTBLResult<()> {
  let instance = {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    let state = binding.lock()?;
    state
      .get(instance_id)
      .cloned()
      .ok_or(InstanceError::InstanceNotFoundByID)?
  };
  let root = instance.version_path;
  let Some(pending) = read_adoption_pending(&root)? else {
    return Ok(());
  };
  if pending.phase == AdoptionPhase::Deleting {
    restore_publish_deletes(&root, &pending.paths)?;
    clear_adoption_pending(&root);
    return Ok(());
  }

  // Check every final target before replacing any of the adoption records.
  ensure_publish_path(
    &root,
    &root.join(crate::instance::constants::INSTANCE_CFG_FILE_NAME),
  )?;
  ensure_publish_path(&root, &root.join(BASELINE_FILE_NAME))?;
  ensure_publish_path(&root, &root.join(release::meta_name()))?;
  install_staged_record(
    &staged_adopt_baseline(&root),
    &root.join(BASELINE_FILE_NAME),
    &root,
  )?;
  let baseline = ModpackBaseline::load(&root).await?;
  if let Err(error) = base_store::sync(&root, &baseline.files) {
    log::warn!("Could not cache adopted text baselines: {error}");
  }
  install_staged_record(
    &staged_adopt_release(&root),
    &root.join(release::meta_name()),
    &root,
  )?;
  commit_adoption_identity(&root, &pending, |origin, label| async move {
    store_instance(app, instance_id, move |stored| {
      adopt_instance_identity(stored, origin, label);
    })
    .await
  })
  .await?;
  clear_adoption_pending(&root);
  Ok(())
}

/// Back up every target before removing any of them. The directory is private
/// to publishing and never shares the update transaction's last-backup area.
#[cfg(test)]
fn backup_and_delete_publish_files(root: &Path, paths: &[String]) -> USTBLResult<usize> {
  backup_and_delete_publish_files_inner(root, paths, false)
}

fn backup_and_delete_publish_files_for_adoption(
  root: &Path,
  paths: &[String],
) -> USTBLResult<usize> {
  backup_and_delete_publish_files_inner(root, paths, true)
}

fn backup_and_delete_publish_files_inner(
  root: &Path,
  paths: &[String],
  current_adoption: bool,
) -> USTBLResult<usize> {
  if paths.is_empty() {
    return Ok(0);
  }
  let backup = root.join(".ustbl-update").join("publish-deleted");
  ensure_publish_path(root, &adopt_pending_path(root))?;
  ensure_publish_path(root, &backup)?;
  if !current_adoption && adopt_pending_path(root).exists() {
    return Err(InstanceError::ModpackUpdateBusy.into());
  }
  for path in paths {
    safe_relative(path)?;
    ensure_publish_path(root, &root.join(path))?;
    ensure_publish_path(root, &backup.join(path))?;
  }
  if backup.exists() {
    fs::remove_dir_all(&backup).at_in(&backup, root)?;
  }
  for path in paths {
    let source = root.join(path);
    let target = backup.join(path);
    if let Some(parent) = target.parent() {
      ensure_publish_path(root, parent)?;
      fs::create_dir_all(parent).at_in(parent, root)?;
    }
    ensure_publish_path(root, &source)?;
    ensure_publish_path(root, &target)?;
    fs::copy(&source, &target).at_in(&source, root)?;
  }
  for path in paths {
    let source = root.join(path);
    ensure_publish_path(root, &source)?;
    if let Err(error) = fs::remove_file(&source) {
      log::warn!("Could not remove published delete target {path}: {error}");
      if let Err(restore_error) = restore_publish_deletes(root, paths) {
        log::error!("Could not restore published delete targets: {restore_error:?}");
      } else if adopt_pending_path(root).exists() {
        clear_adoption_pending(root);
      }
      return Err(tag(error, &root.join(path), Some(root)).into());
    }
  }
  Ok(paths.len())
}

async fn try_adopt(
  app: &AppHandle,
  instance: &Instance,
  project: &str,
  version_id: i64,
  version_number: &str,
) -> USTBLResult<(Adoption, usize)> {
  let loader_type = instance.mod_loader.loader_type;
  // A local import has no source to keep: it adopts like an instance without one.
  let origin = instance
    .origin
    .as_ref()
    .filter(|origin| origin.platform != OriginPlatform::Local);
  // Only ask the platform when the instance follows another campus project;
  // any answer but a confirmed deletion keeps the identity.
  let gone = match origin {
    Some(o)
      if o.platform == OriginPlatform::Campus
        && !may_follow(origin, project, &instance.version, loader_type) =>
    {
      crate::instance::modpack_update::sources::campus_project_gone(app, &o.project_id).await
        == Some(true)
    }
    _ => false,
  };
  if adopt_action(origin, project, &instance.version, loader_type, gone) == Adoption::KeptOther {
    return Ok((Adoption::KeptOther, 0));
  }
  if !get_instance_game_config(app, instance).version_isolation {
    return Ok((Adoption::NotIsolated, 0));
  }

  let root = instance.version_path.clone();
  let _guard = PlanGuard::acquire(&root)?;
  let new_origin = InstanceOrigin {
    platform: OriginPlatform::Campus,
    project_id: project.to_string(),
    version_id: version_id.to_string(),
    game_version: instance.version.clone(),
    loader_type,
    follow: origin.is_none_or(|origin| origin.follow),
    pack_format: None,
  };
  let loader = BaselineLoader {
    loader_type,
    version: canonical_loader_version(loader_type, &instance.mod_loader.version),
  };
  // The version as the platform lists it, the way an update would read it.
  let remote = campus_base_remote(app, &new_origin, &root, &instance.name).await?;
  // The line the instance already follows is the base; any other start (no
  // identity, or a project that is gone) is a first install.
  let following =
    origin.is_some_and(|o| may_follow(Some(o), project, &instance.version, loader_type));
  let base = match ModpackBaseline::load(&root).await {
    Ok(baseline) if following => baseline,
    _ => ModpackBaseline::build(&new_origin, loader.clone(), Vec::new()),
  };
  let compared = compare(&root, &base, &remote).await?;
  let delete_paths = publish_delete_paths(&root, &compared, &remote)?;
  if !is_fast_forward_after_delete_rules(&compared, &remote) {
    return Ok((Adoption::LocalChanged, 0));
  }
  for path in [
    staged_adopt_baseline(&root),
    staged_adopt_release(&root),
    adopt_pending_path(&root),
  ] {
    ensure_publish_path(&root, &path)?;
  }
  let mut baseline = ModpackBaseline::build(&new_origin, loader, compared.next_baseline);
  if let Some(components) = remote.components.clone() {
    // The publisher's disk already matches the pack and must not be rebuilt.
    baseline = baseline
      .with_components(components)
      .with_component_fingerprint(
        remote
          .component_pack
          .as_ref()
          .map(|pack| pack.fingerprint()),
      );
  }
  save_json_async(&baseline, &staged_adopt_baseline(&root)).await?;
  save_json_async(
    &release::Release::from_remote(&remote),
    &staged_adopt_release(&root),
  )
  .await?;
  let mut pending = AdoptionPending {
    schema: ADOPTION_PENDING_SCHEMA,
    phase: AdoptionPhase::Deleting,
    paths: delete_paths.clone(),
    origin: new_origin,
    label: version_number.to_string(),
  };
  write_adoption_pending(&root, &pending)?;
  let locally_deleted = match backup_and_delete_publish_files_for_adoption(&root, &delete_paths) {
    Ok(count) => count,
    Err(error) => {
      log::warn!("Could not apply published delete rules locally: {error:?}");
      return Ok((Adoption::DeleteFailed, 0));
    }
  };

  pending.phase = AdoptionPhase::Finalizing;
  if let Err(error) = write_adoption_pending(&root, &pending) {
    log::warn!("Could not advance publish adoption to finalizing: {error:?}");
    if let Err(restore_error) = restore_publish_deletes(&root, &pending.paths) {
      log::error!("Could not restore publish delete targets: {restore_error:?}");
      return Ok((Adoption::RecordFailed, locally_deleted));
    }
    clear_adoption_pending(&root);
    return Ok((Adoption::DeleteFailed, 0));
  }
  if let Err(error) = settle_adoption(app, &instance.id).await {
    log::warn!("Could not finish publish adoption; it remains pending: {error:?}");
    return Ok((Adoption::RecordFailed, locally_deleted));
  }
  Ok((Adoption::Followed, locally_deleted))
}

fn adopt_instance_identity(instance: &mut Instance, origin: InstanceOrigin, version: String) {
  instance.origin = Some(origin);
  instance.modpack_version = Some(version);
  instance.isolation_locked = true;
}

#[cfg(test)]
mod tests {
  use super::*;

  use crate::instance::models::misc::ModLoaderType;
  use crate::instance::modpack_update::remote::{RemoteModpack, RuleKind, RuleState};
  use std::path::PathBuf;

  #[test]
  fn publish_diff_inputs_are_rejected_before_filesystem_access() {
    let sha1 = "a".repeat(40);
    assert!(!valid_publish_diff_inputs(
      "../config/a.cfg",
      &sha1,
      "1",
      "project"
    ));
    assert!(!valid_publish_diff_inputs(
      "config/a.cfg",
      "../base",
      "1",
      "project"
    ));
    assert!(!valid_publish_diff_inputs(
      "config/a.cfg",
      &sha1,
      "1x",
      "project"
    ));
    assert!(!valid_publish_diff_inputs(
      "config/a.cfg",
      &sha1,
      "1",
      "bad/project"
    ));
    assert!(valid_publish_diff_inputs(
      "config/a.cfg",
      &sha1,
      "1",
      "project_name-2"
    ));
  }

  fn instance_dir(files: &[(&str, &str)]) -> PathBuf {
    let root = std::env::temp_dir().join(format!("ustbl-publish-test-{}", uuid::Uuid::new_v4()));
    for (path, content) in files {
      let file = root.join(path);
      fs::create_dir_all(file.parent().unwrap()).unwrap();
      fs::write(file, content).unwrap();
    }
    root
  }

  #[cfg(any(windows, unix))]
  fn dir_link(link: &Path, target: &Path) -> bool {
    #[cfg(windows)]
    {
      std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
    }
    #[cfg(unix)]
    {
      std::os::unix::fs::symlink(target, link).is_ok()
    }
  }

  #[cfg(any(windows, unix))]
  fn unlink_dir_link(link: &Path) {
    #[cfg(windows)]
    let _ = fs::remove_dir(link);
    #[cfg(unix)]
    let _ = fs::remove_file(link);
  }

  #[test]
  fn adopted_instances_stay_locked_after_unlinking() {
    let mut instance = Instance::default();
    adopt_instance_identity(
      &mut instance,
      InstanceOrigin {
        platform: OriginPlatform::Campus,
        project_id: "project".into(),
        version_id: "version".into(),
        game_version: "1.21.1".into(),
        loader_type: ModLoaderType::Unknown,
        follow: true,
        pack_format: None,
      },
      "1.0.0".into(),
    );
    assert!(instance.isolation_locked);

    instance.origin = None;
    instance.modpack_version = None;
    let global = crate::launcher_config::models::GameConfig {
      version_isolation: false,
      ..Default::default()
    };
    assert_eq!(
      crate::instance::helpers::misc::resolve_isolation(&instance, &global),
      (
        true,
        crate::instance::helpers::misc::IsolationSource::Locked
      )
    );
  }

  fn picked(path: &str) -> PublishFile {
    PublishFile {
      path: path.into(),
      disabled: false,
      once: false,
    }
  }

  #[tokio::test]
  async fn selection_is_hashed_and_cannot_escape_the_instance() {
    let root = instance_dir(&[("config/a.toml", "hello")]);

    let hashed = hash_selection(&root, &[picked("config/a.toml")], |_| {})
      .await
      .unwrap();
    assert_eq!(hashed[0].key.size, 5);
    assert_eq!(
      hashed[0].key.sha1,
      "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d"
    );

    assert!(hash_selection(&root, &[picked("../outside")], |_| {})
      .await
      .is_err());
    assert!(hash_selection(&root, &[picked("missing.txt")], |_| {})
      .await
      .is_err());
    let _ = fs::remove_dir_all(root);
  }

  #[tokio::test]
  async fn hashing_reports_progress_and_preserves_selection_order() {
    let root = instance_dir(&[("config/a.toml", "a"), ("config/b.toml", "bb")]);
    let selected = vec![picked("config/b.toml"), picked("config/a.toml")];
    let mut progress = Vec::new();

    let hashed = hash_selection(&root, &selected, |done| progress.push(done))
      .await
      .unwrap();

    assert_eq!(progress, [1, 2]);
    let paths: Vec<_> = hashed.into_iter().map(|file| file.path).collect();
    assert_eq!(paths, ["config/b.toml", "config/a.toml"]);
    let _ = fs::remove_dir_all(root);
  }

  #[tokio::test]
  async fn a_disabled_mod_is_hashed_from_its_disabled_file_and_both_variants_are_refused() {
    let root = instance_dir(&[("mods/a.jar.disabled", "off"), ("mods/b.jar", "on")]);
    let off = PublishFile {
      path: "mods/a.jar".into(),
      disabled: true,
      once: true,
    };
    let hashed = hash_selection(&root, &[off], |_| {}).await.unwrap();
    assert_eq!(hashed[0].path, "mods/a.jar");
    assert_eq!(hashed[0].key.size, 3);
    assert!(hashed[0].disabled && hashed[0].once);

    // Both variants on disk: neither is picked silently.
    fs::write(root.join("mods/b.jar.disabled"), "x").unwrap();
    assert!(hash_selection(&root, &[picked("mods/b.jar")], |_| {})
      .await
      .is_err());
    // Only mods can ship disabled.
    let config = PublishFile {
      path: "config/a.toml".into(),
      disabled: true,
      once: false,
    };
    assert!(hash_selection(&root, &[config], |_| {}).await.is_err());
    let _ = fs::remove_dir_all(root);
  }

  #[test]
  fn duplicate_entries_are_refused_case_folded() {
    assert!(reject_duplicates(&[picked("mods/a.jar"), picked("mods/b.jar")]).is_ok());
    assert!(reject_duplicates(&[picked("mods/a.jar"), picked("Mods/A.jar")]).is_err());
  }

  #[test]
  fn the_previous_release_keeps_flags_and_rules_as_published() {
    let manifest = serde_json::json!({
      "format": "ustbl.modpack/3",
      "files": [
        { "path": "mods/a.jar", "sha1": "a", "size": 1, "disabled": true },
        { "path": "config/x.toml", "sha1": "b", "size": 1, "once": true },
        { "path": "options.txt", "sha1": "c", "size": 1 }
      ],
      "rules": [
        { "path": "config/cache", "kind": "dir", "state": "ignore" },
        { "path": "mods/gone.jar", "kind": "file", "state": "delete" }
      ]
    });
    let release = previous_release_of(&manifest).unwrap();
    let flags: Vec<_> = release.files.iter().map(|f| (f.disabled, f.once)).collect();
    assert_eq!(flags, [(true, false), (false, true), (false, false)]);
    assert_eq!(release.rules.len(), 2);
    assert_eq!(release.rules[0].path, "config/cache");
    assert_eq!(release.rules[1].kind, RuleKind::File);
    assert_eq!(release.rules[1].state, RuleState::Delete);
    let out = serde_json::to_value(&release).unwrap();
    assert_eq!(out["files"][0]["disabled"], true);
    assert_eq!(out["rules"][0]["state"], "ignore");
  }

  fn published(files: &[(&str, &str, bool, bool)], rules: Vec<RemoteRule>) -> RemoteModpack {
    use crate::instance::modpack_update::remote::{FileSource, RemoteFile};
    use sha1::Digest;
    RemoteModpack {
      version_id: "2".into(),
      label: "2".into(),
      game_version: "1.21.1".into(),
      loader: BaselineLoader {
        loader_type: crate::instance::models::misc::ModLoaderType::Fabric,
        version: "0.16.0".into(),
      },
      components: None,
      component_pack: None,
      recommended_memory_mb: None,
      files: files
        .iter()
        .map(|(path, content, disabled, once)| RemoteFile {
          path: path.to_string(),
          key: FileKey {
            sha1: hex::encode(sha1::Sha1::digest(content.as_bytes())),
            size: content.len() as u64,
          },
          source: FileSource::ArchiveEntry {
            archive: std::path::PathBuf::new(),
            entry: path.to_string(),
          },
          disabled: *disabled,
          once: *once,
        })
        .collect(),
      rules,
      rules_manifest: true,
      disabled_authoritative: true,
      optional: Vec::new(),
      path_index: Default::default(),
    }
  }

  fn first_install() -> ModpackBaseline {
    let origin = followed(OriginPlatform::Campus, "p", "1.21.1");
    ModpackBaseline::build(
      &origin,
      BaselineLoader {
        loader_type: origin.loader_type,
        version: "0.16.0".into(),
      },
      Vec::new(),
    )
  }

  fn rule(path: &str, kind: RuleKind, state: RuleState) -> RemoteRule {
    RemoteRule {
      path: path.into(),
      kind,
      state,
    }
  }

  #[tokio::test]
  async fn a_release_the_disk_matches_is_a_fast_forward_that_records_every_state() {
    let root = instance_dir(&[
      ("mods/a.jar", "a"),
      ("mods/b.jar.disabled", "b"),
      ("config/once.toml", "o"),
      ("config/cache/x", "ignored"),
    ]);
    let remote = published(
      &[
        ("mods/a.jar", "a", false, false),
        ("mods/b.jar", "b", true, false),
        ("config/once.toml", "o", false, true),
      ],
      vec![rule("config/cache", RuleKind::Dir, RuleState::Ignore)],
    );

    let compared = compare(&root, &first_install(), &remote).await.unwrap();

    assert!(is_fast_forward(&compared));
    let entry = |path: &str| {
      compared
        .next_baseline
        .iter()
        .find(|file| file.path == path)
        .unwrap()
    };
    assert!(entry("mods/a.jar").is_managed());
    assert!(entry("mods/b.jar").is_managed() && entry("mods/b.jar").disabled);
    // A once-only file is remembered but not managed.
    assert!(!entry("config/once.toml").is_managed());
    assert!(compared
      .next_baseline
      .iter()
      .all(|f| f.path != "config/cache/x"));
    let _ = fs::remove_dir_all(root);
  }

  #[tokio::test]
  async fn a_red_target_still_on_disk_or_a_changed_file_blocks_the_adoption() {
    let root = instance_dir(&[("mods/a.jar", "a"), ("old/stale.zip", "z")]);
    let delete = published(
      &[("mods/a.jar", "a", false, false)],
      vec![rule("old/stale.zip", RuleKind::File, RuleState::Delete)],
    );
    let compared = compare(&root, &first_install(), &delete).await.unwrap();
    assert!(!is_fast_forward(&compared));

    // The same target gone from disk is fine.
    fs::remove_file(root.join("old/stale.zip")).unwrap();
    let compared = compare(&root, &first_install(), &delete).await.unwrap();
    assert!(is_fast_forward(&compared));
    assert!(is_fast_forward_after_delete_rules(&compared, &delete));

    // A file that no longer matches what was published.
    fs::write(root.join("mods/a.jar"), "edited").unwrap();
    let compared = compare(&root, &first_install(), &delete).await.unwrap();
    assert!(!is_fast_forward(&compared));
    assert!(!is_fast_forward_after_delete_rules(&compared, &delete));
    let _ = fs::remove_dir_all(root);
  }

  #[test]
  fn delete_rule_targets_include_enabled_and_disabled_variants() {
    let root = instance_dir(&[("mods/a.jar.disabled", "a")]);
    let compared = Compared {
      diff: crate::instance::modpack_update::diff::Diff {
        changes: vec![crate::instance::modpack_update::diff::FileChange {
          path: "mods/a.jar".into(),
          kind: crate::instance::modpack_update::diff::ChangeKind::Delete,
          remote: None,
          local_size: Some(1),
          restored: false,
        }],
        ..Default::default()
      },
      next_baseline: Vec::new(),
      variants: Default::default(),
      both_variants: Vec::new(),
      prune_dirs: Default::default(),
      restored_locals: Default::default(),
      restored_writes: Default::default(),
      ignores: Default::default(),
      ignores_on_disk: Default::default(),
      restore_components: false,
    };
    let remote = published(
      &[],
      vec![rule("mods/a.jar", RuleKind::File, RuleState::Delete)],
    );
    let paths = publish_delete_paths(&root, &compared, &remote).unwrap();
    assert_eq!(paths, ["mods/a.jar.disabled"]);
    let _ = fs::remove_dir_all(root);
  }

  #[test]
  fn delete_rule_fast_forward_only_ignores_its_own_delete_changes() {
    let root = instance_dir(&[("old/stale.zip", "z")]);
    let compared = Compared {
      diff: crate::instance::modpack_update::diff::Diff {
        changes: vec![crate::instance::modpack_update::diff::FileChange {
          path: "old/stale.zip".into(),
          kind: crate::instance::modpack_update::diff::ChangeKind::Delete,
          remote: None,
          local_size: Some(1),
          restored: false,
        }],
        ..Default::default()
      },
      next_baseline: Vec::new(),
      variants: Default::default(),
      both_variants: Vec::new(),
      prune_dirs: Default::default(),
      restored_locals: Default::default(),
      restored_writes: Default::default(),
      ignores: Default::default(),
      ignores_on_disk: Default::default(),
      restore_components: false,
    };
    let delete = published(
      &[],
      vec![rule("old/stale.zip", RuleKind::File, RuleState::Delete)],
    );
    assert!(is_fast_forward_after_delete_rules(&compared, &delete));

    let ignore = published(
      &[],
      vec![rule("old/stale.zip", RuleKind::File, RuleState::Ignore)],
    );
    assert!(!is_fast_forward_after_delete_rules(&compared, &ignore));

    let unmentioned = published(&[], Vec::new());
    assert!(!is_fast_forward_after_delete_rules(&compared, &unmentioned));
    let _ = fs::remove_dir_all(root);
  }

  #[test]
  fn publish_deleted_files_are_backed_up_before_removal() {
    let root = instance_dir(&[("config/old.txt", "old")]);
    let count = backup_and_delete_publish_files(&root, &["config/old.txt".into()]).unwrap();
    assert_eq!(count, 1);
    assert!(!root.join("config/old.txt").exists());
    assert_eq!(
      fs::read_to_string(root.join(".ustbl-update/publish-deleted/config/old.txt")).unwrap(),
      "old"
    );
    let _ = fs::remove_dir_all(root);
  }

  #[test]
  fn backup_failure_does_not_remove_any_publish_delete_file() {
    let root = instance_dir(&[("config/old.txt", "old")]);
    let result = backup_and_delete_publish_files(
      &root,
      &["config/old.txt".into(), "config/missing.txt".into()],
    );
    assert!(result.is_err());
    assert!(root.join("config/old.txt").exists());
    let _ = fs::remove_dir_all(root);
  }

  /// Opens `path` so other handles may read it but may not delete it.
  #[cfg(windows)]
  fn hold_against_removal(path: &Path) -> fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 0x1;
    fs::OpenOptions::new()
      .read(true)
      .share_mode(FILE_SHARE_READ)
      .open(path)
      .unwrap()
  }

  #[cfg(windows)]
  #[test]
  fn every_publish_delete_is_backed_up_before_the_first_removal() {
    let root = instance_dir(&[("config/a.txt", "a"), ("config/b.txt", "b")]);
    let held = hold_against_removal(&root.join("config/b.txt"));

    let result =
      backup_and_delete_publish_files(&root, &["config/a.txt".into(), "config/b.txt".into()]);

    assert!(result.is_err());
    let backup = root.join(".ustbl-update/publish-deleted");
    assert_eq!(
      fs::read_to_string(backup.join("config/a.txt")).unwrap(),
      "a"
    );
    assert_eq!(
      fs::read_to_string(backup.join("config/b.txt")).unwrap(),
      "b"
    );
    drop(held);
    let _ = fs::remove_dir_all(root);
  }

  #[cfg(windows)]
  #[test]
  fn a_failed_publish_delete_midway_restores_the_files_it_removed() {
    let root = instance_dir(&[("config/a.txt", "a"), ("config/b.txt", "b")]);
    let held = hold_against_removal(&root.join("config/b.txt"));

    let result =
      backup_and_delete_publish_files(&root, &["config/a.txt".into(), "config/b.txt".into()]);

    assert!(result.is_err());
    assert_eq!(fs::read_to_string(root.join("config/a.txt")).unwrap(), "a");
    assert_eq!(fs::read_to_string(root.join("config/b.txt")).unwrap(), "b");
    drop(held);
    let _ = fs::remove_dir_all(root);
  }

  #[test]
  fn the_current_adoption_can_delete_with_its_own_pending_marker() {
    let root = instance_dir(&[("config/old.txt", "old")]);
    fs::create_dir_all(root.join(".ustbl-update")).unwrap();
    fs::write(root.join(".ustbl-update/adopt-pending.json"), "{}").unwrap();

    assert_eq!(
      backup_and_delete_publish_files_for_adoption(&root, &["config/old.txt".into()]).unwrap(),
      1
    );
    assert!(!root.join("config/old.txt").exists());
    let _ = fs::remove_dir_all(root);
  }

  #[test]
  fn a_pending_restore_prevents_a_later_publish_from_clearing_its_backup() {
    let root = instance_dir(&[("config/old.txt", "old"), ("config/new.txt", "new")]);
    backup_and_delete_publish_files(&root, &["config/old.txt".into()]).unwrap();
    fs::write(root.join(".ustbl-update/adopt-pending.json"), "{}").unwrap();

    assert!(backup_and_delete_publish_files(&root, &["config/new.txt".into()]).is_err());
    assert!(root
      .join(".ustbl-update/publish-deleted/config/old.txt")
      .exists());
    assert_eq!(
      fs::read_to_string(root.join("config/new.txt")).unwrap(),
      "new"
    );
    let _ = fs::remove_dir_all(root);
  }

  #[tokio::test]
  async fn an_identity_write_failure_keeps_the_pending_marker_until_a_retry_succeeds() {
    let root = instance_dir(&[]);
    let pending = AdoptionPending {
      schema: ADOPTION_PENDING_SCHEMA,
      phase: AdoptionPhase::Finalizing,
      paths: Vec::new(),
      origin: followed(OriginPlatform::Campus, "p", "1.21.1"),
      label: "2".into(),
    };
    write_adoption_pending(&root, &pending).unwrap();

    assert!(commit_adoption_identity(&root, &pending, |_, _| async {
      Err(USTBLError("write failed".into()))
    })
    .await
    .is_err());
    assert!(adopt_pending_path(&root).exists());

    commit_adoption_identity(&root, &pending, |_, _| async { Ok(()) })
      .await
      .unwrap();
    assert!(!adopt_pending_path(&root).exists());
    let _ = fs::remove_dir_all(root);
  }

  #[cfg(any(windows, unix))]
  #[test]
  fn publish_deletes_refuse_a_junction_to_outside_the_instance() {
    let root = instance_dir(&[("config/old.txt", "local")]);
    let outside = instance_dir(&[("old.txt", "outside")]);
    fs::create_dir_all(root.join(".ustbl-update")).unwrap();
    let link = root.join(".ustbl-update/publish-deleted");
    if !dir_link(&link, &outside) {
      println!("cannot create a junction or symlink for this test");
      return;
    }

    let result = backup_and_delete_publish_files(&root, &["config/old.txt".into()]);

    assert!(result.is_err());
    assert_eq!(
      fs::read_to_string(outside.join("old.txt")).unwrap(),
      "outside"
    );
    assert_eq!(
      fs::read_to_string(root.join("config/old.txt")).unwrap(),
      "local"
    );
    unlink_dir_link(&link);
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_dir_all(outside);
  }

  #[cfg(any(windows, unix))]
  #[test]
  fn publish_restore_refuses_to_read_a_backup_through_a_junction() {
    let root = instance_dir(&[]);
    let outside = instance_dir(&[("config/old.txt", "outside-backup")]);
    fs::create_dir_all(root.join(".ustbl-update")).unwrap();
    let link = root.join(".ustbl-update/publish-deleted");
    if !dir_link(&link, &outside) {
      println!("cannot create a junction or symlink for this test");
      return;
    }

    let result = restore_publish_deletes(&root, &["config/old.txt".into()]);

    assert!(result.is_err());
    assert!(!root.join("config/old.txt").exists());
    assert_eq!(
      fs::read_to_string(outside.join("config/old.txt")).unwrap(),
      "outside-backup"
    );
    unlink_dir_link(&link);
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_dir_all(outside);
  }

  #[cfg(any(windows, unix))]
  #[test]
  fn adoption_metadata_refuses_a_junction_at_the_update_dir() {
    let root = instance_dir(&[]);
    let outside = instance_dir(&[("adopt-pending.json", "outside")]);
    let link = root.join(".ustbl-update");
    if !dir_link(&link, &outside) {
      println!("cannot create a junction or symlink for this test");
      return;
    }
    let pending = AdoptionPending {
      schema: ADOPTION_PENDING_SCHEMA,
      phase: AdoptionPhase::Deleting,
      paths: Vec::new(),
      origin: followed(OriginPlatform::Campus, "p", "1.21.1"),
      label: "2".into(),
    };

    let result = write_adoption_pending(&root, &pending);

    assert!(result.is_err());
    assert_eq!(
      fs::read_to_string(outside.join("adopt-pending.json")).unwrap(),
      "outside"
    );
    unlink_dir_link(&link);
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_dir_all(outside);
  }

  #[test]
  fn ignored_local_files_are_not_publish_delete_targets() {
    let root = instance_dir(&[("config/old.txt", "old")]);
    let compared = Compared {
      diff: crate::instance::modpack_update::diff::Diff {
        changes: vec![crate::instance::modpack_update::diff::FileChange {
          path: "config/old.txt".into(),
          kind: crate::instance::modpack_update::diff::ChangeKind::Delete,
          remote: None,
          local_size: Some(3),
          restored: false,
        }],
        ..Default::default()
      },
      next_baseline: Vec::new(),
      variants: Default::default(),
      both_variants: Vec::new(),
      prune_dirs: Default::default(),
      restored_locals: Default::default(),
      restored_writes: Default::default(),
      ignores: Default::default(),
      ignores_on_disk: Default::default(),
      restore_components: false,
    };
    let remote = published(
      &[],
      vec![rule("config/old.txt", RuleKind::File, RuleState::Ignore)],
    );
    assert!(publish_delete_paths(&root, &compared, &remote)
      .unwrap()
      .is_empty());
    let _ = fs::remove_dir_all(root);
  }

  fn followed(platform: OriginPlatform, project: &str, version: &str) -> InstanceOrigin {
    InstanceOrigin {
      platform,
      project_id: project.into(),
      version_id: "1".into(),
      game_version: version.into(),
      loader_type: crate::instance::models::misc::ModLoaderType::LegacyForge,
      follow: true,
      pack_format: None,
    }
  }

  #[test]
  fn only_an_unidentified_or_same_line_instance_adopts_the_release() {
    use crate::instance::models::misc::ModLoaderType::{Fabric, LegacyForge};
    assert!(may_follow(None, "gtnh", "1.7.10", LegacyForge));

    let same = followed(OriginPlatform::Campus, "gtnh", "1.7.10");
    assert!(may_follow(Some(&same), "gtnh", "1.7.10", LegacyForge));
    assert!(!may_follow(Some(&same), "other", "1.7.10", LegacyForge));
    assert!(!may_follow(Some(&same), "gtnh", "1.7.10", Fabric));
    assert!(!may_follow(
      Some(&followed(OriginPlatform::Campus, "gtnh", "1.12.2")),
      "gtnh",
      "1.7.10",
      LegacyForge
    ));
    // A pack that follows Modrinth keeps doing so.
    assert!(!may_follow(
      Some(&followed(OriginPlatform::Modrinth, "gtnh", "1.7.10")),
      "gtnh",
      "1.7.10",
      LegacyForge
    ));
  }

  #[test]
  fn a_local_import_has_no_identity_to_keep() {
    use crate::instance::models::misc::ModLoaderType::{Fabric, LegacyForge};
    // Whatever line the imported pack was on, the release may take it over.
    let local = followed(OriginPlatform::Local, "some-pack", "1.12.2");
    assert!(may_follow(Some(&local), "gtnh", "1.7.10", LegacyForge));
    assert!(may_follow(Some(&local), "gtnh", "1.7.10", Fabric));
    assert_eq!(
      adopt_action(Some(&local), "gtnh", "1.7.10", LegacyForge, false),
      Adoption::Followed
    );
  }

  #[test]
  fn a_deleted_previous_project_lets_the_publish_take_over() {
    use crate::instance::models::misc::ModLoaderType::LegacyForge;
    let stale = followed(OriginPlatform::Campus, "old", "1.7.10");
    // Previous campus project is gone: the instance joins the new one.
    assert_eq!(
      adopt_action(Some(&stale), "gtnh", "1.7.10", LegacyForge, true),
      Adoption::Followed
    );
    // Previous campus project is still there or unknown: identity stays.
    assert_eq!(
      adopt_action(Some(&stale), "gtnh", "1.7.10", LegacyForge, false),
      Adoption::KeptOther
    );
    // A modrinth identity is never taken over, gone or not.
    let external = followed(OriginPlatform::Modrinth, "old", "1.7.10");
    assert_eq!(
      adopt_action(Some(&external), "gtnh", "1.7.10", LegacyForge, true),
      Adoption::KeptOther
    );
    // Same project, no question asked.
    let same = followed(OriginPlatform::Campus, "gtnh", "1.7.10");
    assert_eq!(
      adopt_action(Some(&same), "gtnh", "1.7.10", LegacyForge, false),
      Adoption::Followed
    );
    // No identity at all adopts too.
    assert_eq!(
      adopt_action(None, "gtnh", "1.7.10", LegacyForge, false),
      Adoption::Followed
    );
  }

  #[test]
  fn a_recommendation_keeps_the_project_and_the_recommended_line() {
    let body = serde_json::json!({
      "slot": "recommended",
      "project": {
        "id": 1, "slug": "gtnh", "name": "GTNH", "summary": "",
        "lines": [{ "id": 7, "game_version": "1.7.10", "loader_type": "forge",
                    "loader_version": "10.13.4.1614", "version_number": "2.8.0" }]
      },
      "version": { "id": 7, "project_id": 1, "game_version": "1.7.10", "loader_type": "forge",
                   "loader_version": "10.13.4.1614", "version_number": "2.8.0",
                   "changelog": "", "manifest": {} }
    });
    let parsed: CampusRecommendation = serde_json::from_value(body).unwrap();
    let out = serde_json::to_value(&parsed).unwrap();
    assert_eq!(out["slot"], "recommended");
    assert_eq!(out["platform"], "campus");
    assert_eq!(out["project"]["slug"], "gtnh");
    assert_eq!(out["line"]["gameVersion"], "1.7.10");
    assert_eq!(out["line"]["versionNumber"], "2.8.0");
  }

  #[test]
  fn a_listed_line_carries_its_changelog_when_the_platform_sends_one() {
    let body = serde_json::json!([{
      "id": 1, "slug": "gtnh", "name": "GTNH", "summary": "",
      "lines": [
        { "id": 7, "game_version": "1.7.10", "loader_type": "forge",
          "loader_version": "10.13.4.1614", "version_number": "2.8.0",
          "changelog": "修复崩溃\n更新模组" },
        // An older platform has no changelog on the listing.
        { "id": 8, "game_version": "1.12.2", "loader_type": "forge",
          "loader_version": "14.23.5.2860", "version_number": "1.0.0" }
      ]
    }]);
    let parsed: Vec<CampusProject> = serde_json::from_value(body).unwrap();
    let out = serde_json::to_value(&parsed).unwrap();
    assert_eq!(out[0]["lines"][0]["changelog"], "修复崩溃\n更新模组");
    assert!(out[0]["lines"][1]["changelog"].is_null());
  }

  #[test]
  fn a_recommendation_can_point_at_another_platform() {
    let body = serde_json::json!({
      "slot": "recommended", "platform": "modrinth", "project_ref": "UCpApD3P",
      "game_version": "1.21.11", "loader_type": "fabric",
      "project": null, "version": null
    });
    let parsed: CampusRecommendation = serde_json::from_value(body).unwrap();
    let out = serde_json::to_value(&parsed).unwrap();
    assert_eq!(out["platform"], "modrinth");
    assert_eq!(out["projectRef"], "UCpApD3P");
    assert_eq!(out["gameVersion"], "1.21.11");
    assert_eq!(out["loaderType"], "fabric");
    assert!(out["project"].is_null());
    assert!(out["line"].is_null());
  }
}
