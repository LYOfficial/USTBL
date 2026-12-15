pub mod misc;

use crate::error::USTBLResult;
use crate::resource::helpers::hashing::sha1_file_async;
use crate::resource::helpers::mcim::{content_source_priority, ContentSource};
use crate::resource::helpers::misc::{
  apply_local_resource_enhancements, apply_other_resource_enhancements,
};
use crate::resource::helpers::mod_db::handle_search_query;
use crate::resource::helpers::translation::apply_cached_translations;
use crate::resource::models::{
  OtherResourceApiEndpoint, OtherResourceFileInfo, OtherResourceInfo, OtherResourceRequestType,
  OtherResourceSearchQuery, OtherResourceSearchRes, OtherResourceSource, OtherResourceVersionPack,
  OtherResourceVersionPackQuery, ResourceError,
};
use crate::tasks::download::DownloadParam;
use misc::{
  make_modrinth_request_with_fallbacks, map_modrinth_file_to_version_pack, ModrinthProject,
  ModrinthSearchRes, ModrinthVersionPack,
};
use std::collections::HashMap;
use std::path::PathBuf;
use tauri::{AppHandle, Manager};
use url::Url;

const ALL_FILTER: &str = "All";

pub async fn fetch_resource_list_by_name_modrinth(
  app: &AppHandle,
  query: &OtherResourceSearchQuery,
) -> USTBLResult<OtherResourceSearchRes> {
  let OtherResourceSearchQuery {
    resource_type,
    search_query,
    game_version,
    selected_tag,
    sort_by,
    page,
    page_size,
  } = query;

  let handled_search_query = handle_search_query(app, search_query, &OtherResourceSource::Modrinth)
    .await
    .unwrap_or(search_query.clone()); // Handle Chinese query

  let mut facets = vec![vec![format!("project_type:{}", resource_type)]];
  if !game_version.is_empty() && game_version != ALL_FILTER {
    facets.push(vec![format!("versions:{}", game_version)]);
  }
  if !selected_tag.is_empty() && selected_tag != ALL_FILTER {
    facets.push(vec![format!("categories:{}", selected_tag)]);
  }

  let mut params = HashMap::new();
  params.insert("query".to_string(), handled_search_query);
  params.insert(
    "facets".to_string(),
    serde_json::to_string(&facets).unwrap_or_default(),
  );
  params.insert("offset".to_string(), (page * page_size).to_string());
  params.insert("limit".to_string(), page_size.to_string());
  params.insert("index".to_string(), sort_by.to_string());

  let results = make_modrinth_request_with_fallbacks::<ModrinthSearchRes, HashMap<String, String>>(
    app,
    OtherResourceApiEndpoint::Search,
    None,
    OtherResourceRequestType::GetWithParams(&params),
  )
  .await?;

  // Descriptions are translated in a second step (`translate_resource_descriptions`),
  // so the list is returned as soon as the search itself is done.
  let mut search_result: OtherResourceSearchRes = results.into();
  for resource_info in &mut search_result.list {
    apply_local_resource_enhancements(app, resource_info);
  }
  apply_cached_translations(&mut search_result.list);

  Ok(search_result)
}

pub async fn fetch_resource_version_packs_modrinth(
  app: &AppHandle,
  query: &OtherResourceVersionPackQuery,
) -> USTBLResult<Vec<OtherResourceVersionPack>> {
  super::source_fallback::first_available(&content_source_priority(app), |source| {
    versions_from(app, query, source)
  })
  .await
}

pub(crate) async fn versions_from(
  app: &AppHandle,
  query: &OtherResourceVersionPackQuery,
  source: ContentSource,
) -> USTBLResult<Vec<OtherResourceVersionPack>> {
  let OtherResourceVersionPackQuery {
    resource_id,
    mod_loader,
    game_versions,
  } = query;

  let mut params = HashMap::new();
  if mod_loader != ALL_FILTER {
    params.insert(
      "loaders".to_string(),
      format!("[\"{}\"]", mod_loader.to_lowercase()),
    );
  }
  if let Some(first_version) = game_versions.first() {
    if first_version != ALL_FILTER {
      let versions_json = format!(
        "[{}]",
        game_versions
          .iter()
          .map(|v| format!("\"{}\"", v))
          .collect::<Vec<_>>()
          .join(",")
      );

      params.insert("game_versions".to_string(), versions_json);
    }
  }

  let url = misc::get_modrinth_api(
    source,
    OtherResourceApiEndpoint::VersionPack,
    Some(resource_id),
  )?
  .ok_or(ResourceError::NoDownloadApi)?;
  let results: Vec<ModrinthVersionPack> = misc::make_modrinth_request::<_, ()>(
    &app.state::<crate::utils::web::ApiClient>(),
    &url,
    OtherResourceRequestType::GetWithParams(&params),
  )
  .await?;

  let mut packs = map_modrinth_file_to_version_pack(results);
  // Some mirrors ignore query parameters. A nonempty reply for a different
  // line must not stop fallback or supply the wrong Fabric API download.
  packs.retain_mut(|pack| {
    if !game_versions.is_empty()
      && !game_versions
        .iter()
        .any(|v| v == ALL_FILTER || v == &pack.name)
    {
      return false;
    }
    pack.items.retain(|item| {
      !item.file_id.is_empty()
        && !item.download_url.is_empty()
        && (mod_loader == ALL_FILTER
          || item
            .loader
            .as_deref()
            .is_none_or(|l| l.eq_ignore_ascii_case(mod_loader)))
    });
    !pack.items.is_empty()
  });
  Ok(packs)
}

