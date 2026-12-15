//! The engine's environment inside the app: progress and result events, and
//! the task groups an update or install reports to.

use super::*;

pub(super) const PROGRESS_EVENT: &str = "modpack-update:progress";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UpdateOutcome {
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

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CampusInstallFinished {
  pub(super) instance_id: String,
  pub(super) group: String,
  pub(super) error: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ModpackUpdateFinished {
  pub(super) instance_id: String,
  pub(super) instance_name: String,
  pub(super) group: String,
  pub(super) plan_hash: String,
  pub(super) outcome: Option<UpdateOutcome>,
  pub(super) error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProgressEvent {
  pub(super) instance_id: String,
  pub(super) group: Option<String>,
  #[serde(flatten)]
  pub(super) progress: Progress,
}

pub(super) struct AppEnv {
  pub(super) app: AppHandle,
  pub(super) instance_id: String,
  pub(super) label: String,
  /// The loader of the version being installed.
  pub(super) loader: BaselineLoader,
  pub(super) loader_install_pending: AtomicBool,
  pub(super) started: Instant,
  pub(super) tasks: Option<CampusInstallTasks>,
}

pub(super) type ModpackTaskHandle<S> = Arc<RwLock<PHandle<S, PTaskParam>>>;

/// Shared stage handles for campus installs and existing-instance updates.
pub(super) struct CampusInstallTasks<S: Sink = TauriEventSink> {
  pub(super) group: String,
  pub(super) is_update: bool,
  pub(super) waiting_client: ModpackTaskHandle<S>,
  pub(super) preparing: ModpackTaskHandle<S>,
  pub(super) locating: ModpackTaskHandle<S>,
  pub(super) fetching: ModpackTaskHandle<S>,
  pub(super) applying: ModpackTaskHandle<S>,
  last_checkpoint: Arc<Mutex<Option<(Stage, Option<Preparation>, Instant)>>>,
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
      last_checkpoint: self.last_checkpoint.clone(),
    }
  }
}

impl<S: Sink> CampusInstallTasks<S> {
  pub(super) fn all(&self) -> Vec<&ModpackTaskHandle<S>> {
    let mut handles = vec![&self.preparing, &self.locating, &self.fetching];
    if !self.is_update {
      handles.push(&self.waiting_client);
    }
    handles.push(&self.applying);
    handles
  }

  pub(super) fn with_handles(
    group: String,
    is_update: bool,
    mut make: impl FnMut(&str, i64) -> ModpackTaskHandle<S>,
  ) -> Self {
    let preparing = make("Preparing", 0);
    // Updates have no waiting-client phase; this unused alias is not registered.
    let locating = make("Locating", 0);
    let fetching = make("Fetching", 0);
    let waiting_client = if is_update {
      preparing.clone()
    } else {
      make("WaitingClient", 0)
    };
    let applying = make("Applying", 0);
    Self {
      group,
      is_update,
      waiting_client,
      preparing,
      locating,
      fetching,
      applying,
      last_checkpoint: Arc::default(),
    }
  }

  // The live UI samples much more often than the resume record needs to.
  fn checkpoint(&self, progress: Progress) -> bool {
    let mut last = self.last_checkpoint.lock().unwrap();
    let changed =
      last.is_none_or(|(stage, detail, _)| (stage, detail) != (progress.stage, progress.detail));
    if !changed && last.is_some_and(|(_, _, at)| at.elapsed().as_secs() < 2) {
      return false;
    }
    *last = Some((progress.stage, progress.detail, Instant::now()));
    true
  }

  pub(super) fn finish(&self, error: Option<&str>) {
    if let Some(error) = error {
      self.fail(error);
    } else {
      for handle in self.all() {
        Self::complete(handle);
      }
    }
  }

  pub(super) fn complete(handle: &ModpackTaskHandle<S>) {
    let mut handle = handle.write().unwrap();
    handle.desc.current = handle.desc.total;
    handle.mark_completed();
  }

  pub(super) fn start(handle: &ModpackTaskHandle<S>) {
    handle.write().unwrap().mark_started();
  }

  pub(super) fn fail(&self, error: &str) {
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
  pub(super) fn register(app: &AppHandle, instance_id: &str, label: &str) -> Self {
    Self::register_kind(app, instance_id, label, false)
  }

  pub(super) fn register_kind(
    app: &AppHandle,
    instance_id: &str,
    label: &str,
    is_update: bool,
  ) -> Self {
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
  pub(super) fn preparing(app: &AppHandle, target: &Target) -> Self {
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
  pub(super) fn local_pack_format(&self, version_id: &str) -> Option<PackFormat> {
    let instance = current_instance(&self.app, &self.instance_id).ok()?;
    if instance.origin.as_ref()?.platform != OriginPlatform::Local {
      return None;
    }
    super::super::sources::detect_pack_format(&super::super::sources::archive_path(
      &instance.version_path,
      version_id,
    ))
  }

  pub(super) fn progress(&self, stage: Stage) {
    self.report(if stage == Stage::Preparing {
      Progress::preparing(Preparation::Manifest)
    } else {
      Progress::stage(stage, 0)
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

  async fn fetch(
    &self,
    param: DownloadParam,
    counters: Option<Arc<DownloadCounters>>,
  ) -> USTBLResult<()> {
    until_install_cancelled(
      &self.instance_id,
      download_tracked(&self.app, param, counters, None),
    )
    .await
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
    // Cleanroom has no Maven branch, but still needs the exact installer
    // release and the asynchronous library completion step.
    let needs_installer = matches!(
      loader.loader_type,
      ModLoaderType::Forge
        | ModLoaderType::LegacyForge
        | ModLoaderType::NeoForge
        | ModLoaderType::Cleanroom
    );
    let branch = if needs_installer {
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
      .store(needs_installer, Ordering::SeqCst);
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
    let checkpoint = self.tasks.as_ref().map_or(
      progress.bytes_done == 0 && progress.detail != Some(Preparation::Archive),
      |tasks| tasks.checkpoint(progress),
    );
    if checkpoint {
      log::info!(
        "modpack progress: instance={} stage={:?} detail={:?} files={}/{} bytes={}/{} speed_bps={} elapsed_ms={}",
        self.instance_id,
        progress.stage,
        progress.detail,
        progress.done,
        progress.total,
        progress.bytes_done,
        progress.bytes_total,
        progress.speed,
        self.started.elapsed().as_millis()
      );
    }
    if let Some(tasks) = &self.tasks {
      if !tasks.is_update && checkpoint {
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
      if progress.stage == Stage::Fetching || progress.detail == Some(Preparation::Archive) {
        let mut current = current.write().unwrap();
        current.set_total(progress.bytes_total as i64);
        if current.status().is_waiting() {
          current.mark_started();
        }
        current.set_current(progress.bytes_done as i64, progress.speed);
      } else {
        if progress.stage != Stage::Finalizing && progress.total > 0 {
          current.write().unwrap().set_total(progress.total as i64);
        }
        if current.read().unwrap().status().is_waiting() {
          CampusInstallTasks::start(current);
        }
        if progress.stage != Stage::Finalizing && progress.total > 0 {
          current
            .write()
            .unwrap()
            .set_current(progress.done as i64, 0);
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
