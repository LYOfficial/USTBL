//! Reading the instances of the game directories into the managed instance
//! list, at startup and on request, and the loader preparations deferred by it.

use super::isolation::should_lock_on_refresh;
use super::misc::{get_instance_game_config, unify_instance_name};
use crate::error::USTBLResult;
use crate::instance::helpers::client_jar::load_game_version_from_jar;
use crate::instance::helpers::client_json::{libraries_to_info, patches_to_info, McClientInfo};
use crate::instance::helpers::identity::{
  dedup_instance_ids, migrated_selected_id, read_or_assign_id,
};
use crate::instance::helpers::loader::cleanroom::download_cleanroom_libraries;
use crate::instance::helpers::loader::forge::{download_forge_libraries, forge_installer_missing};
use crate::instance::helpers::loader::neoforge::download_neoforge_libraries;
use crate::instance::helpers::loader::optifine::download_optifine_libraries;
use crate::instance::helpers::loader_lifecycle::{
  claim_download, fail_download, recover_interrupted, LOADER_LIFECYCLE,
};
use crate::instance::models::misc::{
  Instance, ModLoader, ModLoaderStatus, ModLoaderType, OptiFine,
};
use crate::launcher_config::models::{GameDirectory, LauncherConfig};
use crate::resource::helpers::misc::get_source_priority_list;
use crate::storage::{load_json_async, read_json, JsonRead, Storage};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::{AppHandle, Manager};
use zip::ZipArchive;

/// A corrupt or unreadable instance config keeps the instance out of the list.
/// The original file is left alone so the user can repair or remove it.
pub(super) fn refresh_config_allowed(path: &Path) -> bool {
  match read_json::<serde_json::Value>(path) {
    JsonRead::Value(_) | JsonRead::Missing => true,
    JsonRead::Corrupt(_) | JsonRead::Unreadable(_) => {
      log::warn!(
        "Skipping instance with unreadable config: {}",
        path.display()
      );
      false
    }
  }
}

/// A Forge installer download that a refresh claimed but has not run. Resolving
/// the installer URL can take a network round trip, which must not happen while
/// the refresh holds LOADER_LIFECYCLE, so the claim (persisted under the lock) is
/// kept and the download runs after the lock is released.
pub(crate) struct DeferredPreparation {
  pub(super) instance: Instance,
  pub(super) client: McClientInfo,
}

/// Persist a failed loader or OptiFine download and publish it to the instance
/// table. Only the status changes, from the file on disk; `instance` is a
/// snapshot and must not be written back as a whole. Call while holding
/// LOADER_LIFECYCLE.
pub(crate) async fn record_failed_preparation(
  app: &AppHandle,
  instance: &Instance,
  optifine: bool,
) {
  if let Err(error) = fail_download(instance, optifine).await {
    log::warn!("Could not save the failed download state: {error:?}");
  }
  let state = app.state::<Mutex<HashMap<String, Instance>>>();
  let Ok(mut table) = state.lock() else {
    return;
  };
  if let Some(current) = table.get_mut(&instance.id) {
    if optifine {
      if let Some(value) = &mut current.optifine {
        value.status = ModLoaderStatus::DownloadFailed;
      }
    } else {
      current.mod_loader.status = ModLoaderStatus::DownloadFailed;
    }
  }
}

/// Run the downloads a refresh deferred. Call after releasing LOADER_LIFECYCLE;
/// a failure takes the lock again only to record it.
pub(crate) async fn run_deferred_preparations(app: &AppHandle, deferred: Vec<DeferredPreparation>) {
  for DeferredPreparation {
    instance,
    mut client,
  } in deferred
  {
    let result = async {
      let priority = {
        let state = app.state::<Mutex<LauncherConfig>>();
        let config = state.lock()?;
        get_source_priority_list(&config)
      };
      download_forge_libraries(app, &priority, &instance, &mut client).await
    }
    .await;
    if let Err(error) = result {
      log::warn!(
        "Failed to install mod loader for {}: {:?}",
        instance.name,
        error
      );
      LOADER_LIFECYCLE
        .run(record_failed_preparation(app, &instance, false))
        .await;
    }
  }
}

