//! Checking for a new version, unlinking, rolling back and following.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CheckStatus {
  /// The instance has no followable identity.
  NotFollowing,
  /// The player paused following; nothing is checked.
  Paused,
  /// Version isolation is off or the baseline is unusable, so the instance
  /// cannot be compared safely. `reason` says which.
  NeedsRepair,
  /// The loader of the instance is not installed yet (a first install or an
  /// update is still finishing it), so nothing is compared.
  WaitingLoader,
  /// A persisted campus installation must be resumed or discarded first.
  Installing,
  UpToDate,
  /// Up to date, but managed files were changed here. Only reported when the
  /// caller asked for the local scan.
  LocalChanges,
  Available,
  /// The platform could not be asked; `reason` carries the error code.
  Unknown,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheck {
  pub status: CheckStatus,
  /// The player paused following; updates are shown but never forced.
  pub follow: bool,
  pub current_label: Option<String>,
  pub latest_version_id: Option<String>,
  pub latest_label: Option<String>,
  /// Error code explaining `Unknown` or `NeedsRepair`.
  pub reason: Option<String>,
  /// The previous update left a backup that can still be rolled back.
  pub can_roll_back: bool,
  /// Counted local changes against the last release; set by the local scan.
  pub local_changes: Option<usize>,
  /// The platform confirmed the followed project is gone, so this check
  /// detached the instance from it. Only set on the check that unlinked.
  pub unlinked: bool,
}

pub(super) fn check_of(status: CheckStatus, target: &Target) -> UpdateCheck {
  UpdateCheck {
    status,
    follow: target.origin.follow,
    current_label: target.instance.modpack_version.clone(),
    latest_version_id: None,
    latest_label: None,
    reason: None,
    can_roll_back: can_roll_back_last(&target.root),
    local_changes: None,
    unlinked: false,
  }
}

#[tauri::command]
pub async fn check_modpack_update(
  app: AppHandle,
  instance_id: String,
  scan_local: Option<bool>,
) -> USTBLResult<UpdateCheck> {
  let Some(target) = target(&app, &instance_id)? else {
    let staged = update_target(&app, &instance_id)?;
    let mut check = match &staged {
      Some(target) => picked_archive_check(target),
      None => settled_local_check(None),
    };
    if scan_local == Some(true) {
      check.local_changes = count_settled_local(&app, &instance_id).await;
    }
    return Ok(check);
  };
  check_unless_installing(&target, check_installed_modpack(&app, &target, scan_local)).await
}

/// Fetch the campus project listing once, so the startup check of every
/// followed campus instance is answered from it instead of one request each.
/// Never fails: without a listing the checks ask per project as before.
#[tauri::command]
pub async fn prime_campus_listing(app: AppHandle) {
  super::super::sources::prime_campus_listing(&app).await;
}

/// Drop the listing primed for the startup check, so later checks are fresh.
#[tauri::command]
pub fn clear_campus_listing() {
  super::super::sources::campus_listing().clear();
}

/// The check of an instance the engine does not follow (a settled local
/// import, or none with an origin). `local_changes` is set only by a scan.
pub(super) fn settled_local_check(local_changes: Option<usize>) -> UpdateCheck {
  UpdateCheck {
    status: CheckStatus::NotFollowing,
    follow: false,
    current_label: None,
    latest_version_id: None,
    latest_label: None,
    reason: None,
    can_roll_back: false,
    local_changes,
    unlinked: false,
  }
}

/// The local-change count of a local import against its baseline. `None`
/// when the instance is not a local import or has no matching baseline, so
/// there is nothing to compare.
pub(super) async fn count_settled_local(app: &AppHandle, instance_id: &str) -> Option<usize> {
  let target = changes_target(app, instance_id).ok()??;
  if target.origin.platform != OriginPlatform::Local || has_campus_install(&target.root) {
    return None;
  }
  let baseline = load_baseline(&target).await.ok()?;
  count_local_changes(&target.root, &baseline).await.ok()
}

/// The check of a local import with an archive picked to update it: the
/// archive is the update. Nothing is asked of a platform. Rolling back is not
/// offered: `rollback_modpack_update` does not serve local imports.
pub(super) fn picked_archive_check(target: &Target) -> UpdateCheck {
  let picked = local_update::pending_target(&target.root, &target.origin);
  UpdateCheck {
    latest_version_id: picked.as_ref().map(|picked| picked.sha1.clone()),
    latest_label: picked.map(|picked| picked.label),
    can_roll_back: false,
    ..check_of(CheckStatus::Available, target)
  }
}

