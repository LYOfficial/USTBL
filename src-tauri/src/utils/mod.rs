pub mod commands;
pub mod fs;
pub mod image;
pub mod logging;
pub mod portable;
pub mod shell;
pub mod string;
pub mod sys_info;
pub mod web;
pub mod window;

use crate::launcher_config::models::LauncherConfig;
use std::sync::Mutex;
use tauri::Manager;
use web::{build_api_client, build_no_redirect_client, build_ustbl_client};

/// The launcher config as startup read it, before any command could change it.
pub struct StartupFacts {
  version: String,
  os: String,
  exe_sha256: String,
  auto_purge_launcher_logs: bool,
}

/// The shared HTTP clients. Runs after the launcher config is managed, and
/// returns what `spawn_background` needs of it.
pub fn setup(app: &tauri::App) -> StartupFacts {
  let facts = {
    let config = app.state::<Mutex<LauncherConfig>>();
    let config = config.lock().unwrap();
    StartupFacts {
      version: config.basic_info.launcher_version.clone(),
      os: config.basic_info.platform.clone(),
      exe_sha256: config.basic_info.exe_sha256.clone(),
      auto_purge_launcher_logs: config.general.advanced.auto_purge_launcher_logs,
    }
  };

  let client = build_ustbl_client(app.handle(), true);
  app.manage(client);
  app.manage(web::CampusClient(web::build_campus_client(app.handle())));
  app.manage(build_no_redirect_client(app.handle()));
  app.manage(build_api_client(app.handle()));
  facts
}

pub fn spawn_background(app: &tauri::App, facts: StartupFacts) {
  let StartupFacts {
    version,
    os,
    exe_sha256,
    auto_purge_launcher_logs,
  } = facts;

  // Send statistics
  tokio::spawn(async move {
    sys_info::send_statistics(version, os, exe_sha256).await;
  });

  // Auto purge launcher logs older than 30 days if enabled
  if auto_purge_launcher_logs {
    let app_handle = app.handle().clone();
    tauri::async_runtime::spawn(async move {
      let _ = logging::purge_old_launcher_logs(app_handle, 30).await;
    });
  }
}

/// The commands this domain registers, handed on to the collector `$next`
/// (see `collect_commands!` in `lib.rs`).
macro_rules! utils_commands {
  ($next:ident [$($acc:tt)*] $($rest:tt)*) => {
    $next!([$($acc)*
      crate::utils::commands::retrieve_memory_info,
      crate::utils::commands::extract_filename,
      crate::utils::commands::delete_file,
      crate::utils::commands::open_directory,
      crate::utils::commands::read_screenshot,
      crate::utils::commands::retrieve_truetype_font_list,
      crate::utils::commands::check_service_availability,
    ] $($rest)*)
  };
}
pub(crate) use utils_commands;
