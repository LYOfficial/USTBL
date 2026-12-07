use crate::account::helpers::authlib_injector::constants::{
  PRESET_AUTH_SERVERS, USTB_AUTH_SERVER_URL,
};
use crate::account::helpers::authlib_injector::info::{
  fetch_auth_server_info, fetch_auth_url, get_auth_server_info_by_url,
};
use crate::account::helpers::authlib_injector::jar::check_authlib_jar;
use crate::account::helpers::authlib_injector::{self};
use crate::account::helpers::{microsoft, misc, offline, skin_backup, vustb, vustb_presence};
use crate::account::models::{
  AccountError, AccountInfo, AuthServer, DeviceAuthResponseInfo, OAuthTokens, Player, PlayerInfo,
  PlayerType, PresetRole, SkinModel, Texture, TextureType, VustbAccount, VustbCheckinResult,
  VustbFriend, VustbServerMessage, VustbServerMessageGroup, VustbSession, VustbTexture,
  VustbTexturePage,
};
use crate::error::USTBLResult;
use crate::launcher_config::models::LauncherConfig;
use crate::storage::Storage;
use crate::utils::fs::get_app_resource_filepath;
use crate::utils::web::normalize_url;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager};
use url::Url;

mod vustb_account;

pub use vustb_account::*;

#[tauri::command]
pub fn retrieve_player_list(app: AppHandle) -> USTBLResult<Vec<Player>> {
  let account_binding = app.state::<Mutex<AccountInfo>>();
  let account_state = account_binding.lock()?;

  let player_list: Vec<Player> = account_state
    .clone()
    .players
    .into_iter()
    .map(Player::from)
    .collect();

  // ensure a player is selected when player_list is not empty
  if !player_list.is_empty() {
    let config_binding = app.state::<Mutex<LauncherConfig>>();
    let mut config_state = config_binding.lock()?;
    if !player_list
      .iter()
      .any(|player| player.id == config_state.states.shared.selected_player_id)
    {
      config_state.partial_update(
        &app,
        "states.shared.selected_player_id",
        &serde_json::to_string(&player_list[0].id).unwrap_or_default(),
      )?;
      config_state.save()?;
    }
  }

  Ok(player_list)
}

#[tauri::command]
pub async fn add_player_offline(
  app: AppHandle,
  username: String,
  uuid: String,
  textures: Option<Vec<VustbTexture>>,
) -> USTBLResult<()> {
  let mut new_player = offline::login(&app, username, uuid).await?;
  if let Some(textures) = textures {
    // New creation UI previews Steve when no skin is selected. Preserve the
    // legacy random preset for callers that omit the optional outfit entirely.
    new_player.textures = offline::load_preset_skin(&app, PresetRole::Steve)?;
    let mut seen = HashSet::new();
    for texture in textures {
      if !seen.insert(texture.texture_type.clone()) {
        return Err(AccountError::Invalid.into());
      }
      let texture_type = match texture.texture_type.as_str() {
        "skin" => TextureType::Skin,
        "cape" => TextureType::Cape,
        _ => return Err(AccountError::Invalid.into()),
      };
      let loaded = if let Some(id) = texture.local_backup_id.as_deref() {
        if texture_type != TextureType::Skin {
          return Err(AccountError::Invalid.into());
        }
        skin_backup::load_local_skin_backup(id)?
      } else {
        Texture {
          texture_type: texture_type.clone(),
          image: misc::fetch_image(&app, texture.url).await?,
          model: texture.model.parse().unwrap_or_default(),
          preset: None,
          source_hash: Some(texture.hash),
        }
      };
      new_player
        .textures
        .retain(|item| item.texture_type != texture_type);
      new_player.textures.push(loaded);
    }
  }
  // Resolve the complete outfit before persisting a new local profile.

  let account_binding = app.state::<Mutex<AccountInfo>>();
  let mut account_state = account_binding.lock()?;

  let config_binding = app.state::<Mutex<LauncherConfig>>();
  let mut config_state = config_binding.lock()?;

  if account_state
    .players
    .iter()
    .any(|player| player.id == new_player.id)
  {
    return Err(AccountError::Duplicate.into());
  }

  config_state.partial_update(
    &app,
    "states.shared.selected_player_id",
    &serde_json::to_string(&new_player.id).unwrap_or_default(),
  )?;
  config_state.save()?;

  account_state.players.push(new_player);
  account_state.save()?;
  Ok(())
}

