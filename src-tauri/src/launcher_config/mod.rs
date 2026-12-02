pub mod commands;
pub mod constants;
pub mod helpers;
pub mod models;

use crate::storage::{recover_json, Storage};
use helpers::java::refresh_and_update_javas;
use helpers::misc::auto_clear_download_cache;
use models::{JavaInfo, LauncherConfig};
use std::sync::Mutex;
use tauri::Manager;

/// Load, repair and manage the launcher config, and the (empty) Java list.
pub fn setup(app: &tauri::App) {
  // Also extract assets in `setup_with_app()` if the application is portable
  let config_path = <LauncherConfig as Storage>::file_path();
  let recovered = recover_json(&config_path);
  crate::startup::record_corrupt_backup(recovered.corrupt_backup);
  crate::startup::record_write_protection(config_path, recovered.write_protected);
  let mut launcher_config: LauncherConfig = recovered.value;
  launcher_config.setup_with_app(app.handle()).unwrap();
  if let Err(error) = launcher_config.save() {
    log::warn!("Could not save the launcher config: {error}");
  }
  app.manage(Mutex::new(launcher_config));

  let javas: Vec<JavaInfo> = vec![];
  app.manage(Mutex::new(javas));
}

pub fn spawn_background(app: &tauri::App) {
  // Refresh all javas
  let app_handle = app.handle().clone();
  tauri::async_runtime::spawn(async move {
    refresh_and_update_javas(&app_handle).await;
  });

  let app_handle = app.handle().clone();
  tauri::async_runtime::spawn(async move {
    let _ = auto_clear_download_cache(&app_handle).await;
  });
}

/// The commands this domain registers, handed on to the collector `$next`
/// (see `collect_commands!` in `lib.rs`).
macro_rules! launcher_config_commands {
  ($next:ident [$($acc:tt)*] $($rest:tt)*) => {
    $next!([$($acc)*
      crate::launcher_config::commands::retrieve_launcher_config,
      crate::launcher_config::commands::update_launcher_config,
      crate::launcher_config::commands::restore_launcher_config,
      crate::launcher_config::commands::export_launcher_config,
      crate::launcher_config::commands::import_launcher_config,
      crate::launcher_config::commands::reveal_launcher_config,
      crate::launcher_config::commands::retrieve_custom_background_list,
      crate::launcher_config::commands::add_custom_background,
      crate::launcher_config::commands::delete_custom_background,
      crate::launcher_config::commands::retrieve_java_list,
      crate::launcher_config::commands::validate_java,
      crate::launcher_config::commands::download_mojang_java,
      crate::launcher_config::commands::game_directory_exists,
      crate::launcher_config::commands::check_game_directory,
      crate::launcher_config::commands::clear_download_cache,
      crate::launcher_config::commands::check_launcher_update,
      crate::launcher_config::commands::download_launcher_update,
      crate::launcher_config::commands::verify_launcher_update,
      crate::launcher_config::commands::install_launcher_update,
    ] $($rest)*)
  };
}
pub(crate) use launcher_config_commands;
