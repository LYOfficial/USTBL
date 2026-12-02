//! Worlds and the server list of an instance.

use super::*;

#[tauri::command]
pub async fn retrieve_world_list(
  app: AppHandle,
  instance_id: String,
) -> USTBLResult<Vec<WorldInfo>> {
  let game_version = {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    let state = binding.lock()?;
    let instance = state
      .get(&instance_id)
      .ok_or(InstanceError::InstanceNotFoundByID)?;
    instance.version.clone()
  };

  // difficulty setting was introduced in game version 14w02a
  let has_difficulty_support = compare_game_versions(&app, &game_version, "14w02a", false)
    .await
    .is_ge();

  let mut world_list: Vec<WorldInfo> = Vec::new();

  let worlds_dir =
    match get_instance_subdir_path_by_id(&app, &instance_id, &InstanceSubdirType::Saves) {
      Some(path) => path,
      None => return Ok(Vec::new()),
    };
  if let Ok(world_paths) = get_subdirectories(worlds_dir) {
    for path in world_paths {
      if let Ok(info) = load_world_info_from_dir(&path, has_difficulty_support).await {
        world_list.push(info);
      }
    }
  }

  Ok(world_list)
}

#[tauri::command]
pub async fn retrieve_game_server_list(
  app: AppHandle,
  instance_id: String,
  query_online: bool,
) -> USTBLResult<Vec<GameServerInfo>> {
  // query_online is false, return local data from nbt (servers.dat)
  let nbt_path = match get_servers_nbt_path_by_instance_id(&app, &instance_id) {
    Some(path) => path,
    None => return Ok(Vec::new()),
  };
  let mut game_servers = match load_servers_info_from_nbt(&nbt_path).await {
    Ok(servers) => servers,
    Err(_) => return Err(InstanceError::ServerNbtReadError.into()),
  };

  // skip hidden servers
  game_servers.retain(|server| !server.hidden);

  // query_online is true, amend query and return player count and online status
  if query_online {
    game_servers = query_servers_online(game_servers).await?;
  }

  Ok(game_servers)
}

#[tauri::command]
pub async fn delete_game_server(
  app: AppHandle,
  instance_id: String,
  server_addr: String,
) -> USTBLResult<()> {
  let nbt_path = match get_servers_nbt_path_by_instance_id(&app, &instance_id) {
    Some(path) => path,
    None => return Err(InstanceError::InstanceNotFoundByID.into()),
  };
  let mut existing_servers = load_servers_info_from_nbt(&nbt_path).await?;

  existing_servers.retain(|server| server.ip != server_addr);
  save_servers_to_nbt(&nbt_path, &existing_servers)
    .await
    .map_err(|_| InstanceError::FileOperationError)?;

  Ok(())
}

#[tauri::command]
pub async fn add_game_server(
  app: AppHandle,
  instance_id: String,
  server_addr: String,
  server_name: String,
) -> USTBLResult<()> {
  let nbt_path = match get_servers_nbt_path_by_instance_id(&app, &instance_id) {
    Some(path) => path,
    None => return Err(InstanceError::InstanceNotFoundByID.into()),
  };
  let mut existing_servers = load_servers_info_from_nbt(&nbt_path).await?;

  if existing_servers
    .iter()
    .any(|server| server.ip == server_addr)
  {
    return Err(InstanceError::DuplicateServer.into());
  }

  existing_servers.push(GameServerInfo {
    ip: server_addr,
    name: server_name,
    ..Default::default()
  });
  save_servers_to_nbt(&nbt_path, &existing_servers)
    .await
    .map_err(|_| InstanceError::FileOperationError)?;

  Ok(())
}

#[tauri::command]
pub async fn retrieve_world_details(
  app: AppHandle,
  instance_id: String,
  world_name: String,
) -> USTBLResult<LevelData> {
  let worlds_dir =
    match get_instance_subdir_path_by_id(&app, &instance_id, &InstanceSubdirType::Saves) {
      Some(path) => path,
      None => return Err(InstanceError::WorldNotExistError.into()),
    };
  let level_path = worlds_dir.join(world_name).join("level.dat");
  if tokio::fs::metadata(&level_path).await.is_err() {
    return Err(InstanceError::LevelNotExistError.into());
  }
  if let Ok(level_data) = load_level_data_from_nbt(&level_path).await {
    Ok(level_data)
  } else {
    Err(InstanceError::LevelParseError.into())
  }
}
