//! Modpack metadata and exporting an instance as a modpack.

use super::*;

#[tauri::command]
pub async fn retrieve_modpack_meta_info(
  app: AppHandle,
  path: String,
) -> USTBLResult<ModpackMetaInfo> {
  let path = PathBuf::from(path);
  let file = fs::File::open(&path).map_err(|_| InstanceError::FileNotFoundError)?;
  crate::instance::modpack_update::sources::check_local_archive(&path).await?;
  ModpackMetaInfo::from_archive(&app, &file).await
}

#[tauri::command]
pub async fn list_modpack_files(
  app: AppHandle,
  instance_id: String,
) -> USTBLResult<ModpackFileList> {
  let instance = {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    let state = binding.lock()?;
    state
      .get(&instance_id)
      .ok_or(InstanceError::InstanceNotFoundByID)?
      .clone()
  };
  tokio::task::spawn_blocking(move || list_files(&instance)).await?
}

pub(super) fn validate_export_destination(path: &Path) -> Result<(), InstanceError> {
  let extension = path
    .extension()
    .and_then(|extension| extension.to_str())
    .map(|extension| extension.to_ascii_lowercase());
  if !path.is_absolute()
    || path.file_name().is_none()
    || !matches!(extension.as_deref(), Some("zip" | "mrpack"))
  {
    return Err(InstanceError::FileCreationFailed);
  }
  match fs::symlink_metadata(path) {
    Ok(_) => Err(InstanceError::FileCreationFailed),
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
    Err(_) => Err(InstanceError::FileCreationFailed),
  }
}

#[tauri::command]
pub async fn export_modpack(
  app: AppHandle,
  instance_id: String,
  save_path: String,
  options: ExportModpackOptions,
  files: Vec<String>,
) -> USTBLResult<()> {
  let instance = {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    let state = binding.lock()?;
    state
      .get(&instance_id)
      .ok_or(InstanceError::InstanceNotFoundByID)?
      .clone()
  };
  validate_export_options(&instance, &options)?;
  validate_export_destination(Path::new(&save_path))?;
  let mut selected_files = Vec::new();
  for relative in files {
    let relative = crate::instance::helpers::modpack::multimc::profile::safe_relative(&relative)
      .map_err(|_| InstanceError::InvalidSourcePath)?
      .to_path_buf();
    let full = instance.version_path.join(&relative);
    if tokio::fs::try_exists(&full).await.unwrap_or(false) {
      if !path_within(&instance.version_path, &full) {
        return Err(InstanceError::InvalidSourcePath.into());
      }
      selected_files.push((relative.to_string_lossy().replace('\\', "/"), full));
    }
  }
  selected_files.retain(|(relative, _)| {
    !crate::instance::helpers::modpack::misc::is_launcher_metadata_path(relative, &instance.name)
  });
  if selected_files.is_empty() {
    return Err(InstanceError::ModpackManifestParseError.into());
  }
  let mut raw_files = Vec::new();
  let (prefix, overrides, extras) = match options.format {
    ExportFormat::Modrinth => {
      let mut manifest = generate_modrinth_manifest(&instance, &options)?;
      let (remote_files, local_files) = collect_modrinth_files(
        &app,
        &selected_files,
        options.no_create_remote_files.unwrap_or(false),
        options.skip_curseforge_remote_files.unwrap_or(false),
      )
      .await?;
      manifest.files = remote_files;
      let json = serde_json::to_string_pretty(&manifest)
        .map_err(|_| InstanceError::ModpackManifestParseError)?;
      (
        "overrides".to_string(),
        local_files,
        vec![("modrinth.index.json".to_string(), json)],
      )
    }
    ExportFormat::MultiMC if is_component_instance(&instance.version_path) => {
      // An imported component profile is written back from what it declared.
      let snapshot = ComponentSnapshot::load(&instance.version_path)
        .await
        .map_err(|_| InstanceError::ModpackExportProfileMissing)?
        .ok_or(InstanceError::ModpackExportProfileMissing)?;
      let libraries_dir =
        get_instance_subdir_paths(&app, &instance, &[&InstanceSubdirType::Libraries])
          .ok_or(InstanceError::InstanceNotFoundByID)?
          .remove(0);
      let export = build_component_export(&snapshot, &options, &libraries_dir)?;
      raw_files = export.libraries;
      (".minecraft".to_string(), selected_files, export.entries)
    }
    ExportFormat::MultiMC => {
      let manifest = generate_multimc_manifest(&instance, &options)?;
      let json = serde_json::to_string_pretty(&manifest)
        .map_err(|_| InstanceError::ModpackManifestParseError)?;
      (
        ".minecraft".to_string(),
        selected_files,
        vec![
          ("mmc-pack.json".to_string(), json),
          (
            "instance.cfg".to_string(),
            generate_multimc_instance_cfg(&instance, &options),
          ),
          (".packignore".to_string(), String::new()),
        ],
      )
    }
  };
  create_modpack_zip(&save_path, &prefix, overrides, extras, raw_files).await?;
  Ok(())
}
