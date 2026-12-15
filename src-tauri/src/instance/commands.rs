use super::helpers::loader::fabric::remove_fabric_api_mods;
use crate::error::USTBLResult;
use crate::instance::helpers::client_json::{replace_native_libraries, McClientInfo};
use crate::instance::helpers::deletion::{delete_instance_files, InstanceDeletionProgress};
use crate::instance::helpers::game_version::{build_game_version_cmp_fn, compare_game_versions};
use crate::instance::helpers::identity::{new_instance_id, persist_display_name};
use crate::instance::helpers::loader::cleanroom::download_cleanroom_libraries;
use crate::instance::helpers::loader::common::{execute_processors, install_mod_loader};
use crate::instance::helpers::loader::forge::InstallProfile;
use crate::instance::helpers::loader::forge::{download_forge_libraries, forge_installer_missing};
use crate::instance::helpers::loader::neoforge::download_neoforge_libraries;
use crate::instance::helpers::loader::optifine::download_optifine_libraries;
use crate::instance::helpers::loader::optifine::{
  download_optifine_installer, finish_optifine_install,
};
use crate::instance::helpers::loader_lifecycle::{
  claim_install, complete_install, loader_patch_ready, optifine_patch_ready, preparation_allowed,
  LOADER_LIFECYCLE,
};
use crate::instance::helpers::misc::{
  check_folder, existing_folder_names, get_instance_game_config, get_instance_subdir_path_by_id,
  get_instance_subdir_paths, is_any_instance_subdir_direct_child, is_instance_subdir_direct_child,
  migrate_selected_instance_id, owns_files, record_failed_preparation,
  refresh_and_update_instances, resolve_isolation, InstanceFolderCheck,
};
use crate::instance::helpers::modpack::base_store;
use crate::instance::helpers::modpack::baseline::{hash_file, BaselineLoader, ModpackBaseline};
use crate::instance::helpers::modpack::export::{
  build_component_export, collect_modrinth_files, create_modpack_zip, generate_modrinth_manifest,
  generate_multimc_instance_cfg, generate_multimc_manifest, list_files, validate_export_options,
  ExportFormat, ExportModpackOptions,
};
use crate::instance::helpers::modpack::misc::ModpackMetaInfo;
use crate::instance::helpers::modpack::multimc::snapshot::{
  is_component_instance, ComponentSnapshot,
};
use crate::instance::helpers::mods::common::{
  compress_icon, get_mod_info_from_dir, get_mod_info_from_jar,
};
use crate::instance::helpers::mods::enrich::{cancel_mod_info_refresh, spawn_mod_info_refresh};
use crate::instance::helpers::mods::remote::apply_cached_infos;
use crate::instance::helpers::options_txt::get_zh_hans_lang_tag;
use crate::instance::helpers::resourcepack::{
  load_resourcepack_from_dir, load_resourcepack_from_zip,
};
use crate::instance::helpers::server::{
  get_servers_nbt_path_by_instance_id, load_servers_info_from_nbt, query_servers_online,
  save_servers_to_nbt, GameServerInfo,
};
use crate::instance::helpers::world::{load_level_data_from_nbt, load_world_info_from_dir};
use crate::instance::models::misc::{
  Instance, InstanceError, InstanceOrigin, InstanceSubdirType, InstanceSummary, LocalModInfo,
  ModLoader, ModLoaderStatus, ModLoaderType, ModpackFileList, ModpackOriginInput, OptiFine,
  OriginPlatform, ResourcePackInfo, SchematicInfo, ScreenshotInfo, ShaderPackInfo,
};
use crate::instance::models::world::base::WorldInfo;
use crate::instance::models::world::level::LevelData;
use crate::instance::modpack_update::commands::store_instance;
use crate::launch::helpers::file_validator::{get_invalid_assets, get_invalid_library_files};
use crate::launcher_config::helpers::misc::get_global_game_config;
use crate::launcher_config::models::{GameConfig, GameDirectory, LauncherConfig};
use crate::partial::{PartialError, PartialUpdate};
use crate::resource::helpers::misc::{get_download_api, get_source_priority_list};
use crate::resource::models::{
  GameClientResourceInfo, ModLoaderResourceInfo, OptiFineResourceInfo, ResourceType, SourceType,
};
use crate::storage::{load_json_async, save_json_async, Storage};
use crate::tasks::commands::schedule_progressive_task_group;
use crate::tasks::download::{DownloadParam, DownloadTransferOptions};
use crate::tasks::PTaskParam;
use crate::utils::fs::{
  copy_whole_dir, create_url_shortcut, generate_unique_filename, get_files_with_regex,
  get_subdirectories, path_within, same_existing_path, RemoveDirGuard,
};
use crate::utils::image::ImageWrapper;
use crate::utils::web::fetch_json_with_fallbacks;
use lazy_static::lazy_static;
use regex::{Regex, RegexBuilder};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use tauri::{AppHandle, Manager};
use tauri_plugin_http::reqwest;
use tokio;
use tokio::sync::Semaphore;
use url::Url;
use zip::read::ZipArchive;