#[tauri::command]
pub async fn fetch_oauth_code(
  app: AppHandle,
  server_type: PlayerType,
  auth_server_url: String,
) -> USTBLResult<DeviceAuthResponseInfo> {
  if server_type == PlayerType::ThirdParty {
    let auth_server = AuthServer::from(get_auth_server_info_by_url(&app, auth_server_url)?);

    authlib_injector::oauth::device_authorization(
      &app,
      auth_server.features.openid_configuration_url,
      auth_server.client_id,
      auth_server.redirect_uri,
      auth_server.client_secret,
    )
    .await
  } else if server_type == PlayerType::Microsoft {
    microsoft::oauth::device_authorization(&app).await
  } else {
    Err(AccountError::Invalid.into())
  }
}

#[tauri::command]
pub async fn add_player_oauth(
  app: AppHandle,
  server_type: PlayerType,
  auth_info: DeviceAuthResponseInfo,
  auth_server_url: String,
) -> USTBLResult<()> {
  let new_player = match server_type {
    PlayerType::ThirdParty => {
      let _ = check_authlib_jar(&app).await; // ignore the error when logging in

      let auth_server =
        AuthServer::from(get_auth_server_info_by_url(&app, auth_server_url.clone())?);

      authlib_injector::oauth::login(
        &app,
        auth_server_url,
        auth_server.features.openid_configuration_url,
        auth_server.client_id,
        auth_info,
        auth_server.redirect_uri,
        auth_server.client_secret,
      )
      .await?
    }

    PlayerType::Microsoft => microsoft::oauth::login(&app, auth_info).await?,

    PlayerType::Offline => {
      return Err(AccountError::Invalid.into());
    }
  };

  {
    let account_binding = app.state::<Mutex<AccountInfo>>();
    let mut account_state = account_binding.lock()?;

    let config_binding = app.state::<Mutex<LauncherConfig>>();
    let mut config_state = config_binding.lock()?;

    if account_state
      .players
      .iter()
      .any(|player| player.id == new_player.id)
    {
      return Err(AccountError::Duplicate.into());
    }

    config_state.partial_update(
      &app,
      "states.shared.selected_player_id",
      &serde_json::to_string(&new_player.id).unwrap_or_default(),
    )?;
    config_state.save()?;

    account_state.players.push(new_player);
    account_state.save()?;
  }

  misc::check_full_login_availability(&app).await
}

/// Replace a role after reauthentication. vUSTB tokens belong to the account,
/// so the independent session and every vUSTB role must move to them together.
fn replace_relogged_player(
  state: &mut AccountInfo,
  player_id: &str,
  new_player: PlayerInfo,
  had_vustb_session: bool,
) -> USTBLResult<()> {
  let is_vustb = is_vustb_player(&new_player);
  if is_vustb && new_player.id != player_id {
    return Err(AccountError::Invalid.into());
  }
  let tokens = if is_vustb {
    Some(OAuthTokens {
      access_token: new_player
        .access_token
        .clone()
        .ok_or(AccountError::Expired)?,
      refresh_token: new_player.refresh_token.clone(),
      id_token: None,
    })
  } else {
    None
  };
  let player = state
    .players
    .iter_mut()
    .find(|player| player.id == player_id)
    .ok_or(AccountError::NotFound)?;
  *player = new_player;
  // Do not revive a vUSTB session that the user explicitly logged out while
  // the relogin OAuth request was in flight.
  if let Some(tokens) = tokens {
    if !had_vustb_session || state.vustb_session.is_some() {
      vustb::apply_tokens(state, &tokens);
    }
  }
  Ok(())
}

#[tauri::command]
pub async fn relogin_player_oauth(
  app: AppHandle,
  player_id: String,
  auth_info: DeviceAuthResponseInfo,
) -> USTBLResult<()> {
  let account_binding = app.state::<Mutex<AccountInfo>>();

  let cloned_account_state = account_binding.lock()?.clone();
  let had_vustb_session = cloned_account_state.vustb_session.is_some();

  let old_player = cloned_account_state
    .players
    .iter()
    .find(|player| player.id == player_id)
    .ok_or(AccountError::NotFound)?;

  let new_player = match old_player.player_type {
    PlayerType::ThirdParty => {
      let auth_server = AuthServer::from(get_auth_server_info_by_url(
        &app,
        old_player.auth_server_url.clone().unwrap_or_default(),
      )?);

      authlib_injector::oauth::login(
        &app,
        old_player.auth_server_url.clone().unwrap_or_default(),
        auth_server.features.openid_configuration_url,
        auth_server.client_id,
        auth_info,
        auth_server.redirect_uri,
        auth_server.client_secret,
      )
      .await?
    }

    PlayerType::Microsoft => microsoft::oauth::login(&app, auth_info).await?,

    PlayerType::Offline => {
      return Err(AccountError::Invalid.into());
    }
  };

  {
    let mut account_state = account_binding.lock()?;
    replace_relogged_player(
      &mut account_state,
      &player_id,
      new_player,
      had_vustb_session,
    )?;
    account_state.save()?;
  }

  misc::check_full_login_availability(&app).await
}

