//! Installing and switching the mod loader of an instance.

use super::*;

#[tauri::command]
pub async fn finish_mod_loader_install(app: AppHandle, instance_id: String) -> USTBLResult<bool> {
  finish_mod_loader_install_inner(&app, &instance_id).await
}

#[tauri::command]
pub async fn prepare_mod_loader_install(
  app: AppHandle,
  instance_id: String,
  component: String,
) -> USTBLResult<bool> {
  let optifine = component == "optifine";
  // Everything except a Forge installer download runs under the lock. That
  // download resolves its URL over the network, so it is handed back and runs
  // after the lock is released.
  let deferred = LOADER_LIFECYCLE
    .run(async {
      let instance = {
        let state = app.state::<Mutex<HashMap<String, Instance>>>();
        let instance = state
          .lock()?
          .get(&instance_id)
          .cloned()
          .ok_or(InstanceError::InstanceNotFoundByID)?;
        instance
      };
      let status = if optifine {
        instance
          .optifine
          .as_ref()
          .ok_or(InstanceError::ClientJsonParseError)?
          .status
          .clone()
      } else {
        instance.mod_loader.status.clone()
      };
      if !preparation_allowed(&status) {
        return Ok(Preparation::NotAllowed);
      }
      let forge = matches!(
        instance.mod_loader.loader_type,
        ModLoaderType::Forge | ModLoaderType::LegacyForge
      );
      if !optifine && forge && forge_installer_missing(&app, &instance) {
        return Ok(Preparation::Deferred(instance));
      }
      match run_loader_preparation(&app, &instance, optifine).await {
        Ok(()) => Ok(Preparation::Done),
        Err(error) => {
          record_failed_preparation(&app, &instance, optifine).await;
          Err(error)
        }
      }
    })
    .await?;
  let instance = match deferred {
    Preparation::NotAllowed => return Ok(false),
    Preparation::Done => return Ok(true),
    Preparation::Deferred(instance) => instance,
  };
  if let Err(error) = run_loader_preparation(&app, &instance, false).await {
    LOADER_LIFECYCLE
      .run(record_failed_preparation(&app, &instance, false))
      .await;
    return Err(error);
  }
  Ok(true)
}

pub(super) enum Preparation {
  NotAllowed,
  Done,
  Deferred(Instance),
}

/// Download the libraries of a claimed loader or OptiFine install. Reads the
/// client json itself and takes no lock; the caller decides whether it runs
/// under LOADER_LIFECYCLE.
pub(super) async fn run_loader_preparation(
  app: &AppHandle,
  instance: &Instance,
  optifine: bool,
) -> USTBLResult<()> {
  let priority = {
    let state = app.state::<Mutex<LauncherConfig>>();
    let config = state.lock()?;
    get_source_priority_list(&config)
  };
  let mut client = load_json_async::<McClientInfo>(
    &instance
      .version_path
      .join(format!("{}.json", instance.name)),
  )
  .await?;
  if optifine {
    download_optifine_libraries(app, &priority, instance, &mut client).await
  } else {
    match instance.mod_loader.loader_type {
      ModLoaderType::Forge | ModLoaderType::LegacyForge => {
        download_forge_libraries(app, &priority, instance, &mut client).await
      }
      ModLoaderType::NeoForge => {
        download_neoforge_libraries(app, &priority, instance, &mut client).await
      }
      ModLoaderType::Cleanroom => {
        download_cleanroom_libraries(app, &priority, instance, &mut client).await
      }
      _ => Ok(()),
    }
  }
}

