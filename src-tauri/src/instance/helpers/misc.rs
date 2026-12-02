use crate::error::USTBLResult;
use crate::instance::models::misc::{Instance, InstanceError};
use crate::launcher_config::helpers::misc::get_global_game_config;
use crate::launcher_config::models::GameConfig;
use sanitize_filename;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use tauri::AppHandle;

pub use super::isolation::*;
pub use super::refresh::*;
pub use super::subdirs::*;

pub fn get_instance_game_config(app: &AppHandle, instance: &Instance) -> GameConfig {
  let global = get_global_game_config(app);
  let mut config = if instance.use_spec_game_config {
    instance
      .spec_game_config
      .clone()
      .unwrap_or_else(|| global.clone())
  } else {
    global.clone()
  };
  config.version_isolation = resolve_isolation(instance, &global).0;
  config
}

pub fn unify_instance_name(src_version_path: &PathBuf, tgt_name: &String) -> USTBLResult<PathBuf> {
  if !sanitize_filename::is_sanitized(tgt_name) {
    return Err(InstanceError::InvalidNameError.into());
  }
  let src_name = src_version_path
    .file_name()
    .ok_or(InstanceError::InvalidSourcePath)?
    .to_string_lossy()
    .to_string();
  let version_root = src_version_path.parent().unwrap();
  // rename version directory (if already exists, return conflict error)
  let dst_dir = version_root.join(tgt_name);
  if dst_dir.exists() {
    let mut entries = fs::read_dir(&dst_dir)?;
    if entries.next().is_some() {
      return Err(InstanceError::ConflictNameError.into());
    }
  }
  fs::rename(src_version_path, &dst_dir).map_err(|_| InstanceError::FileMoveFailed)?;

  // rename client jar
  let old_jar = dst_dir.join(format!("{}.jar", src_name));
  let new_jar = dst_dir.join(format!("{}.jar", tgt_name));
  fs::rename(old_jar, new_jar).map_err(|_| InstanceError::FileMoveFailed)?;

  // rewrite client json, update "id" field and filename
  let old_json = dst_dir.join(format!("{}.json", src_name));
  let new_json = dst_dir.join(format!("{}.json", tgt_name));
  let mut json_value: Value = serde_json::from_reader(fs::File::open(&old_json)?)?;
  if let Some(obj) = json_value.as_object_mut() {
    obj.insert("id".to_string(), Value::String(tgt_name.clone()));
  }
  fs::write(&new_json, json_value.to_string())?;
  fs::remove_file(old_json)?;

  Ok(dst_dir)
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceFolderCheck {
  pub available: bool,
  /// The first `<folder>-N` (N from 2) that is free, when `folder` is taken.
  pub suggestion: Option<String>,
}

/// Lowercased names of everything under a `versions` directory.
pub fn existing_folder_names(versions_dir: &Path) -> HashSet<String> {
  fs::read_dir(versions_dir)
    .map(|entries| {
      entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .map(|name| name.to_lowercase())
        .collect()
    })
    .unwrap_or_default()
}

/// Names compare case-insensitively: `GTNH` and `gtnh` are one folder on Windows.
pub fn check_folder(existing: &HashSet<String>, folder: &str) -> InstanceFolderCheck {
  if !existing.contains(&folder.to_lowercase()) {
    return InstanceFolderCheck {
      available: true,
      suggestion: None,
    };
  }
  let suggestion = (2..)
    .map(|n| format!("{folder}-{n}"))
    .find(|candidate| !existing.contains(&candidate.to_lowercase()));
  InstanceFolderCheck {
    available: false,
    suggestion,
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::instance::models::misc::{ModLoaderType, OptiFine};

  fn instance_with(
    locked: bool,
    use_spec: bool,
    spec_isolated: Option<bool>,
    owns_files: bool,
  ) -> Instance {
    let mut instance = Instance {
      isolation_locked: locked,
      use_spec_game_config: use_spec,
      ..Default::default()
    };
    if let Some(version_isolation) = spec_isolated {
      instance.spec_game_config = Some(GameConfig {
        version_isolation,
        ..Default::default()
      });
    }
    if owns_files {
      instance.modpack_version = Some("1.0.0".into());
    }
    instance
  }

  #[test]
  fn resolve_isolation_uses_locked_before_instance_or_global() {
    for spec_isolated in [false, true] {
      for global_isolated in [false, true] {
        let instance = instance_with(true, true, Some(spec_isolated), true);
        let global = GameConfig {
          version_isolation: global_isolated,
          ..Default::default()
        };
        assert_eq!(
          resolve_isolation(&instance, &global),
          (true, IsolationSource::Locked)
        );
      }
    }
  }

  #[test]
  fn resolve_isolation_uses_instance_setting_when_enabled() {
    for spec_isolated in [false, true] {
      for global_isolated in [false, true] {
        let instance = instance_with(false, true, Some(spec_isolated), true);
        let global = GameConfig {
          version_isolation: global_isolated,
          ..Default::default()
        };
        assert_eq!(
          resolve_isolation(&instance, &global),
          (spec_isolated, IsolationSource::Instance)
        );
      }
    }
  }

  #[test]
  fn resolve_isolation_uses_global_when_instance_setting_is_disabled() {
    for spec_isolated in [false, true] {
      for global_isolated in [false, true] {
        let instance = instance_with(false, false, Some(spec_isolated), true);
        let global = GameConfig {
          version_isolation: global_isolated,
          ..Default::default()
        };
        assert_eq!(
          resolve_isolation(&instance, &global),
          (global_isolated, IsolationSource::Global)
        );
      }
    }
  }

  fn taken(names: &[&str]) -> HashSet<String> {
    names.iter().map(|name| name.to_lowercase()).collect()
  }

  #[test]
  fn a_free_folder_name_is_available() {
    assert_eq!(
      check_folder(&taken(&["other"]), "GTNH"),
      InstanceFolderCheck {
        available: true,
        suggestion: None
      }
    );
  }

  #[test]
  fn a_taken_folder_name_suggests_the_first_free_suffix() {
    let check = check_folder(&taken(&["GTNH", "GTNH-2", "gtnh-3", "GTNH-5"]), "GTNH");
    assert!(!check.available);
    assert_eq!(check.suggestion.as_deref(), Some("GTNH-4"));
    assert_eq!(
      check_folder(&taken(&["pack"]), "pack")
        .suggestion
        .as_deref(),
      Some("pack-2")
    );
  }

  #[test]
  fn folder_names_compare_without_case() {
    let existing = taken(&["GTNH"]);
    for name in ["gtnh", "GTNH", "GtNh"] {
      assert!(!check_folder(&existing, name).available);
    }
    // The suggestion keeps the caller's spelling and is checked without case too.
    let existing = taken(&["gtnh", "GTNH-2"]);
    assert_eq!(
      check_folder(&existing, "Gtnh").suggestion.as_deref(),
      Some("Gtnh-3")
    );
  }

  #[test]
  fn existing_folder_names_lists_the_versions_directory_lowercased() {
    let root = std::env::temp_dir().join(format!("ustbl-folders-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(root.join("Pack")).unwrap();
    fs::create_dir_all(root.join("other")).unwrap();
    assert_eq!(existing_folder_names(&root), taken(&["pack", "other"]));
    assert!(existing_folder_names(&root.join("missing")).is_empty());
    fs::remove_dir_all(root).unwrap();
  }

  #[test]
  fn refresh_lock_requires_owned_files_and_isolation() {
    let owned = instance_with(false, false, None, true);
    assert!(should_lock_on_refresh(&owned, true));
    assert!(!should_lock_on_refresh(&owned, false));
    assert!(!should_lock_on_refresh(
      &instance_with(false, false, None, false),
      true
    ));
    assert!(!should_lock_on_refresh(
      &instance_with(true, false, None, true),
      true
    ));
  }

  #[test]
  fn owns_files_detects_each_source() {
    assert!(!owns_files(&Instance::default()));

    let mut instance = Instance::default();
    instance.origin = Some(crate::instance::models::misc::InstanceOrigin {
      platform: crate::instance::models::misc::OriginPlatform::Campus,
      project_id: "project".into(),
      version_id: "version".into(),
      game_version: "1.21.1".into(),
      loader_type: ModLoaderType::Unknown,
      follow: true,
      pack_format: None,
    });
    assert!(owns_files(&instance));

    instance.origin = None;
    instance.modpack_version = Some("1.0.0".into());
    assert!(owns_files(&instance));

    instance.modpack_version = None;
    instance.mod_loader.loader_type = ModLoaderType::Fabric;
    assert!(owns_files(&instance));

    instance.mod_loader.loader_type = ModLoaderType::Unknown;
    instance.optifine = Some(OptiFine::default());
    assert!(owns_files(&instance));
  }

  #[test]
  fn isolation_source_serializes_to_lowercase() {
    assert_eq!(
      serde_json::to_string(&IsolationSource::Locked).unwrap(),
      "\"locked\""
    );
    assert_eq!(
      serde_json::to_string(&IsolationSource::Instance).unwrap(),
      "\"instance\""
    );
    assert_eq!(
      serde_json::to_string(&IsolationSource::Global).unwrap(),
      "\"global\""
    );
  }
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
pub fn create_instance_shortcut_icon(
  app: &AppHandle,
  instance: &Instance,
  icon_src: &str,
) -> USTBLResult<PathBuf> {
  use crate::utils::fs::get_app_resource_filepath;

  let mut img = if icon_src == "custom" {
    image::ImageReader::open(instance.version_path.join("icon"))?
      .with_guessed_format()?
      .decode()?
  } else {
    let asset = app
      .asset_resolver()
      .get(icon_src.to_string())
      .ok_or_else(|| crate::error::USTBLError(format!("Icon asset not found: {}", icon_src)))?;
    image::load_from_memory(asset.bytes())?
  };

  // combine instance icon with square overlay of the launcher icon's variant. (see #448)
  img = img.resize_exact(128, 128, image::imageops::FilterType::Nearest);
  let overlay = get_app_resource_filepath(app, "assets/icons/variants/square.png")?;
  let square = image::open(overlay)?.resize_exact(42, 42, image::imageops::FilterType::Lanczos3);
  image::imageops::overlay(&mut img, &square, 80, 80);

  #[cfg(target_os = "windows")]
  let icon_name = "icon.ico";
  #[cfg(target_os = "linux")]
  let icon_name = "icon.png";

  let icon_path = instance.version_path.join(icon_name);
  img.save(&icon_path)?;
  Ok(icon_path)
}

#[cfg(test)]
mod corrupt_config_tests {
  use super::*;

  #[test]
  fn corrupt_instance_config_is_not_refreshed_or_rewritten() {
    let dir = crate::storage::test_support::TempDir::new("instance-corrupt");
    let path = dir.0.join("instance.json");
    fs::write(&path, b"corrupt marker").unwrap();
    assert!(!refresh_config_allowed(&path));
    assert_eq!(fs::read(&path).unwrap(), b"corrupt marker");
  }

  #[test]
  fn a_missing_instance_config_can_be_created() {
    let dir = crate::storage::test_support::TempDir::new("instance-missing");
    assert!(refresh_config_allowed(&dir.0.join("instance.json")));
  }

  #[cfg(windows)]
  #[test]
  fn an_occupied_instance_config_is_not_refreshed() {
    let dir = crate::storage::test_support::TempDir::new("instance-occupied");
    let path = dir.0.join("instance.json");
    fs::write(&path, b"{}").unwrap();
    let _held = crate::storage::test_support::lock_exclusive(&path);
    assert!(!refresh_config_allowed(&path));
  }
}