#[tauri::command]
pub fn cancel_oauth(app: AppHandle) -> USTBLResult<()> {
  let account_binding = app.state::<Mutex<AccountInfo>>();
  let mut account_state = account_binding.lock()?;
  account_state.is_oauth_processing = false;

  Ok(())
}

#[tauri::command]
pub async fn add_player_3rdparty_password(
  app: AppHandle,
  auth_server_url: String,
  username: String,
  password: String,
) -> USTBLResult<Vec<Player>> {
  let _ = check_authlib_jar(&app).await; // ignore the error when logging in

  let (mut new_players, is_token_binded) =
    authlib_injector::password::login(&app, auth_server_url, username, password).await?;

  if new_players.is_empty() {
    return Err(AccountError::NotFound.into());
  }

  {
    let account_binding = app.state::<Mutex<AccountInfo>>();
    let account_state = account_binding.lock()?;
    new_players.retain_mut(|new_player| {
      account_state
        .players
        .iter()
        .all(|player| new_player.id != player.id)
    });
  }

  if new_players.is_empty() {
    Err(AccountError::Duplicate.into())
  } else if new_players.len() == 1 {
    // if only one player will be added, save it and return **an empty vector** to inform the frontend not to trigger selector.
    if !is_token_binded {
      // if the token is not binded, refresh it to bind the token.
      new_players[0] = authlib_injector::password::refresh(&app, &new_players[0], true).await?;
    }
    {
      let account_binding = app.state::<Mutex<AccountInfo>>();
      let mut account_state = account_binding.lock()?;
      let config_binding = app.state::<Mutex<LauncherConfig>>();
      let mut config_state = config_binding.lock()?;

      config_state.partial_update(
        &app,
        "states.shared.selected_player_id",
        &serde_json::to_string(&new_players[0].id).unwrap_or_default(),
      )?;
      account_state.players.push(new_players[0].clone());

      account_state.save()?;
      config_state.save()?;
    }

    Ok(vec![])
  } else {
    // if more than one player will be added, return the players to inform the frontend to trigger selector.
    let players = new_players
      .iter()
      .map(|player| Player::from(player.clone()))
      .collect::<Vec<Player>>();

    Ok(players)
  }
}

#[tauri::command]
pub async fn relogin_player_3rdparty_password(
  app: AppHandle,
  player_id: String,
  password: String,
) -> USTBLResult<()> {
  let account_binding = app.state::<Mutex<AccountInfo>>();

  let cloned_account_state = account_binding.lock()?.clone();

  let old_player = cloned_account_state
    .players
    .iter()
    .find(|player| player.id == player_id)
    .ok_or(AccountError::NotFound)?;

  if old_player.player_type != PlayerType::ThirdParty {
    return Err(AccountError::Invalid.into());
  }

  let (player_list, is_token_binded) = authlib_injector::password::login(
    &app,
    old_player.auth_server_url.clone().unwrap_or_default(),
    old_player.auth_account.clone().unwrap_or_default(),
    password,
  )
  .await?;

  let mut new_player = player_list
    .into_iter()
    .find(|player| player.uuid == old_player.uuid)
    .ok_or(AccountError::NotFound)?;

  if !is_token_binded {
    new_player = authlib_injector::password::refresh(&app, &new_player, true).await?;
  }

  {
    let mut account_state = account_binding.lock()?;

    if let Some(player) = account_state
      .players
      .iter_mut()
      .find(|player| player.id == player_id)
    {
      *player = new_player;
      account_state.save()?;
    }
  }

  misc::check_full_login_availability(&app).await
}

