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

static FRIEND_STREAM_RUNNING: AtomicBool = AtomicBool::new(false);

fn next_stream_delay(seconds: u64) -> u64 {
  seconds.saturating_mul(2).min(60)
}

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

/// 完成像素北科设备流登录，同时保存其网站账户资料和可用于启动游戏的角色。
#[tauri::command]
pub async fn login_vustb_account(
  app: AppHandle,
  auth_info: DeviceAuthResponseInfo,
) -> USTBLResult<VustbAccount> {
  let refresh_guard = vustb::SESSION_REFRESH_LOCK.lock().await;
  let _ = check_authlib_jar(&app).await;
  let auth_server = AuthServer::from(get_auth_server_info_by_url(
    &app,
    USTB_AUTH_SERVER_URL.to_string(),
  )?);
  let login = authlib_injector::oauth::login_all(
    &app,
    USTB_AUTH_SERVER_URL.to_string(),
    auth_server.features.openid_configuration_url,
    auth_server.client_id,
    auth_info,
    auth_server.redirect_uri,
    auth_server.client_secret,
  )
  .await?;

  let account = vustb::fetch_account(
    &app,
    &login.tokens.access_token,
    login.selected_player_id.clone(),
  )
  .await?;

  {
    let account_binding = app.state::<Mutex<AccountInfo>>();
    let mut account_state = account_binding.lock()?;
    account_state.players.retain(|player| {
      player
        .auth_server_url
        .as_deref()
        .is_none_or(|url| normalize_url(url) != normalize_url(USTB_AUTH_SERVER_URL))
    });
    account_state.players.extend(login.players);
    account_state.vustb_account = Some(account.clone());
    account_state.vustb_session = Some(VustbSession {
      access_token: login.tokens.access_token,
      refresh_token: login.tokens.refresh_token,
    });
    account_state.save()?;

    if !login.selected_player_id.is_empty() {
      let config_binding = app.state::<Mutex<LauncherConfig>>();
      let mut config_state = config_binding.lock()?;
      config_state.partial_update(
        &app,
        "states.shared.selected_player_id",
        &serde_json::to_string(&login.selected_player_id).unwrap_or_default(),
      )?;
      config_state.save()?;
    }
  }

  drop(refresh_guard);
  start_vustb_friend_message_stream(app.clone()).await?;
  misc::check_full_login_availability(&app).await?;
  let sync_app = app.clone();
  tauri::async_runtime::spawn(async move {
    let _ = crate::launch::helpers::playtime_sync::flush_playtime_queue(&sync_app).await;
    let _ = vustb::post_authenticated::<_, serde_json::Value>(
      &sync_app,
      "/api/launcher/playtime/claim",
      &serde_json::json!({}),
    )
    .await;
    let _ = vustb_presence::sync(&sync_app).await;
  });
  Ok(account)
}

#[tauri::command]
pub fn retrieve_vustb_account(app: AppHandle) -> USTBLResult<Option<VustbAccount>> {
  let binding = app.state::<Mutex<AccountInfo>>();
  let account = binding.lock()?.vustb_account.clone();
  Ok(account)
}

#[tauri::command]
pub async fn refresh_vustb_account(app: AppHandle) -> USTBLResult<VustbAccount> {
  let (player_id, subject) = {
    let binding = app.state::<Mutex<AccountInfo>>();
    let state = binding.lock()?;
    let account = state.vustb_account.as_ref().ok_or(AccountError::NotFound)?;
    (account.player_id.clone(), account.subject.clone())
  };
  let account = vustb::fetch_current_account(&app, player_id).await?;
  let binding = app.state::<Mutex<AccountInfo>>();
  let mut state = binding.lock()?;
  if state
    .vustb_account
    .as_ref()
    .is_none_or(|value| value.subject != subject)
    || account.subject != subject
  {
    return Err(AccountError::Expired.into());
  }
  state.vustb_account = Some(account.clone());
  state.save()?;
  Ok(account)
}

