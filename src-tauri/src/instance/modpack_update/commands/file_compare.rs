//! The line diff of one file of a cached plan.

use super::*;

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
pub(super) async fn read_local_text(root: &Path, path: &str) -> Option<Vec<u8>> {
  let enabled = root.join(path);
  match tokio::fs::read(&enabled).await {
    Ok(bytes) => Some(bytes),
    Err(_) => tokio::fs::read(root.join(format!("{path}.disabled")))
      .await
      .ok(),
  }
}

/// The new version's bytes of one file the plan remembered a source for.
pub(super) async fn fetch_diff_remote(
  app: &AppHandle,
  target: &Target,
  cache: &PlanCache,
  stored: super::super::remote::StoredRemoteFile,
) -> USTBLResult<Vec<u8>> {
  let max = text::MAX_TEXT_SIZE as u64;
  if let super::super::remote::StoredFileSource::Listed { entry, .. } = &stored.source {
    let range = cache
      .diff_sources
      .range
      .as_ref()
      .ok_or(InstanceError::ModpackUpdateStale)?;
    return super::super::preview_fetch::read_listed_entry(app, &target.root, range, entry, max)
      .await;
  }
  let file = super::super::remote::RemoteFile::from_stored(stored, |version_id| {
    super::super::packs::PackSession::new(
      super::super::packs::AppTransport::new(app.clone()),
      version_id,
    )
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
    .join(super::super::remote::UPDATE_DIR)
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
