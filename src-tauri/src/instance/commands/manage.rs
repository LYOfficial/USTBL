//! Commands on instances themselves: listing, configuration, game config,
//! deletion, renaming, icons and shortcuts.

use super::*;

#[tauri::command]
pub async fn retrieve_instance_list(app: AppHandle) -> USTBLResult<Vec<InstanceSummary>> {
  refresh_and_update_instances(&app, false).await; // firstly refresh and update
  let global_game_config = get_global_game_config(&app);
  let mut summary_list = Vec::new();

  let instance_binding = app.state::<Mutex<HashMap<String, Instance>>>();
  let mut instances = instance_binding.lock().unwrap().clone();
  for (id, instance) in crate::instance::modpack_update::commands::pending_campus_instances(&app) {
    instances.entry(id).or_insert(instance);
  }
  // The refresh covers the main table; this also covers a pending install.
  migrate_selected_instance_id(&app, &instances);
  for (id, instance) in instances.iter() {
    let (is_version_isolated, isolation_source) = resolve_isolation(instance, &global_game_config);

    summary_list.push(
      InstanceSummary::from_instance(
        &app,
        id.clone(),
        instance,
        is_version_isolated,
        isolation_source.as_str(),
      )
      .await,
    );
  }

  let config_binding = app.state::<Mutex<LauncherConfig>>();
  let mut config_state = config_binding.lock()?;
  // sort instances (starred instance will be pinned to top by frontend)
  let version_cmp_fn = build_game_version_cmp_fn(&app);
  match config_state.states.all_instances_page.sort_by.as_str() {
    "versionAsc" => {
      summary_list.sort_by(|a, b| {
        version_cmp_fn(&a.version, &b.version)
          .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
      });
    }
    "versionDesc" => {
      summary_list.sort_by(|a, b| {
        version_cmp_fn(&b.version, &a.version)
          .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
      });
    }
    _ => {
      summary_list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    }
  }

  // ensure an instance is selected if instance list is not empty
  if !summary_list.is_empty()
    && !summary_list
      .iter()
      .any(|instance| instance.id == config_state.states.shared.selected_instance_id)
  {
    config_state.partial_update(
      &app,
      "states.shared.selected_instance_id",
      &serde_json::to_string(&summary_list[0].id).unwrap_or_default(),
    )?;
    config_state.save()?;
  }

  Ok(summary_list)
}

#[tauri::command]
pub async fn update_instance_config(
  app: AppHandle,
  instance_id: String,
  key_path: String,
  value: String,
) -> USTBLResult<()> {
  let instance = {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    let mut state = binding.lock().unwrap();
    let instance = state
      .get_mut(&instance_id)
      .ok_or(InstanceError::InstanceNotFoundByID)?;
    let key_path = {
      let mut snake = String::new();
      for (i, ch) in key_path.char_indices() {
        if i > 0 && ch.is_uppercase() {
          snake.push('_');
        }
        snake.push(ch.to_ascii_lowercase());
      }
      snake
    };
    // PartialUpdate not support Option<T> yet
    if key_path == "description" {
      instance.description = serde_json::from_str::<String>(&value).unwrap_or(value);
    } else if key_path == "icon_src" {
      instance.icon_src = serde_json::from_str::<String>(&value).unwrap_or(value);
    } else if key_path == "starred" {
      instance.starred = value.parse::<bool>()?;
    } else if key_path == "use_spec_game_config" {
      let value = value.parse::<bool>()?;
      instance.use_spec_game_config = value;
      if value && instance.spec_game_config.is_none() {
        instance.spec_game_config = Some(get_global_game_config(&app));
      }
    } else if key_path.starts_with("spec_game_config.") {
      let key = key_path.split_at("spec_game_config.".len()).1;
      if let Some(game_config) = instance.spec_game_config.as_mut() {
        game_config.update(key, &value)?;
      }
    } else {
      return Err(PartialError::NotFound.into());
    }
    instance.clone()
  };
  instance.save_json_cfg().await?;
  Ok(())
}

#[tauri::command]
pub fn retrieve_instance_game_config(
  app: AppHandle,
  instance_id: String,
) -> USTBLResult<GameConfig> {
  let binding = app.state::<Mutex<HashMap<String, Instance>>>();
  let state = binding.lock().unwrap();
  let instance = state
    .get(&instance_id)
    .ok_or(InstanceError::InstanceNotFoundByID)?;

  Ok(get_instance_game_config(&app, instance))
}

#[tauri::command]
pub async fn restore_instance_game_config(app: AppHandle, instance_id: String) -> USTBLResult<()> {
  let instance = {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    let mut state = binding.lock().unwrap();
    let instance = state
      .get_mut(&instance_id)
      .ok_or(InstanceError::InstanceNotFoundByID)?;
    instance.spec_game_config = Some(get_global_game_config(&app));
    instance.clone()
  };
  instance.save_json_cfg().await?;
  Ok(())
}

#[tauri::command]
pub fn retrieve_instance_subdir_path(
  app: AppHandle,
  instance_id: String,
  dir_type: InstanceSubdirType,
) -> USTBLResult<PathBuf> {
  match get_instance_subdir_path_by_id(&app, &instance_id, &dir_type) {
    Some(path) => Ok(path),
    None => Err(InstanceError::InstanceNotFoundByID.into()),
  }
}

