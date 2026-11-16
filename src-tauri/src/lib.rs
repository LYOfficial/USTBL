mod accelerator;
mod account;
mod discover;
mod error;
mod file_error;
mod instance;
mod launch;
mod launcher_config;
mod partial;
mod resource;
mod storage;
mod tasks;
mod tray_popup;
mod utils;

use account::helpers::authlib_injector::info::refresh_and_update_auth_servers;
use account::helpers::offline::yggdrasil_server::YggdrasilServer;
use account::models::AccountInfo;
use instance::helpers::misc::refresh_and_update_instances;
use instance::helpers::mods::translation::LocalModTranslationsCache;
use instance::models::misc::Instance;
use launch::models::LaunchingState;
use launcher_config::helpers::java::refresh_and_update_javas;
use launcher_config::helpers::misc::auto_clear_download_cache;
use launcher_config::models::{JavaInfo, LauncherConfig};
use resource::helpers::mod_db::{initialize_mod_db, ModDataBase};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use storage::{recover_json, Storage};
use tasks::monitor::TaskMonitor;
use utils::portable::is_portable;
use utils::web::{build_api_client, build_no_redirect_client, build_ustbl_client};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
use tauri::path::BaseDirectory;
use tauri::Manager;
use tauri::{Emitter, PhysicalPosition, PhysicalSize, Position, Size};

static EXE_PATH: LazyLock<PathBuf> = LazyLock::new(|| std::env::current_exe().unwrap());

static EXE_DIR: LazyLock<PathBuf> = LazyLock::new(|| EXE_PATH.parent().unwrap().to_path_buf());

static IS_PORTABLE: LazyLock<bool> = LazyLock::new(|| is_portable().unwrap_or(false));

static APP_DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
static STARTUP_CORRUPT_FILES: LazyLock<Mutex<Vec<PathBuf>>> =
  LazyLock::new(|| Mutex::new(Vec::new()));

fn record_corrupt_backup(backup: Option<PathBuf>) {
  if let Some(backup) = backup {
    STARTUP_CORRUPT_FILES
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .push(backup);
  }
}

#[tauri::command]
fn take_startup_corrupt_files() -> Vec<PathBuf> {
  let mut issues = STARTUP_CORRUPT_FILES
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner());
  std::mem::take(&mut *issues)
}

static STARTUP_WRITE_PROTECTED_FILES: LazyLock<Mutex<Vec<PathBuf>>> =
  LazyLock::new(|| Mutex::new(Vec::new()));

fn record_write_protection(path: PathBuf, protected: bool) {
  if protected {
    STARTUP_WRITE_PROTECTED_FILES
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .push(path);
  }
}

#[tauri::command]
fn take_startup_write_protected_files() -> Vec<PathBuf> {
  let mut files = STARTUP_WRITE_PROTECTED_FILES
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner());
  std::mem::take(&mut *files)
}

static EXITING_AFTER_PRESENCE_CLEAR: AtomicBool = AtomicBool::new(false);

pub fn show_tray_popup(app: &tauri::AppHandle, view: &str, message: Option<String>) {
  if let Some(window) = app.get_webview_window("tray_popup") {
    position_tray_popup(app, &window, view);
    let _ = window.set_skip_taskbar(true);
    let _ = window.show();
    let _ = window.set_focus();
    let _ = window.emit(
      "tray-popup-open",
      serde_json::json!({ "view": view, "message": message }),
    );
  }
}

pub(crate) fn position_tray_popup(
  app: &tauri::AppHandle,
  window: &tauri::WebviewWindow,
  view: &str,
) {
  if let Ok(Some(monitor)) = app.primary_monitor() {
    let work_area = monitor.work_area();
    let scale = monitor.scale_factor();
    let popup_width = ((if view == "friends" { 360.0 } else { 268.0 }) * scale).ceil() as u32;
    let popup_height_logical = match view {
      "friends" => 560.0,
      "notification" => 200.0,
      _ => 300.0,
    };
    let requested_height = (popup_height_logical * scale).ceil() as u32;
    let popup_height =
      requested_height.min(work_area.size.height.saturating_sub((24.0 * scale) as u32));
    let x = work_area.position.x + work_area.size.width as i32
      - popup_width as i32
      - (12.0 * scale) as i32;
    let y = work_area.position.y + work_area.size.height as i32
      - popup_height as i32
      - (12.0 * scale) as i32;
    let _ = window.set_size(Size::Physical(PhysicalSize::new(popup_width, popup_height)));
    let _ = window.set_position(Position::Physical(PhysicalPosition::new(x, y)));
  }
}