#[tauri::command]
pub async fn sync_vustb_account(app: AppHandle) -> USTBLResult<VustbAccount> {
  let player_id = {
    let binding = app.state::<Mutex<AccountInfo>>();
    let account_state = binding.lock()?;
    let vustb_account = account_state
      .vustb_account
      .as_ref()
      .ok_or(AccountError::NotFound)?;
    vustb_account.player_id.clone()
  };
  let login = vustb::load_all_profiles(&app).await?;
  let refreshed = vustb::fetch_current_account(
    &app,
    if login.selected_player_id.is_empty() {
      player_id
    } else {
      login.selected_player_id.clone()
    },
  )
  .await?;
  let binding = app.state::<Mutex<AccountInfo>>();
  let mut account_state = binding.lock()?;
  account_state.players.retain(|player| {
    player
      .auth_server_url
      .as_deref()
      .is_none_or(|url| normalize_url(url) != normalize_url(USTB_AUTH_SERVER_URL))
  });
  account_state.players.extend(login.players);
  account_state.vustb_account = Some(refreshed.clone());
  vustb::synchronize_profile_tokens(&mut account_state)?;
  account_state.save()?;

  if !login.selected_player_id.is_empty() {
    let config_binding = app.state::<Mutex<LauncherConfig>>();
    let mut config_state = config_binding.lock()?;
    config_state.partial_update(
      &app,
      "states.shared.selected_player_id",
      &serde_json::to_string(&login.selected_player_id).unwrap_or_default(),
    )?;
    config_state.save()?;
  }
  let sync_app = app.clone();
  tauri::async_runtime::spawn(async move {
    let _ = crate::launch::helpers::playtime_sync::flush_playtime_queue(&sync_app).await;
    let _ = vustb::post_authenticated::<_, serde_json::Value>(
      &sync_app,
      "/api/launcher/playtime/claim",
      &serde_json::json!({}),
    )
    .await;
  });
  Ok(refreshed)
}

#[tauri::command]
pub async fn checkin_vustb_account(app: AppHandle) -> USTBLResult<VustbCheckinResult> {
  let player_id = {
    let binding = app.state::<Mutex<AccountInfo>>();
    let state = binding.lock()?;
    state
      .vustb_account
      .as_ref()
      .ok_or(AccountError::NotFound)?
      .player_id
      .clone()
  };
  let result = vustb::checkin(&app, player_id).await?;
  let binding = app.state::<Mutex<AccountInfo>>();
  let mut state = binding.lock()?;
  state.vustb_account = Some(result.account.clone());
  state.save()?;
  Ok(result)
}

#[tauri::command]
pub async fn retrieve_vustb_friends(app: AppHandle) -> USTBLResult<Vec<VustbFriend>> {
  vustb::fetch_friends(&app).await
}

#[tauri::command]
pub async fn retrieve_vustb_announcements(
  app: AppHandle,
) -> USTBLResult<Vec<vustb::VustbAnnouncement>> {
  vustb::fetch_launcher_announcements(&app).await
}

#[tauri::command]
pub async fn retrieve_vustb_server_messages(
  app: AppHandle,
) -> USTBLResult<Vec<VustbServerMessageGroup>> {
  vustb::fetch_server_messages(&app).await
}

#[tauri::command]
pub async fn send_vustb_server_message(
  app: AppHandle,
  server_id: u64,
  sender_mc_id: String,
  content: String,
) -> USTBLResult<VustbServerMessage> {
  vustb::send_server_message(&app, server_id, &sender_mc_id, &content).await
}

#[tauri::command]
pub async fn send_vustb_friend_message(
  app: AppHandle,
  friend_id: u64,
  content: String,
) -> USTBLResult<serde_json::Value> {
  vustb::send_friend_message(&app, friend_id, &content).await
}

