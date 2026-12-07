pub mod commands;
pub mod constants;
pub mod helpers;
pub mod models;

use models::LaunchingState;
use std::sync::Mutex;
use tauri::Manager;

pub fn setup(app: &tauri::App) {
  let launching_queue = Vec::<LaunchingState>::new();
  app.manage(Mutex::new(launching_queue));
}

pub fn spawn_background(app: &tauri::App) {
  let app_handle = app.handle().clone();
  tauri::async_runtime::spawn(async move {
    helpers::playtime_sync::monitor_playtime_sync(app_handle).await;
  });
}

/// The commands this domain registers, handed on to the collector `$next`
/// (see `collect_commands!` in `lib.rs`).
macro_rules! launch_commands {
  ($next:ident [$($acc:tt)*] $($rest:tt)*) => {
    $next!([$($acc)*
      crate::launch::commands::select_suitable_jre,
      crate::launch::commands::validate_game_files,
      crate::launch::commands::validate_selected_player,
      crate::launch::commands::launch_game,
      crate::launch::commands::cancel_launch_process,
      crate::launch::commands::open_game_log_window,
      crate::launch::commands::retrieve_game_log,
      crate::launch::commands::retrieve_game_launching_state,
      crate::launch::commands::export_game_crash_info,
    ] $($rest)*)
  };
}
pub(crate) use launch_commands;