struct StartupInvokeGate<T> {
  ready: bool,
  pending: Vec<T>,
}

impl<T> StartupInvokeGate<T> {
  fn submit(&mut self, item: T) -> Option<T> {
    if self.ready {
      Some(item)
    } else {
      self.pending.push(item);
      None
    }
  }

  fn release(&mut self) -> Vec<T> {
    self.ready = true;
    std::mem::take(&mut self.pending)
  }
}

static STARTUP_COMMAND_HANDLER: OnceLock<std::sync::Arc<tauri::ipc::InvokeHandler<tauri::Wry>>> =
  OnceLock::new();

static STARTUP_INVOKE_GATE: Mutex<StartupInvokeGate<tauri::ipc::Invoke<tauri::Wry>>> =
  Mutex::new(StartupInvokeGate {
    ready: false,
    pending: Vec::new(),
  });

/// Let the real frontend load during setup, but keep application commands in
/// arrival order until all managed state exists. Plugin/core window commands
/// do not pass through this application handler and retain their old behavior.
fn startup_invoke_handler(
  invoke: tauri::ipc::Invoke<tauri::Wry>,
  handler: &tauri::ipc::InvokeHandler<tauri::Wry>,
) -> bool {
  let immediate = STARTUP_INVOKE_GATE
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
    .submit(invoke);
  match immediate {
    Some(invoke) => handler(invoke),
    None => true,
  }
}

fn gate_startup_handler<F>(
  handler: F,
) -> impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync + 'static
where
  F: Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync + 'static,
{
  let handler: std::sync::Arc<tauri::ipc::InvokeHandler<tauri::Wry>> = std::sync::Arc::new(handler);
  let _ = STARTUP_COMMAND_HANDLER.set(handler.clone());
  move |invoke| startup_invoke_handler(invoke, handler.as_ref())
}

fn release_startup_invokes() {
  let pending = STARTUP_INVOKE_GATE
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
    .release();
  let Some(handler) = STARTUP_COMMAND_HANDLER.get() else {
    debug_assert!(pending.is_empty());
    return;
  };
  for invoke in pending {
    handler(invoke);
  }
}

