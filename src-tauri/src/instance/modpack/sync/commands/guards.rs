//! Process-wide registries of the modpack commands: one plan or update per
//! instance directory, the cancel and timeout control of an install or
//! update, and the abort handles of running previews.

use super::*;

/// Instances an install or an update is being planned or applied to, from
/// the command's first step (prepare included) until it answers. The
/// `UpdateGuard` only covers the transaction on disk; this one covers the
/// whole run, so a second request is told busy instead of re-planning.
///
/// The value tells whether the holder is only a preview, which a newer request
/// for the same instance may cancel (see [`acquire_over_preview`]).
pub(super) fn active_plans() -> &'static Mutex<HashMap<PathBuf, bool>> {
  static ACTIVE: OnceLock<Mutex<HashMap<PathBuf, bool>>> = OnceLock::new();
  ACTIVE.get_or_init(Default::default)
}

pub(crate) struct PlanGuard(pub(super) PathBuf);

impl PlanGuard {
  pub(crate) fn acquire(root: &Path) -> USTBLResult<Self> {
    Self::claim(root, false)
  }

  pub(super) fn claim(root: &Path, preview: bool) -> USTBLResult<Self> {
    Self::try_claim(root, preview)?.map_err(|_| InstanceError::ModpackUpdateBusy.into())
  }

  /// Claim `root`, or say in the same locked step whether its holder is a
  /// preview.
  pub(super) fn try_claim(root: &Path, preview: bool) -> USTBLResult<Result<Self, bool>> {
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
pub(super) enum InstallPhase {
  Running,
  CancelRequested,
  /// The operation exceeded its overall deadline; safe pre-commit work stops.
  TimedOut,
  /// `apply` is about to write its journal; the operation can only finish.
  Committing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InstallKind {
  CampusInstall,
  UpdateApply,
}

/// Overall watchdog for a first install or an update apply. Network requests
/// already have idle timeouts; this bounds waits and CPU-heavy local work that
/// are otherwise unbounded.
pub(super) const MODPACK_OPERATION_TIMEOUT: std::time::Duration =
  std::time::Duration::from_secs(6 * 60 * 60);

/// Cooperative cancellation of one running first install or update apply. A
/// cancel request, a timeout and the move into the commit are decided under one
/// lock, so exactly one wins and the commit is never interrupted.
pub(super) struct InstallControl {
  pub(super) kind: InstallKind,
  pub(super) phase: Mutex<InstallPhase>,
  pub(super) wake: tokio::sync::Notify,
}

impl InstallControl {
  pub(super) fn new(kind: InstallKind) -> Arc<Self> {
    Arc::new(Self {
      kind,
      phase: Mutex::new(InstallPhase::Running),
      wake: tokio::sync::Notify::new(),
    })
  }

  /// Refused with `ModpackUpdateBusy` once the operation passed the point where
  /// it can still be abandoned. A timeout has the same safe cancellation path.
  pub(super) fn request_cancel(&self) -> USTBLResult<()> {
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

  pub(super) fn request_timeout(&self) {
    if let Ok(mut phase) = self.phase.lock() {
      if *phase == InstallPhase::Running {
        *phase = InstallPhase::TimedOut;
      }
    }
    self.wake.notify_waiters();
  }

  pub(super) fn begin_commit(&self) -> USTBLResult<()> {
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

  pub(super) fn cancel_requested(&self) -> bool {
    self.phase.lock().is_ok_and(|phase| {
      matches!(
        *phase,
        InstallPhase::CancelRequested | InstallPhase::TimedOut
      )
    })
  }

  pub(super) fn user_cancel_requested(&self) -> bool {
    self
      .phase
      .lock()
      .is_ok_and(|phase| *phase == InstallPhase::CancelRequested)
  }

  pub(super) fn timed_out(&self) -> bool {
    self
      .phase
      .lock()
      .is_ok_and(|phase| *phase == InstallPhase::TimedOut)
  }

  pub(super) async fn cancelled(&self) {
    loop {
      let notified = self.wake.notified();
      if self.cancel_requested() {
        return;
      }
      notified.await;
    }
  }
}

pub(super) fn install_controls() -> &'static Mutex<HashMap<String, Arc<InstallControl>>> {
  static CONTROLS: OnceLock<Mutex<HashMap<String, Arc<InstallControl>>>> = OnceLock::new();
  CONTROLS.get_or_init(Default::default)
}

pub(super) fn install_control(instance_id: &str) -> Option<Arc<InstallControl>> {
  install_controls().lock().ok()?.get(instance_id).cloned()
}

/// Keeps an install's control registered while its job runs.
pub(super) struct InstallControlGuard {
  pub(super) instance_id: String,
  pub(super) control: Arc<InstallControl>,
  pub(super) watchdog: tauri::async_runtime::JoinHandle<()>,
}

impl InstallControlGuard {
  pub(super) fn register(instance_id: &str) -> Self {
    Self::register_with_timeout(
      instance_id,
      InstallKind::CampusInstall,
      MODPACK_OPERATION_TIMEOUT,
    )
  }

  pub(super) fn register_update(instance_id: &str) -> Self {
    Self::register_with_timeout(
      instance_id,
      InstallKind::UpdateApply,
      MODPACK_OPERATION_TIMEOUT,
    )
  }

  pub(super) fn register_with_timeout(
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
pub(super) fn ensure_install_not_cancelled(instance_id: &str) -> USTBLResult<()> {
  if install_control(instance_id).is_some_and(|control| control.cancel_requested()) {
    return Err(InstanceError::ModpackInstallInterrupted.into());
  }
  Ok(())
}

/// A deadline is reported as the existing generic task failure. User
/// cancellation keeps the interrupted wording, and a timeout after the commit
/// point leaves the result alone because no cancellation was accepted there.
pub(super) fn map_operation_timeout<T>(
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
pub(super) async fn until_install_cancelled<T>(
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
pub(super) async fn wait_for_plan_guard(root: &Path) -> USTBLResult<PlanGuard> {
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
pub(super) fn held_by_preview(root: &Path) -> bool {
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
pub(super) async fn acquire_over_preview(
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
pub(super) const PREVIEW_RELEASE_POLLS: usize = 500;

/// The preview task of each instance. A new preview aborts the previous one.
pub(super) fn prepare_handles() -> &'static Mutex<HashMap<String, tokio::task::AbortHandle>> {
  static HANDLES: OnceLock<Mutex<HashMap<String, tokio::task::AbortHandle>>> = OnceLock::new();
  HANDLES.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn cancel_prepare(instance_id: &str) {
  if let Ok(mut handles) = prepare_handles().lock() {
    if let Some(handle) = handles.remove(instance_id) {
      handle.abort();
    }
  }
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
