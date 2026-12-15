//! The public website uses page numbers, a different schema and no digests.
//! Only use it for a known project or file; it cannot answer fingerprints.
use super::misc::{
  is_game_version_like, loaders_of_game_versions, release_type_of, CurseForgeDataRes,
};
use crate::error::USTBLResult;
use crate::resource::models::{
  OtherResourceFileInfo, OtherResourceVersionPack, OtherResourceVersionPackQuery, ResourceError,
};
use crate::utils::fs::is_plain_file_name;
use crate::utils::web::ApiClient;
use serde::Deserialize;
use std::path::Path;
use tauri::{AppHandle, Manager};

pub(crate) const WEBSITE_BASE: &str = "https://www.curseforge.com/api/v1";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WebsiteFile {
  id: u64,
  project_id: u64,
  pub file_name: String,
  pub file_length: u64,
  status: u32,
  #[serde(default)]
  is_early_access_content: bool,
}

impl WebsiteFile {
  pub fn download(&self, project: u64, id: u64) -> Option<String> {
    (self.project_id == project
      && self.id == id
      && id != 0
      && project != 0
      && self.status == 4
      && !self.is_early_access_content
      && self.file_length > 0
      && is_plain_file_name(Path::new(&self.file_name)))
    .then(|| format!("{WEBSITE_BASE}/mods/{project}/files/{id}/download"))
  }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListedFile {
  #[serde(flatten)]
  file: WebsiteFile,
  date_created: String,
  display_name: String,
  #[serde(default)]
  release_type: u64,
  #[serde(default)]
  total_downloads: u64,
  game_versions: Vec<String>,
  is_compatible_with_client: bool,
  #[serde(default)]
  is_server_pack: bool,
  parent_project_file_id: Option<u64>,
}

impl ListedFile {
  fn candidates(&self, project: u64, game: &str) -> Vec<OtherResourceFileInfo> {
    let Some(url) = self.file.download(project, self.file.id) else {
      return vec![];
    };
    if !self.is_compatible_with_client
      || self.is_server_pack
      || self.parent_project_file_id.is_some()
      || !self.game_versions.iter().any(|v| v == game)
      || self.date_created.is_empty()
    {
      return vec![];
    }
    let mut loaders: Vec<_> = loaders_of_game_versions(&self.game_versions)
      .into_iter()
      .map(Some)
      .collect();
    if loaders.is_empty() {
      loaders.push(None);
    }
    loaders
      .into_iter()
      .map(|loader| OtherResourceFileInfo {
        resource_id: project.to_string(),
        file_id: self.file.id.to_string(),
        name: self.display_name.clone(),
        release_type: release_type_of(self.release_type),
        downloads: self.total_downloads,
        file_date: self.date_created.clone(),
        download_url: url.clone(),
        file_name: self.file.file_name.clone(),
        loader,
        ..Default::default()
      })
      .collect()
  }
}

async fn get<T: serde::de::DeserializeOwned>(app: &AppHandle, path: &str) -> USTBLResult<T> {
  Ok(
    app
      .state::<ApiClient>()
      .get(format!("{WEBSITE_BASE}/mods/{path}"))
      .send()
      .await
      .and_then(|r| r.error_for_status())
      .map_err(|_| ResourceError::NetworkError)?
      .json::<T>()
      .await
      .map_err(|_| ResourceError::ParseError)?,
  )
}

#[derive(Deserialize)]
struct Page {
  data: Vec<ListedFile>,
  pagination: Pagination,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pagination {
  index: u64,
  page_size: u64,
  total_count: u64,
}

async fn page(app: &AppHandle, project: u64, index: u64) -> USTBLResult<(Vec<ListedFile>, bool)> {
  let page: Page = get(
    app,
    &format!("{project}/files?pageIndex={index}&pageSize=50"),
  )
  .await?;
  let p = page.pagination;
  if p.index != index || p.page_size != 50 || (page.data.is_empty() && index * 50 < p.total_count) {
    return Err(ResourceError::ParseError.into());
  }
  Ok((page.data, (index + 1) * p.page_size >= p.total_count))
}

/// Match the resource browser's two-page budget for unfiltered listings.
pub(super) async fn browse(
  app: &AppHandle,
  query: &OtherResourceVersionPackQuery,
) -> USTBLResult<Vec<OtherResourceVersionPack>> {
  let project = query.resource_id.parse()?;
  let all =
    query.game_versions.is_empty() || query.game_versions.iter().any(|v| v == super::ALL_FILTER);
  let mut packs = std::collections::HashMap::<String, Vec<OtherResourceFileInfo>>::new();
  let limit = if all {
    u64::from(super::ALL_VERSION_PAGES)
  } else {
    8
  };
  for index in 0..limit {
    let (entries, last) = page(app, project, index).await?;
    for entry in entries {
      for game in entry
        .game_versions
        .iter()
        .filter(|v| is_game_version_like(v) && (all || query.game_versions.contains(v)))
      {
        for item in entry.candidates(project, game) {
          if query.mod_loader == super::ALL_FILTER
            || item
              .loader
              .as_deref()
              .is_some_and(|l| l.eq_ignore_ascii_case(&query.mod_loader))
          {
            packs.entry(game.clone()).or_default().push(item);
          }
        }
      }
    }
    if last || (!all && !packs.is_empty()) {
      break;
    }
  }
  Ok(
    packs
      .into_iter()
      .map(|(name, items)| OtherResourceVersionPack { name, items })
      .collect(),
  )
}

/// Pages are newest first. An older game/loader line may start several pages
/// down. Bound the scan and look up an older installed file directly rather
/// than enumerating the full history just to establish the comparison date.
pub(crate) async fn recent(
  app: &AppHandle,
  project: u64,
  game: &str,
  current: &str,
  matches: impl Fn(&OtherResourceFileInfo) -> bool,
) -> USTBLResult<Vec<OtherResourceFileInfo>> {
  let mut files = Vec::new();
  for index in 0..8 {
    let (entries, last) = page(app, project, index).await?;
    files.extend(
      entries
        .into_iter()
        .flat_map(|file| file.candidates(project, game))
        .filter(&matches),
    );
    if !files.is_empty() || last {
      break;
    }
  }
  if !current.is_empty() && !files.iter().any(|v| v.file_id == current) {
    let id = current.parse::<u64>()?;
    if let Ok(CurseForgeDataRes { data: entry }) =
      get::<CurseForgeDataRes<ListedFile>>(app, &format!("{project}/files/{id}")).await
    {
      if entry.file.id == id {
        files.extend(entry.candidates(project, game).into_iter().filter(matches));
      }
    }
  }
  Ok(files)
}

pub(crate) async fn archive(
  app: &AppHandle,
  project: u64,
  id: u64,
  game: &str,
) -> USTBLResult<(String, u64)> {
  let entry = get::<CurseForgeDataRes<ListedFile>>(app, &format!("{project}/files/{id}"))
    .await?
    .data;
  let url = entry
    .file
    .download(project, id)
    .ok_or(ResourceError::ParseError)?;
  let size = entry.file.file_length;
  if entry.candidates(project, game).is_empty() {
    return Err(ResourceError::ParseError.into());
  }
  Ok((url, size))
}

#[test]
fn website_only_lists_matching_approved_client_archives() {
  let raw = serde_json::json!({
    "id":12,"projectId":34,"fileLength":56,"fileName":"pack.zip","displayName":"pack",
    "status":4,"dateCreated":"2026-12-08T05:41:36.63Z","gameVersions":["1.21.1","NeoForge"],
    "isCompatibleWithClient":true
  });
  let parse = |value| serde_json::from_value::<ListedFile>(value).unwrap();
  let items = parse(raw.clone()).candidates(34, "1.21.1");
  assert_eq!(items[0].loader.as_deref(), Some("NeoForge"));
  assert!(items[0]
    .download_url
    .ends_with("/mods/34/files/12/download"));
  assert!(parse(raw.clone()).candidates(33, "1.21.1").is_empty());
  assert!(parse(raw.clone()).candidates(34, "1.21").is_empty());
  for (key, value) in [
    ("status", 5.into()),
    ("isServerPack", true.into()),
    ("isCompatibleWithClient", false.into()),
    ("parentProjectFileId", 99.into()),
    ("isEarlyAccessContent", true.into()),
  ] {
    let mut bad = raw.clone();
    bad[key] = value;
    assert!(parse(bad).candidates(34, "1.21.1").is_empty());
  }
}
