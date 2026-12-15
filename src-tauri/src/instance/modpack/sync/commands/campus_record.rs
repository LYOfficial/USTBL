//! The record of a campus or platform install that has not finished, and
//! the commands that list, register, discard it.

use super::*;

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
pub(super) struct CampusInstallRecord {
  pub(super) instance_id: String,
  pub(super) instance_name: String,
  pub(super) label: String,
  pub(super) phase: String,
  pub(super) error: Option<String>,
  #[serde(default)]
  pub(super) group: Option<String>,
  #[serde(default)]
  pub(super) progress: Option<Progress>,
  #[serde(default)]
  pub(super) client_group: Option<String>,
  #[serde(default)]
  pub(super) target: Option<InstallTarget>,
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
pub(super) fn is_campus_install(
  origin: &InstanceOrigin,
  record: Option<&CampusInstallRecord>,
) -> bool {
  origin.platform == OriginPlatform::Campus
    || matches!(
      origin.platform,
      OriginPlatform::Modrinth | OriginPlatform::CurseForge | OriginPlatform::Local
    ) && record.is_some_and(|record| record.target.is_some())
}

pub(super) fn latest_from_install_target(
  target: InstallTarget,
  origin: &InstanceOrigin,
) -> USTBLResult<LatestVersion> {
  let payload = if origin.platform == OriginPlatform::CurseForge && target.sha1.is_empty() {
    Payload::CurseForgeFile {
      project: origin.project_id.parse()?,
      file: target.version_id.parse()?,
    }
  } else {
    Payload::Archive {
      url: target.url,
      sha1: target.sha1,
    }
  };
  Ok(LatestVersion {
    version_id: target.version_id,
    label: target.label,
    payload: Some(payload),
  })
}

pub(super) fn rewrite_install_record(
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

pub(super) fn save_campus_install_record(
  root: &Path,
  record: &CampusInstallRecord,
) -> USTBLResult<()> {
  let path = campus_install_record(root);
  let bytes = serde_json::to_vec_pretty(record)?;
  ensure_update_path(root, path.parent().unwrap())?;
  ensure_update_path(root, &path)?;
  fs::create_dir_all(path.parent().unwrap()).at_in(path.parent().unwrap(), root)?;
  write_atomic(&path, &bytes, Durability::Sync).at_in(&path, root)?;
  Ok(())
}

pub(super) fn read_campus_install_record(root: &Path) -> JsonRead<CampusInstallRecord> {
  read_json(&campus_install_record(root))
}

pub(super) fn load_campus_install_record(root: &Path) -> Option<CampusInstallRecord> {
  match read_campus_install_record(root) {
    JsonRead::Value(record) => Some(record),
    JsonRead::Missing | JsonRead::Corrupt(_) | JsonRead::Unreadable(_) => None,
  }
}

pub fn pending_campus_instances(app: &AppHandle) -> HashMap<String, Instance> {
  campus_instances_on_disk(app)
    .into_iter()
    .filter(|(_, instance)| has_campus_install(&instance.version_path))
    .collect()
}

pub(super) fn remove_campus_install_record(root: &Path) {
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

pub(super) fn campus_install_records(app: &AppHandle) -> Vec<CampusUnfinishedInstall> {
  let instances = campus_instances_on_disk(app);
  instances
    .values()
    .filter_map(unfinished_campus_install)
    .collect()
}

pub(super) fn unfinished_campus_install(instance: &Instance) -> Option<CampusUnfinishedInstall> {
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

pub(super) fn fail_campus_install_record(root: &Path, error: &str) -> USTBLResult<()> {
  if let Some(mut record) = load_campus_install_record(root) {
    record.phase = "failed".into();
    record.error = Some(error.to_string());
    save_campus_install_record(root, &record)?;
  }
  Ok(())
}

pub(super) fn campus_install_group_belongs_to(group: &str, instance_id: &str) -> bool {
  let suffix = format!(" [{}]", instance_id.replace(['?', '@', '\n', '\r'], " "));
  group.starts_with("modpack-install?")
    && group
      .rsplit_once('@')
      .is_some_and(|(name, _)| name.ends_with(&suffix))
}

pub(super) fn remove_campus_install_groups(
  app: &AppHandle,
  instance_id: &str,
  recorded: Option<&str>,
) {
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
  let update_root = root.join(super::super::remote::UPDATE_DIR);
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

pub(super) fn unfinished_download(desc: &PDesc<PTaskParam>) -> bool {
  desc.status.is_in_progress() || desc.status.is_waiting() || desc.status.is_stopped()
}

pub(super) fn writes_into(desc: &PDesc<PTaskParam>, root: &Path) -> bool {
  matches!(&desc.payload, PTaskParam::Download(param) if param.dest.starts_with(root))
}

/// Groups that download for a pending install: the client (including its
/// retries) and the loader installers. Descriptors outlive their group, so
/// they are read from the descriptor list.
pub(super) fn pending_install_groups(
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

pub(super) fn belongs_to_pending_install(
  desc: &PDesc<PTaskParam>,
  root: &Path,
  groups: &[String],
) -> bool {
  writes_into(desc, root)
    || desc
      .task_group
      .as_ref()
      .is_some_and(|group| groups.contains(group))
}

/// Stop every download that could still write into a first install about to
/// be deleted, and wait for their jobs to end. Fails, so that nothing is
/// deleted, when a task is still unfinished afterwards.
pub(super) async fn cancel_pending_install_downloads(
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
