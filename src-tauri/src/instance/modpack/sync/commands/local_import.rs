//! Updating a local import from an archive the player picks.

use super::*;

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

  let facts = super::super::sources::local_pack_facts(&source).await?;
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
    let previous_archive = super::super::sources::archive_path(&root, &previous.sha1);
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