#[tauri::command]
pub async fn delete_instance(
  app: AppHandle,
  instance_id: String,
  on_progress: tauri::ipc::Channel<InstanceDeletionProgress>,
) -> USTBLResult<()> {
  let version_path = {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    let instances = binding.lock()?;
    instances
      .get(&instance_id)
      .ok_or(InstanceError::InstanceNotFoundByID)?
      .version_path
      .clone()
  };

  LOADER_LIFECYCLE
    .run(async move {
      tauri::async_runtime::spawn_blocking(move || -> USTBLResult<()> {
        remove_instance_blocking(&app, &instance_id, &version_path, |progress| {
          let _ = on_progress.send(progress);
        })
      })
      .await?
    })
    .await
}

/// Delete an instance's files, forget it and move the selection off it.
/// Blocking; shared by `delete_instance` and discarding a first install.
pub(crate) fn remove_instance_blocking(
  app: &AppHandle,
  instance_id: &str,
  version_path: &Path,
  report: impl FnMut(InstanceDeletionProgress),
) -> USTBLResult<()> {
  cancel_mod_info_refresh(instance_id);
  delete_instance_files(version_path, report)?;
  crate::instance::modpack_update::plan::invalidate_scan_cache(version_path);

  let next_instance_id = {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    let mut instances = binding.lock()?;
    forget_instance(&mut instances, instance_id)
  };
  let binding = app.state::<Mutex<LauncherConfig>>();
  let mut config = binding.lock()?;
  if config.states.shared.selected_instance_id == instance_id {
    config.partial_update(
      app,
      "states.shared.selected_instance_id",
      &serde_json::to_string(&next_instance_id)?,
    )?;
    config.save()?;
  }
  Ok(())
}

/// Drop the instance from the table; returns the ID to select instead.
pub(super) fn forget_instance(
  instances: &mut HashMap<String, Instance>,
  instance_id: &str,
) -> String {
  instances.remove(instance_id);
  instances.keys().next().cloned().unwrap_or_default()
}

/// Changes only the display name; the folder, jar and version json stay as they
/// are, so it also works while the game runs. An empty name restores the default
/// (the folder name). Returns the name now shown.
#[tauri::command]
pub async fn rename_instance(
  app: AppHandle,
  instance_id: String,
  new_name: String,
) -> USTBLResult<String> {
  let display_name = new_name.trim().to_string();
  let in_table = {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    let state = binding.lock().unwrap();
    state.get(&instance_id).cloned()
  };
  let (located, pending) = match in_table {
    Some(instance) => (instance, false),
    // A pending install is not in the table yet, but it has a config to write.
    None => {
      let mut pending = crate::instance::modpack_update::commands::pending_campus_instances(&app);
      let instance = pending
        .remove(&instance_id)
        .ok_or(InstanceError::InstanceNotFoundByID)?;
      (instance, true)
    }
  };
  let folder = located.name.clone();
  // The saved config is read again under LOADER_LIFECYCLE, so a scan or loader
  // claim that started earlier cannot write its older copy over the new name.
  persist_display_name(&LOADER_LIFECYCLE, &located, &display_name)
    .await
    .map_err(|error| {
      log::warn!("Could not save the display name of {instance_id}: {error:?}");
      InstanceError::FileCreationFailed
    })?;
  if !pending {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    let mut state = binding.lock().unwrap();
    if let Some(instance) = state.get_mut(&instance_id) {
      instance.display_name = display_name.clone();
    }
  }
  Ok(if display_name.is_empty() {
    folder
  } else {
    display_name
  })
}

/// Whether `folder` can still be created under `versions`, or which name to use
/// instead.
#[tauri::command]
pub fn check_instance_folder(
  directory: GameDirectory,
  folder: String,
) -> USTBLResult<InstanceFolderCheck> {
  let existing = existing_folder_names(&directory.dir.join("versions"));
  Ok(check_folder(&existing, &folder))
}

#[tauri::command]
pub fn create_launch_desktop_shortcut(
  app: AppHandle,
  instance_id: String,
  icon_src: String,
) -> USTBLResult<()> {
  let binding = app.state::<Mutex<HashMap<String, Instance>>>();
  let state = binding
    .lock()
    .map_err(|_| InstanceError::InstanceNotFoundByID)?;
  let instance = state
    .get(&instance_id)
    .ok_or(InstanceError::InstanceNotFoundByID)?;

  // The display name is free text, so make it safe as a file name.
  let name = match sanitize_filename::sanitize(instance.shown_name()) {
    name if name.trim().is_empty() => instance.name.clone(),
    name => name,
  };
  let encoded_id = url::form_urlencoded::Serializer::new(String::new())
    .append_pair("id", &instance.id)
    .finish()
    .replace("+", "%20");
  let url = format!("ustbl://launch?{}", encoded_id);

  #[cfg(any(target_os = "windows", target_os = "linux"))]
  let icon_path = {
    use crate::instance::helpers::misc::create_instance_shortcut_icon;
    create_instance_shortcut_icon(&app, instance, &icon_src).ok()
  };
  #[cfg(target_os = "macos")]
  let icon_path = {
    let _ = icon_src; // explicitly consume to avoid warning
    None
  };

  create_url_shortcut(&app, name, url, icon_path)
    .map_err(|_| InstanceError::ShortcutCreationFailed)?;

  Ok(())
}

#[tauri::command]
pub fn add_custom_instance_icon(
  app: AppHandle,
  instance_id: String,
  source_src: String,
) -> USTBLResult<()> {
  let version_path = {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    let state = binding.lock()?;
    let instance = state
      .get(&instance_id)
      .ok_or(InstanceError::InstanceNotFoundByID)?;
    instance.version_path.clone()
  };

  let source_path = Path::new(&source_src);
  if !source_path.exists() || !source_path.is_file() {
    return Err(InstanceError::FileNotFoundError.into());
  }

  let dest_path = Path::new(&version_path).join("icon");
  fs::copy(source_path, &dest_path)?;

  Ok(())
}