pub async fn fetch_remote_resource_by_local_modrinth(
  app: &AppHandle,
  file_path: &str,
) -> USTBLResult<OtherResourceFileInfo> {
  let hash_string = sha1_file_async(PathBuf::from(file_path))
    .await
    .map_err(|_| ResourceError::ParseError)?;
  fetch_remote_resource_by_hash_modrinth(app, &hash_string).await
}

/// Look a file up on Modrinth by its SHA-1.
pub async fn fetch_remote_resource_by_hash_modrinth(
  app: &AppHandle,
  hash_string: &str,
) -> USTBLResult<OtherResourceFileInfo> {
  let mut params = HashMap::new();
  params.insert("algorithm".to_string(), "sha1".to_string());

  let version_pack =
    make_modrinth_request_with_fallbacks::<ModrinthVersionPack, HashMap<String, String>>(
      app,
      OtherResourceApiEndpoint::FromLocal,
      Some(hash_string),
      OtherResourceRequestType::GetWithParams(&params),
    )
    .await?;

  let file_info = version_pack
    .files
    .iter()
    .find(|file| file.hashes.sha1 == hash_string)
    .ok_or(ResourceError::ParseError)?;

  Ok(
    (
      &version_pack,
      file_info,
      if version_pack.loaders.is_empty() {
        None
      } else {
        Some(version_pack.loaders[0].clone())
      },
    )
      .into(),
  )
}

pub async fn fetch_remote_resource_by_id_modrinth(
  app: &AppHandle,
  resource_id: &str,
) -> USTBLResult<OtherResourceInfo> {
  let results = make_modrinth_request_with_fallbacks::<ModrinthProject, ()>(
    app,
    OtherResourceApiEndpoint::ById,
    Some(resource_id),
    OtherResourceRequestType::Get,
  )
  .await?;

  let mut resource_info: OtherResourceInfo = results.into();
  let _ = apply_other_resource_enhancements(app, &mut resource_info).await;

  Ok(resource_info)
}

pub async fn get_latest_fabric_api_mod_download(
  app: &AppHandle,
  game_version: &str,
  mods_dir: PathBuf,
) -> USTBLResult<Option<DownloadParam>> {
  const FABRIC_API_MOD_ID: &str = "P7dR8mSH"; // Fabric API Mod Id in Modrinth

  let query = OtherResourceVersionPackQuery {
    resource_id: FABRIC_API_MOD_ID.to_string(),
    mod_loader: "Fabric".to_string(),
    game_versions: vec![game_version.to_string()],
  };

  let version_packs = fetch_resource_version_packs_modrinth(app, &query).await?;

  let version_pack = version_packs.first().ok_or(ResourceError::ParseError)?;

  let mut candidate_files: Vec<&OtherResourceFileInfo> = version_pack
    .items
    .iter()
    .filter(|file| matches!(file.release_type.as_str(), "beta" | "release"))
    .collect();

  if candidate_files.is_empty() {
    return Ok(None);
  }

  candidate_files.sort_by(|a, b| b.file_date.cmp(&a.file_date));

  let latest_file = candidate_files.first().ok_or(ResourceError::ParseError)?;

  let download_url =
    Url::parse(&latest_file.download_url).map_err(|_| ResourceError::ParseError)?;

  let filename = latest_file.file_name.clone();
  let dest_path = mods_dir.join(&filename);

  Ok(Some(DownloadParam {
    src: download_url,
    dest: dest_path,
    filename: Some(filename),
    sha1: Some(latest_file.sha1.clone()),
    custom_headers: None,
    transfer_options: Default::default(),
  }))
}