#[tauri::command]
pub async fn start_vustb_friend_message_stream(app: AppHandle) -> USTBLResult<()> {
  if FRIEND_STREAM_RUNNING.swap(true, Ordering::SeqCst) {
    return Ok(());
  }
  tauri::async_runtime::spawn(async move {
    let mut retry_delay = 2;
    while FRIEND_STREAM_RUNNING.load(Ordering::SeqCst) {
      match vustb::open_friend_event_stream(&app).await {
        Ok(mut response) if response.status().is_success() => {
          retry_delay = 2;
          let mut buffer = String::new();
          loop {
            match response.chunk().await {
              Ok(Some(chunk)) => {
                buffer.push_str(&String::from_utf8_lossy(&chunk));
                while let Some(end) = buffer.find("\n\n") {
                  let event = buffer[..end].to_string();
                  buffer.drain(..end + 2);
                  let data = event.lines().find_map(|line| line.strip_prefix("data: "));
                  let Some(data) = data else { continue };
                  let Ok(value) = serde_json::from_str::<serde_json::Value>(data) else {
                    continue;
                  };
                  if value.get("type").and_then(|item| item.as_str()) != Some("friend_message") {
                    continue;
                  }
                  if let Some(message) = value.get("message") {
                    let _ = app.emit("ustbl:friend-message", message.clone());
                  }
                }
              }
              Ok(None) | Err(_) => break,
            }
          }
        }
        Ok(response) => {
          log::trace!("vUSTB friend stream returned status {}", response.status());
        }
        Err(error) => {
          if vustb::is_expired(&error) {
            let _guard = vustb::SESSION_REFRESH_LOCK.lock().await;
            if vustb::stored_tokens(&app).is_ok() {
              continue;
            }
            FRIEND_STREAM_RUNNING.store(false, Ordering::SeqCst);
            return;
          }
          log::trace!("vUSTB friend stream unavailable: {error:?}");
        }
      }
      tokio::time::sleep(std::time::Duration::from_secs(retry_delay)).await;
      retry_delay = next_stream_delay(retry_delay);
    }
    FRIEND_STREAM_RUNNING.store(false, Ordering::SeqCst);
  });
  Ok(())
}

#[tauri::command]
pub async fn retrieve_vustb_skin_library(
  app: AppHandle,
  page: u32,
  limit: u32,
  texture_type: Option<String>,
) -> USTBLResult<VustbTexturePage> {
  vustb::fetch_skin_library(&app, page, limit, texture_type).await
}

#[tauri::command]
pub async fn retrieve_vustb_wardrobe(
  app: AppHandle,
  texture_type: Option<String>,
  local_only: Option<bool>,
) -> USTBLResult<Vec<VustbTexture>> {
  let include_local_skins = texture_type
    .as_deref()
    .is_none_or(|texture_type| texture_type.eq_ignore_ascii_case("skin"));
  let mut wardrobe = if local_only.unwrap_or(false) {
    Vec::new()
  } else {
    vustb::fetch_wardrobe(&app, texture_type).await?
  };
  if include_local_skins {
    let cloud_hashes = wardrobe
      .iter()
      .map(|texture| texture.hash.clone())
      .collect::<HashSet<_>>();
    let mut local_backups = skin_backup::list_local_skin_backups(&cloud_hashes)?;
    local_backups.append(&mut wardrobe);
    Ok(local_backups)
  } else {
    Ok(wardrobe)
  }
}

#[tauri::command]
pub async fn collect_vustb_texture(app: AppHandle, hash: String) -> USTBLResult<()> {
  vustb::collect_texture(&app, &hash).await
}

/// Creation and synchronization are separate: a failed sync must not disguise
/// successful creation (or encourage another points-consuming POST).
#[tauri::command]
pub async fn create_vustb_profile(
  app: AppHandle,
  name: String,
  skin_hash: Option<String>,
  cape_hash: Option<String>,
) -> USTBLResult<crate::account::models::VustbProfile> {
  vustb::post_authenticated(
    &app,
    "/api/launcher/profiles",
    &serde_json::json!({
      "name": name, "skin_hash": skin_hash, "cape_hash": cape_hash,
    }),
  )
  .await
}

