use regex::Regex;
use serde::Deserialize;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use tauri::{AppHandle, Manager};
use tauri_plugin_http::reqwest;
use url::Url;

use crate::error::{USTBLError, USTBLResult};
use crate::instance::helpers::client_json::McClientInfo;
use crate::instance::helpers::loader::common::add_library_entry;
use crate::instance::models::misc::ModLoader;
use crate::launch::helpers::file_validator::convert_library_name_to_path;
use crate::resource::helpers::misc::{download_with_source_fallbacks, get_download_api};
use crate::resource::helpers::modrinth::get_latest_fabric_api_mod_download;
use crate::resource::models::{ResourceError, ResourceType, SourceType};
use crate::tasks::download::DownloadParam;
use crate::tasks::PTaskParam;
use crate::utils::fs::get_files_with_regex;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FabricProfile {
  loader: Coordinate,
  intermediary: Coordinate,
  launcher_meta: LauncherMeta,
}

#[derive(Deserialize)]
struct Coordinate {
  maven: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LauncherMeta {
  main_class: MainClass,
  libraries: std::collections::HashMap<String, Vec<Library>>,
}

#[derive(Deserialize)]
struct MainClass {
  client: String,
}

#[derive(Deserialize)]
struct Library {
  name: String,
  url: Option<Url>,
}

async fn fetch_profile(
  client: &reqwest::Client,
  urls: &[Url],
  game: &str,
  version: &str,
) -> USTBLResult<FabricProfile> {
  let mut error = ResourceError::NetworkError;
  for url in urls {
    let Ok(response) = client
      .get(url.clone())
      .send()
      .await
      .and_then(|r| r.error_for_status())
    else {
      continue;
    };
    if let Ok(profile) = response.json::<FabricProfile>().await {
      if profile.loader.maven == format!("net.fabricmc:fabric-loader:{version}")
        && profile.intermediary.maven == format!("net.fabricmc:intermediary:{game}")
        && !profile.launcher_meta.main_class.client.is_empty()
        && profile.launcher_meta.libraries.contains_key("common")
        && profile
          .launcher_meta
          .libraries
          .values()
          .flatten()
          .all(|lib| convert_library_name_to_path(&lib.name, None).is_ok())
      {
        return Ok(profile);
      }
    }
    error = ResourceError::ParseError;
  }
  Err(error.into())
}

pub async fn install_fabric_loader(
  app: AppHandle,
  priority: &[SourceType],
  game_version: &str,
  loader: &ModLoader,
  lib_dir: PathBuf,
  mods_dir: PathBuf,
  client_info: &mut McClientInfo,
  task_params: &mut Vec<PTaskParam>,
  is_install_fabric_api: Option<bool>,
) -> USTBLResult<()> {
  let client = app.state::<reqwest::Client>();
  let loader_ver = &loader.version;

  let meta_url = get_download_api(SourceType::Official, ResourceType::FabricMeta)?
    .join(&format!("v2/versions/loader/{game_version}/{loader_ver}"))?;
  let urls = crate::resource::helpers::misc::download_source_candidates(
    &meta_url,
    &[ResourceType::FabricMeta],
    priority,
  )?;
  let meta = fetch_profile(client.inner(), &urls, game_version, loader_ver).await?;
  let loader_path = &meta.loader.maven;
  let int_path = &meta.intermediary.maven;
  client_info.main_class = Some(meta.launcher_meta.main_class.client);

  let mut new_patch = McClientInfo {
    id: "fabric".to_string(),
    version: Some(loader_ver.to_string()),
    priority: Some(30000),
    ..Default::default()
  };

  let maven_root = get_download_api(SourceType::Official, ResourceType::FabricMaven)?;

  add_library_entry(&mut client_info.libraries, loader_path, None)?;
  add_library_entry(&mut client_info.libraries, int_path, None)?;
  add_library_entry(&mut new_patch.libraries, loader_path, None)?;
  add_library_entry(&mut new_patch.libraries, int_path, None)?;

  let mut push_task = |coord: &str, url_root: &Url| -> USTBLResult<()> {
    let rel: String = convert_library_name_to_path(coord, None)?;
    // A mirror node that has not synced a fresh artifact answers 404; the
    // other source keeps the install from depending on it.
    let (src, transfer_options) = download_with_source_fallbacks(
      &url_root.join(&rel)?,
      &[ResourceType::FabricMaven, ResourceType::Libraries],
      priority,
    )?;
    task_params.push(PTaskParam::Download(DownloadParam {
      src,
      dest: lib_dir.join(&rel),
      filename: None,
      sha1: None,
      custom_headers: None,
      transfer_options,
    }));
    Ok(())
  };

  push_task(loader_path, &maven_root)?;
  push_task(int_path, &maven_root)?;

  for side in ["common", "server", "client"] {
    for item in meta.launcher_meta.libraries.get(side).into_iter().flatten() {
      add_library_entry(&mut client_info.libraries, &item.name, None)?;
      add_library_entry(&mut new_patch.libraries, &item.name, None)?;
      push_task(&item.name, item.url.as_ref().unwrap_or(&maven_root))?;
    }
  }
  client_info.patches.push(new_patch);

  // Download Fabric API mod
  if is_install_fabric_api.unwrap_or(true) {
    if let Ok(Some(fabric_api_download)) =
      get_latest_fabric_api_mod_download(&app, game_version, mods_dir).await
    {
      task_params.push(PTaskParam::Download(fabric_api_download));
    }
  }

  Ok(())
}

pub async fn remove_fabric_api_mods<P: AsRef<Path>>(mods_dir: P) -> USTBLResult<()> {
  let mods_dir = mods_dir.as_ref();
  if !mods_dir.exists() {
    return Ok(());
  }
  let re = Regex::new(r"(?i)^(fabric-api|quilted-fabric-api)-.*\.jar$")
    .map_err(|e| USTBLError(format!("Invalid regex: {}", e)))?;
  let targets: Vec<PathBuf> = get_files_with_regex(mods_dir, &re).unwrap_or_default();
  for p in targets {
    let name = p
      .file_name()
      .and_then(|s| s.to_str())
      .unwrap_or_default()
      .to_string();
    fs::remove_file(&p).map_err(|e| USTBLError(format!("Failed to remove {}: {}", name, e)))?;
  }

  Ok(())
}
