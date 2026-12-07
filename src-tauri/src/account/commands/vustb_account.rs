//! Commands of the vUSTB account: login and session, friends and messages, the
//! wardrobe and skin library, and the textures applied from them.

use super::*;

pub(super) static FRIEND_STREAM_RUNNING: AtomicBool = AtomicBool::new(false);

pub(super) fn next_stream_delay(seconds: u64) -> u64 {
  seconds.saturating_mul(2).min(60)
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

pub(super) fn replace_player_texture(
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
