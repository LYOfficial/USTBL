use std::collections::HashMap;
use std::fs::File;
use std::future::Future;
use std::io::Read;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use async_trait::async_trait;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};
use tauri_plugin_http::reqwest;
use zip::ZipArchive;

use crate::error::{USTBLError, USTBLResult};
use crate::instance::models::misc::{InstanceError, ModLoader, ModLoaderType};
use crate::instance::modpack::formats::curseforge_cache::{
  cache_path, is_cacheable, FileMetaCache, MAX_ENTRIES,
};
use crate::instance::modpack::formats::manifest::{
  ModpackDownload, ModpackManifest, ModpackMetaInfo,
};
use crate::resource::helpers::curseforge::misc::{authenticated, has_official_api_key};
use crate::resource::helpers::mcim::{
  acquire_mcim_api_permit_for, content_source_priority, curseforge_api_base, ContentSource,
};
use crate::resource::models::OtherResourceSource;
use crate::tasks::download::DownloadParam;
use crate::utils::web::ApiClient;

const WEBSITE_BASE: &str = "https://www.curseforge.com/api/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetadataSource {
  Api(ContentSource),
  Website,
}

impl MetadataSource {
  fn label(self) -> &'static str {
    match self {
      Self::Api(ContentSource::Mcim) => "MCIM",
      Self::Api(ContentSource::Official) => "CurseForge API",
      Self::Website => "CurseForge",
    }
  }
}

fn unavailable(project_id: u64, file_id: u64, reason: String) -> USTBLError {
  let detail = serde_json::json!({
    "file": format!("{project_id}/{file_id}"), "detail": reason,
  });
  USTBLError(format!(
    "{}:{detail}",
    InstanceError::CurseforgeFileUnavailable
  ))
}