pub(super) async fn check_installed_modpack(
  app: &AppHandle,
  target: &Target,
  scan_local: Option<bool>,
) -> USTBLResult<UpdateCheck> {
  if !target.origin.follow {
    return Ok(check_of(CheckStatus::Paused, target));
  }
  if !get_instance_game_config(app, &target.instance).version_isolation {
    return Ok(UpdateCheck {
      reason: Some(InstanceError::ModpackUpdateNotIsolated.to_string()),
      ..check_of(CheckStatus::NeedsRepair, target)
    });
  }
  let baseline = match load_baseline(target).await {
    Ok(baseline) => baseline,
    Err(err) => {
      return Ok(UpdateCheck {
        reason: Some(err.0),
        ..check_of(CheckStatus::NeedsRepair, target)
      })
    }
  };
  if target.instance.mod_loader.status != ModLoaderStatus::Installed {
    return Ok(check_of(CheckStatus::WaitingLoader, target));
  }
  match light_check(app, target).await {
    // The status stays `Available`; the count rides along so the local
    // edits can be shown next to the update.
    Ok(LightCheck::Available {
      latest_version_id,
      latest_label,
    }) => Ok(UpdateCheck {
      latest_version_id: Some(latest_version_id),
      latest_label: Some(latest_label),
      local_changes: if scan_local == Some(true) {
        Some(count_local_changes(&target.root, &baseline).await?)
      } else {
        None
      },
      ..check_of(CheckStatus::Available, target)
    }),
    Ok(LightCheck::UpToDate) => {
      let mut check = check_of(CheckStatus::UpToDate, target);
      if scan_local == Some(true) {
        let changed = count_local_changes(&target.root, &baseline).await?;
        check.local_changes = Some(changed);
        if changed > 0 {
          check.status = CheckStatus::LocalChanges;
        }
      }
      Ok(check)
    }
    Ok(LightCheck::LineGone) => Ok(UpdateCheck {
      reason: Some(InstanceError::ModpackUpdateLineGone.to_string()),
      ..check_of(CheckStatus::Unknown, target)
    }),
    Ok(LightCheck::ProjectGone) => {
      // The project listing already confirmed the deletion, so the identity
      // is dropped on this same check.
      match unlink_origin(app, &target.instance.id, target).await {
        Ok(()) => {
          // The ledger groups rows by the origin in the instance list, so it
          // has to hear about the lost identity right away.
          refresh_and_update_instances(app, false).await;
          Ok(UpdateCheck {
            unlinked: true,
            ..check_of(CheckStatus::NotFollowing, target)
          })
        }
        Err(error) => Ok(UpdateCheck {
          reason: Some(error.0),
          ..check_of(CheckStatus::Unknown, target)
        }),
      }
    }
    Err(err) => Ok(UpdateCheck {
      reason: Some(err.0),
      ..check_of(CheckStatus::Unknown, target)
    }),
  }
}

pub(super) async fn check_unless_installing(
  target: &Target,
  check: impl std::future::Future<Output = USTBLResult<UpdateCheck>>,
) -> USTBLResult<UpdateCheck> {
  if has_campus_install(&target.root) {
    return Ok(check_of(CheckStatus::Installing, target));
  }
  check.await
}

/// What a light check found: whether there is a newer version, or why that
/// cannot be said. It never downloads a manifest.
pub(super) enum LightCheck {
  UpToDate,
  Available {
    latest_version_id: String,
    latest_label: String,
  },
  LineGone,
  ProjectGone,
}