mod create;
mod files;
mod loader;
mod local_content;
mod manage;
mod modpack;
mod resources;
mod worlds;

pub use create::*;
pub use files::*;
pub use loader::*;
pub use local_content::*;
pub use manage::*;
pub use modpack::*;
pub use resources::*;
pub use worlds::*;

#[cfg(test)]
mod ipc_path_tests {
  use super::*;
  use crate::storage::test_support::TempDir;

  #[test]
  fn instance_creation_only_accepts_a_configured_game_directory() {
    let dir = TempDir::new("create-instance-directory");
    let other = TempDir::new("create-instance-other");
    let mut config = LauncherConfig::default();
    config.local_game_directories = vec![GameDirectory {
      name: "Games".into(),
      dir: dir.0.clone(),
    }];

    assert!(is_known_game_directory(
      &config,
      &GameDirectory {
        name: "Games".into(),
        dir: dir.0.clone(),
      }
    ));
    assert!(!is_known_game_directory(
      &config,
      &GameDirectory {
        name: "Other".into(),
        dir: dir.0.clone(),
      }
    ));
    assert!(!is_known_game_directory(
      &config,
      &GameDirectory {
        name: "Games".into(),
        dir: other.0.clone(),
      }
    ));
  }

  #[test]
  fn modpack_export_requires_a_new_zip_or_mrpack_destination() {
    let dir = TempDir::new("modpack-export-destination");
    assert!(validate_export_destination(&dir.0.join("pack.zip")).is_ok());
    assert!(validate_export_destination(&dir.0.join("pack.mrpack")).is_ok());
    assert!(validate_export_destination(&dir.0.join("pack.exe")).is_err());
    assert!(validate_export_destination(Path::new("pack.zip")).is_err());

    let existing = dir.0.join("existing.zip");
    fs::write(&existing, b"existing").unwrap();
    assert!(validate_export_destination(&existing).is_err());
  }
}

#[cfg(test)]
mod origin_tests {
  use super::*;

  fn input(platform: OriginPlatform, version_id: &str, sha1: &str) -> ModpackOriginInput {
    ModpackOriginInput {
      platform,
      project_id: "p".into(),
      version_id: version_id.into(),
      expected_sha1: sha1.into(),
      url: None,
      label: None,
      loader_type: ModLoaderType::Fabric,
      local_path: None,
    }
  }

  #[test]
  fn a_campus_install_starts_from_the_placeholder_version() {
    let origin = creation_origin(
      Some(input(OriginPlatform::Campus, "42", "")),
      "1.7.10",
      ModLoaderType::Forge,
    )
    .unwrap();
    assert_eq!(origin.version_id, "");
    assert_eq!(origin.loader_type, ModLoaderType::Forge);
    assert!(origin.follow);
    // A hash on a campus input is not a campus install.
    assert!(creation_origin(
      Some(input(OriginPlatform::Campus, "42", "abc")),
      "1.7.10",
      ModLoaderType::Forge
    )
    .is_none());
    assert!(creation_origin(None, "1.7.10", ModLoaderType::Forge).is_none());
  }

