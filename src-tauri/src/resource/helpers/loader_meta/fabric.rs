use crate::error::USTBLResult;
use crate::mod_loader::ModLoaderType;
use crate::resource::helpers::misc::get_download_api;
use crate::resource::models::{ModLoaderResourceInfo, ResourceError, ResourceType, SourceType};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Manager};
use tauri_plugin_http::reqwest;

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct FabricMetaItem {
  pub loader: FabricLoaderInfo,
  pub intermediary: Value,
  pub launcher_meta: Value,
}

#[derive(Serialize, Deserialize, Default)]
struct FabricLoaderInfo {
  pub separator: String,
  pub build: i64,
  pub maven: String,
  pub version: String,
  pub stable: bool,
}

pub async fn get_fabric_meta_by_game_version(
  app: &AppHandle,
  source: SourceType,
  game_version: &str,
) -> USTBLResult<Vec<ModLoaderResourceInfo>> {
  let client = app.state::<reqwest::Client>();
  let url = get_download_api(source, ResourceType::FabricMeta)?
    .join("v2/versions/loader/")?
    .join(game_version)?;
  let manifest = client
    .get(url)
    .send()
    .await
    .and_then(|r| r.error_for_status())
    .map_err(|_| ResourceError::NetworkError)?
    .json::<Vec<FabricMetaItem>>()
    .await
    .map_err(|_| ResourceError::ParseError)?;
  Ok(
    manifest
      .into_iter()
      .map(|info| ModLoaderResourceInfo {
        loader_type: ModLoaderType::Fabric,
        version: info.loader.version,
        description: String::new(),
        stable: info.loader.stable,
        branch: None,
      })
      .collect(),
  )
}
