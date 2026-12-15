use crate::error::USTBLResult;
use crate::mod_loader::ModLoaderType;
use crate::resource::helpers::misc::{download_source_candidates, get_download_api};
use crate::resource::models::{ModLoaderResourceInfo, ResourceError, ResourceType, SourceType};
use crate::utils::web::fetch_json_with_fallbacks;
use semver::Version;
use serde::Deserialize;
use tauri::{AppHandle, Manager};
use tauri_plugin_http::reqwest;
use url::Url;

pub const GAME_VERSION: &str = "1.12.2";

// Match SJMCL #2149 for new installations. This is not a launch-time filter
// on installed instances or packs that already supply their own components.
pub fn supported_version(name: &str) -> bool {
  Version::parse(name).is_ok_and(|v| (v.major, v.minor) < (0, 7))
}

pub fn sources(priority: &[SourceType], relative: &str) -> USTBLResult<Vec<Url>> {
  let root = get_download_api(SourceType::Official, ResourceType::Cleanroom)?;
  download_source_candidates(&root.join(relative)?, &[ResourceType::Cleanroom], priority)
}

#[derive(Deserialize)]
struct Release {
  name: String,
  created_at: String,
}

fn version_list(mut releases: Vec<Release>) -> Vec<ModLoaderResourceInfo> {
  releases.retain(|r| supported_version(&r.name));
  releases.sort_by(|a, b| b.created_at.cmp(&a.created_at));
  releases
    .into_iter()
    .map(|r| ModLoaderResourceInfo {
      loader_type: ModLoaderType::Cleanroom,
      version: r.name,
      description: r.created_at,
      stable: false,
      branch: None,
    })
    .collect()
}

pub async fn get_cleanroom_meta_by_game_version(
  app: &AppHandle,
  priority: &[SourceType],
  game: &str,
) -> USTBLResult<Vec<ModLoaderResourceInfo>> {
  if game != GAME_VERSION {
    return Ok(Vec::new());
  }
  let client = app.state::<reqwest::Client>();
  for url in sources(priority, "index.json")? {
    if let Ok(releases) = fetch_json_with_fallbacks(client.inner(), &[url], 1).await {
      let versions = version_list(releases);
      if !versions.is_empty() {
        return Ok(versions);
      }
    }
  }
  Err(ResourceError::NetworkError.into())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn offers_supported_installers_by_date_and_respects_both_source_orders() {
    let versions = version_list(
      [
        ("0.4.4-alpha", "2026-02"),
        ("0.7.0-alpha", "2026-08"),
        ("0.6.13-alpha", "2026-07"),
        ("1.0.0", "2026-09"),
        ("../other", "2026-10"),
      ]
      .map(|(name, date)| Release {
        name: name.into(),
        created_at: date.into(),
      })
      .into(),
    );
    assert_eq!(
      versions
        .iter()
        .map(|v| v.version.as_str())
        .collect::<Vec<_>>(),
      ["0.6.13-alpha", "0.4.4-alpha"]
    );
    for relative in ["index.json", "files/cleanroom-0.6.13-alpha-installer.jar"] {
      let official = sources(&[SourceType::Official, SourceType::BMCLAPIMirror], relative).unwrap();
      assert_eq!(official[0].host_str(), Some("hmcl.glavo.site"));
      assert_eq!(official[1].host_str(), Some("alist.8mi.tech"));
      assert!(official.iter().all(|url| url.path().ends_with(relative)));
      let mirror = sources(&[SourceType::BMCLAPIMirror, SourceType::Official], relative).unwrap();
      assert_eq!(mirror, official.into_iter().rev().collect::<Vec<_>>());
    }
  }
}