  #[test]
  fn a_platform_install_uses_the_input_loader_and_needs_a_version_and_hash() {
    let platform = input(OriginPlatform::Modrinth, "version", "abc");
    let origin = creation_origin(Some(platform.clone()), "1.21.1", ModLoaderType::Unknown).unwrap();
    assert_eq!(origin.version_id, "");
    assert_eq!(origin.loader_type, ModLoaderType::Fabric);
    assert!(origin.follow);
    for broken in [
      ModpackOriginInput {
        version_id: String::new(),
        ..platform.clone()
      },
      ModpackOriginInput {
        expected_sha1: String::new(),
        ..platform
      },
    ] {
      assert!(creation_origin(Some(broken), "1.21.1", ModLoaderType::Unknown).is_none());
    }
  }

  #[test]
  fn create_instance_inputs_reject_traversal_names_and_loader_versions() {
    assert!(validate_create_instance_inputs("My Pack 1.20.1", "47.4.28", None).is_ok());
    assert!(validate_create_instance_inputs("Pack", "", Some("OptiFine_1.20.1.jar")).is_ok());
    for bad_name in ["", ".", "..", "../escape", r"..\..\escape", "a/b", "CON"] {
      assert!(
        validate_create_instance_inputs(bad_name, "", None).is_err(),
        "expected name to be rejected: {bad_name}"
      );
    }
    for bad_loader in ["../evil", "47.4.0/../../x", r"47\evil", "47:evil"] {
      assert!(
        validate_create_instance_inputs("ValidPack", bad_loader, None).is_err(),
        "expected loader version to be rejected: {bad_loader}"
      );
    }
    for bad_optifine in ["../evil.jar", "sub/optifine.jar", r"C:\optifine.jar"] {
      assert!(
        validate_create_instance_inputs("ValidPack", "", Some(bad_optifine)).is_err(),
        "expected optifine filename to be rejected: {bad_optifine}"
      );
    }
  }

  #[test]
  fn bounded_zip_extraction_rejects_oversized_archives() {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    let dir = crate::storage::test_support::TempDir::new("zip-bounded");
    let zip_path = dir.0.join("pack.zip");
    {
      let file = fs::File::create(&zip_path).unwrap();
      let mut writer = zip::ZipWriter::new(file);
      writer
        .start_file("payload.txt", SimpleFileOptions::default())
        .unwrap();
      writer.write_all(&vec![b'a'; 1024]).unwrap();
      writer.finish().unwrap();
    }
    let out_small = dir.0.join("out-small");
    fs::create_dir_all(&out_small).unwrap();
    let mut archive = ZipArchive::new(fs::File::open(&zip_path).unwrap()).unwrap();
    assert!(extract_zip_bounded(&mut archive, &out_small, 512, 10).is_err());

    let out_ok = dir.0.join("out-ok");
    fs::create_dir_all(&out_ok).unwrap();
    let mut archive = ZipArchive::new(fs::File::open(&zip_path).unwrap()).unwrap();
    assert!(extract_zip_bounded(&mut archive, &out_ok, 2048, 10).is_ok());
    assert_eq!(fs::read(out_ok.join("payload.txt")).unwrap().len(), 1024);
  }

  #[test]
  fn a_local_import_needs_its_file_and_follows_nothing() {
    let local = ModpackOriginInput {
      local_path: Some("pack.zip".into()),
      ..input(OriginPlatform::Local, "", "")
    };
    let origin = creation_origin(Some(local.clone()), "1.20.1", ModLoaderType::Unknown).unwrap();
    assert_eq!(
      (
        origin.platform,
        origin.version_id.as_str(),
        origin.loader_type
      ),
      (OriginPlatform::Local, "", ModLoaderType::Fabric)
    );
    assert!(!origin.follow);
    assert!(creation_origin(
      Some(ModpackOriginInput {
        local_path: None,
        ..local
      }),
      "1.20.1",
      ModLoaderType::Unknown
    )
    .is_none());
  }