#[tauri::command]
pub async fn add_player_from_selection(app: AppHandle, player: Player) -> USTBLResult<()> {
  let player_info: PlayerInfo = player.into();
  let refreshed_player = authlib_injector::password::refresh(&app, &player_info, true).await?;

  {
    let account_binding = app.state::<Mutex<AccountInfo>>();
    let mut account_state = account_binding.lock()?;

    let config_binding = app.state::<Mutex<LauncherConfig>>();
    let mut config_state = config_binding.lock()?;

    if account_state
      .players
      .iter()
      .any(|x| x.id == refreshed_player.id)
    {
      return Err(AccountError::Duplicate.into());
    }

    config_state.partial_update(
      &app,
      "states.shared.selected_player_id",
      &serde_json::to_string(&refreshed_player.id).unwrap_or_default(),
    )?;
    account_state.players.push(refreshed_player);

    account_state.save()?;
    config_state.save()?;
  }

  misc::check_full_login_availability(&app).await
}

#[tauri::command]
pub fn update_player_skin_offline_preset(
  app: AppHandle,
  player_id: String,
  preset_role: PresetRole,
) -> USTBLResult<()> {
  let account_binding = app.state::<Mutex<AccountInfo>>();
  let mut account_state = account_binding.lock()?;

  let current_player = account_state
    .players
    .iter()
    .find(|player| player.id == player_id)
    .cloned()
    .ok_or(AccountError::NotFound)?;
  if current_player.player_type != PlayerType::Offline {
    return Err(AccountError::Invalid.into());
  }
  skin_backup::backup_current_skin(&current_player, &[])?;

  let player = account_state
    .get_player_by_id_mut(player_id.clone())
    .ok_or(AccountError::NotFound)?;

  player.textures = offline::load_preset_skin(&app, preset_role)?;
  account_state.save()?;
  Ok(())
}

#[tauri::command]
pub fn update_player_skin_offline_local(
  app: AppHandle,
  player_id: String,
  image_path: String,
  texture_type: TextureType,
  skin_model: SkinModel,
) -> USTBLResult<()> {
  let image_path = if image_path == "dummy" {
    // this is an Easter Egg :)
    get_app_resource_filepath(&app, "assets/skins/dummy.png")
      .map_err(|_| AccountError::TextureError)?
  } else {
    Path::new(&image_path).to_path_buf()
  };
  let texture_img =
    crate::utils::image::load_image_from_dir(&image_path).ok_or(AccountError::TextureError)?;

  let account_binding = app.state::<Mutex<AccountInfo>>();
  let mut account_state = account_binding.lock()?;

  let current_player = account_state
    .players
    .iter()
    .find(|player| player.id == player_id)
    .cloned()
    .ok_or(AccountError::NotFound)?;
  if current_player.player_type != PlayerType::Offline {
    return Err(AccountError::Invalid.into());
  }
  if texture_type == TextureType::Skin {
    skin_backup::backup_current_skin(&current_player, &[])?;
  }

  let player = account_state
    .get_player_by_id_mut(player_id.clone())
    .ok_or(AccountError::NotFound)?;

  // remove existing texture of the same type
  player
    .textures
    .retain(|texture| texture.texture_type != texture_type);

  // add the new texture
  player.textures.push(crate::account::models::Texture {
    texture_type: texture_type.clone(),
    image: texture_img.into(),
    model: skin_model.clone(),
    preset: None,
    source_hash: None,
  });

  account_state.save()?;
  Ok(())
}

fn is_vustb_player(player: &PlayerInfo) -> bool {
  player.player_type == PlayerType::ThirdParty
    && player
      .auth_server_url
      .as_deref()
      .and_then(|url| Url::parse(url).ok())
      .is_some_and(|url| {
        url.scheme() == "https"
          && url.host_str() == Some("www.ustb.world")
          && url.port().is_none()
          && url.path().trim_end_matches('/') == "/skinapi"
          && url.query().is_none()
          && url.fragment().is_none()
      })
}

/// Called only after cloud deletion succeeds (or for local-only removals).
fn remove_local_player(state: &mut AccountInfo, player_id: &str) -> USTBLResult<()> {
  let index = state
    .players
    .iter()
    .position(|player| player.id == player_id)
    .ok_or(AccountError::NotFound)?;
  let removed = state.players.remove(index);
  let replacement_id = state
    .players
    .iter()
    .find(|player| is_vustb_player(player))
    .map(|player| player.id.clone())
    .unwrap_or_default();
  if let Some(account) = state.vustb_account.as_mut() {
    if is_vustb_player(&removed) {
      account
        .profiles
        .retain(|profile| uuid::Uuid::parse_str(&profile.id).ok() != Some(removed.uuid));
    }
    if account.player_id == player_id {
      if state.vustb_session.is_some() {
        account.player_id = replacement_id;
      } else {
        state.vustb_account = None;
      }
    }
  }
  Ok(())
}

