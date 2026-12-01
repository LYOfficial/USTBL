//! The local-changes list and its ignore commands.

use super::*;

/// A missing release record is repaired at most twice per process for one
/// instance/version: the initial lookup and one retry. This keeps an offline
/// instance usable without retrying a failed request on every render.
pub(super) static RELEASE_FETCH_ATTEMPTS: std::sync::LazyLock<Mutex<HashMap<String, u8>>> =
  std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) fn release_fetch_allowed(root: &Path, version_id: &str) -> bool {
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

pub(super) fn release_fetch_succeeded(root: &Path, version_id: &str) {
  let key = format!("{}\0{version_id}", root.to_string_lossy());
  RELEASE_FETCH_ATTEMPTS
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
    .remove(&key);
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModpackChangeDetail {
  pub version_id: String,
  pub label: String,
  pub incomplete: bool,
  pub entries: Vec<super::super::changes::ChangeDetailEntry>,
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
        super::super::sources::campus_base_remote(
          &app,
          &origin,
          &target.root,
          &target.instance.name,
        )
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
  let entries = super::super::changes::classify(&target.root, &baseline, &release, &listed).await?;
  Ok(ModpackChangeDetail {
    version_id: release.version_id,
    label: release.label,
    incomplete,
    entries,
  })
}

/// Map the ignore store's refusals onto the update errors: a request that no
/// longer matches the files is a stale one.
pub(super) fn ignore_error(error: super::super::ignores::IgnoreError) -> crate::error::USTBLError {
  match error {
    super::super::ignores::IgnoreError::Mismatch => InstanceError::ModpackUpdateStale.into(),
    super::super::ignores::IgnoreError::Io(message) => crate::error::USTBLError(message),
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
  range: Option<super::super::ignores::Region>,
) -> USTBLResult<()> {
  let target =
    changes_target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  let _guard = UpdateGuard::acquire(&target.root)?;
  let baseline = load_baseline(&target).await?;
  let root = target.root.clone();
  tokio::task::spawn_blocking(move || {
    super::super::ignores::add(&root, &baseline, &path, &baseline_sha1, range)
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
  super::super::changes::ignore_added_file(&target.root, &baseline, &release, &listed, &path)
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
) -> USTBLResult<Vec<super::super::ignores::IgnoredItem>> {
  let target =
    changes_target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  let baseline = load_baseline(&target).await?;
  let (release, _) = release::release_for(&target.root, &baseline);
  let root = target.root.clone();
  tokio::task::spawn_blocking(move || {
    super::super::ignores::list_for_release(&root, &baseline, &release)
  })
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
  range: Option<super::super::ignores::Region>,
) -> USTBLResult<()> {
  let target =
    changes_target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  let _guard = UpdateGuard::acquire(&target.root)?;
  let baseline = load_baseline(&target).await?;
  let root = target.root.clone();
  let undo_path = path.clone();
  tokio::task::spawn_blocking(move || {
    super::super::ignores::undo(&root, &baseline, &undo_path, range)
  })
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
  let relative = super::super::remote::safe_relative_path(&relative_path)?;
  reveal_item_in_dir(instance.version_path.join(relative)).map_err(crate::error::USTBLError::from)
}
