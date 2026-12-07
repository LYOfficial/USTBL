//! Which instance a command works on, and whether its game is running.

use super::*;

pub(super) fn ensure_update_path(root: &Path, path: &Path) -> USTBLResult<()> {
  ensure_no_reparse_point(root, path).map_err(|error| {
    crate::error::USTBLError::from(crate::file_error::tag(error, path, Some(root)))
  })
}

pub(super) struct Target {
  pub(super) instance: Instance,
  pub(super) origin: InstanceOrigin,
  pub(super) root: PathBuf,
}

pub(super) fn current_instance(app: &AppHandle, instance_id: &str) -> USTBLResult<Instance> {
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

pub(super) fn campus_instances_on_disk(app: &AppHandle) -> HashMap<String, Instance> {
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
pub(super) fn scan_campus_instances(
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
pub(super) fn is_settled_local(origin: &InstanceOrigin, installing: bool) -> bool {
  origin.platform == OriginPlatform::Local && !is_fresh(origin) && !installing
}

/// Whether the engine handles an instance with this origin. A settled local
/// import is left out, unless the caller works on an update and an archive
/// picked for it is staged.
pub(super) fn engine_handles(
  origin: &InstanceOrigin,
  root: &Path,
  installing: bool,
  with_picked_archive: bool,
) -> bool {
  !is_settled_local(origin, installing)
    || (with_picked_archive && local_update::pending_target(root, origin).is_some())
}

pub(super) fn target(app: &AppHandle, instance_id: &str) -> USTBLResult<Option<Target>> {
  target_with(app, instance_id, false)
}

/// [`target`] for the commands that compare and apply an update: a settled
/// local import is theirs too while an archive picked to update it is staged.
pub(super) fn update_target(app: &AppHandle, instance_id: &str) -> USTBLResult<Option<Target>> {
  target_with(app, instance_id, true)
}

/// [`target`] for the local-changes commands. They only read the files and the
/// baseline, so a settled local import is theirs too.
pub(super) fn changes_target(app: &AppHandle, instance_id: &str) -> USTBLResult<Option<Target>> {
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

pub(super) fn target_with(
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

pub(super) fn ensure_not_running(app: &AppHandle, instance_id: &str) -> USTBLResult<()> {
  let binding = app.state::<Mutex<Vec<LaunchingState>>>();
  let queue = binding.lock()?;
  let now_ms = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|elapsed| elapsed.as_millis() as u64)
    .unwrap_or(0);
  if queue.iter().enumerate().any(|(index, launching)| {
    launching.selected_instance.id == instance_id
      && launch_is_live(launching, index + 1 == queue.len(), now_ms, process_alive)
  }) {
    return Err(InstanceError::ModpackUpdateRunning.into());
  }
  Ok(())
}

/// How long a launch may sit between its steps before it counts as abandoned.
pub(super) const LAUNCH_STEPS_WINDOW_MS: u64 = 15 * 60 * 1000;

/// Whether a queued launch still has a game running or starting. An entry
/// outlives its game when the game crashed (the error window reads it) and
/// when a launch step failed before the game started, so being queued alone
/// does not say it runs. Once the game started its process decides; before
/// that only the newest entry can be in its steps (they work on the last
/// one), and only for a while. `id` is the launch's start in Unix milliseconds.
pub(super) fn launch_is_live(
  launching: &LaunchingState,
  is_newest: bool,
  now_ms: u64,
  alive: impl Fn(u32) -> bool,
) -> bool {
  if launching.pid != 0 {
    return alive(launching.pid);
  }
  is_newest && now_ms.saturating_sub(launching.id) < LAUNCH_STEPS_WINDOW_MS
}

pub(super) fn process_alive(pid: u32) -> bool {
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

/// The baseline is the record of what the modpack installed. Without a
/// matching one the instance cannot be compared safely.
pub(super) async fn load_baseline(target: &Target) -> USTBLResult<ModpackBaseline> {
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

/// An instance created for a modpack that has not installed a version yet.
pub(super) fn is_fresh(origin: &InstanceOrigin) -> bool {
  origin.version_id.is_empty()
}