#[cfg(test)]
mod deletion_tests {
  #[test]
  fn friend_stream_backoff_is_bounded() {
    let mut delay = 2;
    let mut sequence = vec![delay];
    for _ in 0..7 {
      delay = super::next_stream_delay(delay);
      sequence.push(delay);
    }
    assert_eq!(sequence, vec![2, 4, 8, 16, 32, 60, 60, 60]);
  }

  use super::*;

  fn state() -> AccountInfo {
    serde_json::from_value(serde_json::json!({
      "players": [{
        "id": "cloud", "name": "Cloud", "uuid": "00000000-0000-0000-0000-000000000001",
        "playerType": "3rdparty", "authServerUrl": USTB_AUTH_SERVER_URL, "textures": []
      }, {
        "id": "local", "name": "Local", "uuid": "00000000-0000-0000-0000-000000000001",
        "playerType": "offline", "textures": []
      }],
      "authServers": [],
      "vustbAccount": {
        "subject": "42", "username": "Owner", "avatarUrl": "", "userGroup": "user",
        "playerId": "cloud", "profiles": [{"id": "00000000000000000000000000000001", "name": "Cloud"}]
      },
      "vustbSession": {"accessToken": "test-session"},
      "isOauthProcessing": false
    }))
    .unwrap()
  }

  #[test]
  fn last_cloud_profile_removal_preserves_account_and_independent_session() {
    let mut state = state();
    remove_local_player(&mut state, "cloud").unwrap();
    assert_eq!(state.players.len(), 1);
    let account = state.vustb_account.unwrap();
    assert!(account.profiles.is_empty());
    assert!(account.player_id.is_empty());
    assert_eq!(state.vustb_session.unwrap().access_token, "test-session");
  }

  #[test]
  fn local_removal_does_not_modify_cloud_profile_with_same_uuid() {
    let mut state = state();
    remove_local_player(&mut state, "local").unwrap();
    let account = state.vustb_account.unwrap();
    assert_eq!(account.profiles.len(), 1);
    assert_eq!(account.player_id, "cloud");
  }

  #[test]
  fn missing_player_leaves_state_unchanged() {
    let mut state = state();
    let before = serde_json::to_value(&state).unwrap();
    assert!(remove_local_player(&mut state, "missing").is_err());
    assert_eq!(serde_json::to_value(&state).unwrap(), before);
  }

  #[test]
  fn linked_player_moves_to_another_cloud_profile() {
    let mut state = state();
    let mut another = state.players[0].clone();
    another.id = "another".into();
    another.uuid = uuid::Uuid::from_u128(2);
    state.players.push(another);
    remove_local_player(&mut state, "cloud").unwrap();
    assert_eq!(state.vustb_account.unwrap().player_id, "another");
  }

  #[test]
  fn only_builtin_third_party_profiles_use_cloud_deletion() {
    let mut player = state().players.remove(0);
    assert!(is_vustb_player(&player));
    player.auth_server_url = Some(USTB_AUTH_SERVER_URL.trim_end_matches('/').into());
    assert!(is_vustb_player(&player));
    player.auth_server_url = Some("https://WWW.USTB.WORLD:443/skinapi/".into());
    assert!(is_vustb_player(&player));
    player.auth_server_url = Some("https://www.ustb.world:8443/skinapi/".into());
    assert!(!is_vustb_player(&player));
    player.auth_server_url = Some(USTB_AUTH_SERVER_URL.into());
    player.player_type = PlayerType::Microsoft;
    assert!(!is_vustb_player(&player));
    player.player_type = PlayerType::ThirdParty;
    player.auth_server_url = Some("https://other.example/skinapi/".into());
    assert!(!is_vustb_player(&player));
  }
}

#[cfg(test)]
mod relogin_tests {
  use super::*;

