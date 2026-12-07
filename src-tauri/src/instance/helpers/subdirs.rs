//! The subdirectories of an instance (mods, saves, packs, ...) and checks that a
//! path the frontend names lies directly inside one.

use super::misc::get_instance_game_config;
use crate::instance::models::misc::{Instance, InstanceSubdirType};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::{AppHandle, Manager};

pub fn get_instance_subdir_paths(
  app: &AppHandle,
  instance: &Instance,
  directory_types: &[&InstanceSubdirType],
) -> Option<Vec<PathBuf>> {
  let version_path = &instance.version_path;
  let game_dir = version_path.parent()?.parent()?; // safe unwrap to `?`

  let version_isolation = get_instance_game_config(app, instance).version_isolation;
  let path = if version_isolation {
    version_path
  } else {
    game_dir
  };

  let paths = directory_types
    .iter()
    .map(|directory_type| {
      let path_buf = match directory_type {
        InstanceSubdirType::Assets => game_dir.join("assets"),
        InstanceSubdirType::Libraries => game_dir.join("libraries"),
        InstanceSubdirType::Mods => path.join("mods"),
        InstanceSubdirType::ResourcePacks => path.join("resourcepacks"),
        InstanceSubdirType::Root => path.to_path_buf(),
        InstanceSubdirType::Saves => path.join("saves"),
        InstanceSubdirType::Schematics => path.join("schematics"),
        InstanceSubdirType::Screenshots => path.join("screenshots"),
        InstanceSubdirType::ServerResourcePacks => path.join("server-resource-packs"),
        InstanceSubdirType::ShaderPacks => path.join("shaderpacks"),
        // native libraries extracted by USTBL
        InstanceSubdirType::NativeLibraries => version_path.join(format!(
          "natives-{}-{}",
          tauri_plugin_os::platform(),
          tauri_plugin_os::arch()
        )),
      };

      // Create directory if it doesn't exist
      if !path_buf.exists() {
        let _ = fs::create_dir_all(&path_buf);
      }

      path_buf
    })
    .collect();

  Some(paths) // if instance_id not exists, return None
}

pub fn get_instance_subdir_path_by_id(
  app: &AppHandle,
  instance_id: &String,
  directory_type: &InstanceSubdirType,
) -> Option<PathBuf> {
  let binding = app.state::<Mutex<HashMap<String, Instance>>>();
  let state = binding.lock().unwrap();
  let instance = state.get(instance_id)?;

  get_instance_subdir_paths(app, instance, &[directory_type]).and_then(|mut paths| paths.pop())
}

pub fn is_instance_subdir_direct_child(
  app: &AppHandle,
  instance_id: &String,
  directory_type: &InstanceSubdirType,
  path: &Path,
) -> bool {
  get_instance_subdir_path_by_id(app, instance_id, directory_type)
    .is_some_and(|root| crate::utils::fs::direct_child_within(&root, path))
}

pub fn is_any_instance_subdir_direct_child(
  app: &AppHandle,
  directory_type: &InstanceSubdirType,
  path: &Path,
) -> bool {
  let ids = {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    let Ok(state) = binding.lock() else {
      return false;
    };
    state.keys().cloned().collect::<Vec<_>>()
  };
  ids
    .iter()
    .any(|instance_id| is_instance_subdir_direct_child(app, instance_id, directory_type, path))
}