#[tauri::command]
pub async fn apply_vustb_outfit(
  app: AppHandle,
  player_id: String,
  textures: Vec<VustbTexture>,
  clear_skin: bool,
  clear_cape: bool,
) -> USTBLResult<()> {
  let player = {
    let binding = app.state::<Mutex<AccountInfo>>();
    let state = binding.lock()?;
    state
      .players
      .iter()
      .find(|p| p.id == player_id)
      .cloned()
      .ok_or(AccountError::NotFound)?
  };
  if player.player_type != PlayerType::ThirdParty
    || !player
      .auth_server_url
      .as_deref()
      .is_some_and(|url| normalize_url(url) == normalize_url(USTB_AUTH_SERVER_URL))
  {
    return Err(AccountError::Invalid.into());
  }
  let mut body = serde_json::Map::new();
  let mut replacements = Vec::new();
  if clear_skin {
    body.insert("skin_hash".into(), serde_json::Value::Null);
    replacements.extend(offline::load_preset_skin(&app, PresetRole::Steve)?);
  }
  if clear_cape {
    body.insert("cape_hash".into(), serde_json::Value::Null);
  }
  // Fetch before modifying the cloud profile so a download error leaves the
  // existing outfit untouched. Save both local textures in one state update.
  for texture in textures {
    if texture.local_backup || texture.local_backup_id.is_some() {
      return Err(AccountError::Invalid.into());
    }
    let texture_type = match texture.texture_type.as_str() {
      "skin" => TextureType::Skin,
      "cape" => TextureType::Cape,
      _ => return Err(AccountError::Invalid.into()),
    };
    let field = format!("{}_hash", texture.texture_type);
    if body.contains_key(&field) {
      return Err(AccountError::Invalid.into());
    }
    body.insert(field, serde_json::json!(texture.hash));
    replacements.push(Texture {
      texture_type,
      image: misc::fetch_image(&app, texture.url).await?,
      model: texture.model.parse().unwrap_or_default(),
      preset: None,
      source_hash: Some(texture.hash),
    });
  }
  let _: serde_json::Value = vustb::patch_authenticated(
    &app,
    &format!("/api/launcher/skins/profiles/{}", player.uuid.simple()),
    &body,
  )
  .await?;
  let binding = app.state::<Mutex<AccountInfo>>();
  let mut state = binding.lock()?;
  let player = state
    .get_player_by_id_mut(player_id)
    .ok_or(AccountError::NotFound)?;
  player
    .textures
    .retain(|texture| match texture.texture_type {
      TextureType::Skin => !body.contains_key("skin_hash"),
      TextureType::Cape => !body.contains_key("cape_hash"),
    });
  player.textures.extend(replacements);
  state.save()?;
  Ok(())
}

fn replace_player_texture(
  app: &AppHandle,
  player_id: &str,
  texture_type: TextureType,
  texture: Option<Texture>,
) -> USTBLResult<()> {
  let binding = app.state::<Mutex<AccountInfo>>();
  let mut state = binding.lock()?;
  let player = state
    .get_player_by_id_mut(player_id.to_string())
    .ok_or(AccountError::NotFound)?;
  player
    .textures
    .retain(|item| item.texture_type != texture_type);
  if let Some(texture) = texture {
    player.textures.push(texture);
  } else if texture_type == TextureType::Skin {
    player
      .textures
      .extend(offline::load_preset_skin(app, PresetRole::Steve)?);
  }
  state.save()?;
  Ok(())
}