  fn state() -> AccountInfo {
    serde_json::from_value(serde_json::json!({
      "players": [{
        "id": "cloud", "name": "Cloud", "uuid": "00000000-0000-0000-0000-000000000001",
        "playerType": "3rdparty", "authServerUrl": USTB_AUTH_SERVER_URL,
        "accessToken": "old-access", "refreshToken": "old-refresh", "textures": []
      }],
      "authServers": [],
      "vustbSession": {"accessToken": "old-access", "refreshToken": "old-refresh"},
      "isOauthProcessing": false
    }))
    .unwrap()
  }

  #[test]
  fn vustb_relogin_replaces_the_session_and_every_role_token() {
    let mut state = state();
    let mut other = state.players[0].clone();
    other.id = "other".into();
    state.players.push(other);
    let mut player = state.players[0].clone();
    player.access_token = Some("new-access".into());
    player.refresh_token = Some("new-refresh".into());

    replace_relogged_player(&mut state, "cloud", player, true).unwrap();

    let session = state.vustb_session.unwrap();
    assert_eq!(session.access_token, "new-access");
    assert_eq!(session.refresh_token.as_deref(), Some("new-refresh"));
    for player in &state.players {
      assert_eq!(player.access_token.as_deref(), Some("new-access"));
      assert_eq!(player.refresh_token.as_deref(), Some("new-refresh"));
    }
  }

  #[test]
  fn vustb_relogin_rejects_mismatched_player_and_does_not_revive_logged_out_session() {
    let mut state = state();
    let mut mismatched = state.players[0].clone();
    mismatched.id = "someone-else".into();
    mismatched.access_token = Some("new-access".into());
    assert!(replace_relogged_player(&mut state, "cloud", mismatched, true).is_err());

    // Simulate user logging out of vUSTB while relogin OAuth was in flight.
    state.vustb_session = None;
    let mut player = state.players[0].clone();
    player.access_token = Some("new-access".into());
    replace_relogged_player(&mut state, "cloud", player, true).unwrap();
    assert!(state.vustb_session.is_none());
    assert_eq!(state.players[0].access_token.as_deref(), Some("new-access"));
  }

  #[test]
  fn unrelated_relogin_does_not_touch_the_vustb_session() {
    let mut state = state();
    let mut player = state.players[0].clone();
    player.auth_server_url = Some("https://other.example/skinapi/".into());
    player.access_token = Some("other-access".into());

    replace_relogged_player(&mut state, "cloud", player, true).unwrap();

    assert_eq!(
      state.players[0].access_token.as_deref(),
      Some("other-access")
    );
    assert_eq!(state.vustb_session.unwrap().access_token, "old-access");
  }
}

#[tauri::command]
pub async fn delete_player(app: AppHandle, player_id: String) -> USTBLResult<()> {
  let player = {
    let binding = app.state::<Mutex<AccountInfo>>();
    let state = binding.lock()?;
    state
      .players
      .iter()
      .find(|player| player.id == player_id)
      .cloned()
      .ok_or(AccountError::NotFound)?
  };
  if is_vustb_player(&player) {
    // Preserve legacy player-bound tokens before removing even the last profile.
    let tokens = vustb::stored_tokens(&app)?;
    vustb::store_tokens(&app, &tokens)?;
    let result: serde_json::Value = vustb::delete_authenticated(
      &app,
      &format!("/api/launcher/profiles/{}", player.uuid.simple()),
    )
    .await?;
    if result.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
      return Err(AccountError::ParseError.into());
    }
  }

  {
    let account_binding = app.state::<Mutex<AccountInfo>>();
    let mut account_state = account_binding.lock()?;

    let config_binding = app.state::<Mutex<LauncherConfig>>();
    let mut config_state = config_binding.lock()?;

    remove_local_player(&mut account_state, &player_id)?;

    if config_state.states.shared.selected_player_id == player_id {
      config_state.partial_update(
        &app,
        "states.shared.selected_player_id",
        &serde_json::to_string(
          &account_state
            .players
            .first()
            .map_or("".to_string(), |player| player.id.clone()),
        )
        .unwrap_or_default(),
      )?;
      config_state.save()?;
    }

    account_state.save()?;
  }

  misc::check_full_login_availability(&app).await
}

