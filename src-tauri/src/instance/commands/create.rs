//! Creating an instance, from a version, a modpack archive or a campus pack.

use super::*;

/// The origin an instance is created with, for a modpack that installs after
/// the instance exists. A campus or platform install has no archive yet; a
/// local import has one, copied in by `create_instance`. Either way the origin
/// starts at the placeholder version `""` and the update engine installs the
/// real version into the instance like any other update.
pub(super) fn creation_origin(
  input: Option<ModpackOriginInput>,
  game_version: &str,
  loader_type: ModLoaderType,
) -> Option<InstanceOrigin> {
  let input = input?;
  let (loader_type, follow) = match input.platform {
    OriginPlatform::Campus if input.expected_sha1.is_empty() => (loader_type, true),
    // For a pinned CurseForge file the install can obtain the original from
    // the public site, even if the resource API did not supply a digest.
    OriginPlatform::CurseForge
      if input.expected_sha1.is_empty()
        && [&input.project_id, &input.version_id]
          .iter()
          .all(|id| id.parse::<u64>().is_ok_and(|n| n > 0)) =>
    {
      (input.loader_type, true)
    }
    OriginPlatform::Modrinth | OriginPlatform::CurseForge
      if !input.version_id.is_empty() && !input.expected_sha1.is_empty() =>
    {
      (input.loader_type, true)
    }
    // Nothing is followed: the pack was picked from disk, not published.
    OriginPlatform::Local if input.local_path.is_some() => (input.loader_type, false),
    _ => return None,
  };
  Some(InstanceOrigin {
    platform: input.platform,
    project_id: input.project_id,
    version_id: String::new(),
    game_version: game_version.to_string(),
    loader_type,
    follow,
    pack_format: None,
  })
}

/// Copy the picked archive into the instance's update folder under its SHA-1
/// and describe it as the version to install. The original may be moved or
/// deleted before the install runs, or while it is retried.
pub(super) async fn stage_local_archive(
  source: &str,
  version_path: &Path,
  label: String,
) -> USTBLResult<crate::instance::modpack::sync::commands::InstallTarget> {
  let (source, root) = (PathBuf::from(source), version_path.to_path_buf());
  tokio::task::spawn_blocking(move || {
    let (sha1, _) = hash_file(&source)?;
    crate::instance::modpack::sync::local_update::stage_archive(&source, &root, &sha1)?;
    Ok::<_, crate::error::USTBLError>(crate::instance::modpack::sync::commands::InstallTarget {
      version_id: sha1.clone(),
      label,
      url: String::new(),
      sha1,
    })
  })
  .await
  .map_err(|e| crate::error::USTBLError(e.to_string()))?
}

pub(super) fn apply_creation_isolation(instance: &mut Instance) {
  if owns_files(instance) {
    instance.isolation_locked = true;
  }
}

pub(super) fn is_known_game_directory(config: &LauncherConfig, directory: &GameDirectory) -> bool {
  config
    .local_game_directories
    .iter()
    .any(|known| known.name == directory.name && same_existing_path(&known.dir, &directory.dir))
}

pub(super) fn validate_create_instance_inputs(
  name: &str,
  mod_loader_version: &str,
  optifine_filename: Option<&str>,
) -> USTBLResult<()> {
  if !sanitize_filename::is_sanitized(name)
    || !crate::utils::fs::is_plain_file_name(Path::new(name))
  {
    return Err(InstanceError::InvalidNameError.into());
  }
  if !mod_loader_version.is_empty() && !crate::utils::fs::is_safe_path_token(mod_loader_version) {
    return Err(InstanceError::InvalidSourcePath.into());
  }
  if let Some(filename) = optifine_filename {
    if !crate::utils::fs::is_plain_file_name(Path::new(filename)) {
      return Err(InstanceError::InvalidSourcePath.into());
    }
  }
  Ok(())
}