/// The website only supports individual file lookups, not bulk metadata or
/// project classification. Never turn a large manifest into a website crawl.
fn metadata_sources(
  priority: &[ContentSource],
  has_key: bool,
  single_file: bool,
) -> Vec<MetadataSource> {
  let mut sources = Vec::new();
  for &source in priority {
    if source == ContentSource::Mcim || has_key {
      sources.push(MetadataSource::Api(source));
    }
    if source == ContentSource::Official && single_file {
      sources.push(MetadataSource::Website);
    }
  }
  sources
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CurseForgeModLoader {
  pub id: String,
  pub primary: bool,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CurseForgeFiles {
  #[serde(rename = "projectID")]
  pub project_id: u64,
  #[serde(rename = "fileID")]
  pub file_id: u64,
  pub required: bool,
}

structstruck::strike! {
#[strikethrough[derive(Deserialize, Serialize, Debug, Clone)]]
#[strikethrough[serde(rename_all = "camelCase")]]
  pub struct CurseForgeManifest {
    pub name: String,
    pub version: Option<String>,
    pub author: String,
    pub overrides: String,
    pub minecraft: struct {
      pub version: String,
      pub mod_loaders: Vec<CurseForgeModLoader>,
      #[serde(default, skip_serializing_if = "Option::is_none")]
      pub recommended_ram: Option<u32>,
    },
    pub files: Vec<CurseForgeFiles>,
  }
}

/// One file of `POST /mods/files`, or of `GET /mods/{id}/files/{fileId}`.
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CurseForgeFileData {
  #[serde(default)]
  pub id: u64,
  #[serde(default)]
  pub mod_id: u64,
  pub download_url: Option<String>,
  pub file_name: String,
  pub file_length: Option<u64>,
  pub hashes: Option<Vec<CurseForgeFileHash>>,
}

impl CurseForgeFileData {
  fn matches(&self, project_id: u64, file_id: u64) -> bool {
    // Some single-file API responses omit the IDs. An explicit mismatch is
    // never a match, even if the filename looks right.
    (self.id == 0 || self.id == file_id)
      && (self.mod_id == 0 || self.mod_id == project_id)
      && crate::utils::fs::is_plain_file_name(Path::new(&self.file_name))
  }
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct CurseForgeFileHash {
  pub value: String,
  pub algo: u64,
}

#[derive(Deserialize, Debug, Clone)]
struct CurseForgeDataRes<T> {
  data: T,
}

/// The public file page uses a different schema and does not supply a digest.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WebsiteFile {
  id: u64,
  project_id: u64,
  file_name: String,
  file_length: u64,
  status: u32,
}

impl WebsiteFile {
  fn checked(self, project_id: u64, file_id: u64) -> Option<CurseForgeFileData> {
    if self.project_id != project_id
      || self.id != file_id
      || self.status != 4 // Approved
      || self.file_length == 0
      || !crate::utils::fs::is_plain_file_name(Path::new(&self.file_name))
    {
      return None;
    }
    Some(CurseForgeFileData {
      id: file_id,
      mod_id: project_id,
      file_name: self.file_name,
      file_length: Some(self.file_length),
      // No trusted hash: bind the download to the very same official file,
      // not a reconstructed mirror URL. The archive reader hashes it locally.
      download_url: Some(format!(
        "{WEBSITE_BASE}/mods/{project_id}/files/{file_id}/download"
      )),
      hashes: None,
    })
  }
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CurseForgeProject {
  pub id: u64,
  pub class_id: Option<i32>,
}

/// The part of a file's metadata that a modpack install needs.
///
/// `download_url` is kept as the API returned it (`None` when the author
/// disabled third-party distribution), so the value does not depend on which
/// source answered.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CurseForgeFileMeta {
  pub project_id: u64,
  pub class_id: Option<i32>,
  pub download_url: Option<String>,
  pub file_name: String,
  pub file_length: Option<u64>,
  pub sha1: Option<String>,
}

/// Maximum number of ids sent in one `POST /mods` or `POST /mods/files`.
const BATCH_SIZE: usize = 50;
/// Concurrent single-id requests when a batch left some ids out.
const SINGLE_FALLBACK_CONCURRENCY: usize = 4;
/// Pause before asking a batch again. The mirror answers a project it has not
/// cached yet with a miss and fetches it in the background.
#[cfg(not(test))]
const BATCH_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(500);
#[cfg(test)]
const BATCH_RETRY_DELAY: std::time::Duration = std::time::Duration::ZERO;

/// Metadata lookups against the CurseForge API, split out so the batching and
/// fallback logic can be tested without a network.
#[async_trait]
trait MetadataClient: Send + Sync {
  /// `POST /mods`. Ids the server does not know are silently left out.
  async fn mods(&self, ids: &[u64]) -> USTBLResult<Vec<CurseForgeProject>>;
  /// `POST /mods/files`. Ids the server does not know are silently left out.
  async fn files(&self, ids: &[u64]) -> USTBLResult<Vec<CurseForgeFileData>>;
  /// `GET /mods/{id}`.
  async fn mod_by_id(&self, id: u64) -> USTBLResult<CurseForgeProject>;
  /// `GET /mods/{id}/files/{fileId}`.
  async fn file_by_id(&self, project_id: u64, file_id: u64) -> USTBLResult<CurseForgeFileData>;
}

/// Sends metadata requests to the configured sources in order.
struct HttpMetadataClient {
  client: reqwest::Client,
  api_sources: Vec<MetadataSource>,
  file_sources: Vec<MetadataSource>,
  requests: AtomicUsize,
}

impl HttpMetadataClient {
  fn new(client: reqwest::Client, priority: Vec<ContentSource>) -> Self {
    let has_key = has_official_api_key();
    let api_sources = metadata_sources(&priority, has_key, false);
    let file_sources = metadata_sources(&priority, has_key, true);
    log::info!("CurseForge metadata: bulk={api_sources:?}, single file={file_sources:?}");
    Self {
      client,
      api_sources,
      file_sources,
      requests: AtomicUsize::new(0),
    }
  }

  /// Number of HTTP requests sent so far, failed attempts included.
  fn request_count(&self) -> usize {
    self.requests.load(Ordering::Relaxed)
  }

  async fn request<T>(
    &self,
    source: MetadataSource,
    endpoint: &str,
    body: Option<&serde_json::Value>,
  ) -> Result<T, String>
  where
    T: serde::de::DeserializeOwned,
  {
    let base = match source {
      MetadataSource::Api(api) => curseforge_api_base(api),
      MetadataSource::Website => WEBSITE_BASE,
    };
    let url = format!("{base}{endpoint}");
    let request = match body {
      Some(body) => self.client.post(&url).json(body),
      None => self.client.get(&url),
    };
    let request = match source {
      MetadataSource::Api(api) => authenticated(request, api),
      MetadataSource::Website => request.header("accept", "application/json"),
    };
    let _permit = acquire_mcim_api_permit_for(&url).await;
    self.requests.fetch_add(1, Ordering::Relaxed);
    let response = request.send().await.map_err(|err| {
      log::warn!("CurseForge request to {url} failed: {err}");
      "NETWORK_ERROR".to_owned()
    })?;
    if !response.status().is_success() {
      log::warn!("CurseForge request to {url} failed: {}", response.status());
      return Err(format!("HTTP {}", response.status().as_u16()));
    }
    response
      .json::<CurseForgeDataRes<T>>()
      .await
      .map(|res| res.data)
      .map_err(|err| {
        log::warn!("Invalid CurseForge response from {url}: {err}");
        "INVALID_RESPONSE".to_owned()
      })
  }

  async fn fetch<T>(&self, endpoint: &str, body: Option<&serde_json::Value>) -> USTBLResult<T>
  where
    T: serde::de::DeserializeOwned,
  {
    for &source in &self.api_sources {
      if let Ok(data) = self.request(source, endpoint, body).await {
        return Ok(data);
      }
    }
    Err(InstanceError::NetworkError.into())
  }
}

#[async_trait]
impl MetadataClient for HttpMetadataClient {
  async fn mods(&self, ids: &[u64]) -> USTBLResult<Vec<CurseForgeProject>> {
    let body = serde_json::json!({ "modIds": ids, "filterPcOnly": false });
    self.fetch("/mods", Some(&body)).await
  }

  async fn files(&self, ids: &[u64]) -> USTBLResult<Vec<CurseForgeFileData>> {
    let body = serde_json::json!({ "fileIds": ids });
    self.fetch("/mods/files", Some(&body)).await
  }

  async fn mod_by_id(&self, id: u64) -> USTBLResult<CurseForgeProject> {
    let mut failures = Vec::new();
    for &source in &self.api_sources {
      let reason = match self
        .request::<CurseForgeProject>(source, &format!("/mods/{id}"), None)
        .await
      {
        Ok(project) if project.id == id => return Ok(project),
        Ok(_) => "INVALID_METADATA".to_owned(),
        Err(reason) => reason,
      };
      failures.push(format!("{} /mods/{id}: {reason}", source.label()));
    }
    Err(USTBLError(failures.join(", ")))
  }

  async fn file_by_id(&self, project_id: u64, file_id: u64) -> USTBLResult<CurseForgeFileData> {
    let endpoint = format!("/mods/{project_id}/files/{file_id}");
    let mut failures = Vec::new();
    for &source in &self.file_sources {
      let result = match source {
        MetadataSource::Website => self
          .request::<WebsiteFile>(source, &endpoint, None)
          .await
          .map(|file| file.checked(project_id, file_id)),
        MetadataSource::Api(_) => self
          .request::<CurseForgeFileData>(source, &endpoint, None)
          .await
          .map(|file| file.matches(project_id, file_id).then_some(file)),
      };
      let reason = match result {
        Ok(Some(file)) => {
          log::info!("CurseForge {project_id}/{file_id} resolved by {source:?}");
          return Ok(file);
        }
        Ok(None) => "INVALID_METADATA".to_owned(),
        Err(reason) => reason,
      };
      failures.push(format!("{}: {reason}", source.label()));
    }
    Err(unavailable(project_id, file_id, failures.join(", ")))
  }
}

/// Look up `ids` in batches of [`BATCH_SIZE`].
///
/// The batch endpoints leave unknown ids out instead of failing, so whatever is
/// still missing is asked for in a second batch. Finish both sets of batches
/// before the fallible single lookups so complete answers can be cached.
async fn lookup_in_batches<T, B, BF>(
  ids: &[u64],
  id_of: impl Fn(&T) -> Option<u64>,
  batch: B,
) -> (HashMap<u64, T>, Vec<u64>)
where
  B: Fn(Vec<u64>) -> BF,
  BF: Future<Output = USTBLResult<Vec<T>>>,
{
  let mut found: HashMap<u64, T> = HashMap::new();
  let mut pending: Vec<u64> = Vec::new();
  for id in ids {
    if !pending.contains(id) {
      pending.push(*id);
    }
  }

  for attempt in 0..2 {
    if pending.is_empty() {
      break;
    }
    if attempt > 0 {
      tokio::time::sleep(BATCH_RETRY_DELAY).await;
    }

    let results = futures::future::join_all(
      pending
        .chunks(BATCH_SIZE)
        .map(|chunk| batch(chunk.to_vec())),
    )
    .await;
    for result in results {
      match result {
        Ok(items) => {
          for item in items {
            if let Some(id) = id_of(&item).filter(|id| pending.contains(id)) {
              found.insert(id, item);
            }
          }
        }
        Err(error) => log::warn!("CurseForge batch lookup failed: {:?}", error),
      }
    }
    pending.retain(|id| !found.contains_key(id));
  }

  (found, pending)
}

/// Stop at the first error; an outage should not cost one failed request per id.
async fn fill_missing<T, F: Future<Output = USTBLResult<T>>>(
  found: &mut HashMap<u64, T>,
  pending: Vec<u64>,
  single: impl Fn(u64) -> F,
) -> USTBLResult<()> {
  let mut results = futures::stream::iter(pending)
    .map(|id| {
      let lookup = single(id);
      async move { lookup.await.map(|item| (id, item)) }
    })
    .buffer_unordered(SINGLE_FALLBACK_CONCURRENCY);
  while let Some(result) = results.next().await {
    let (id, item) = result?;
    found.insert(id, item);
  }
  Ok(())
}

async fn resolve_misses(
  client: &dyn MetadataClient,
  files: &[CurseForgeFiles],
  metas: &mut HashMap<u64, CurseForgeFileMeta>,
) -> USTBLResult<()> {
  let project_of: HashMap<u64, u64> = files.iter().map(|f| (f.file_id, f.project_id)).collect();
  let file_ids: Vec<u64> = files.iter().map(|f| f.file_id).collect();
  let project_ids: Vec<u64> = files.iter().map(|f| f.project_id).collect();

  let ((mut file_data, missing_files), (mut projects, missing_projects)) = tokio::join!(
    lookup_in_batches(
      &file_ids,
      |file: &CurseForgeFileData| {
        let project = *project_of.get(&file.id)?;
        file.matches(project, file.id).then_some(file.id)
      },
      |ids| async move { client.files(&ids).await },
    ),
    lookup_in_batches(
      &project_ids,
      |project: &CurseForgeProject| Some(project.id),
      |ids| async move { client.mods(&ids).await },
    ),
  );
  // Resolve missing classifications before the website fallback: if the API
  // is down, even successful website lookups cannot tell us where files go.
  let result = async {
    fill_missing(&mut projects, missing_projects, |id| async move {
      client.mod_by_id(id).await.map_err(|err| {
        let file = files
          .iter()
          .find(|file| file.project_id == id)
          .expect("requested project");
        unavailable(id, file.file_id, err.0)
      })
    })
    .await?;
    fill_missing(&mut file_data, missing_files, |id| {
      client.file_by_id(project_of[&id], id)
    })
    .await
  }
  .await;

  for (file_id, file) in file_data {
    let project_id = project_of[&file_id];
    let Some(project) = projects.get(&project_id) else {
      continue;
    };
    if project.id != project_id || !file.matches(project_id, file_id) {
      return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
    }
    let sha1 = file
      .hashes
      .as_ref()
      .and_then(|hashes| hashes.iter().find(|hash| hash.algo == 1))
      .map(|hash| hash.value.clone());
    metas.insert(
      file_id,
      CurseForgeFileMeta {
        project_id,
        class_id: project.class_id,
        download_url: file.download_url.filter(|url| !url.is_empty()),
        file_name: file.file_name,
        file_length: file.file_length,
        sha1,
      },
    );
  }
  result
}

/// Serializes cache writes, so two installs finishing together cannot drop each
/// other's entries.
static CACHE_WRITE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Metadata for a modpack's files, plus how many came from the cache.
struct ResolvedMetas {
  metas: HashMap<u64, CurseForgeFileMeta>,
  cache_hits: usize,
}

/// Reuse complete answers and store new ones even when another file was missing.
/// Cache problems never fail the lookup.
async fn fetch_file_metas_cached(
  client: &dyn MetadataClient,
  files: &[CurseForgeFiles],
  cache_path: Option<&Path>,
) -> USTBLResult<ResolvedMetas> {
  let cache = if let Some(cache_path) = cache_path {
    let path = cache_path.to_path_buf();
    tokio::task::spawn_blocking(move || FileMetaCache::load(&path))
      .await
      .unwrap_or_default()
  } else {
    FileMetaCache::default()
  };

  let mut metas: HashMap<u64, CurseForgeFileMeta> = HashMap::new();
  let mut seen = HashMap::new();
  let mut misses: Vec<CurseForgeFiles> = Vec::new();
  for file in files {
    if let Some(previous) = seen.insert(file.file_id, file.project_id) {
      if previous != file.project_id {
        return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
      }
      continue;
    }
    match cache.get(file.file_id, file.project_id) {
      Some(meta) => {
        metas.insert(file.file_id, meta);
      }
      None => misses.push(file.clone()),
    }
  }
  let hit_ids: Vec<u64> = metas.keys().copied().collect();
  let cache_hits = hit_ids.len();

  if !misses.is_empty() {
    let mut fetched = HashMap::new();
    let result = resolve_misses(client, &misses, &mut fetched).await;
    let storable: Vec<(u64, CurseForgeFileMeta)> = fetched
      .iter()
      .filter(|(_, meta)| is_cacheable(meta))
      .map(|(id, meta)| (*id, meta.clone()))
      .collect();
    metas.extend(fetched);

    if let Some(cache_path) = cache_path.filter(|_| !storable.is_empty()) {
      let path = cache_path.to_path_buf();
      let _guard = CACHE_WRITE_LOCK.lock().await;
      let saved = tokio::task::spawn_blocking(move || {
        // Reload under the lock to keep what other installs stored meanwhile.
        let mut cache = FileMetaCache::load(&path);
        for (id, meta) in storable {
          cache.insert(id, meta);
        }
        for id in hit_ids {
          cache.touch(id);
        }
        cache.save(&path, MAX_ENTRIES)
      })
      .await;
      match saved {
        Ok(Ok(())) => {}
        Ok(Err(error)) => log::warn!("Failed to store CurseForge metadata cache: {error}"),
        Err(error) => log::warn!("Failed to store CurseForge metadata cache: {error}"),
      }
    }
    result?;
  }

  Ok(ResolvedMetas { metas, cache_hits })
}
/// Where a file of the given CurseForge class belongs in the instance.
///
/// Classes: 6 mods, 12 resource packs, 17 worlds, 6552 shaders, 6945 data
/// packs. Anything else (including an unknown class) stays in `mods`. A world
/// is delivered as a zip; it is only placed in `saves` and not unpacked.
fn target_folder(class_id: Option<i32>) -> &'static str {
  match class_id {
    Some(12) => "resourcepacks",
    Some(6945) => "datapacks",
    Some(6552) => "shaderpacks",
    Some(17) => "saves",
    _ => "mods",
  }
}

fn build_download(
  instance_path: &Path,
  file: &CurseForgeFiles,
  meta: &CurseForgeFileMeta,
) -> USTBLResult<ModpackDownload> {
  if !crate::utils::fs::is_plain_file_name(Path::new(&meta.file_name)) {
    return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
  }
  let file_id = file.file_id;
  let download_url = meta.download_url.clone().unwrap_or_else(|| {
    format!(
      "https://edge.forgecdn.net/files/{}/{}/{}",
      file_id / 1000,
      file_id % 1000,
      urlencoding::encode(&meta.file_name)
    )
  });

  Ok(ModpackDownload {
    param: DownloadParam {
      src: url::Url::parse(&download_url).map_err(|_| InstanceError::InvalidSourcePath)?,
      sha1: meta.sha1.clone(),
      dest: instance_path
        .join(target_folder(meta.class_id))
        .join(&meta.file_name),
      filename: Some(meta.file_name.clone()),
      custom_headers: None,
      transfer_options: Default::default(),
    },
    size: meta.file_length,
    optional: !file.required,
    select_key: format!("curseforge:{}", file.project_id),
  })
}

#[async_trait]
impl ModpackManifest for CurseForgeManifest {
  fn recommended_memory_mb(&self) -> Option<u32> {
    self.minecraft.recommended_ram.filter(|mb| *mb > 0)
  }

  fn from_archive(file: &File) -> USTBLResult<Self> {
    let mut archive = ZipArchive::new(file)?;
    let mut manifest_file = archive.by_name("manifest.json")?;
    let mut manifest_content = String::new();
    manifest_file.read_to_string(&mut manifest_content)?;
    let manifest: Self = serde_json::from_str(&manifest_content).inspect_err(|e| {
      eprintln!("{:?}", e);
    })?;

    Ok(manifest)
  }

  async fn get_meta_info(&self, app: &AppHandle) -> USTBLResult<ModpackMetaInfo> {
    let client_version = self.get_client_version()?;
    let mod_loader = if let Ok((loader_type, version)) = self.get_mod_loader_type_version() {
      Some(
        ModLoader {
          loader_type,
          version,
          ..Default::default()
        }
        .with_branch(app, client_version.clone())
        .await?,
      )
    } else {
      None
    };
    Ok(ModpackMetaInfo {
      name: self.name.clone(),
      version: self.version.clone(),
      description: None,
      author: Some(self.author.clone()),
      modpack_source: OtherResourceSource::CurseForge,
      client_version,
      mod_loader,
    })
  }

  fn get_client_version(&self) -> USTBLResult<String> {
    Ok(self.minecraft.version.clone())
  }

  fn get_mod_loader_type_version(&self) -> USTBLResult<(ModLoaderType, String)> {
    let loader = self
      .minecraft
      .mod_loaders
      .iter()
      .find(|l| l.primary)
      .ok_or(InstanceError::ModpackManifestParseError)?;

    let Some((loader_type, version)) = loader.id.split_once('-') else {
      return Err(InstanceError::ModLoaderVersionParseError.into());
    };
    Ok((
      ModLoaderType::from_str(loader_type)
        .ok()
        .ok_or(InstanceError::ModLoaderVersionParseError)?,
      version.to_string(),
    ))
  }

  async fn get_download_params(
    &self,
    app: &AppHandle,
    instance_path: &Path,
  ) -> USTBLResult<Vec<ModpackDownload>> {
    let started = Instant::now();
    let client = HttpMetadataClient::new(
      app.state::<ApiClient>().inner().0.clone(),
      content_source_priority(app),
    );

    let store_path = crate::APP_DATA_DIR.get().map(|dir| cache_path(dir));
    let ResolvedMetas { metas, cache_hits } =
      fetch_file_metas_cached(&client, &self.files, store_path.as_deref()).await?;

    let mut downloads = Vec::with_capacity(self.files.len());
    for file in &self.files {
      let meta = metas
        .get(&file.file_id)
        .ok_or(InstanceError::NetworkError)?;
      downloads.push(build_download(instance_path, file, meta)?);
    }

    log::info!(
      "CurseForge modpack metadata: {} files, {} from cache, {} requests, {} ms",
      self.files.len(),
      cache_hits,
      client.request_count(),
      started.elapsed().as_millis()
    );
    Ok(downloads)
  }

  fn has_optional_files(&self) -> bool {
    self.files.iter().any(|file| !file.required)
  }

  fn get_overrides_paths(&self) -> Vec<String> {
    vec![self.overrides.clone()]
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::Mutex as StdMutex;

  async fn fetch_file_metas(
    client: &dyn MetadataClient,
    files: &[CurseForgeFiles],
  ) -> USTBLResult<HashMap<u64, CurseForgeFileMeta>> {
    Ok(fetch_file_metas_cached(client, files, None).await?.metas)
  }

  #[test]
  fn recommended_ram_is_read_from_the_manifest() {
    let parse = |minecraft: &str| -> CurseForgeManifest {
      serde_json::from_str(&format!(
        r#"{{"name":"P","author":"A","overrides":"overrides","files":[],"minecraft":{minecraft}}}"#
      ))
      .unwrap()
    };
    let with = parse(r#"{"version":"1.21.1","modLoaders":[],"recommendedRam":8196}"#);
    assert_eq!(with.recommended_memory_mb(), Some(8196));
    let without = parse(r#"{"version":"1.21.1","modLoaders":[]}"#);
    assert_eq!(without.recommended_memory_mb(), None);
    let zero = parse(r#"{"version":"1.21.1","modLoaders":[],"recommendedRam":0}"#);
    assert_eq!(zero.recommended_memory_mb(), None);
    let null = parse(r#"{"version":"1.21.1","modLoaders":[],"recommendedRam":null}"#);
    assert_eq!(null.recommended_memory_mb(), None);
  }
  /// A fake CurseForge that knows a fixed set of files, and can be told to
  /// leave ids out of the first N batch answers or to fail.
  #[derive(Default)]
  struct FakeClient {
    /// file id -> (project id, class id)
    files: HashMap<u64, (u64, Option<i32>)>,
    /// Ids that `files`/`mods` batches omit until this many batch calls were made.
    hidden_until_call: HashMap<u64, usize>,
    /// Ids the single endpoints do not know either.
    unknown: Vec<u64>,
    fail_everything: bool,
    batch_sizes: StdMutex<Vec<usize>>,
    batch_calls: AtomicUsize,
    single_calls: AtomicUsize,
  }

  impl FakeClient {
    fn with_files(entries: &[(u64, u64, Option<i32>)]) -> Self {
      Self {
        files: entries
          .iter()
          .map(|(file, project, class)| (*file, (*project, *class)))
          .collect(),
        ..Default::default()
      }
    }

    fn file_data(&self, file_id: u64) -> CurseForgeFileData {
      let (project, _) = self.files[&file_id];
      CurseForgeFileData {
        id: file_id,
        mod_id: project,
        download_url: Some(format!("https://edge.forgecdn.net/files/{file_id}/a.jar")),
        file_name: format!("{file_id}.jar"),
        file_length: Some(file_id * 10),
        hashes: Some(vec![
          CurseForgeFileHash {
            value: "md5".into(),
            algo: 2,
          },
          CurseForgeFileHash {
            value: format!("sha1-{file_id}"),
            algo: 1,
          },
        ]),
      }
    }

    fn hidden(&self, id: u64, call: usize) -> bool {
      self
        .hidden_until_call
        .get(&id)
        .is_some_and(|until| call < *until)
    }
  }

  #[async_trait]
  impl MetadataClient for FakeClient {
    async fn mods(&self, ids: &[u64]) -> USTBLResult<Vec<CurseForgeProject>> {
      let call = self.batch_calls.fetch_add(1, Ordering::SeqCst);
      self.batch_sizes.lock().unwrap().push(ids.len());
      if self.fail_everything {
        return Err(InstanceError::NetworkError.into());
      }
      Ok(
        ids
          .iter()
          .filter(|id| !self.hidden(**id, call))
          .filter_map(|id| {
            self
              .files
              .values()
              .find(|(project, _)| project == id)
              .map(|(project, class)| CurseForgeProject {
                id: *project,
                class_id: *class,
              })
          })
          .collect(),
      )
    }

    async fn files(&self, ids: &[u64]) -> USTBLResult<Vec<CurseForgeFileData>> {
      let call = self.batch_calls.fetch_add(1, Ordering::SeqCst);
      self.batch_sizes.lock().unwrap().push(ids.len());
      if self.fail_everything {
        return Err(InstanceError::NetworkError.into());
      }
      Ok(
        ids
          .iter()
          .filter(|id| self.files.contains_key(id) && !self.hidden(**id, call))
          .map(|id| self.file_data(*id))
          .collect(),
      )
    }

    async fn mod_by_id(&self, id: u64) -> USTBLResult<CurseForgeProject> {
      self.single_calls.fetch_add(1, Ordering::SeqCst);
      if self.fail_everything || self.unknown.contains(&id) {
        return Err(InstanceError::NetworkError.into());
      }
      self
        .files
        .values()
        .find(|(project, _)| *project == id)
        .map(|(project, class)| CurseForgeProject {
          id: *project,
          class_id: *class,
        })
        .ok_or_else(|| InstanceError::NetworkError.into())
    }

    async fn file_by_id(&self, _project_id: u64, file_id: u64) -> USTBLResult<CurseForgeFileData> {
      self.single_calls.fetch_add(1, Ordering::SeqCst);
      if self.fail_everything
        || self.unknown.contains(&file_id)
        || !self.files.contains_key(&file_id)
      {
        return Err(InstanceError::NetworkError.into());
      }
      let mut data = self.file_data(file_id);
      // The single endpoint's answer is not relied on to carry the ids.
      data.id = 0;
      data.mod_id = 0;
      Ok(data)
    }
  }

  fn manifest_files(entries: &[(u64, u64)]) -> Vec<CurseForgeFiles> {
    entries
      .iter()
      .map(|(project_id, file_id)| CurseForgeFiles {
        project_id: *project_id,
        file_id: *file_id,
        required: true,
      })
      .collect()
  }

  #[test]
  fn the_public_file_endpoint_follows_resource_priority_without_becoming_a_batch_source() {
    use crate::launcher_config::models::LauncherConfig;
    use crate::resource::helpers::mcim::get_content_source_priority_list;
    use ContentSource::{Mcim, Official};
    use MetadataSource::{Api, Website};
    let mut config = LauncherConfig::default();
    config.download.source.strategy = "official".into();
    config.download.resource.strategy = "mirror".into();
    let priority = get_content_source_priority_list(&config);
    assert_eq!(
      metadata_sources(&priority, false, true),
      [Api(Mcim), Website]
    );
    config.download.resource.strategy = "official".into();
    let priority = get_content_source_priority_list(&config);
    assert_eq!(metadata_sources(&priority, false, false), [Api(Mcim)]);
    assert_eq!(
      metadata_sources(&priority, false, true),
      [Website, Api(Mcim)]
    );
    assert_eq!(
      metadata_sources(&priority, true, false),
      [Api(Official), Api(Mcim)]
    );
    assert_eq!(
      metadata_sources(&priority, true, true),
      [Api(Official), Website, Api(Mcim)]
    );
  }

  #[test]
  fn an_alternate_file_is_bound_to_its_own_project_and_download_not_the_parent() {
    let mut raw = serde_json::json!({
      "id": 9712478, "projectId": 1617673, "parentProjectFileId": 9712477,
      "fileName": "neofontrender-0.8.1-full.jar", "fileLength": 31737414, "status": 4
    });
    let parse =
      |value: &serde_json::Value| serde_json::from_value::<WebsiteFile>(value.clone()).unwrap();
    let file = parse(&raw).checked(1617673, 9712478).unwrap();
    assert_eq!(file.file_length, Some(31737414));
    assert!(file.hashes.is_none());
    assert_eq!(
      file.download_url.as_deref(),
      Some("https://www.curseforge.com/api/v1/mods/1617673/files/9712478/download")
    );
    assert!(parse(&raw).checked(1617673, 9712477).is_none());
    assert!(parse(&raw).checked(1, 9712478).is_none());
    for (key, value) in [
      ("fileLength", serde_json::json!(0)),
      ("status", serde_json::json!(5)),
      ("fileName", serde_json::json!("../bad.jar")),
    ] {
      let old = raw[key].take();
      raw[key] = value;
      assert!(parse(&raw).checked(1617673, 9712478).is_none());
      raw[key] = old;
    }
  }

  #[test]
  fn parses_batch_responses() {
    let files: CurseForgeDataRes<Vec<CurseForgeFileData>> = serde_json::from_str(
      r#"{"data":[{"id":5000000,"modId":951084,"fileName":"a.zip","fileLength":1466420,
      "downloadUrl":"https://edge.forgecdn.net/files/5000/0/a.zip","displayName":"x",
      "hashes":[{"value":"4f6c","algo":1},{"value":"c78c","algo":2}]},
      {"id":7,"modId":8,"fileName":"b.jar","downloadUrl":null,"hashes":[]}]}"#,
    )
    .unwrap();
    assert_eq!(files.data.len(), 2);
    assert_eq!(files.data[0].id, 5000000);
    assert_eq!(files.data[0].mod_id, 951084);
    assert_eq!(files.data[0].hashes.as_ref().unwrap()[0].value, "4f6c");
    assert_eq!(files.data[1].download_url, None);
    assert_eq!(files.data[1].file_length, None);

    let mods: CurseForgeDataRes<Vec<CurseForgeProject>> =
      serde_json::from_str(r#"{"data":[{"id":238222,"classId":6,"slug":"jei"},{"id":1}]}"#)
        .unwrap();
    assert_eq!(mods.data[0].class_id, Some(6));
    assert_eq!(mods.data[1].class_id, None);
  }

  #[tokio::test]
  async fn resolves_files_in_batches_of_50() {
    let entries: Vec<(u64, u64, Option<i32>)> =
      (1..=430).map(|i| (i, i + 10_000, Some(6))).collect();
    let client = FakeClient::with_files(&entries);
    let manifest: Vec<(u64, u64)> = (1..=430).map(|i| (i + 10_000, i)).collect();

    let metas = fetch_file_metas(&client, &manifest_files(&manifest))
      .await
      .unwrap();

    assert_eq!(metas.len(), 430);
    assert_eq!(metas[&7].project_id, 10_007);
    assert_eq!(metas[&7].sha1.as_deref(), Some("sha1-7"));
    assert_eq!(metas[&7].class_id, Some(6));
    assert_eq!(metas[&7].file_length, Some(70));
    assert_eq!(client.single_calls.load(Ordering::SeqCst), 0);
    let mut sizes = client.batch_sizes.lock().unwrap().clone();
    sizes.sort();
    // 430 files and 430 projects, each as 8 x 50 + 30.
    let mut expected = vec![30, 30];
    expected.extend([50; 16]);
    assert_eq!(sizes, expected);
  }

  #[tokio::test]
  async fn an_id_the_first_batch_omits_is_found_by_the_second() {
    let mut client = FakeClient::with_files(&[(1, 100, Some(6)), (2, 200, Some(12))]);
    client.hidden_until_call.insert(2, 2);

    let metas = fetch_file_metas(&client, &manifest_files(&[(100, 1), (200, 2)]))
      .await
      .unwrap();

    assert_eq!(metas.len(), 2);
    assert_eq!(client.single_calls.load(Ordering::SeqCst), 0);
  }

  #[tokio::test]
  async fn an_id_both_batches_omit_falls_back_to_a_single_request() {
    let mut client = FakeClient::with_files(&[(1, 100, Some(6)), (2, 200, Some(12))]);
    client.hidden_until_call.insert(2, usize::MAX);
    client.hidden_until_call.insert(200, usize::MAX);

    let metas = fetch_file_metas(&client, &manifest_files(&[(100, 1), (200, 2)]))
      .await
      .unwrap();

    // One single request for the file and one for its project.
    assert_eq!(client.single_calls.load(Ordering::SeqCst), 2);
    assert_eq!(metas[&2].file_name, "2.jar");
    assert_eq!(metas[&2].project_id, 200);
    assert_eq!(metas[&2].class_id, Some(12));
  }

  #[tokio::test]
  async fn an_id_nobody_knows_is_an_error() {
    let mut client = FakeClient::with_files(&[(1, 100, Some(6)), (2, 200, Some(6))]);
    client.hidden_until_call.insert(2, usize::MAX);
    client.unknown.push(2);

    let result = fetch_file_metas(&client, &manifest_files(&[(100, 1), (200, 2)])).await;

    assert!(result.is_err());
  }

  #[tokio::test]
  async fn a_missing_project_reports_the_affected_dependency() {
    let mut client = FakeClient::with_files(&[(1, 100, Some(6))]);
    client.hidden_until_call.insert(100, usize::MAX);
    client.unknown.push(100);
    let error = fetch_file_metas(&client, &manifest_files(&[(100, 1)]))
      .await
      .err()
      .unwrap();
    assert!(error.0.starts_with("CURSEFORGE_FILE_UNAVAILABLE:"));
    assert!(error.0.contains("100/1"));
  }

  #[tokio::test]
  async fn total_failure_is_an_error_without_one_request_per_file() {
    let entries: Vec<(u64, u64, Option<i32>)> = (1..=300).map(|i| (i, i + 10_000, None)).collect();
    let mut client = FakeClient::with_files(&entries);
    client.fail_everything = true;
    let manifest: Vec<(u64, u64)> = (1..=300).map(|i| (i + 10_000, i)).collect();

    let result = fetch_file_metas(&client, &manifest_files(&manifest)).await;

    assert!(result.is_err());
    let singles = client.single_calls.load(Ordering::SeqCst);
    assert!(
      singles <= SINGLE_FALLBACK_CONCURRENCY,
      "{singles} single requests"
    );
  }

  #[tokio::test]
  async fn no_files_means_no_requests() {
    let client = FakeClient::default();
    let metas = fetch_file_metas(&client, &[]).await.unwrap();
    assert!(metas.is_empty());
    assert_eq!(client.batch_calls.load(Ordering::SeqCst), 0);
  }

  fn meta(class_id: Option<i32>, download_url: Option<&str>) -> CurseForgeFileMeta {
    CurseForgeFileMeta {
      project_id: 1,
      class_id,
      download_url: download_url.map(String::from),
      file_name: "a b.jar".into(),
      file_length: Some(5),
      sha1: Some("abc".into()),
    }
  }

  fn listed(file_id: u64, required: bool) -> CurseForgeFiles {
    CurseForgeFiles {
      project_id: 1,
      file_id,
      required,
    }
  }

  #[test]
  fn optional_files_are_flagged_and_keyed_by_project() {
    let optional = build_download(
      Path::new("inst"),
      &listed(9, false),
      &meta(None, Some("https://x.test/a.jar")),
    )
    .unwrap();
    assert!(optional.optional);
    assert_eq!(optional.select_key, "curseforge:1");
    // A newer file of the same project is the same choice.
    let newer = build_download(
      Path::new("inst"),
      &CurseForgeFiles {
        file_id: 10,
        ..listed(9, false)
      },
      &meta(None, Some("https://x.test/b.jar")),
    )
    .unwrap();
    assert_eq!(newer.select_key, optional.select_key);

    let required = build_download(
      Path::new("inst"),
      &listed(9, true),
      &meta(None, Some("https://x.test/a.jar")),
    )
    .unwrap();
    assert!(!required.optional);
  }

  #[test]
  fn downloads_go_to_the_folder_of_their_class() {
    let root = Path::new("inst");
    for (class_id, folder) in [
      (Some(6), "mods"),
      (None, "mods"),
      (Some(12), "resourcepacks"),
      (Some(6945), "datapacks"),
      (Some(6552), "shaderpacks"),
      (Some(17), "saves"),
      (Some(4471), "mods"),
      (Some(0), "mods"),
    ] {
      let download = build_download(
        root,
        &listed(9, true),
        &meta(class_id, Some("https://x.test/a.jar")),
      )
      .unwrap();
      assert_eq!(download.param.dest, root.join(folder).join("a b.jar"));
      assert_eq!(download.param.sha1.as_deref(), Some("abc"));
      assert_eq!(download.size, Some(5));
    }
  }

  #[test]
  fn a_missing_download_url_falls_back_to_the_forge_cdn() {
    let download = build_download(
      Path::new("inst"),
      &listed(5_123_456, true),
      &meta(None, None),
    )
    .unwrap();
    assert_eq!(
      download.param.src.as_str(),
      "https://edge.forgecdn.net/files/5123/456/a%20b.jar"
    );
  }

  fn cache_test_path() -> std::path::PathBuf {
    std::env::temp_dir()
      .join(format!("ustbl-cf-meta-{}", uuid::Uuid::new_v4()))
      .join("curseforge_file_meta.json")
  }

  #[tokio::test]
  async fn a_second_lookup_is_served_from_the_cache_without_requests() {
    let path = cache_test_path();
    let client = FakeClient::with_files(&[(1, 100, Some(6)), (2, 200, Some(12))]);
    let files = manifest_files(&[(100, 1), (200, 2)]);

    let first = fetch_file_metas_cached(&client, &files, Some(&path))
      .await
      .unwrap();
    assert_eq!(first.cache_hits, 0);
    let calls = client.batch_calls.load(Ordering::SeqCst);
    assert!(calls > 0);

    let second = fetch_file_metas_cached(&client, &files, Some(&path))
      .await
      .unwrap();
    assert_eq!(second.cache_hits, 2);
    assert_eq!(client.batch_calls.load(Ordering::SeqCst), calls);
    assert_eq!(second.metas, first.metas);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
  }

  #[tokio::test]
  async fn only_files_missing_from_the_cache_are_requested() {
    let path = cache_test_path();
    let client =
      FakeClient::with_files(&[(1, 100, Some(6)), (2, 200, Some(12)), (3, 300, Some(6))]);

    fetch_file_metas_cached(&client, &manifest_files(&[(100, 1), (200, 2)]), Some(&path))
      .await
      .unwrap();
    client.batch_sizes.lock().unwrap().clear();

    let all = manifest_files(&[(100, 1), (200, 2), (300, 3)]);
    let result = fetch_file_metas_cached(&client, &all, Some(&path))
      .await
      .unwrap();

    assert_eq!(result.cache_hits, 2);
    assert_eq!(result.metas.len(), 3);
    // One file batch and one project batch, one id each.
    assert_eq!(*client.batch_sizes.lock().unwrap(), vec![1, 1]);

    let third = fetch_file_metas_cached(&client, &all, Some(&path))
      .await
      .unwrap();
    assert_eq!(third.cache_hits, 3);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
  }

  #[tokio::test]
  async fn a_corrupt_cache_is_ignored_and_rewritten() {
    let path = cache_test_path();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"\0\0 definitely not json").unwrap();
    let client = FakeClient::with_files(&[(1, 100, Some(6))]);
    let files = manifest_files(&[(100, 1)]);

    let first = fetch_file_metas_cached(&client, &files, Some(&path))
      .await
      .unwrap();
    assert_eq!(first.cache_hits, 0);
    assert_eq!(first.metas.len(), 1);

    let second = fetch_file_metas_cached(&client, &files, Some(&path))
      .await
      .unwrap();
    assert_eq!(second.cache_hits, 1);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
  }

  #[tokio::test]
  async fn answers_without_a_class_are_not_cached() {
    let path = cache_test_path();
    let client = FakeClient::with_files(&[(1, 100, None)]);
    let files = manifest_files(&[(100, 1)]);

    fetch_file_metas_cached(&client, &files, Some(&path))
      .await
      .unwrap();
    let second = fetch_file_metas_cached(&client, &files, Some(&path))
      .await
      .unwrap();

    assert_eq!(second.cache_hits, 0);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
  }

  #[tokio::test]
  async fn a_missing_file_does_not_discard_the_other_complete_answers() {
    let path = cache_test_path();
    let mut client = FakeClient::with_files(&[(1, 100, Some(6)), (2, 200, Some(12))]);
    client.hidden_until_call.insert(2, usize::MAX);
    client.unknown.push(2);
    let files = manifest_files(&[(100, 1), (200, 2)]);
    assert!(fetch_file_metas_cached(&client, &files, Some(&path))
      .await
      .is_err());
    let cache = FileMetaCache::load(&path);
    assert!(cache.get(1, 100).is_some());
    assert!(cache.get(2, 200).is_none());
    client.unknown.clear();
    let retry = fetch_file_metas_cached(&client, &files, Some(&path))
      .await
      .unwrap();
    assert_eq!(retry.cache_hits, 1);
    assert_eq!(retry.metas.len(), 2);
    let conflicting = manifest_files(&[(100, 1), (200, 1)]);
    assert!(fetch_file_metas_cached(&client, &conflicting, Some(&path))
      .await
      .is_err());
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
  }

  #[tokio::test]
  async fn a_failed_lookup_stores_nothing() {
    let path = cache_test_path();
    let mut client = FakeClient::with_files(&[(1, 100, Some(6))]);
    client.fail_everything = true;
    let files = manifest_files(&[(100, 1)]);

    assert!(fetch_file_metas_cached(&client, &files, Some(&path))
      .await
      .is_err());
    assert!(!path.exists());
  }

  #[tokio::test]
  async fn without_a_cache_path_everything_is_requested() {
    let client = FakeClient::with_files(&[(1, 100, Some(6))]);
    let files = manifest_files(&[(100, 1)]);

    let result = fetch_file_metas_cached(&client, &files, None)
      .await
      .unwrap();

    assert_eq!(result.cache_hits, 0);
    assert_eq!(result.metas.len(), 1);
  }
}