pub(super) async fn finish_mod_loader_install_inner(
  app: &AppHandle,
  instance_id: &str,
) -> USTBLResult<bool> {
  // Keep only the claim under the lifecycle lock. The processors may run for
  // minutes and must not block instance-list refreshes.
  let claimed = LOADER_LIFECYCLE
    .run(async {
      let snapshot = {
        let binding = app.state::<Mutex<HashMap<String, Instance>>>();
        let state = binding.lock()?;
        state
          .get(instance_id)
          .ok_or(InstanceError::InstanceNotFoundByID)?
          .clone()
      };
      let mut instance = snapshot.load_json_cfg().await?;
      {
        use crate::tasks::events::GEventStatus;
        use crate::tasks::monitor::TaskMonitor;
        use std::pin::Pin;
        let groups = app.state::<Pin<Box<TaskMonitor>>>().state_list();
        if groups.iter().any(|group| {
          let key = group
            .task_group
            .rsplit_once('@')
            .map_or(group.task_group.as_str(), |(key, _)| key);
          key.split_once('?').is_some_and(|(name, id)| {
            id == instance_id
              && matches!(
                name,
                "forge-libraries"
                  | "neoforge-libraries"
                  | "cleanroom-libraries"
                  | "optifine-libraries"
              )
              && matches!(group.status, GEventStatus::Started | GEventStatus::Stopped)
          })
        }) {
          return Ok::<
            Option<(
              Instance,
              crate::instance::helpers::loader_lifecycle::InstallSteps,
            )>,
            crate::error::USTBLError,
          >(None);
        }
      }
      Ok(
        claim_install(&mut instance)
          .await?
          .map(|steps| (instance, steps)),
      )
    })
    .await?;
  let Some((instance, steps)) = claimed else {
    return Ok(false);
  };

  // The marker is already durable; run the expensive work without the global
  // lock. A concurrent refresh sees Installing and leaves it untouched.
  let process_result = async {
    let client_info_dir = instance
      .version_path
      .join(format!("{}.json", instance.name));
    let client_info = load_json_async::<McClientInfo>(&client_info_dir).await?;
    let install_profile_dir = instance.version_path.join("install_profile.json");
    if steps.loader {
      if !loader_patch_ready(&client_info, instance.mod_loader.loader_type) {
        return Err(InstanceError::ProcessorExecutionFailed.into());
      }
      if install_profile_dir.exists() {
        let install_profile = load_json_async::<InstallProfile>(&install_profile_dir).await?;
        // Some Forge installers (including 1.12.2) have no client steps.
        if !install_profile.processors.is_empty() {
          execute_processors(app, &instance, &client_info, &install_profile).await?;
        }
      }
    }
    if steps.optifine {
      if !optifine_patch_ready(&client_info) {
        return Err(InstanceError::ProcessorExecutionFailed.into());
      }
      finish_optifine_install(app, &instance, &client_info).await?;
    }
    Ok(())
  }
  .await;

  // Only the final status write and publication to the in-memory map are
  // serialized. This also publishes DownloadFailed when processors fail.
  LOADER_LIFECYCLE
    .run(async {
      // The claim snapshot only located the config and fed the processors; the
      // saved config (re-read inside the lock) is what gets published.
      let (saved, result) = complete_install(&instance, steps, process_result).await;
      if let Some(saved) = saved {
        let binding = app.state::<Mutex<HashMap<String, Instance>>>();
        let mut state = binding.lock()?;
        let current = state
          .get_mut(instance_id)
          .ok_or(InstanceError::InstanceNotFoundByID)?;
        current.mod_loader = saved.mod_loader;
        current.optifine = saved.optifine;
      }
      result
    })
    .await
    .map(|()| true)
}

#[tauri::command]
pub async fn check_change_mod_loader_availablity(
  app: AppHandle,
  instance_id: String,
) -> USTBLResult<bool> {
  let instance = {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    let launcher_config_state = binding.lock()?;
    launcher_config_state
      .get(&instance_id)
      .ok_or(InstanceError::InstanceNotFoundByID)?
      .clone()
  };

  let json_path = instance
    .version_path
    .join(format!("{}.json", instance.name));
  if !json_path.exists() {
    return Err(InstanceError::NotSupportChangeModLoader.into());
  }

  let current_info: McClientInfo = load_json_async(&json_path)
    .await
    .map_err(|_| InstanceError::NotSupportChangeModLoader)?;

  if current_info.patches.is_empty() || current_info.component_profile.is_some() {
    return Err(InstanceError::NotSupportChangeModLoader.into());
  }

  Ok(true)
}