#[tauri::command]
pub async fn create_instance(
  app: AppHandle,
  directory: GameDirectory,
  name: String,
  description: String,
  icon_src: String,
  game: GameClientResourceInfo,
  mod_loader: ModLoaderResourceInfo,
  optifine: Option<OptiFineResourceInfo>,
  mut is_install_fabric_api: Option<bool>,
  modpack_version: Option<String>,
  origin: Option<ModpackOriginInput>,
) -> USTBLResult<String> {
  let client = app.state::<reqwest::Client>();
  let launcher_config_state = app.state::<Mutex<LauncherConfig>>();
  // Get priority list
  let priority_list = {
    let launcher_config = launcher_config_state.lock()?;
    if !is_known_game_directory(&launcher_config, &directory) {
      return Err(InstanceError::InvalidSourcePath.into());
    }
    get_source_priority_list(&launcher_config)
  };

  validate_create_instance_inputs(
    &name,
    &mod_loader.version,
    optifine.as_ref().map(|info| info.filename.as_str()),
  )?;

  // The frontend checks the folder first; this is the check that counts. Creating
  // the directory claims the name, so two creations cannot both pass.
  let versions_dir = directory.dir.join("versions");
  let version_path = versions_dir.join(&name);
  if !check_folder(&existing_folder_names(&versions_dir), &name).available {
    return Err(InstanceError::ConflictNameError.into());
  }
  fs::create_dir_all(&versions_dir)?;
  match fs::create_dir(&version_path) {
    Ok(()) => {}
    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
      return Err(InstanceError::ConflictNameError.into());
    }
    Err(e) => return Err(e.into()),
  }

  // Guard removes version_path on any early return (errors)
  let dir_guard = RemoveDirGuard::new(version_path.clone());

  let origin_input = origin.clone();
  let origin = creation_origin(origin, &game.id, mod_loader.loader_type);

  let optifine_info = optifine.as_ref().map(|info| OptiFine {
    filename: info.filename.clone(),
    version: format!("{}_{}", info.r#type, info.patch),
    status: ModLoaderStatus::NotDownloaded,
  });

  // Create instance config
  let mut instance = Instance {
    id: new_instance_id(),
    name: name.clone(),
    display_name: String::new(),
    game_dir: directory.name.clone(),
    version: game.id.clone(),
    version_path: version_path.clone(),
    mod_loader: ModLoader {
      loader_type: mod_loader.loader_type,
      status: if matches!(
        mod_loader.loader_type,
        ModLoaderType::Unknown | ModLoaderType::Fabric
      ) {
        ModLoaderStatus::Installed
      } else {
        ModLoaderStatus::NotDownloaded
      },
      version: mod_loader.version.clone(),
      branch: mod_loader.branch.clone(),
    },
    optifine: optifine_info,
    description,
    icon_src,
    starred: false,
    play_time: 0,
    use_spec_game_config: false,
    spec_game_config: None,
    modpack_version,
    origin,
    isolation_locked: false,
  };

  apply_creation_isolation(&mut instance);

  // Download version info, retrying through both official and mirror routes.
  let official_version_url =
    Url::parse(&game.url).map_err(|_| InstanceError::ClientJsonParseError)?;
  let mut version_sources = Vec::new();
  for source in &priority_list {
    let candidate = match source {
      SourceType::Official => official_version_url.clone(),
      SourceType::BMCLAPIMirror => {
        get_download_api(SourceType::BMCLAPIMirror, ResourceType::Launcher)?
          .join(&format!("version/{}/json", game.id))?
      }
    };
    if !version_sources.contains(&candidate) {
      version_sources.push(candidate);
    }
  }
  if version_sources.is_empty() {
    version_sources.push(official_version_url);
  }
  let mut version_info: McClientInfo =
    fetch_json_with_fallbacks(client.inner(), &version_sources, 10).await?;

  version_info.id = name.clone();
  version_info.jar = Some(name.clone());

  // convert vanilla version info to vanilla patch
  let mut vanilla_patch = version_info.clone();
  vanilla_patch.id = "game".to_string();
  vanilla_patch.version = Some(game.id.clone());
  vanilla_patch.inherits_from = None;
  vanilla_patch.priority = Some(0);
  version_info.patches.push(vanilla_patch);

  let mut task_params = Vec::<PTaskParam>::new();

  // Download client (use task)
  let client_download_info = version_info
    .downloads
    .get("client")
    .ok_or(InstanceError::ClientJsonParseError)?;

  if !client_download_info.url.is_empty() {
    let original_client_url = Url::parse(&client_download_info.url.clone())
      .map_err(|_| InstanceError::ClientJsonParseError)?;
    let official_client_url = Url::parse(&format!(
      "https://piston-data.mojang.com/v1/objects/{}/client.jar",
      client_download_info.sha1
    ))
    .map_err(|_| InstanceError::ClientJsonParseError)?;
    let mut client_sources = Vec::new();
    for source in &priority_list {
      let candidate = match source {
        SourceType::Official => official_client_url.clone(),
        SourceType::BMCLAPIMirror => {
          get_download_api(SourceType::BMCLAPIMirror, ResourceType::Launcher)?
            .join(&format!("version/{}/client", game.id))?
        }
      };
      if !client_sources.contains(&candidate) {
        client_sources.push(candidate);
      }
    }
    if client_sources.is_empty() {
      client_sources.push(original_client_url.clone());
    }
    if !client_sources.contains(&original_client_url) {
      client_sources.push(original_client_url);
    }
    let client_src = client_sources.remove(0);

    task_params.push(PTaskParam::Download(DownloadParam {
      src: client_src,
      dest: instance.version_path.join(format!("{}.jar", name)),
      filename: None,
      sha1: (!client_download_info.sha1.is_empty()).then(|| client_download_info.sha1.clone()),
      custom_headers: None,
      transfer_options: DownloadTransferOptions::resumable(client_sources, 10),
    }));
  }
  let subdirs = get_instance_subdir_paths(
    &app,
    &instance,
    &[
      &InstanceSubdirType::Libraries,
      &InstanceSubdirType::Assets,
      &InstanceSubdirType::Mods,
    ],
  )
  .ok_or(InstanceError::InstanceNotFoundByID)?;
  let [libraries_dir, assets_dir, mods_dir] = subdirs.as_slice() else {
    return Err(InstanceError::InstanceNotFoundByID.into());
  };

  replace_native_libraries(&app, &mut version_info, &instance)
    .await
    .map_err(|_| InstanceError::ClientJsonParseError)?;

  // We only download libraries if they are invalid (not already downloaded)
  task_params
    .extend(get_invalid_library_files(&priority_list, libraries_dir, &version_info, false).await?);

  // We only download assets if they are invalid (not already downloaded)
  task_params
    .extend(get_invalid_assets(&app, &version_info, &priority_list, assets_dir, false).await?);

  // A local import installs its own loader and mods afterwards; Fabric API
  // would duplicate the one the pack names.
  if origin_input
    .as_ref()
    .is_some_and(|input| input.platform == OriginPlatform::Local)
  {
    is_install_fabric_api = Some(false);
  }

  // download loader (installer)
  if instance.mod_loader.loader_type != ModLoaderType::Unknown {
    install_mod_loader(
      app.clone(),
      &priority_list,
      &instance.version,
      &instance.mod_loader,
      libraries_dir.to_path_buf(),
      mods_dir.to_path_buf(),
      &mut version_info,
      &mut task_params,
      is_install_fabric_api,
    )
    .await?;
  }

  if let Some(info) = optifine.as_ref() {
    download_optifine_installer(
      &instance.version,
      info,
      libraries_dir.to_path_buf(),
      &mut task_params,
    )
    .await?;
  }

  // Optionally skip first-screen options by adding options.txt (available for zh-Hans only)
  let (language, skip_first_screen_options) = {
    let launcher_config = launcher_config_state.lock()?;
    (
      launcher_config.general.general.language.clone(),
      launcher_config
        .general
        .functionality
        .skip_first_screen_options,
    )
  };
  if language == "zh-Hans" && skip_first_screen_options {
    if let Some(lang_code) = get_zh_hans_lang_tag(&instance.version, &app).await {
      let options_path = get_instance_subdir_paths(&app, &instance, &[&InstanceSubdirType::Root])
        .ok_or(InstanceError::InstanceNotFoundByID)?[0]
        .join("options.txt");
      if !options_path.exists() {
        fs::write(options_path, format!("lang:{}\n", lang_code))
          .map_err(|_| InstanceError::FileCreationFailed)?;
      }
    }
  }

  // Save the edited client json
  save_json_async(&version_info, &version_path.join(format!("{}.json", name))).await?;
  // Save the USTBL instance config json
  instance
    .save_json_cfg()
    .await
    .map_err(|_| InstanceError::FileCreationFailed)?;
  // A local import is copied in before the install is scheduled, so a failure
  // here still rolls the whole instance back.
  let local_target = match origin_input.as_ref() {
    Some(input) if input.platform == OriginPlatform::Local => {
      let source = input
        .local_path
        .as_deref()
        .ok_or(InstanceError::ModpackManifestParseError)?;
      let label = input.label.clone().unwrap_or_default();
      Some(stage_local_archive(source, &version_path, label).await?)
    }
    _ => None,
  };
  if let Some(origin) = &instance.origin {
    let baseline = ModpackBaseline::build(
      origin,
      BaselineLoader {
        loader_type: instance.mod_loader.loader_type,
        version: instance.mod_loader.version.clone(),
      },
      Vec::new(),
    );
    baseline
      .save(&version_path)
      .await
      .map_err(|_| InstanceError::FileCreationFailed)?;
    crate::instance::modpack::sync::release::write(
      &version_path,
      &crate::instance::modpack::sync::release::Release::from_baseline(
        &baseline,
        origin.version_id.clone(),
      ),
    )
    .await
    .map_err(|_| InstanceError::FileCreationFailed)?;
    let files = baseline.files.clone();
    tokio::task::spawn_blocking({
      let version_path = version_path.clone();
      move || base_store::sync(&version_path, &files)
    })
    .await
    .map_err(|_| InstanceError::FileCreationFailed)?
    .map_err(|_| InstanceError::FileCreationFailed)?;
  }

  // Register the pending install before queueing: even a cached client can
  // complete immediately. A stable instance id makes the group known up front.
  let client_group = format!("game-client?{}", instance.id);
  crate::instance::modpack::sync::commands::register_created_campus_instance(
    &instance,
    client_group.clone(),
    local_target.or_else(|| {
      crate::instance::modpack::sync::commands::install_target_from_origin(origin_input.as_ref())
    }),
  )?;
  if let Err(error) =
    schedule_progressive_task_group(app.clone(), client_group.clone(), task_params, false).await
  {
    // Scheduling normally fails before enqueueing; cancel defensively if a
    // future implementation ever queues part of the group first.
    app
      .state::<std::pin::Pin<Box<crate::tasks::monitor::TaskMonitor>>>()
      .cancel_progressive_task_group(client_group);
    return Err(error);
  }
  dir_guard.commit(); // disarm the cleanup guard on success
  Ok(instance.id)
}