#[tauri::command]
pub async fn apply_vustb_texture_to_player(
  app: AppHandle,
  player_id: String,
  texture: VustbTexture,
) -> USTBLResult<()> {
  let player = {
    let binding = app.state::<Mutex<AccountInfo>>();
    let player = binding
      .lock()?
      .players
      .iter()
      .find(|item| item.id == player_id)
      .cloned()
      .ok_or(AccountError::NotFound)?;
    player
  };
  let texture_type = if texture.texture_type.eq_ignore_ascii_case("cape") {
    TextureType::Cape
  } else {
    TextureType::Skin
  };
  let local_texture = texture
    .local_backup_id
    .as_deref()
    .map(skin_backup::load_local_skin_backup)
    .transpose()?;
  let model = local_texture
    .as_ref()
    .map(|texture| texture.model.clone())
    .unwrap_or_else(|| texture.model.parse().unwrap_or_default());

  if texture_type == TextureType::Skin
    && matches!(
      player.player_type,
      PlayerType::Offline | PlayerType::Microsoft
    )
  {
    let cloud_hashes = vustb::fetch_wardrobe(&app, Some("skin".to_string()))
      .await
      .map(|textures| {
        textures
          .into_iter()
          .map(|texture| texture.hash)
          .collect::<Vec<_>>()
      })
      .unwrap_or_default();
    skin_backup::backup_current_skin(&player, &cloud_hashes)?;
  }

  match player.player_type {
    PlayerType::Offline => {}
    PlayerType::ThirdParty
      if player
        .auth_server_url
        .as_deref()
        .is_some_and(|url| normalize_url(url) == normalize_url(USTB_AUTH_SERVER_URL)) =>
    {
      vustb::select_profile_texture(
        &app,
        &player.uuid.simple().to_string(),
        &texture.texture_type,
        Some(&texture.hash),
      )
      .await?;
    }
    PlayerType::Microsoft if texture_type == TextureType::Skin => {
      if let Some(local_backup_id) = texture.local_backup_id.as_deref() {
        microsoft::oauth::set_skin_from_bytes(
          &app,
          &player,
          skin_backup::local_skin_backup_bytes(local_backup_id)?,
          model.clone(),
        )
        .await?;
      } else {
        microsoft::oauth::set_skin_from_url(&app, &player, &texture.url, model.clone()).await?;
      }
    }
    _ => return Err(AccountError::Invalid.into()),
  }

  let image = match local_texture {
    Some(texture) => texture.image,
    None => misc::fetch_image(&app, texture.url).await?,
  };
  replace_player_texture(
    &app,
    &player_id,
    texture_type.clone(),
    Some(Texture {
      texture_type,
      image,
      model,
      preset: None,
      source_hash: (!texture.local_backup).then_some(texture.hash),
    }),
  )
}

#[tauri::command]
pub async fn clear_player_texture(
  app: AppHandle,
  player_id: String,
  texture_type: TextureType,
) -> USTBLResult<()> {
  let player = {
    let binding = app.state::<Mutex<AccountInfo>>();
    let player = binding
      .lock()?
      .players
      .iter()
      .find(|item| item.id == player_id)
      .cloned()
      .ok_or(AccountError::NotFound)?;
    player
  };
  if texture_type == TextureType::Skin
    && matches!(
      player.player_type,
      PlayerType::Offline | PlayerType::Microsoft
    )
  {
    let cloud_hashes = vustb::fetch_wardrobe(&app, Some("skin".to_string()))
      .await
      .map(|textures| {
        textures
          .into_iter()
          .map(|texture| texture.hash)
          .collect::<Vec<_>>()
      })
      .unwrap_or_default();
    skin_backup::backup_current_skin(&player, &cloud_hashes)?;
  }
  match player.player_type {
    PlayerType::Offline => {}
    PlayerType::ThirdParty
      if player
        .auth_server_url
        .as_deref()
        .is_some_and(|url| normalize_url(url) == normalize_url(USTB_AUTH_SERVER_URL)) =>
    {
      vustb::select_profile_texture(
        &app,
        &player.uuid.simple().to_string(),
        &texture_type.to_string().to_lowercase(),
        None,
      )
      .await?;
    }
    PlayerType::Microsoft if texture_type == TextureType::Skin => {
      microsoft::oauth::clear_skin(&app, &player).await?;
    }
    _ => return Err(AccountError::Invalid.into()),
  }
  replace_player_texture(&app, &player_id, texture_type, None)
}

#[tauri::command]
pub async fn logout_vustb_account(app: AppHandle) -> USTBLResult<()> {
  FRIEND_STREAM_RUNNING.store(false, Ordering::SeqCst);
  let _ = vustb_presence::clear(&app).await;
  {
    let binding = app.state::<Mutex<AccountInfo>>();
    let mut account_state = binding.lock()?;
    let removed_player_ids: Vec<String> = account_state
      .players
      .iter()
      .filter(|player| {
        player
          .auth_server_url
          .as_deref()
          .is_some_and(|url| normalize_url(url) == normalize_url(USTB_AUTH_SERVER_URL))
      })
      .map(|player| player.id.clone())
      .collect();
    account_state
      .players
      .retain(|player| !removed_player_ids.contains(&player.id));
    account_state.vustb_account = None;
    account_state.vustb_session = None;
    account_state.save()?;

    let config_binding = app.state::<Mutex<LauncherConfig>>();
    let mut config_state = config_binding.lock()?;
    if removed_player_ids.contains(&config_state.states.shared.selected_player_id) {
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