#[tauri::command]
pub async fn change_mod_loader(
  app: AppHandle,
  instance_id: String,
  new_mod_loader: ModLoaderResourceInfo,
  is_install_fabric_api: Option<bool>,
) -> USTBLResult<()> {
  switch_mod_loader(
    app,
    instance_id,
    new_mod_loader,
    is_install_fabric_api,
    false,
  )
  .await
}

/// keep_fabric_api leaves the Fabric API mods alone when leaving Fabric; a
/// modpack update manages those files itself.
pub(crate) async fn switch_mod_loader(
  app: AppHandle,
  instance_id: String,
  new_mod_loader: ModLoaderResourceInfo,
  is_install_fabric_api: Option<bool>,
  keep_fabric_api: bool,
) -> USTBLResult<()> {
  let instance = {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    let state = binding.lock()?;
    state
      .get(&instance_id)
      .ok_or(InstanceError::InstanceNotFoundByID)?
      .clone()
  };
  let version_isolation = get_instance_game_config(&app, &instance).version_isolation;
  // Get priority list
  let priority_list = {
    let launcher_config_state = app.state::<Mutex<LauncherConfig>>();
    let launcher_config = launcher_config_state.lock()?;
    get_source_priority_list(&launcher_config)
  };

  // load current version info
  let json_path = instance
    .version_path
    .join(format!("{}.json", instance.name));
  let current_info: McClientInfo = load_json_async(&json_path).await?;
  if current_info.component_profile.is_some() {
    return Err(InstanceError::NotSupportChangeModLoader.into());
  }
  let vanilla_info = current_info
    .patches
    .first()
    .cloned()
    .ok_or(InstanceError::NotSupportChangeModLoader)?;

  let mod_loader = ModLoader {
    loader_type: new_mod_loader.loader_type,
    version: new_mod_loader.version.clone(),
    status: if matches!(
      new_mod_loader.loader_type,
      ModLoaderType::Unknown | ModLoaderType::Fabric
    ) {
      ModLoaderStatus::Installed
    } else {
      ModLoaderStatus::NotDownloaded
    },
    branch: new_mod_loader.branch.clone(),
  };
  let game_version = instance.version.clone();
  let subdirs = get_instance_subdir_paths(
    &app,
    &instance,
    &[&InstanceSubdirType::Libraries, &InstanceSubdirType::Mods],
  )
  .ok_or(InstanceError::InstanceNotFoundByID)?;
  let [libraries_dir, mods_dir] = subdirs.as_slice() else {
    return Err(InstanceError::InstanceNotFoundByID.into());
  };
  // construct new version info
  let mut version_info: McClientInfo = vanilla_info.clone();
  version_info.id = current_info.id.clone();
  version_info.jar = Some(instance.name.clone());
  version_info.java_version = vanilla_info
    .java_version
    .clone()
    .or(current_info.java_version);
  version_info.client_version = Some(instance.version.clone());
  version_info.patches = vec![vanilla_info];

  // install new mod loader
  let mut task_params: Vec<PTaskParam> = Vec::new();
  install_mod_loader(
    app.clone(),
    &priority_list,
    &game_version,
    &mod_loader,
    libraries_dir.to_path_buf(),
    mods_dir.to_path_buf(),
    &mut version_info,
    &mut task_params,
    is_install_fabric_api,
  )
  .await?;

  // Only touch the old loader's API after planning the replacement succeeded.
  if instance.mod_loader.loader_type == ModLoaderType::Fabric
    && version_isolation
    && !keep_fabric_api
  {
    remove_fabric_api_mods(mods_dir).await?;
  }

  save_json_async(&version_info, &json_path).await?;
  let next_loader = mod_loader.clone();
  store_instance(&app, &instance_id, move |stored| {
    stored.mod_loader = next_loader;
  })
  .await
  .map_err(|_| InstanceError::FileCreationFailed)?;

  schedule_progressive_task_group(
    app.clone(),
    format!(
      "change-mod-loader?{} {}",
      mod_loader.loader_type, mod_loader.version
    ),
    task_params,
    true,
  )
  .await?;

  Ok(())
}
