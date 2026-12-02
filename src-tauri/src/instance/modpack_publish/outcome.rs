//! What a finished publish does to the instance: adopting the published
//! version as its baseline, and settling an adoption that was interrupted.

use crate::error::{USTBLError, USTBLResult};
use crate::file_error::{tag, AtPath};
use crate::instance::helpers::misc::get_instance_game_config;
use crate::instance::helpers::modpack::multimc::profile::safe_relative;
use crate::instance::models::misc::{Instance, InstanceError, InstanceOrigin, OriginPlatform};
use crate::instance::modpack_core::base_store;
use crate::instance::modpack_core::baseline::{
  canonical_loader_version, BaselineLoader, ModpackBaseline, BASELINE_FILE_NAME,
};
use crate::instance::modpack_update::commands::store_instance;
use crate::instance::modpack_update::commands::{fast_forward, PlanGuard};
use crate::instance::modpack_update::decide::Policy;
use crate::instance::modpack_update::plan::{compare, Compared};
use crate::instance::modpack_update::release;
use crate::instance::modpack_update::sources::campus_base_remote;
use crate::storage::{save_json_async, write_json_atomic};
use crate::utils::fs::ensure_no_reparse_point;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::{AppHandle, Manager};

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
pub(super) enum AdoptionPhase {
  Deleting,
  Finalizing,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AdoptionPending {
  pub(super) schema: u32,
  pub(super) phase: AdoptionPhase,
  pub(super) paths: Vec<String>,
  pub(super) origin: InstanceOrigin,
  pub(super) label: String,
}

pub(super) const ADOPTION_PENDING_SCHEMA: u32 = 1;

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

pub(super) fn may_follow(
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
pub(super) fn adopt_action(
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
pub(super) fn is_fast_forward_after_delete_rules(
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
          !(change.kind == crate::instance::modpack_core::keys::ChangeKind::Delete
            && remote.policy_of(&change.path) == Policy::Delete)
        }),
      compared.diff.conflicts.len(),
      false,
    )
}

#[cfg(test)]
pub(super) fn is_fast_forward(compared: &Compared) -> bool {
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

pub(super) fn publish_delete_paths(
  root: &Path,
  compared: &Compared,
  remote: &crate::instance::modpack_update::remote::RemoteModpack,
) -> USTBLResult<Vec<String>> {
  let mut paths = Vec::new();
  for change in compared.diff.changes.iter().filter(|change| {
    change.kind == crate::instance::modpack_core::keys::ChangeKind::Delete
      && remote.policy_of(&change.path) == Policy::Delete
  }) {
    safe_relative(&change.path)?;
    for path in [
      change.path.clone(),
      format!(
        "{}{}",
        change.path,
        crate::instance::modpack_core::keys::DISABLED_SUFFIX
      ),
    ] {
      if root.join(&path).is_file() {
        paths.push(path);
      }
    }
  }
  Ok(paths)
}

pub(super) fn adopt_pending_path(root: &Path) -> PathBuf {
  root.join(".ustbl-update").join("adopt-pending.json")
}

pub(super) fn staged_adopt_baseline(root: &Path) -> PathBuf {
  root.join(".ustbl-update").join("adopt-baseline.json")
}

pub(super) fn staged_adopt_release(root: &Path) -> PathBuf {
  root.join(".ustbl-update").join("adopt-release.json")
}

pub(super) fn ensure_publish_path(root: &Path, path: &Path) -> USTBLResult<()> {
  ensure_no_reparse_point(root, path).map_err(|error| tag(error, path, Some(root)).into())
}

pub(super) fn read_adoption_pending(root: &Path) -> USTBLResult<Option<AdoptionPending>> {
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

pub(super) fn io_invalid_data(error: serde_json::Error, path: &Path, root: &Path) -> USTBLError {
  tag(
    std::io::Error::new(std::io::ErrorKind::InvalidData, error),
    path,
    Some(root),
  )
  .into()
}

pub(super) fn write_adoption_pending(root: &Path, pending: &AdoptionPending) -> USTBLResult<()> {
  let path = adopt_pending_path(root);
  ensure_publish_path(root, &path)?;
  write_json_atomic(&path, pending)?;
  Ok(())
}

pub(super) fn clear_adoption_pending(root: &Path) {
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

pub(super) fn restore_publish_deletes(root: &Path, paths: &[String]) -> USTBLResult<()> {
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

pub(super) fn install_staged_record(staged: &Path, target: &Path, root: &Path) -> USTBLResult<()> {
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

pub(super) async fn commit_adoption_identity<F, Fut>(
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
pub(super) fn backup_and_delete_publish_files(root: &Path, paths: &[String]) -> USTBLResult<usize> {
  backup_and_delete_publish_files_inner(root, paths, false)
}

pub(super) fn backup_and_delete_publish_files_for_adoption(
  root: &Path,
  paths: &[String],
) -> USTBLResult<usize> {
  backup_and_delete_publish_files_inner(root, paths, true)
}

pub(super) fn backup_and_delete_publish_files_inner(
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

pub(super) async fn try_adopt(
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

pub(super) fn adopt_instance_identity(
  instance: &mut Instance,
  origin: InstanceOrigin,
  version: String,
) {
  instance.origin = Some(origin);
  instance.modpack_version = Some(version);
  instance.isolation_locked = true;
}

#[cfg(test)]
pub(super) mod tests;