fn prepare_tray_popup(app: &tauri::App) {
  if let Some(tray_popup) = app.get_webview_window("tray_popup") {
    let _ = tray_popup.set_skip_taskbar(true);
    let app_handle = app.handle().clone();
    tray_popup.on_window_event(move |event| {
      if matches!(event, tauri::WindowEvent::Focused(false)) {
        if let Some(window) = app_handle.get_webview_window("tray_popup") {
          let _ = window.hide();
        }
      }
    });
  }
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
    .invoke_handler(gate_startup_handler(tauri::generate_handler![
      launcher_config::commands::retrieve_launcher_config,
      launcher_config::commands::update_launcher_config,
      launcher_config::commands::restore_launcher_config,
      launcher_config::commands::export_launcher_config,
      launcher_config::commands::import_launcher_config,
      launcher_config::commands::reveal_launcher_config,
      launcher_config::commands::retrieve_custom_background_list,
      launcher_config::commands::add_custom_background,
      launcher_config::commands::delete_custom_background,
      launcher_config::commands::retrieve_java_list,
      launcher_config::commands::validate_java,
      launcher_config::commands::download_mojang_java,
      launcher_config::commands::game_directory_exists,
      launcher_config::commands::check_game_directory,
      launcher_config::commands::clear_download_cache,
      launcher_config::commands::check_launcher_update,
      launcher_config::commands::download_launcher_update,
      launcher_config::commands::verify_launcher_update,
      launcher_config::commands::install_launcher_update,
      accelerator::commands::start_resource_acceleration,
      accelerator::commands::stop_resource_acceleration,
      accelerator::commands::retrieve_resource_acceleration_status,
      accelerator::commands::test_resource_acceleration_latency,
      accelerator::ipv6::retrieve_ipv6_status,
      accelerator::ipv6::install_ipv6_core,
      accelerator::ipv6::start_ipv6_acceleration,
      accelerator::ipv6::stop_ipv6_acceleration,
      accelerator::ipv6::retrieve_ipv6_nodes,
      accelerator::ipv6::select_ipv6_node,
      account::commands::retrieve_player_list,
      account::commands::add_player_offline,
      account::commands::fetch_oauth_code,
      account::commands::add_player_oauth,
      account::commands::login_vustb_account,
      account::commands::retrieve_vustb_account,
      account::commands::refresh_vustb_account,
      account::commands::sync_vustb_account,
      account::commands::create_vustb_profile,
      account::commands::apply_vustb_outfit,
      account::commands::checkin_vustb_account,
      account::commands::retrieve_vustb_friends,
      account::commands::retrieve_vustb_announcements,
      account::commands::retrieve_vustb_server_messages,
      account::commands::send_vustb_server_message,
      account::commands::send_vustb_friend_message,
      account::commands::start_vustb_friend_message_stream,
      account::commands::retrieve_vustb_skin_library,
      account::commands::retrieve_vustb_wardrobe,
      account::commands::collect_vustb_texture,
      account::commands::apply_vustb_texture_to_player,
      account::commands::clear_player_texture,
      account::commands::logout_vustb_account,
      account::commands::relogin_player_oauth,
      account::commands::cancel_oauth,
      account::commands::add_player_3rdparty_password,
      account::commands::relogin_player_3rdparty_password,
      account::commands::add_player_from_selection,
      account::commands::update_player_skin_offline_preset,
      account::commands::update_player_skin_offline_local,
      account::commands::delete_player,
      account::commands::refresh_player,
      account::commands::retrieve_auth_server_list,
      account::commands::fetch_auth_server,
      account::commands::add_auth_server,
      account::commands::delete_auth_server,
      instance::commands::retrieve_instance_list,
      instance::commands::create_instance,
      instance::modpack_update::commands::check_modpack_update,
      instance::modpack_update::commands::prime_campus_listing,
      instance::modpack_update::commands::clear_campus_listing,
      instance::modpack_update::commands::prepare_modpack_update,
      instance::modpack_update::optional_list::list_modpack_optional_files,
      instance::modpack_update::optional_list::list_local_modpack_optional_files,
      instance::modpack_update::download_allowlist::list_local_modpack_unofficial_downloads,
      instance::modpack_update::commands::cancel_modpack_update_prepare,
      instance::modpack_update::commands::cancel_modpack_update_apply,
      instance::modpack_update::commands::apply_modpack_update,
      instance::modpack_update::commands::recover_modpack_update,
      instance::modpack_update::commands::stage_local_modpack_update,
      instance::modpack_update::commands::discard_local_modpack_update,
      instance::modpack_update::commands::install_campus_modpack,
      instance::modpack_update::commands::list_campus_modpack_install_jobs,
      instance::modpack_update::commands::register_campus_modpack_install,
      instance::modpack_update::commands::resume_campus_modpack_install,
      instance::modpack_update::commands::discard_campus_modpack_install,
      instance::modpack_update::commands::reveal_modpack_conflict_file,
      instance::modpack_update::commands::list_modpack_change_detail,
      instance::modpack_update::commands::modpack_update_file_diff,
      instance::modpack_update::commands::ignore_modpack_local_change,
      instance::modpack_update::commands::ignore_modpack_added_file,
      instance::modpack_update::commands::list_modpack_ignores,
      instance::modpack_update::commands::unignore_modpack_local_change,
      instance::modpack_publish::commands::list_campus_modpack_projects,
      instance::modpack_publish::commands::fetch_campus_modpack_recommendation,
      instance::modpack_publish::commands::list_campus_modpack_publish_jobs,
      instance::modpack_publish::commands::resume_campus_modpack_publish,
      instance::modpack_publish::commands::discard_campus_modpack_publish,
      instance::modpack_publish::commands::delete_campus_modpack_project,
      instance::modpack_publish::commands::publish_campus_modpack,
      instance::modpack_publish::commands::prepare_campus_modpack_publish_tree,
      instance::modpack_publish::commands::diff_campus_modpack_publish_file,
      instance::modpack_publish::commands::check_campus_modpack_publishable,
      instance::modpack_update::commands::set_modpack_follow,
      instance::modpack_update::commands::unlink_modpack_origin,
      instance::modpack_update::commands::rollback_modpack_update,
      instance::modpack_update::commands::get_modpack_update_notice,
      instance::modpack_update::commands::set_modpack_update_notice,
      instance::modpack_update::memory::list_memory_suggestions,
      instance::modpack_update::memory::answer_memory_suggestion,
      instance::commands::update_instance_config,
      instance::commands::retrieve_instance_game_config,
      instance::commands::restore_instance_game_config,
      instance::commands::retrieve_instance_subdir_path,
      instance::commands::delete_instance,
      instance::commands::rename_instance,
      instance::commands::check_instance_folder,
      instance::commands::copy_resource_to_instances,
      instance::commands::move_resource_to_instance,
      instance::commands::retrieve_world_list,
      instance::commands::retrieve_world_details,
      instance::commands::retrieve_game_server_list,
      instance::commands::add_game_server,
      instance::commands::delete_game_server,
      instance::commands::retrieve_local_mod_list,
      instance::commands::retrieve_resource_pack_list,
      instance::commands::retrieve_server_resource_pack_list,
      instance::commands::retrieve_schematic_list,
      instance::commands::retrieve_shader_pack_list,
      instance::commands::retrieve_screenshot_list,
      instance::commands::toggle_mod_by_extension,
      instance::commands::create_launch_desktop_shortcut,
      instance::commands::finish_mod_loader_install,
      instance::commands::prepare_mod_loader_install,
      instance::commands::check_change_mod_loader_availablity,
      instance::commands::change_mod_loader,
      instance::commands::retrieve_modpack_meta_info,
      instance::commands::add_custom_instance_icon,
      instance::commands::list_modpack_files,
      instance::commands::export_modpack,
      launch::commands::select_suitable_jre,
      launch::commands::validate_game_files,
      launch::commands::validate_selected_player,
      launch::commands::launch_game,
      launch::commands::cancel_launch_process,
      launch::commands::open_game_log_window,
      launch::commands::retrieve_game_log,
      launch::commands::retrieve_game_launching_state,
      launch::commands::export_game_crash_info,
      resource::commands::fetch_game_version_list,
      resource::commands::fetch_game_version_specific,
      resource::commands::fetch_mod_loader_version_list,
      resource::commands::fetch_optifine_version_list,
      resource::commands::fetch_resource_list_by_name,
      resource::commands::translate_resource_descriptions,
      resource::commands::fetch_resource_version_packs,
      resource::commands::download_game_server,
      resource::commands::fetch_remote_resource_by_local,
      resource::commands::update_mods,
      resource::commands::fetch_remote_resource_by_id,
      discover::commands::fetch_news_sources_info,
      discover::commands::fetch_news_post_summaries,
      discover::commands::fetch_vustb_server_statuses,
      tasks::commands::schedule_progressive_task_group,
      tasks::commands::cancel_progressive_task,
      tasks::commands::resume_progressive_task,
      tasks::commands::stop_progressive_task,
      tasks::commands::retrieve_progressive_task_list,
      tasks::commands::create_transient_task,
      tasks::commands::get_transient_task,
      tasks::commands::set_transient_task_state,
      tasks::commands::cancel_transient_task,
      tasks::commands::cancel_progressive_task_group,
      tasks::commands::stop_progressive_task_group,
      tasks::commands::resume_progressive_task_group,
      tasks::commands::delete_progressive_task_group,
      utils::commands::retrieve_memory_info,
      take_startup_corrupt_files,
      take_startup_write_protected_files,
      utils::commands::extract_filename,
      utils::commands::delete_file,
      utils::commands::open_directory,
      utils::commands::read_screenshot,
      utils::commands::retrieve_truetype_font_list,
      utils::commands::check_service_availability,
      tray_popup::resize,
      tray_popup::show_message_notification,
    ]))
    .setup(|app| {
      // init APP_DATA_DIR
      APP_DATA_DIR
        .set(app.path().resolve("", BaseDirectory::AppData).unwrap())
        .expect("APP_DATA_DIR initialization failed");

      // Set up logging
      utils::logging::setup_with_app(app.handle().clone()).unwrap();

      // Set the launcher config and other states
      // Also extract assets in `setup_with_app()` if the application is portable
      let config_path = <LauncherConfig as Storage>::file_path();
      let recovered = recover_json(&config_path);
      record_corrupt_backup(recovered.corrupt_backup);
      record_write_protection(config_path, recovered.write_protected);
      let mut launcher_config: LauncherConfig = recovered.value;
      launcher_config.setup_with_app(app.handle()).unwrap();
      if let Err(error) = launcher_config.save() {
        log::warn!("Could not save the launcher config: {error}");
      }
      let version = launcher_config.basic_info.launcher_version.clone();
      let os = launcher_config.basic_info.platform.clone();
      let exe_sha256 = launcher_config.basic_info.exe_sha256.clone();
      let auto_purge_launcher_logs = launcher_config.general.advanced.auto_purge_launcher_logs;
      app.manage(Mutex::new(launcher_config));
      app.manage(tokio::sync::Mutex::new(
        accelerator::ResourceAccelerationService::default(),
      ));
      accelerator::recover_system_proxy(app.handle());
      app.manage(tokio::sync::Mutex::new(
        accelerator::ipv6::Ipv6Service::default(),
      ));
      let account_path = <AccountInfo as Storage>::file_path();
      let recovered = recover_json(&account_path);
      record_corrupt_backup(recovered.corrupt_backup);
      record_write_protection(account_path, recovered.write_protected);
      let account_info: AccountInfo = recovered.value;
      app.manage(Mutex::new(account_info.clone()));

      // Migrate account info to new format
      // TODO: will be removed after the new migration utils crate implemented
      if let Err(error) = account_info.save() {
        log::warn!("Could not save account info: {error}");
      }

      let instances: HashMap<String, Instance> = HashMap::new();
      app.manage(Mutex::new(instances));

      let javas: Vec<JavaInfo> = vec![];
      app.manage(Mutex::new(javas));

      let mod_database = ModDataBase::new();
      app.manage(Mutex::new(mod_database));

      let task_monitor = Box::pin(TaskMonitor::new(app.handle().clone()));
      let cache_dir = {
        let binding = app.state::<Mutex<LauncherConfig>>();
        let state = binding.lock().unwrap();
        state.download.cache.directory.clone()
      };
      if let Some(maximum) = tasks::monitor::max_saved_task_id(&cache_dir) {
        task_monitor.advance_id_counter(maximum);
      }
      app.manage(task_monitor);

      let local_mod_translations = LocalModTranslationsCache::load().unwrap_or_default();
      app.manage(Mutex::new(local_mod_translations));

      let client = build_ustbl_client(app.handle(), true);
      app.manage(client);
      app.manage(utils::web::CampusClient(utils::web::build_campus_client(
        app.handle(),
      )));
      app.manage(build_no_redirect_client(app.handle()));
      app.manage(build_api_client(app.handle()));

      let launching_queue = Vec::<LaunchingState>::new();
      app.manage(Mutex::new(launching_queue));

      // start local yggdrasil server for offline accounts
      let local_ygg_server = YggdrasilServer::new();
      app.manage(Mutex::new(local_ygg_server.clone()));

      release_startup_invokes();
      prepare_tray_popup(app);

      tauri::async_runtime::spawn(async move {
        local_ygg_server.run().await.unwrap_or_default();
      });

      // check if full account feature (offline and 3rd-party login) is available
      let app_handle = app.handle().clone();
      tauri::async_runtime::spawn(async move {
        account::helpers::misc::check_full_login_availability(&app_handle)
          .await
          .unwrap_or_default();
      });

      // Refresh all auth servers
      let app_handle = app.handle().clone();
      tauri::async_runtime::spawn(async move {
        refresh_and_update_auth_servers(&app_handle)
          .await
          .unwrap_or_default();
      });

      // Refresh all instances
      let app_handle = app.handle().clone();
      tauri::async_runtime::spawn(async move {
        refresh_and_update_instances(&app_handle, true).await;
        // Instance adoption needs the loaded instance list.
        instance::modpack_publish::job::resume_monitors(&app_handle);
      });

      // Refresh all javas
      let app_handle = app.handle().clone();
      tauri::async_runtime::spawn(async move {
        refresh_and_update_javas(&app_handle).await;
      });

      let app_handle = app.handle().clone();
      tauri::async_runtime::spawn(async move {
        let _ = auto_clear_download_cache(&app_handle).await;
      });

      // Initialize mod database
      let app_handle = app.handle().clone();
      tauri::async_runtime::spawn(async move {
        initialize_mod_db(&app_handle).await.unwrap_or_default();
      });

      let app_handle = app.handle().clone();
      tauri::async_runtime::spawn(async move {
        tasks::background::monitor_background_process(app_handle).await;
      });

      let app_handle = app.handle().clone();
      tauri::async_runtime::spawn(async move {
        launch::helpers::playtime_sync::monitor_playtime_sync(app_handle).await;
      });

      let app_handle = app.handle().clone();
      tauri::async_runtime::spawn(async move {
        account::helpers::vustb_presence::monitor(app_handle).await;
      });

      // Send statistics
      tokio::spawn(async move {
        utils::sys_info::send_statistics(version, os, exe_sha256).await;
      });

      // Auto purge launcher logs older than 30 days if enabled
      if auto_purge_launcher_logs {
        let app_handle = app.handle().clone();
        tauri::async_runtime::spawn(async move {
          let _ = utils::logging::purge_old_launcher_logs(app_handle, 30).await;
        });
      }

      // On platforms other than macOS, set the menu to empty to hide the default menu.
      // On macOS, some shortcuts depend on default menu: https://github.com/tauri-apps/tauri/issues/12458
      #[cfg(not(target_os = "macos"))]
      {
        use tauri::tray::{MouseButton, TrayIconBuilder, TrayIconEvent};
        let mut tray = TrayIconBuilder::with_id("main").tooltip("USTBL");
        if let Some(icon) = app.default_window_icon().cloned() {
          tray = tray.icon(icon);
        }
        tray
          .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
              button: MouseButton::Left,
              ..
            } = event
            {
              if let Some(window) = tray.app_handle().get_webview_window("main") {
                let _ = window.show();
                let _ = window.set_focus();
              }
            } else if let TrayIconEvent::Click {
              button: MouseButton::Right,
              ..
            } = event
            {
              show_tray_popup(tray.app_handle(), "menu", None);
            }
          })
          .build(app)?;
      }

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

#[cfg(test)]
mod startup_invoke_tests {
  use super::StartupInvokeGate;

  #[test]
  fn commands_wait_and_release_in_arrival_order() {
    let mut gate = StartupInvokeGate {
      ready: false,
      pending: Vec::new(),
    };
    assert_eq!(gate.submit("first"), None);
    assert_eq!(gate.submit("second"), None);
    assert_eq!(gate.release(), vec!["first", "second"]);
    assert_eq!(gate.submit("third"), Some("third"));
  }

  #[test]
  fn release_is_idempotent_and_does_not_replay_old_commands() {
    let mut gate = StartupInvokeGate {
      ready: false,
      pending: vec!["command"],
    };
    assert_eq!(gate.release(), vec!["command"]);
    assert!(gate.release().is_empty());
  }
}