#[tauri::command]
pub async fn refresh_player(app: AppHandle, player_id: String) -> USTBLResult<()> {
  let account_binding = app.state::<Mutex<AccountInfo>>();

  let cloned_account_state = account_binding.lock()?.clone();

  let player = cloned_account_state
    .players
    .iter()
    .find(|player| player.id == player_id)
    .ok_or(AccountError::NotFound)?;

  if is_vustb_player(player) {
    vustb::refresh_session_after(&app, player.access_token.as_deref()).await?;
    return Ok(());
  }

  let refreshed_player = match player.player_type {
    PlayerType::ThirdParty => {
      let auth_server = AuthServer::from(get_auth_server_info_by_url(
        &app,
        player.auth_server_url.clone().unwrap_or_default(),
      )?);

      authlib_injector::common::refresh(&app, player, &auth_server).await?
    }

    PlayerType::Microsoft => microsoft::oauth::refresh(&app, player).await?,

    PlayerType::Offline => {
      return Err(AccountError::Invalid.into());
    }
  };

  let mut account_state = account_binding.lock()?;

  if let Some(player) = account_state
    .players
    .iter_mut()
    .find(|player| player.id == player_id)
  {
    *player = refreshed_player;
    account_state.save()?;
  }

  Ok(())
}

#[tauri::command]
pub fn retrieve_auth_server_list(app: AppHandle) -> USTBLResult<Vec<AuthServer>> {
  let binding = app.state::<Mutex<AccountInfo>>();
  let state = binding.lock()?;
  let auth_servers = state
    .auth_servers
    .iter()
    .map(|server| AuthServer::from(server.clone()))
    .collect();
  Ok(auth_servers)
}

#[tauri::command]
pub async fn fetch_auth_server(app: AppHandle, url: String) -> USTBLResult<AuthServer> {
  // check the url integrity following the standard
  // https://github.com/yushijinhun/authlib-injector/wiki/%E5%90%AF%E5%8A%A8%E5%99%A8%E6%8A%80%E6%9C%AF%E8%A7%84%E8%8C%83#%E5%9C%A8%E5%90%AF%E5%8A%A8%E5%99%A8%E4%B8%AD%E8%BE%93%E5%85%A5%E5%9C%B0%E5%9D%80
  let parsed_url = Url::parse(&url)
    .or(Url::parse(&format!("https://{}", url)))
    .map_err(|_| AccountError::Invalid)?;

  let auth_url = fetch_auth_url(&app, parsed_url).await?;

  if get_auth_server_info_by_url(&app, auth_url.clone()).is_ok() {
    return Err(AccountError::Duplicate.into());
  }

  Ok(AuthServer::from(
    fetch_auth_server_info(&app, auth_url).await?,
  ))
}

#[tauri::command]
pub async fn add_auth_server(app: AppHandle, auth_url: String) -> USTBLResult<()> {
  if get_auth_server_info_by_url(&app, auth_url.clone()).is_ok() {
    return Err(AccountError::Duplicate.into());
  }

  let server = fetch_auth_server_info(&app, auth_url).await?;

  let binding = app.state::<Mutex<AccountInfo>>();
  let mut state = binding.lock()?;
  state.auth_servers.push(server);
  state.save()?;
  Ok(())
}

#[tauri::command]
pub fn delete_auth_server(app: AppHandle, url: String) -> USTBLResult<()> {
  // prevent deletion of preset auth servers
  if PRESET_AUTH_SERVERS
    .iter()
    .any(|s| normalize_url(s) == normalize_url(&url))
  {
    return Err(AccountError::Invalid.into());
  }

  let account_binding = app.state::<Mutex<AccountInfo>>();
  let mut account_state = account_binding.lock()?;

  let config_binding = app.state::<Mutex<LauncherConfig>>();
  let mut config_state = config_binding.lock()?;

  let initial_len = account_state.auth_servers.len();

  // try to remove the server from the storage
  account_state
    .auth_servers
    .retain(|server| server.auth_url != url);
  if account_state.auth_servers.len() == initial_len {
    return Err(AccountError::NotFound.into());
  }

  // remove all players using this server & check if the selected player needs reset
  let mut need_reset = false;
  let selected_id = config_state.states.shared.selected_player_id.clone();

  account_state.players.retain(|player| {
    let should_remove = player.auth_server_url == Some(url.clone());
    if should_remove && player.id == selected_id {
      need_reset = true;
    }
    !should_remove
  });

  if need_reset {
    config_state.partial_update(
      &app,
      "states.shared.selected_player_id",
      &serde_json::to_string(
        &(if let Some(first_player) = account_state.players.first() {
          first_player.id.clone()
        } else {
          "".to_string()
        }),
      )
      .unwrap_or_default(),
    )?;
  }

  account_state.save()?;
  config_state.save()?;
  Ok(())
}
