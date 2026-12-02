pub mod commands;
pub mod constants;
pub mod helpers;
pub mod models;

use crate::storage::{recover_json, Storage};
use helpers::authlib_injector::info::refresh_and_update_auth_servers;
use helpers::offline::yggdrasil_server::YggdrasilServer;
use models::AccountInfo;
use std::sync::Mutex;
use tauri::Manager;

pub fn setup(app: &tauri::App) {
  let account_path = <AccountInfo as Storage>::file_path();
  let recovered = recover_json(&account_path);
  crate::startup::record_corrupt_backup(recovered.corrupt_backup);
  crate::startup::record_write_protection(account_path, recovered.write_protected);
  let account_info: AccountInfo = recovered.value;
  app.manage(Mutex::new(account_info.clone()));

  // Migrate account info to new format
  // TODO: will be removed after the new migration utils crate implemented
  if let Err(error) = account_info.save() {
    log::warn!("Could not save account info: {error}");
  }

  // the local yggdrasil server for offline accounts, started by `spawn_background`
  let local_ygg_server = YggdrasilServer::new();
  app.manage(Mutex::new(local_ygg_server));
}

pub fn spawn_background(app: &tauri::App) {
  // start local yggdrasil server for offline accounts
  let local_ygg_server = app
    .state::<Mutex<YggdrasilServer>>()
    .lock()
    .unwrap()
    .clone();
  tauri::async_runtime::spawn(async move {
    local_ygg_server.run().await.unwrap_or_default();
  });

  // check if full account feature (offline and 3rd-party login) is available
  let app_handle = app.handle().clone();
  tauri::async_runtime::spawn(async move {
    helpers::misc::check_full_login_availability(&app_handle)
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

  let app_handle = app.handle().clone();
  tauri::async_runtime::spawn(async move {
    helpers::vustb_presence::monitor(app_handle).await;
  });
}

/// The commands this domain registers, handed on to the collector `$next`
/// (see `collect_commands!` in `lib.rs`).
macro_rules! account_commands {
  ($next:ident [$($acc:tt)*] $($rest:tt)*) => {
    $next!([$($acc)*
      crate::account::commands::retrieve_player_list,
      crate::account::commands::add_player_offline,
      crate::account::commands::fetch_oauth_code,
      crate::account::commands::add_player_oauth,
      crate::account::commands::login_vustb_account,
      crate::account::commands::retrieve_vustb_account,
      crate::account::commands::refresh_vustb_account,
      crate::account::commands::sync_vustb_account,
      crate::account::commands::create_vustb_profile,
      crate::account::commands::apply_vustb_outfit,
      crate::account::commands::checkin_vustb_account,
      crate::account::commands::retrieve_vustb_friends,
      crate::account::commands::retrieve_vustb_announcements,
      crate::account::commands::retrieve_vustb_server_messages,
      crate::account::commands::send_vustb_server_message,
      crate::account::commands::send_vustb_friend_message,
      crate::account::commands::start_vustb_friend_message_stream,
      crate::account::commands::retrieve_vustb_skin_library,
      crate::account::commands::retrieve_vustb_wardrobe,
      crate::account::commands::collect_vustb_texture,
      crate::account::commands::apply_vustb_texture_to_player,
      crate::account::commands::clear_player_texture,
      crate::account::commands::logout_vustb_account,
      crate::account::commands::relogin_player_oauth,
      crate::account::commands::cancel_oauth,
      crate::account::commands::add_player_3rdparty_password,
      crate::account::commands::relogin_player_3rdparty_password,
      crate::account::commands::add_player_from_selection,
      crate::account::commands::update_player_skin_offline_preset,
      crate::account::commands::update_player_skin_offline_local,
      crate::account::commands::delete_player,
      crate::account::commands::refresh_player,
      crate::account::commands::retrieve_auth_server_list,
      crate::account::commands::fetch_auth_server,
      crate::account::commands::add_auth_server,
      crate::account::commands::delete_auth_server,
    ] $($rest)*)
  };
}
pub(crate) use account_commands;
