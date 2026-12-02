mod accelerator;
mod account;
mod discover;
mod error;
mod file_error;
mod instance;
mod launch;
mod launcher_config;
mod mod_loader;
mod partial;
mod resource;
mod startup;
mod storage;
mod tasks;
mod tray;
mod tray_popup;
mod utils;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, OnceLock};
use utils::portable::is_portable;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
use tauri::path::BaseDirectory;
use tauri::Manager;

static EXE_PATH: LazyLock<PathBuf> = LazyLock::new(|| std::env::current_exe().unwrap());

static EXE_DIR: LazyLock<PathBuf> = LazyLock::new(|| EXE_PATH.parent().unwrap().to_path_buf());

static IS_PORTABLE: LazyLock<bool> = LazyLock::new(|| is_portable().unwrap_or(false));

static APP_DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

pub(crate) use tray::{position_tray_popup, show_tray_popup};

static EXITING_AFTER_PRESENCE_CLEAR: AtomicBool = AtomicBool::new(false);

/// Chain the domain command lists into one `generate_handler!`: each
/// `<domain>_commands!` appends its commands and calls back with the rest.
macro_rules! collect_commands {
  ([$($acc:tt)*] $(,)?) => { tauri::generate_handler![$($acc)*] };
  ([$($acc:tt)*] $($domain:ident)::+ $(, $($rest:ident)::+)* $(,)?) => {
    $($domain)::+!(collect_commands [$($acc)*] $($($rest)::+),*)
  };
}

pub async fn run() -> i32 {
  tauri::Builder::default()
    .plugin(tauri_plugin_clipboard_manager::init())
    .plugin(tauri_plugin_deep_link::init())
    .plugin(tauri_plugin_dialog::init())
    .plugin(tauri_plugin_fs::init())
    .plugin(tauri_plugin_http::init())
    .plugin(tauri_plugin_opener::init())
    .plugin(tauri_plugin_notification::init())
    .plugin(tauri_plugin_os::init())
    .plugin(tauri_plugin_process::init())
    .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
      // The early-created main window may still be loading while setup runs.
      // Application commands are held by the startup gate, so showing it is safe.
      if let Some(main_window) = app.get_webview_window("main") {
        let _ = main_window.show(); // may hide by launcher_visibility settings
                                    // FIXME: this show() seems no use in macOS build mode (ref: https://github.com/tauri-apps/tauri/issues/13400#issuecomment-2866462355).
        let _ = main_window.set_focus();
      }
    }))
    .plugin(
      tauri_plugin_window_state::Builder::new()
        .with_state_flags(
          tauri_plugin_window_state::StateFlags::all()
            & !tauri_plugin_window_state::StateFlags::VISIBLE,
        )
        .build(),
    )
    .invoke_handler(startup::gate_startup_handler(collect_commands!(
      [
        startup::take_startup_corrupt_files,
        startup::take_startup_write_protected_files,
        tray_popup::resize,
        tray_popup::show_message_notification,
      ]
      launcher_config::launcher_config_commands,
      accelerator::accelerator_commands,
      account::account_commands,
      instance::instance_commands,
      instance::modpack_update::modpack_update_commands,
      instance::modpack_publish::modpack_publish_commands,
      launch::launch_commands,
      resource::resource_commands,
      discover::discover_commands,
      tasks::tasks_commands,
      utils::utils_commands,
    )))
    .setup(|app| {
      // init APP_DATA_DIR
      APP_DATA_DIR
        .set(app.path().resolve("", BaseDirectory::AppData).unwrap())
        .expect("APP_DATA_DIR initialization failed");

      // Set up logging
      utils::logging::setup_with_app(app.handle().clone()).unwrap();

      // Managed state. The launcher config comes first: the others read it.
      launcher_config::setup(app);
      accelerator::setup(app);
      account::setup(app);
      instance::setup(app);
      resource::setup(app);
      tasks::setup(app);
      let startup_facts = utils::setup(app);
      launch::setup(app);

      startup::release_startup_invokes();
      tray::prepare_tray_popup(app);

      account::spawn_background(app);
      instance::spawn_background(app);
      launcher_config::spawn_background(app);
      resource::spawn_background(app);
      tasks::spawn_background(app);
      launch::spawn_background(app);
      utils::spawn_background(app, startup_facts);

      tray::build_tray_icon(app)?;

      // Registering the deep links at runtime on Linux and Windows
      // ref: https://v2.tauri.app/plugin/deep-linking/#registering-desktop-deep-links-at-runtime
      #[cfg(any(target_os = "linux", target_os = "windows"))]
      {
        use tauri_plugin_deep_link::DeepLinkExt;
        if let Err(e) = app.deep_link().register_all() {
          log::warn!("Failed to register deep links: {e}");
        }
      }

      Ok(())
    })
    .build(tauri::generate_context!())
    // Catch and show a native error dialog when Tauri fails to initialize.
    // A plain panic would be invisible to the user by default, and tauri-plugin-dialog isn't available since the app never started.
    .unwrap_or_else(|e| {
      log::error!("Failed to build Tauri application: {:?}", e);
      eprintln!("Failed to build Tauri application: {:?}", e); // fallback when logging is not available
      native_dialog::DialogBuilder::message()
        .set_title("Initialization error")
        .set_text(format!("Cannot initialize USTBL due to an error:\n{e}"))
        .set_level(native_dialog::MessageLevel::Error)
        .alert()
        .show()
        .ok();
      std::process::exit(1);
    })
    .run_return(|app_handle, event| match event {
      tauri::RunEvent::ExitRequested { api, code, .. }
        if !EXITING_AFTER_PRESENCE_CLEAR.swap(true, Ordering::SeqCst) =>
      {
        api.prevent_exit();
        log::info!("Launcher exit requested with code {code:?}; restoring network state");
        let app_handle = app_handle.clone();
        tauri::async_runtime::spawn(async move {
          let _ = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            accelerator::ipv6::shutdown(&app_handle),
          )
          .await;
          {
            let service =
              app_handle.state::<tokio::sync::Mutex<accelerator::ResourceAccelerationService>>();
            let mut service = service.lock().await;
            let _ = service.stop().await;
          }
          let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            account::helpers::vustb_presence::clear(&app_handle),
          )
          .await;
          app_handle.exit(code.unwrap_or(0));
        });
      }
      tauri::RunEvent::Exit => log::info!("Launcher exited normally."),
      _ => {}
    })
}
