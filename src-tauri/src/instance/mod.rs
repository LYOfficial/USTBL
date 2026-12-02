pub mod campus_api;
pub mod commands;
pub mod constants;
pub mod helpers;
pub mod models;
pub mod modpack_core;
pub mod modpack_publish;
pub mod modpack_update;

use crate::storage::Storage;
use helpers::misc::refresh_and_update_instances;
use helpers::mods::translation::LocalModTranslationsCache;
use models::misc::Instance;
use std::collections::HashMap;
use std::sync::Mutex;
use tauri::Manager;

pub fn setup(app: &tauri::App) {
  let instances: HashMap<String, Instance> = HashMap::new();
  app.manage(Mutex::new(instances));

  let local_mod_translations = LocalModTranslationsCache::load().unwrap_or_default();
  app.manage(Mutex::new(local_mod_translations));
}

pub fn spawn_background(app: &tauri::App) {
  // Refresh all instances
  let app_handle = app.handle().clone();
  tauri::async_runtime::spawn(async move {
    refresh_and_update_instances(&app_handle, true).await;
    // Instance adoption needs the loaded instance list.
    modpack_publish::job::resume_monitors(&app_handle);
  });
}

/// The commands this domain registers, handed on to the collector `$next`
/// (see `collect_commands!` in `lib.rs`).
macro_rules! instance_commands {
  ($next:ident [$($acc:tt)*] $($rest:tt)*) => {
    $next!([$($acc)*
      crate::instance::commands::retrieve_instance_list,
      crate::instance::commands::create_instance,
      crate::instance::commands::update_instance_config,
      crate::instance::commands::retrieve_instance_game_config,
      crate::instance::commands::restore_instance_game_config,
      crate::instance::commands::retrieve_instance_subdir_path,
      crate::instance::commands::delete_instance,
      crate::instance::commands::rename_instance,
      crate::instance::commands::check_instance_folder,
      crate::instance::commands::copy_resource_to_instances,
      crate::instance::commands::move_resource_to_instance,
      crate::instance::commands::retrieve_world_list,
      crate::instance::commands::retrieve_world_details,
      crate::instance::commands::retrieve_game_server_list,
      crate::instance::commands::add_game_server,
      crate::instance::commands::delete_game_server,
      crate::instance::commands::retrieve_local_mod_list,
      crate::instance::commands::retrieve_resource_pack_list,
      crate::instance::commands::retrieve_server_resource_pack_list,
      crate::instance::commands::retrieve_schematic_list,
      crate::instance::commands::retrieve_shader_pack_list,
      crate::instance::commands::retrieve_screenshot_list,
      crate::instance::commands::toggle_mod_by_extension,
      crate::instance::commands::create_launch_desktop_shortcut,
      crate::instance::commands::finish_mod_loader_install,
      crate::instance::commands::prepare_mod_loader_install,
      crate::instance::commands::check_change_mod_loader_availablity,
      crate::instance::commands::change_mod_loader,
      crate::instance::commands::retrieve_modpack_meta_info,
      crate::instance::commands::add_custom_instance_icon,
      crate::instance::commands::list_modpack_files,
      crate::instance::commands::export_modpack,
      crate::instance::commands::delete_file,
      crate::instance::commands::open_directory,
      crate::instance::commands::read_screenshot,
    ] $($rest)*)
  };
}
pub(crate) use instance_commands;