  #[tokio::test]
  async fn the_staged_archive_is_kept_under_its_sha1_and_survives_the_original() {
    let dir = std::env::temp_dir().join(format!("ustbl-stage-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("pack.zip");
    fs::write(&source, b"abc").unwrap();
    let root = dir.join("versions").join("pack");
    let target = stage_local_archive(source.to_str().unwrap(), &root, "1.0".into())
      .await
      .unwrap();
    // SHA-1 of "abc"
    assert_eq!(target.sha1, "a9993e364706816aba3e25717850c26c9cd0d89d");
    assert_eq!(target.version_id, target.sha1);
    assert_eq!((target.label.as_str(), target.url.as_str()), ("1.0", ""));
    fs::remove_file(&source).unwrap();
    let staged = crate::instance::modpack_update::sources::archive_path(&root, &target.sha1);
    assert_eq!(fs::read(&staged).unwrap(), b"abc");
    assert!(!staged.with_extension("zip.part").exists());
    let _ = fs::remove_dir_all(dir);
  }

  #[tokio::test]
  async fn a_missing_local_file_is_an_error_and_stages_nothing() {
    let dir = std::env::temp_dir().join(format!("ustbl-stage-{}", uuid::Uuid::new_v4()));
    let missing = dir.join("gone.zip");
    let root = dir.join("versions").join("pack");
    assert!(
      stage_local_archive(missing.to_str().unwrap(), &root, String::new())
        .await
        .is_err()
    );
    assert!(!root.exists());
  }
}

#[cfg(test)]
mod removal_tests {
  use super::*;

  #[test]
  fn forgetting_an_instance_removes_only_its_entry_and_picks_another() {
    let entry = |id: &str| {
      (
        id.to_string(),
        Instance {
          id: id.into(),
          ..Default::default()
        },
      )
    };
    let mut instances: HashMap<String, Instance> = [entry("a"), entry("b")].into();
    assert_eq!(forget_instance(&mut instances, "a"), "b");
    assert!(!instances.contains_key("a") && instances.contains_key("b"));
    assert_eq!(forget_instance(&mut instances, "b"), "");
    assert!(instances.is_empty());
    // An instance that was never in the table (no jar yet) is a no-op.
    assert_eq!(forget_instance(&mut instances, "pending"), "");
  }
}

#[cfg(test)]
mod isolation_tests {
  use super::*;

  #[test]
  fn create_lock_detects_origin_pack_loader_and_optifine() {
    let mut instance = Instance::default();
    apply_creation_isolation(&mut instance);
    assert!(!instance.isolation_locked);

    instance.origin = Some(InstanceOrigin {
      platform: OriginPlatform::Campus,
      project_id: "project".into(),
      version_id: "version".into(),
      game_version: "1.21.1".into(),
      loader_type: ModLoaderType::Unknown,
      follow: true,
      pack_format: None,
    });
    apply_creation_isolation(&mut instance);
    assert!(instance.isolation_locked);

    for change in [
      |i: &mut Instance| i.modpack_version = Some("1.0.0".into()),
      |i: &mut Instance| i.mod_loader.loader_type = ModLoaderType::Fabric,
      |i: &mut Instance| i.optifine = Some(OptiFine::default()),
    ] {
      let mut instance = Instance::default();
      change(&mut instance);
      apply_creation_isolation(&mut instance);
      assert!(instance.isolation_locked);
    }
  }

  #[test]
  fn creation_isolation_does_not_enable_specific_game_settings() {
    let mut instance = Instance {
      modpack_version: Some("1.0.0".into()),
      ..Default::default()
    };
    apply_creation_isolation(&mut instance);
    assert!(instance.isolation_locked);
    assert!(!instance.use_spec_game_config);
    assert!(instance.spec_game_config.is_none());
  }
}
