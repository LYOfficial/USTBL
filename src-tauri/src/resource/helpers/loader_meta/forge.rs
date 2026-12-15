use crate::error::USTBLResult;
use crate::mod_loader::ModLoaderType;
use crate::resource::helpers::misc::get_download_api;
use crate::resource::models::{ModLoaderResourceInfo, ResourceError, ResourceType, SourceType};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Manager};
use tauri_plugin_http::reqwest;

#[derive(Serialize, Deserialize, Default)]
struct ForgeMetaItem {
  pub branch: Option<Value>,
  pub build: i64,
  pub files: Vec<Value>,
  pub mcversion: String,
  pub modified: String,
  pub version: String,
}

async fn get_forge_meta_by_game_version_bmcl(
  app: &AppHandle,
  game_version: &str,
) -> USTBLResult<Vec<ModLoaderResourceInfo>> {
  let client = app.state::<reqwest::Client>();
  let url = get_download_api(SourceType::BMCLAPIMirror, ResourceType::ForgeMeta)?
    .join("minecraft/")?
    .join(game_version)?;
  match client.get(url).send().await {
    Ok(response) => {
      if response.status().is_success() {
        if let Ok(mut manifest) = response.json::<Vec<ForgeMetaItem>>().await {
          manifest.sort_by(|a, b| b.build.cmp(&a.build));
          Ok(
            manifest
              .into_iter()
              .map(|info| ModLoaderResourceInfo {
                loader_type: ModLoaderType::Forge,
                version: info.version,
                description: info.modified,
                stable: true,
                branch: info.branch.and_then(|v| v.as_str().map(String::from)),
              })
              .collect(),
          )
        } else {
          Err(ResourceError::ParseError.into())
        }
      } else {
        Err(ResourceError::NetworkError.into())
      }
    }
    Err(_) => Err(ResourceError::NetworkError.into()),
  }
}

async fn get_forge_meta_by_game_version_official(
  app: &AppHandle,
  game_version: &str,
) -> USTBLResult<Vec<ModLoaderResourceInfo>> {
  let url = get_download_api(SourceType::Official, ResourceType::ForgeMeta)?;
  let versions = app
    .state::<reqwest::Client>()
    .get(url)
    .send()
    .await
    .and_then(|r| r.error_for_status())
    .map_err(|_| ResourceError::NetworkError)?
    .json::<std::collections::HashMap<String, Vec<String>>>()
    .await
    .map_err(|_| ResourceError::ParseError)?;
  Ok(
    versions
      .get(game_version)
      .into_iter()
      .flatten()
      .rev()
      .filter_map(|id| official_entry(game_version, id))
      .collect(),
  )
}

fn official_entry(game: &str, id: &str) -> Option<ModLoaderResourceInfo> {
  let suffix = id.strip_prefix(game)?.strip_prefix('-')?;
  let (version, branch) = suffix
    .split_once('-')
    .map_or((suffix, None), |(v, b)| (v, Some(b.to_string())));
  if version.is_empty()
    || !suffix
      .bytes()
      .all(|b| b.is_ascii_alphanumeric() || b".-_+".contains(&b))
  {
    return None;
  }
  Some(ModLoaderResourceInfo {
    loader_type: ModLoaderType::Forge,
    version: version.to_string(),
    description: String::new(),
    stable: true,
    branch,
  })
}

pub async fn get_forge_meta_by_game_version(
  app: &AppHandle,
  source: SourceType,
  game_version: &str,
) -> USTBLResult<Vec<ModLoaderResourceInfo>> {
  match source {
    SourceType::BMCLAPIMirror => get_forge_meta_by_game_version_bmcl(app, game_version).await,
    SourceType::Official => get_forge_meta_by_game_version_official(app, game_version).await,
  }
}

#[test]
fn official_versions_preserve_the_installer_branch() {
  let entry = official_entry("1.7.10", "1.7.10-10.13.4.1614-1.7.10").unwrap();
  assert_eq!(entry.version, "10.13.4.1614");
  assert_eq!(entry.branch.as_deref(), Some("1.7.10"));
  assert!(official_entry("1.12", "1.12.2-14.23.5.2864").is_none());
}