/// Ask the platform what the newest version is, cheaply. Campus instances are
/// answered from the project listing (`GET /projects/{ref}`), which also
/// carries the deletion proof on its 404; the other platforms query their
/// version lists as before.
pub(super) async fn light_check(app: &AppHandle, target: &Target) -> USTBLResult<LightCheck> {
  if target.origin.platform != OriginPlatform::Campus {
    return match newest_version(app, target).await? {
      Some(latest) => Ok(LightCheck::Available {
        latest_version_id: latest.version_id,
        latest_label: latest.label,
      }),
      None => Ok(LightCheck::UpToDate),
    };
  }
  let Some(project) =
    super::super::sources::campus_project_for_light_check(app, &target.origin.project_id).await?
  else {
    return Ok(LightCheck::ProjectGone);
  };
  Ok(
    match super::super::sources::campus_line_status(&project.lines, &target.origin) {
      super::super::sources::CampusLineStatus::Current => LightCheck::UpToDate,
      super::super::sources::CampusLineStatus::Newer { id, version_number } => {
        LightCheck::Available {
          latest_version_id: id.to_string(),
          latest_label: version_number,
        }
      }
      super::super::sources::CampusLineStatus::LineGone => LightCheck::LineGone,
    },
  )
}

/// Drop the identity and baseline; the game files and isolation stay.
pub(super) async fn unlink_origin(
  app: &AppHandle,
  instance_id: &str,
  target: &Target,
) -> USTBLResult<()> {
  let _guard = ensure_unlink_safe(&target.root)?;
  let baseline_path = target.root.join(BASELINE_FILE_NAME);
  ensure_update_path(&target.root, &baseline_path)?;
  ensure_update_path(
    &target.root,
    &target
      .root
      .join(crate::instance::constants::INSTANCE_CFG_FILE_NAME),
  )?;
  // Clear stored identity before removing local metadata files so a crash
  // mid-unlink cannot leave an instance pointing at deleted baseline data.
  store_instance(app, instance_id, |instance| {
    instance.origin = None;
    instance.modpack_version = None;
  })
  .await?;
  match fs::remove_file(&baseline_path) {
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
    result => result?,
  }
  release::remove(&target.root)?;
  super::super::ignores::remove(&target.root);
  plan_cache::clear_plan_cache(&target.root);
  invalidate_scan_cache(&target.root);
  Ok(())
}

/// Detach the instance from its modpack: identity and baseline go, the game
/// files stay. Refused while an update transaction is unfinished.
#[tauri::command]
pub async fn unlink_modpack_origin(app: AppHandle, instance_id: String) -> USTBLResult<()> {
  let target = target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  crate::instance::modpack::publish::commands::settle_adoption(&app, &instance_id).await?;
  unlink_origin(&app, &instance_id, &target).await?;
  refresh_and_update_instances(&app, false).await;
  Ok(())
}

/// Take back the previous update. Returns whether there was one to take back.
#[tauri::command]
pub async fn rollback_modpack_update(app: AppHandle, instance_id: String) -> USTBLResult<bool> {
  let target = target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  ensure_not_running(&app, &instance_id)?;
  let root = target.root.clone();
  let check_app = app.clone();
  let done = tokio::task::spawn_blocking({
    let root = root.clone();
    move || roll_back_last_checked(&root, || ensure_not_running(&check_app, &instance_id))
  })
  .await
  .map_err(|e| crate::error::USTBLError(e.to_string()))??;
  if done {
    plan_cache::clear_plan_cache(&root);
    refresh_and_update_instances(&app, false).await;
  }
  Ok(done)
}

/// Pause or resume following. A paused instance is never checked; its identity
/// and baseline stay, so resuming picks up where it left off.
#[tauri::command]
pub async fn set_modpack_follow(
  app: AppHandle,
  instance_id: String,
  follow: bool,
) -> USTBLResult<()> {
  target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  store_instance(&app, &instance_id, |instance| {
    if let Some(origin) = instance.origin.as_mut() {
      origin.follow = follow;
    }
  })
  .await
}

/// The modpack version the launcher already announced for this instance.
/// `None` when no version was announced yet or the record is unreadable.
#[tauri::command]
pub async fn get_modpack_update_notice(
  app: AppHandle,
  instance_id: String,
) -> USTBLResult<Option<String>> {
  let instance = current_instance(&app, &instance_id)?;
  let notice = read_update_notice(&instance.version_path);
  Ok(notice.map(|n| n.version_id))
}

/// Remember that the launcher announced `version_id` for this instance, so a
/// later startup check does not announce the same version again.
#[tauri::command]
pub async fn set_modpack_update_notice(
  app: AppHandle,
  instance_id: String,
  version_id: String,
) -> USTBLResult<()> {
  let instance = current_instance(&app, &instance_id)?;
  write_update_notice(&instance.version_path, &UpdateNotice { version_id })
}
