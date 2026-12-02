pub mod commands;
pub mod helpers;
pub mod models;

use helpers::mod_db::{initialize_mod_db, ModDataBase};
use std::sync::Mutex;
use tauri::Manager;

pub fn setup(app: &tauri::App) {
  let mod_database = ModDataBase::new();
  app.manage(Mutex::new(mod_database));
}

pub fn spawn_background(app: &tauri::App) {
  // Initialize mod database
  let app_handle = app.handle().clone();
  tauri::async_runtime::spawn(async move {
    initialize_mod_db(&app_handle).await.unwrap_or_default();
  });
}

/// The commands this domain registers, handed on to the collector `$next`
/// (see `collect_commands!` in `lib.rs`).
macro_rules! resource_commands {
  ($next:ident [$($acc:tt)*] $($rest:tt)*) => {
    $next!([$($acc)*
      crate::resource::commands::fetch_game_version_list,
      crate::resource::commands::fetch_game_version_specific,
      crate::resource::commands::fetch_mod_loader_version_list,
      crate::resource::commands::fetch_optifine_version_list,
      crate::resource::commands::fetch_resource_list_by_name,
      crate::resource::commands::translate_resource_descriptions,
      crate::resource::commands::fetch_resource_version_packs,
      crate::resource::commands::download_game_server,
      crate::resource::commands::fetch_remote_resource_by_local,
      crate::resource::commands::update_mods,
      crate::resource::commands::fetch_remote_resource_by_id,
    ] $($rest)*)
  };
}
pub(crate) use resource_commands;