pub(super) async fn refresh_instance(
  app: &AppHandle,
  mut version_path: PathBuf,
  name: String,
  jar_path: PathBuf,
  json_path: PathBuf,
  is_first_run: bool,
  deferred: &mut Vec<DeferredPreparation>,
) -> USTBLResult<Option<Instance>> {
  let mut client_data = match load_json_async::<McClientInfo>(&json_path).await {
    Ok(v) => v,
    Err(e) => {
      log::warn!("Failed to load client info for {}: {}", name, e);
      return Ok(None);
    }
  };
  if client_data.id != name {
    if let Ok(dst_dir) = unify_instance_name(&version_path, &client_data.id) {
      version_path = dst_dir;
    } else {
      log::warn!("Failed to unify instance name for {}", name);
      return Ok(None);
    }
  }
  let name = client_data.id.clone();
  let cfg_path = Instance {
    version_path: version_path.clone(),
    ..Default::default()
  }
  .get_json_cfg_path();
  if !refresh_config_allowed(&cfg_path) {
    return Ok(None);
  }
  let mut cfg_read = Instance {
    version_path: version_path.clone(),
    ..Default::default()
  }
  .load_json_cfg()
  .await
  .unwrap_or_default();
  // The saved path is where the config lived when it was written, which is wrong
  // for a copied folder. Claims and failures save through this value.
  cfg_read.version_path = version_path.clone();
  cfg_read.id = read_or_assign_id(&version_path, &cfg_read.id);

  if cfg_read.mod_loader.status != ModLoaderStatus::Installed {
    let priority_list = {
      let launcher_config_state = app.state::<Mutex<LauncherConfig>>();
      let launcher_config = launcher_config_state.lock()?;
      get_source_priority_list(&launcher_config)
    };
    if let Err(e) = async {
      match cfg_read.mod_loader.status {
        ModLoaderStatus::NotDownloaded | ModLoaderStatus::DownloadFailed => {
          match cfg_read.mod_loader.loader_type {
            ModLoaderType::Forge => {
              if claim_download(&mut cfg_read, false).await? {
                if forge_installer_missing(app, &cfg_read) {
                  deferred.push(DeferredPreparation {
                    instance: cfg_read.clone(),
                    client: client_data.clone(),
                  });
                } else {
                  download_forge_libraries(app, &priority_list, &cfg_read, &mut client_data)
                    .await?;
                }
              }
            }
            ModLoaderType::NeoForge => {
              if claim_download(&mut cfg_read, false).await? {
                download_neoforge_libraries(app, &priority_list, &cfg_read, &mut client_data)
                  .await?;
              }
            }
            ModLoaderType::Cleanroom => {
              if claim_download(&mut cfg_read, false).await? {
                download_cleanroom_libraries(app, &priority_list, &cfg_read, &mut client_data)
                  .await?;
              }
            }
            _ => {}
          }
          Ok::<(), crate::error::USTBLError>(())
        }
        ModLoaderStatus::Downloading | ModLoaderStatus::Installing => {
          recover_interrupted(&mut cfg_read.mod_loader.status, is_first_run);
          Ok::<(), crate::error::USTBLError>(())
        }
        ModLoaderStatus::Installed => Ok(()),
      }
    }
    .await
    {
      log::warn!("Failed to install mod loader for {}: {:?}", name, e);
      cfg_read.mod_loader.status = ModLoaderStatus::DownloadFailed;
      cfg_read.save_json_cfg().await?;
    }
  }

  if cfg_read
    .optifine
    .as_ref()
    .is_some_and(|o| o.status != ModLoaderStatus::Installed)
  {
    let priority_list = {
      let launcher_config_state = app.state::<Mutex<LauncherConfig>>();
      let launcher_config = launcher_config_state.lock()?;
      get_source_priority_list(&launcher_config)
    };
    if let Err(e) = async {
      match cfg_read.optifine.as_ref().unwrap().status {
        ModLoaderStatus::Downloading | ModLoaderStatus::Installing => {
          recover_interrupted(
            &mut cfg_read.optifine.as_mut().unwrap().status,
            is_first_run,
          );
          Ok::<(), crate::error::USTBLError>(())
        }
        ModLoaderStatus::NotDownloaded | ModLoaderStatus::DownloadFailed => {
          if claim_download(&mut cfg_read, true).await? {
            download_optifine_libraries(app, &priority_list, &cfg_read, &mut client_data).await?;
          }
          Ok(())
        }
        ModLoaderStatus::Installed => Ok(()),
      }
    }
    .await
    {
      log::warn!("Failed to install OptiFine for {}: {:?}", name, e);
      if let Some(optifine_cfg) = &mut cfg_read.optifine {
        optifine_cfg.status = ModLoaderStatus::DownloadFailed;
      }
      cfg_read.save_json_cfg().await?;
    }
  }

  let (mut game_version, loader_version, loader_type, optifine_info) =
    if !client_data.patches.is_empty() {
      patches_to_info(&client_data.patches)
    } else {
      libraries_to_info(&client_data).await
    };
  // TODO: patches related logic
  if game_version.is_none() {
    let file = Cursor::new(tokio::fs::read(jar_path).await?);
    if let Ok(mut jar) = ZipArchive::new(file) {
      game_version = load_game_version_from_jar(&mut jar);
    }
  }

  if cfg_read.icon_src.is_empty() {
    cfg_read.icon_src = loader_type.to_icon_path().to_string();
  }

  let mod_loader_installed = cfg_read.mod_loader.status == ModLoaderStatus::Installed;
  let optifine_installed = cfg_read
    .optifine
    .as_ref()
    .is_some_and(|o| o.status == ModLoaderStatus::Installed);
  let optifine_filename = optifine_info.as_ref().map(|info| info.filename.clone());
  let optifine_version = optifine_info.map(|info| info.r#type.to_string());
  let mut instance = Instance {
    name,
    version: game_version.unwrap_or_default(),
    version_path,
    mod_loader: if !mod_loader_installed {
      // pass mod loader check if download is not ready
      cfg_read.mod_loader
    } else {
      ModLoader {
        loader_type,
        version: loader_version.unwrap_or_default(),
        status: ModLoaderStatus::Installed,
        branch: None,
      }
    },
    optifine: if !optifine_installed {
      cfg_read.optifine.clone()
    } else {
      Some(OptiFine {
        filename: optifine_filename.unwrap_or_default(),
        version: optifine_version.unwrap_or_default(),
        status: ModLoaderStatus::Installed,
      })
    },
    ..cfg_read
  };
  if should_lock_on_refresh(
    &instance,
    get_instance_game_config(app, &instance).version_isolation,
  ) {
    instance.isolation_locked = true;
  }
  // ignore error here, for now
  instance.save_json_cfg().await?;

  Ok(Some(instance))
}

pub async fn refresh_instances(
  app: &AppHandle,
  game_directory: &GameDirectory,
  is_first_run: bool,
) -> USTBLResult<Vec<Instance>> {
  let mut deferred = vec![];
  let instances = LOADER_LIFECYCLE
    .run(refresh_instances_inner(
      app,
      game_directory,
      is_first_run,
      &mut deferred,
    ))
    .await;
  run_deferred_preparations(app, deferred).await;
  instances
}

pub(super) async fn refresh_instances_inner(
  app: &AppHandle,
  game_directory: &GameDirectory,
  is_first_run: bool,
  deferred: &mut Vec<DeferredPreparation>,
) -> USTBLResult<Vec<Instance>> {
  let mut instances = vec![];
  // traverse the "versions" directory
  let versions_dir = game_directory.dir.join("versions");
  for entry in fs::read_dir(versions_dir)? {
    let entry = match entry {
      Ok(v) => v,
      Err(_) => continue,
    };
    let version_path = entry.path();
    if !version_path.is_dir() {
      continue;
    }

    let name = match entry.file_name().into_string() {
      Ok(v) => v,
      Err(_) => {
        log::warn!("Skipped instance with non-UTF-8 name: {:?}", version_path);
        continue;
      }
    };
    // A modpack update that died half way is undone before the instance is read.
    if is_first_run && version_path.join(".ustbl-update/journal.json").is_file() {
      match crate::instance::modpack::sync::apply::recover(&version_path) {
        Ok(outcome) => log::warn!("Recovered interrupted modpack update of {name}: {outcome:?}"),
        Err(error) => log::error!("Could not recover modpack update of {name}: {error:?}"),
      }
    }

    // if there exists name.jar and name.json, then it's a valid instance
    let jar_path = version_path.join(format!("{}.jar", name));
    let json_path = version_path.join(format!("{}.json", name));
    if !jar_path.exists() || !json_path.exists() {
      continue; // not a valid instance
    }

    match refresh_instance(
      app,
      version_path.clone(),
      name.clone(),
      jar_path,
      json_path,
      is_first_run,
      deferred,
    )
    .await
    {
      Ok(Some(mut instance)) => {
        instance.game_dir = game_directory.name.clone();
        instances.push(instance);
      }
      Ok(None) => {}
      Err(e) => {
        log::warn!(
          "Skipped invalid instance {} at {:?}: {:?}",
          name,
          version_path,
          e
        );
      }
    }
  }

  // Directory listing order is arbitrary; duplicate ids resolve by folder name.
  instances.sort_by(|a, b| a.name.cmp(&b.name));
  Ok(instances)
}

pub(super) async fn refresh_all_instances(
  app: &AppHandle,
  game_directories: &[GameDirectory],
  is_first_run: bool,
  deferred: &mut Vec<DeferredPreparation>,
) -> HashMap<String, Instance> {
  let mut ordered = vec![];
  for game_directory in game_directories {
    if let Ok(instances) =
      refresh_instances_inner(app, game_directory, is_first_run, deferred).await
    {
      ordered.extend(instances);
    }
  }
  dedup_instance_ids(ordered.iter_mut(), &HashSet::new());
  ordered
    .into_iter()
    .map(|instance| (instance.id.clone(), instance))
    .collect()
}

/// Rewrites a selected instance id saved by an older version to the instance's
/// current id. Safe to repeat: it does nothing once the id is current.
pub fn migrate_selected_instance_id(app: &AppHandle, instances: &HashMap<String, Instance>) {
  let binding = app.state::<Mutex<LauncherConfig>>();
  let Ok(mut config) = binding.lock() else {
    return;
  };
  let Some(id) = migrated_selected_id(instances, &config.states.shared.selected_instance_id) else {
    return;
  };
  let value = serde_json::to_string(&id).unwrap_or_default();
  if config
    .partial_update(app, "states.shared.selected_instance_id", &value)
    .is_ok()
  {
    let _ = config.save();
  }
}

pub async fn refresh_and_update_instances(app: &AppHandle, is_first_run: bool) {
  let mut deferred = vec![];
  LOADER_LIFECYCLE
    .run(refresh_and_update_instances_inner(
      app,
      is_first_run,
      &mut deferred,
    ))
    .await;
  run_deferred_preparations(app, deferred).await;
  if is_first_run {
    let pending = {
      let binding = app.state::<Mutex<HashMap<String, Instance>>>();
      let state = match binding.lock() {
        Ok(state) => state,
        Err(_) => return,
      };
      state
        .values()
        .filter(|instance| {
          instance
            .version_path
            .join(".ustbl-update/adopt-pending.json")
            .is_file()
        })
        .map(|instance| instance.id.clone())
        .collect::<Vec<_>>()
    };
    for instance_id in pending {
      if let Err(error) =
        crate::instance::modpack::publish::commands::settle_adoption(app, &instance_id).await
      {
        log::error!("Could not settle publish adoption of {instance_id}: {error:?}");
      }
    }
  }
}

pub(super) async fn refresh_and_update_instances_inner(
  app: &AppHandle,
  is_first_run: bool,
  deferred: &mut Vec<DeferredPreparation>,
) {
  // get launcher config -> local game directories
  let local_game_directories = {
    let binding = app.state::<Mutex<LauncherConfig>>();
    let state = binding.lock().unwrap();
    state.local_game_directories.clone()
  };
  let instances = refresh_all_instances(app, &local_game_directories, is_first_run, deferred).await;
  // update the instances in the app state
  {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    let mut state = binding.lock().unwrap();
    *state = instances.clone();
  }
  migrate_selected_instance_id(app, &instances);
}
