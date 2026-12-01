//! The first install of a campus or platform modpack, which follows the
//! game client's install.

use super::*;

#[tauri::command]
pub async fn resume_campus_modpack_install(
  app: AppHandle,
  instance_id: String,
) -> USTBLResult<CampusInstallStarted> {
  start_campus_modpack_install(app, instance_id, true).await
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

pub(super) async fn start_campus_modpack_install(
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

pub(super) async fn run_campus_install_task(
  task: impl std::future::Future<Output = USTBLResult<UpdateOutcome>> + Send + 'static,
) -> USTBLResult<UpdateOutcome> {
  tokio::spawn(task).await.map_err(|error| {
    log::warn!("campus install task terminated: {error:?}");
    crate::error::USTBLError::from(InstanceError::ModpackInstallTaskFailed)
  })?
}

/// History and cancelled groups may no longer be in the monitor's group queue.
/// Select from all descriptors, matching the jar path to isolate game directories.
pub(super) fn campus_client_tasks(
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
pub(super) enum ClientState {
  Pending,
  Ready,
  Failed(String),
}

/// Shared by the task that follows the game client download and the install
/// that must not write into the instance before the client is in place.
pub(super) struct ClientGate {
  pub(super) state: Mutex<ClientState>,
  pub(super) changed: tokio::sync::Notify,
  pub(super) stop: AtomicBool,
}

impl ClientGate {
  pub(super) fn new() -> Arc<Self> {
    Arc::new(Self {
      state: Mutex::new(ClientState::Pending),
      changed: tokio::sync::Notify::new(),
      stop: AtomicBool::new(false),
    })
  }

  pub(super) fn set(&self, state: ClientState) {
    if let Ok(mut current) = self.state.lock() {
      *current = state;
    }
    self.changed.notify_waiters();
  }

  pub(super) fn state(&self) -> ClientState {
    self
      .state
      .lock()
      .map_or(ClientState::Pending, |state| state.clone())
  }

  pub(super) fn failure(&self) -> Option<crate::error::USTBLError> {
    match self.state() {
      ClientState::Failed(error) => Some(crate::error::USTBLError(error)),
      _ => None,
    }
  }

  /// Resolves with `Ready` or `Failed`, whichever the client download ends in.
  pub(super) async fn settled(&self) -> ClientState {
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
  pub(super) async fn failed(&self) {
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
pub(super) struct ClientFollower {
  pub(super) gate: Arc<ClientGate>,
  pub(super) task: Option<tokio::task::JoinHandle<()>>,
}

impl ClientFollower {
  pub(super) fn start(
    app: &AppHandle,
    instance: &Instance,
    instance_id: &str,
    retry_client: bool,
  ) -> Self {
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

  pub(super) async fn stop(mut self) {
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
pub(super) struct FirstInstallEnv {
  pub(super) env: AppEnv,
  pub(super) client: Arc<ClientGate>,
  /// Loader type to record on the instance once its client is in place.
  pub(super) identity_loader: Option<ModLoaderType>,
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
pub(super) async fn wait_for_client(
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

pub(super) async fn install_campus_modpack_inner(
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

pub(super) async fn install_beside_client(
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
  let ignores = super::super::ignores::plan_update(&target.root, &prepared, &remote);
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
  super::super::memory::Recommendation::of(&remote).record(&target.root, &target.instance.name);
  remove_campus_install_record(&target.root);
  Ok(UpdateOutcome {
    version_id,
    loader_install_pending: env.env.loader_install_pending.load(Ordering::SeqCst),
  })
}

pub(super) async fn resume_campus_client(
  app: &AppHandle,
  instance: &Instance,
) -> USTBLResult<Option<String>> {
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
