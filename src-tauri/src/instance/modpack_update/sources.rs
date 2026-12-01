//! Where the next version of a followed modpack comes from.
//!
//! Modrinth and CurseForge publish an archive that is downloaded and read;
//! the campus platform publishes a manifest whose files are either remote or
//! stored in the platform's packs.

use super::diff::{FileKey, DISABLED_SUFFIX};
use super::optional::OptionalFile;
use super::packs::{AppTransport, PackSession};
use super::remote::{ComponentPack, FileSource, RemoteFile, RemoteModpack, UPDATE_DIR};
use crate::error::{USTBLError, USTBLResult};
use crate::file_error::AtPath;
use crate::instance::helpers::modpack::baseline::{
  canonical_loader_version, components_of_mmc_pack, hash_file, normalize_relative_path,
  BaselineLoader,
};
use crate::instance::helpers::modpack::curseforge::CurseForgeManifest;
use crate::instance::helpers::modpack::misc::{
  list_override_entries, parse_platform_manifest, ManifestBox, ModpackDownload, ModpackManifest,
};
use crate::instance::helpers::modpack::multimc::profile::{safe_relative, PackFiles, ZipFiles};
use crate::instance::helpers::modpack::multimc::MultiMcManifest;
use crate::instance::models::misc::{
  InstanceError, InstanceOrigin, ModLoaderType, OriginPlatform, PackFormat,
};
use crate::resource::commands::fetch_resource_version_packs;
use crate::resource::models::{
  OtherResourceFileInfo, OtherResourceSource, OtherResourceVersionPackQuery,
};
use crate::tasks::download::{DownloadParam, DownloadTransferOptions};
use serde::Deserialize;
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};
use url::Url;

pub const CAMPUS_API: &str = "https://www.ustb.world/api/modpacks";
const ALL_FILTER: &str = "All";

#[derive(Debug, Clone)]
pub enum Payload {
  /// A Modrinth or CurseForge modpack archive.
  Archive { url: String, sha1: String },
  /// A campus version, manifest included.
  Campus(Box<CampusVersion>),
}

#[derive(Debug, Clone)]
pub struct LatestVersion {
  pub version_id: String,
  pub label: String,
  pub payload: Option<Payload>,
}

impl LatestVersion {
  /// The archive sha1 and download url of an Archive payload.
  pub fn archive_ref(&self) -> Option<(&str, &str)> {
    match &self.payload {
      Some(Payload::Archive { url, sha1 }) => Some((sha1, url)),
      _ => None,
    }
  }
}

pub fn loader_slug(loader: ModLoaderType) -> Option<&'static str> {
  match loader {
    ModLoaderType::Unknown => Some("vanilla"),
    ModLoaderType::Fabric => Some("fabric"),
    ModLoaderType::Forge => Some("forge"),
    ModLoaderType::LegacyForge => Some("legacyforge"),
    ModLoaderType::NeoForge => Some("neoforge"),
    ModLoaderType::LiteLoader | ModLoaderType::Quilt => None,
  }
}

fn loader_from_slug(slug: &str) -> Option<ModLoaderType> {
  match slug {
    "vanilla" => Some(ModLoaderType::Unknown),
    "fabric" => Some(ModLoaderType::Fabric),
    "forge" => Some(ModLoaderType::Forge),
    "legacyforge" => Some(ModLoaderType::LegacyForge),
    "neoforge" => Some(ModLoaderType::NeoForge),
    _ => None,
  }
}

/// Platform file listings name the loader loosely; a file without a loader
/// matches everything and is checked against its manifest after download.
fn loader_matches(listed: Option<&str>, wanted: ModLoaderType) -> bool {
  let Some(listed) = listed.map(str::trim).filter(|s| !s.is_empty()) else {
    return true;
  };
  let listed = listed.to_lowercase();
  match wanted {
    ModLoaderType::Forge | ModLoaderType::LegacyForge => listed == "forge",
    other => loader_slug(other) == Some(listed.as_str()),
  }
}

/// The file to update to, if any. The newest listed file wins regardless of its
/// release channel; nothing newer than the current file means nothing to do.
/// Files flagged `update_excluded` (Modrinth additional files, CurseForge server
/// packs) are not candidates.
pub fn select_update(
  items: Vec<OtherResourceFileInfo>,
  loader: ModLoaderType,
  current_id: &str,
) -> Option<OtherResourceFileInfo> {
  let candidates: Vec<OtherResourceFileInfo> = items
    .into_iter()
    .filter(|item| !item.update_excluded && loader_matches(item.loader.as_deref(), loader))
    .collect();
  let best = candidates
    .iter()
    .max_by(|a, b| a.file_date.cmp(&b.file_date))?;
  if best.file_id == current_id {
    return None;
  }
  if let Some(current) = candidates.iter().find(|item| item.file_id == current_id) {
    if current.file_date >= best.file_date {
      return None;
    }
  }
  Some(best.clone())
}

// ---- campus -----------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct CampusVersion {
  pub id: i64,
  pub version_number: String,
  pub game_version: String,
  pub loader_type: String,
  pub loader_version: String,
  pub manifest: CampusManifest,
}

/// A line of the project listing: its newest version, without the manifest.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CampusLine {
  pub id: i64,
  pub version_number: String,
  pub game_version: String,
  pub loader_type: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CampusProject {
  #[serde(default)]
  pub id: i64,
  #[serde(default)]
  pub slug: String,
  pub lines: Vec<CampusLine>,
}

/// The only manifest format the client reads.
pub const MANIFEST_FORMAT: &str = "ustbl.modpack/3";

#[derive(Debug, Clone, Deserialize)]
pub struct CampusManifest {
  pub format: String,
  pub files: Vec<CampusFile>,
  /// Publish rules: the grey (ignore) and red (delete) entries of the tree.
  #[serde(default)]
  pub rules: Vec<CampusRule>,
  /// Everything a component-profile pack needs to be rebuilt.
  #[serde(default)]
  pub components: Option<CampusComponents>,
}

/// One publish rule. `kind` is `dir` or `file`, `state` `ignore` or `delete`.
#[derive(Debug, Clone, Deserialize)]
pub struct CampusRule {
  pub path: String,
  pub kind: String,
  pub state: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CampusComponents {
  /// `mmc-pack.json` as published, component flags included.
  #[serde(rename = "mmcPack")]
  pub mmc_pack: serde_json::Value,
  #[serde(rename = "instanceCfg", default)]
  pub instance_cfg: BTreeMap<String, String>,
  #[serde(default)]
  pub patches: Vec<CampusComponentPatch>,
  #[serde(default)]
  pub libraries: Vec<CampusComponentLibrary>,
}

/// A patch file the pack ships itself, stored in the packs (`blob` is its sha1).
#[derive(Debug, Clone, Deserialize)]
pub struct CampusComponentPatch {
  pub uid: String,
  pub blob: String,
  pub size: u64,
}

/// A library the pack ships itself (`libraries/<name>`), stored in the packs.
#[derive(Debug, Clone, Deserialize)]
pub struct CampusComponentLibrary {
  pub path: String,
  pub blob: String,
  pub size: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CampusFile {
  pub path: String,
  pub size: u64,
  pub sha1: String,
  #[serde(default)]
  pub env: CampusEnv,
  pub source: CampusSource,
  #[serde(default)]
  pub disabled: bool,
  #[serde(default)]
  pub once: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CampusEnv {
  #[serde(default = "required")]
  pub client: String,
}

impl Default for CampusEnv {
  fn default() -> Self {
    Self { client: required() }
  }
}

fn required() -> String {
  "required".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct CampusSource {
  pub kind: String,
  pub url: Option<String>,
}

pub(super) fn plain_download(url: &str) -> USTBLResult<Box<DownloadParam>> {
  Ok(Box::new(DownloadParam {
    src: Url::parse(url).map_err(|_| InstanceError::ModpackUpdateRemoteInvalid)?,
    dest: PathBuf::new(),
    filename: None,
    sha1: None,
    custom_headers: None,
    transfer_options: DownloadTransferOptions::resumable(Vec::new(), 5),
  }))
}

fn is_sha1(value: &str) -> bool {
  value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A patch or library of a component profile. Like every other file it is an
/// object in the platform's packs.
fn pack_file(
  name: String,
  blob: &str,
  size: u64,
  packs: &Arc<PackSession>,
) -> USTBLResult<RemoteFile> {
  if !is_sha1(blob) {
    return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
  }
  Ok(RemoteFile {
    path: name,
    source: FileSource::Pack(packs.clone()),
    key: FileKey {
      sha1: blob.to_lowercase(),
      size,
    },
    disabled: false,
    once: false,
  })
}

fn component_pack(
  components: &CampusComponents,
  packs: &Arc<PackSession>,
) -> USTBLResult<ComponentPack> {
  let mut files = Vec::new();
  for patch in &components.patches {
    files.push(pack_file(
      format!("patches/{}.json", patch.uid),
      &patch.blob,
      patch.size,
      packs,
    )?);
  }
  for library in &components.libraries {
    files.push(pack_file(
      library.path.clone(),
      &library.blob,
      library.size,
      packs,
    )?);
  }
  Ok(ComponentPack {
    mmc_pack: components.mmc_pack.clone(),
    instance_cfg: components.instance_cfg.clone(),
    files,
  })
}

/// Turn a campus version into the platform independent description. Files the
/// client does not use are left out; files in packs are read through `packs`.
/// Only `ustbl.modpack/3` manifests are read at all: anything older has no
/// rules and no file attributes the client could trust.
pub fn campus_remote(
  version: &CampusVersion,
  packs: &Arc<PackSession>,
) -> USTBLResult<RemoteModpack> {
  if version.manifest.format != MANIFEST_FORMAT {
    return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
  }
  let loader_type =
    loader_from_slug(&version.loader_type).ok_or(InstanceError::ModpackUpdateRemoteInvalid)?;
  let mut files = Vec::new();
  for file in &version.manifest.files {
    if file.env.client == "unsupported" {
      continue;
    }
    let source = match (file.source.kind.as_str(), &file.source.url) {
      ("remote", Some(url)) => FileSource::Download(plain_download(url)?),
      ("pack", _) if is_sha1(&file.sha1) => FileSource::Pack(packs.clone()),
      _ => return Err(InstanceError::ModpackUpdateRemoteInvalid.into()),
    };
    files.push(RemoteFile {
      path: normalize_relative_path(&file.path),
      key: FileKey {
        sha1: file.sha1.to_lowercase(),
        size: file.size,
      },
      source,
      disabled: file.disabled,
      once: file.once,
    });
  }
  let mut rules = Vec::new();
  for rule in &version.manifest.rules {
    let kind = match rule.kind.as_str() {
      "dir" => super::remote::RuleKind::Dir,
      "file" => super::remote::RuleKind::File,
      _ => return Err(InstanceError::ModpackUpdateRemoteInvalid.into()),
    };
    let state = match rule.state.as_str() {
      "ignore" => super::remote::RuleState::Ignore,
      "delete" => super::remote::RuleState::Delete,
      _ => return Err(InstanceError::ModpackUpdateRemoteInvalid.into()),
    };
    rules.push(super::remote::RemoteRule {
      path: normalize_relative_path(&rule.path),
      kind,
      state,
    });
  }
  Ok(RemoteModpack {
    version_id: version.id.to_string(),
    label: version.version_number.clone(),
    game_version: version.game_version.clone(),
    loader: BaselineLoader {
      loader_type,
      version: canonical_loader_version(loader_type, &version.loader_version),
    },
    components: version
      .manifest
      .components
      .as_ref()
      .map(|components| components_of_mmc_pack(&components.mmc_pack)),
    component_pack: version
      .manifest
      .components
      .as_ref()
      .map(|components| component_pack(components, packs))
      .transpose()?,
    recommended_memory_mb: None,
    files,
    rules,
    rules_manifest: true,
    disabled_authoritative: true,
    optional: Vec::new(),
    path_index: Arc::new(std::sync::OnceLock::new()),
  })
}

// ---- archives ---------------------------------------------------------------

/// A version's parsed remote, cached under the update folder. The archive of
/// an Archive version is also kept next to it; a hit skips re-downloading,
/// re-hashing and re-parsing it.
const REMOTE_CACHE_SCHEMA: u32 = 2;

fn remote_cache_path(root: &Path, version_id: &str) -> PathBuf {
  remote_dir(root).join(format!("{version_id}.remote.json"))
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteCache {
  pub schema: u32,
  pub platform: OriginPlatform,
  pub version_id: String,
  /// Sha1 and size of the archive the remote was parsed from, Archive only.
  pub archive_sha1: Option<String>,
  pub archive_size: Option<u64>,
  /// The instance root the `DownloadParam.dest` paths were built against.
  pub root: PathBuf,
  pub remote: super::remote::StoredRemoteModpack,
}

impl RemoteCache {
  pub fn new(
    origin: &InstanceOrigin,
    root: &Path,
    remote: &RemoteModpack,
    archive: Option<(&str, u64)>,
  ) -> Self {
    Self {
      schema: REMOTE_CACHE_SCHEMA,
      platform: origin.platform,
      version_id: remote.version_id.clone(),
      archive_sha1: archive.map(|(sha1, _)| sha1.to_string()),
      archive_size: archive.map(|(_, size)| size),
      root: root.to_path_buf(),
      remote: super::remote::StoredRemoteModpack::from(remote),
    }
  }

  /// Whether this cache describes `version` fetched into `root` again. An
  /// Archive cache additionally needs its archive, still there with the same
  /// size (overrides are read from it).
  pub fn matches(&self, origin: &InstanceOrigin, root: &Path, version: &LatestVersion) -> bool {
    if self.schema != REMOTE_CACHE_SCHEMA
      || self.platform != origin.platform
      || self.version_id != version.version_id
      || self.root != root
    {
      return false;
    }
    match (
      version.archive_ref(),
      &self.archive_sha1,
      &self.archive_size,
    ) {
      (Some((sha1, _)), Some(cached_sha1), Some(cached_size)) => {
        if cached_sha1 != sha1 {
          return false;
        }
        let path = archive_path(root, sha1);
        fs::metadata(&path)
          .map(|meta| meta.len() == *cached_size)
          .unwrap_or(false)
      }
      (None, None, None) => true,
      _ => false,
    }
  }
}

/// The archive of an Archive payload: its sha1 and the path it is kept at.
pub(crate) fn archive_path(root: &Path, sha1: &str) -> PathBuf {
  remote_dir(root).join(format!("{sha1}.zip"))
}

/// The archive of an Archive payload, when it is on disk. The update has just
/// downloaded and verified it by the time it asks.
pub fn downloaded_archive(root: &Path, latest: &LatestVersion) -> Option<PathBuf> {
  let (sha1, _) = latest.archive_ref()?;
  let path = archive_path(root, sha1);
  (super::ensure_path(root, &path).is_ok() && path.is_file()).then_some(path)
}

/// The cache of `version`, when one exists that describes it fetched into `root`.
pub fn matching_remote_cache(
  origin: &InstanceOrigin,
  root: &Path,
  version: &LatestVersion,
) -> Option<RemoteCache> {
  let path = remote_cache_path(root, &version.version_id);
  super::ensure_path(root, &path).ok()?;
  let bytes = fs::read(path).ok()?;
  let cache: RemoteCache = serde_json::from_slice(&bytes).ok()?;
  (cache.matches(origin, root, version)
    && !cache.remote.has_listed_files()
    && cache.remote.cached_files_present())
  .then_some(cache)
}

pub fn load_remote_cache(
  app: &AppHandle,
  origin: &InstanceOrigin,
  root: &Path,
  version: &LatestVersion,
) -> Option<RemoteModpack> {
  let cache = matching_remote_cache(origin, root, version)?;
  Some(RemoteModpack::from_stored(cache.remote, |version_id| {
    PackSession::new(AppTransport::new(app.clone()), version_id)
  }))
}

pub fn write_remote_cache(root: &Path, cache: &RemoteCache) -> std::io::Result<()> {
  let path = remote_cache_path(root, &cache.version_id);
  super::ensure_path(root, &path)?;
  if let Some(parent) = path.parent() {
    super::ensure_path(root, parent)?;
    fs::create_dir_all(parent)?;
  }
  let temp = path.with_extension("json.tmp");
  super::ensure_path(root, &temp)?;
  fs::write(&temp, serde_json::to_vec_pretty(cache)?)?;
  fs::rename(temp, path)
}

/// SHA-1 and size of one entry of an open archive, streamed.
fn hash_zip_entry(
  zip: &mut zip::ZipArchive<File>,
  archive: &Path,
  entry: &str,
) -> USTBLResult<FileKey> {
  let mut source = zip.by_name(entry)?;
  let mut hasher = Sha1::new();
  let mut buffer = vec![0u8; 64 * 1024];
  let mut size = 0u64;
  loop {
    let read = source.read(&mut buffer).at(archive)?;
    if read == 0 {
      break;
    }
    hasher.update(&buffer[..read]);
    size += read as u64;
  }
  Ok(FileKey {
    sha1: hex::encode(hasher.finalize()),
    size,
  })
}

/// Downloaded files first, then overrides: an override wins over a download of
/// the same path, matching what a fresh install does.
///
/// Paths that differ only in case land on the same file on Windows. When they
/// carry the same content (GTNH 2.8.4 ships four such pairs) one of them is
/// kept; when the content differs both stay and `validate` refuses the pack.
pub fn merge_files(downloads: Vec<RemoteFile>, overrides: Vec<RemoteFile>) -> Vec<RemoteFile> {
  let mut by_path = BTreeMap::new();
  for file in downloads.into_iter().chain(overrides) {
    by_path.insert(file.path.clone(), file);
  }
  let mut kept: BTreeMap<String, usize> = BTreeMap::new();
  let mut files: Vec<RemoteFile> = Vec::with_capacity(by_path.len());
  for file in by_path.into_values() {
    let lowered = file.path.to_lowercase();
    if let Some(&index) = kept.get(&lowered) {
      let first = &files[index];
      if first.key == file.key && first.disabled == file.disabled {
        log::warn!(
          "modpack ships {} and {} with the same content; keeping the first",
          first.path,
          file.path
        );
        continue;
      }
    } else {
      kept.insert(lowered, files.len());
    }
    files.push(file);
  }
  files
}

/// Read the `.disabled` files of a platform archive. A mod under `mods/` named
/// `x.jar.disabled` is the disabled mod `mods/x.jar`; where the pack carries
/// both spellings the enabled one stays. A `.disabled` file anywhere else is
/// dropped: the engine owns that suffix only for mods.
fn read_disabled_mods(
  downloads: Vec<RemoteFile>,
  overrides: Vec<RemoteFile>,
) -> (Vec<RemoteFile>, Vec<RemoteFile>) {
  fn fold(files: Vec<RemoteFile>) -> Vec<RemoteFile> {
    files
      .into_iter()
      .filter_map(|mut file| {
        let lowered = file.path.to_lowercase();
        if !lowered.ends_with(DISABLED_SUFFIX) {
          return Some(file);
        }
        if lowered.starts_with("mods/") && lowered.len() > "mods/".len() + DISABLED_SUFFIX.len() {
          file.path.truncate(file.path.len() - DISABLED_SUFFIX.len());
          file.disabled = true;
          Some(file)
        } else {
          log::warn!(
            "skipping modpack file outside mods/ with a .disabled suffix: {}",
            file.path
          );
          None
        }
      })
      .collect()
  }
  let (downloads, overrides) = (fold(downloads), fold(overrides));
  let enabled: std::collections::HashSet<String> = downloads
    .iter()
    .chain(&overrides)
    .filter(|file| !file.disabled)
    .map(|file| file.path.to_lowercase())
    .collect();
  let keep_enabled = |files: Vec<RemoteFile>| -> Vec<RemoteFile> {
    files
      .into_iter()
      .filter(|file| {
        let shadowed = file.disabled && enabled.contains(&file.path.to_lowercase());
        if shadowed {
          log::warn!(
            "modpack carries both {0} and {0}{DISABLED_SUFFIX}; keeping the enabled one",
            file.path
          );
        }
        !shadowed
      })
      .collect()
  };
  (keep_enabled(downloads), keep_enabled(overrides))
}

/// Read a downloaded Modrinth or CurseForge archive.
pub async fn remote_from_archive(
  app: &AppHandle,
  archive: &Path,
  root: &Path,
  instance_name: &str,
  origin: &InstanceOrigin,
  latest: &LatestVersion,
) -> USTBLResult<RemoteModpack> {
  let file = File::open(archive)?;
  let manifest = parse_platform_manifest(&file)?;
  remote_from_manifest(app, &manifest, archive, root, instance_name, origin, latest).await
}

async fn remote_from_manifest(
  app: &AppHandle,
  manifest: &ManifestBox,
  archive: &Path,
  root: &Path,
  instance_name: &str,
  origin: &InstanceOrigin,
  latest: &LatestVersion,
) -> USTBLResult<RemoteModpack> {
  let line = manifest_line(manifest, origin)?;
  let downloads = manifest.get_download_params(app, root).await?;
  remote_from_downloads(
    manifest,
    line,
    downloads,
    |param| download_param(app, param),
    archive,
    root,
    instance_name,
    latest,
  )
  .await
}

#[allow(clippy::too_many_arguments)]
async fn remote_from_downloads<F, Fut>(
  manifest: &ManifestBox,
  line: (String, BaselineLoader),
  downloads: Vec<ModpackDownload>,
  fetch: F,
  archive: &Path,
  root: &Path,
  instance_name: &str,
  latest: &LatestVersion,
) -> USTBLResult<RemoteModpack>
where
  F: Fn(DownloadParam) -> Fut,
  Fut: std::future::Future<Output = USTBLResult<()>>,
{
  let facts = facts_of(manifest, line, downloads, fetch, root).await?;
  let overrides = hash_overrides(archive, &facts, instance_name).await?;
  Ok(assemble_remote(latest, facts, overrides))
}

/// The files the archive's override directories contribute, hashed in place.
async fn hash_overrides(
  archive: &Path,
  facts: &ArchiveFacts,
  instance_name: &str,
) -> USTBLResult<Vec<RemoteFile>> {
  let hashing_started = std::time::Instant::now();
  let overrides_paths = facts.overrides_paths.clone();
  let (archive_path, name) = (archive.to_path_buf(), instance_name.to_string());
  let overrides = tokio::task::spawn_blocking(move || -> USTBLResult<Vec<RemoteFile>> {
    let file = File::open(&archive_path)?;
    let entries = list_override_entries(&file, &overrides_paths, &name)?;
    // One open archive for every entry, not one per entry.
    let mut zip = zip::ZipArchive::new(file)?;
    entries
      .into_iter()
      .map(|(path, entry)| {
        Ok(RemoteFile {
          key: hash_zip_entry(&mut zip, &archive_path, &entry)?,
          path,
          source: FileSource::ArchiveEntry {
            archive: archive_path.clone(),
            entry,
          },
          disabled: false,
          once: false,
        })
      })
      .collect()
  })
  .await
  .map_err(|e| USTBLError(e.to_string()))??;
  log::info!(
    "modpack archive overrides: {} files hashed elapsed_ms={}",
    overrides.len(),
    hashing_started.elapsed().as_millis()
  );
  Ok(overrides)
}

/// What a picked archive turned out to be.
enum LocalPack {
  /// Modrinth or CurseForge: the manifest lists downloads, the overrides ship the rest.
  Platform(ManifestBox),
  /// MultiMC: a component chain plus the files of its game folder.
  MultiMc(ArchiveFacts, ComponentPack),
}

impl LocalPack {
  fn open(archive: &Path) -> USTBLResult<Self> {
    let file = File::open(archive)?;
    if let Ok(manifest) = parse_platform_manifest(&file) {
      // The formats name these loaders, the engine installs neither.
      if matches!(
        declared_loader(manifest.as_ref())?.0,
        ModLoaderType::Quilt | ModLoaderType::LiteLoader
      ) {
        return Err(InstanceError::UnsupportedModLoader.into());
      }
      return Ok(Self::Platform(manifest));
    }
    drop(file);
    let (facts, pack) = multimc_pack(archive)?;
    Ok(Self::MultiMc(facts, pack))
  }
}

/// Whether the engine can install the archive, by the same reading the install
/// starts with. Lets the import dialog refuse a pack before an instance exists.
pub async fn check_local_archive(archive: &Path) -> USTBLResult<()> {
  let archive = archive.to_path_buf();
  tokio::task::spawn_blocking(move || LocalPack::open(&archive).map(|_| ()))
    .await
    .map_err(|e| USTBLError(e.to_string()))?
}

/// What updating a local import with a picked archive needs to know about it.
pub struct LocalPackFacts {
  pub format: PackFormat,
  pub game_version: String,
}

/// Read a picked archive the way the install does and say which format it is
/// and which Minecraft version it names.
pub async fn local_pack_facts(archive: &Path) -> USTBLResult<LocalPackFacts> {
  let archive = archive.to_path_buf();
  tokio::task::spawn_blocking(move || {
    Ok(match LocalPack::open(&archive)? {
      LocalPack::Platform(manifest) => LocalPackFacts {
        format: platform_format(&archive),
        game_version: manifest.get_client_version()?,
      },
      LocalPack::MultiMc(facts, _) => LocalPackFacts {
        format: PackFormat::MultiMc,
        game_version: facts.game_version,
      },
    })
  })
  .await
  .map_err(|e| USTBLError(e.to_string()))?
}

/// The format of an archive the install can read, without reading its files.
/// `None` when it is none of the three.
pub fn detect_pack_format(archive: &Path) -> Option<PackFormat> {
  let file = File::open(archive).ok()?;
  if parse_platform_manifest(&file).is_ok() {
    return Some(platform_format(archive));
  }
  MultiMcManifest::from_archive(&file)
    .ok()
    .map(|_| PackFormat::MultiMc)
}

/// Which platform's manifest `parse_platform_manifest` reads from the archive;
/// it tries CurseForge first.
fn platform_format(archive: &Path) -> PackFormat {
  let curseforge =
    File::open(archive).is_ok_and(|file| CurseForgeManifest::from_archive(&file).is_ok());
  if curseforge {
    PackFormat::CurseForge
  } else {
    PackFormat::Modrinth
  }
}

/// Read a modpack archive the user picked from disk. A Modrinth or CurseForge
/// pack is described like a downloaded one; a MultiMC pack becomes a component
/// pack plus the files of its game folder.
pub async fn local_remote(
  app: &AppHandle,
  archive: &Path,
  root: &Path,
  instance_name: &str,
  origin: &InstanceOrigin,
  latest: &LatestVersion,
) -> USTBLResult<RemoteModpack> {
  let pack = tokio::task::spawn_blocking({
    let archive = archive.to_path_buf();
    move || LocalPack::open(&archive)
  })
  .await
  .map_err(|e| USTBLError(e.to_string()))??;
  match pack {
    LocalPack::Platform(manifest) => {
      remote_from_manifest(app, &manifest, archive, root, instance_name, origin, latest).await
    }
    LocalPack::MultiMc(facts, pack) => {
      multimc_remote(facts, pack, archive, instance_name, latest).await
    }
  }
}

async fn multimc_remote(
  facts: ArchiveFacts,
  pack: ComponentPack,
  archive: &Path,
  instance_name: &str,
  latest: &LatestVersion,
) -> USTBLResult<RemoteModpack> {
  let overrides = hash_overrides(archive, &facts, instance_name).await?;
  let mut remote = assemble_remote(latest, facts, overrides);
  remote.components = Some(components_of_mmc_pack(&pack.mmc_pack));
  remote.component_pack = Some(pack);
  Ok(remote)
}
/// What a MultiMC archive says: the game and loader its component chain
/// names, and the chain itself with the patches and libraries it ships.
/// Nothing is resolved here; the chain is resolved when it is restored.
fn multimc_pack(archive: &Path) -> USTBLResult<(ArchiveFacts, ComponentPack)> {
  let file = File::open(archive)?;
  let manifest = MultiMcManifest::from_archive(&file)?;
  let game_version = manifest.get_client_version()?;
  let (loader_type, loader_version) = declared_loader(&manifest)?;
  let mmc_pack: Value = serde_json::from_slice(
    &ZipFiles::new(&file, &manifest.base_path)?.read("mmc-pack.json", 4 << 20)?,
  )?;

  let mut zip = zip::ZipArchive::new(&file)?;
  let mut pack_files = Vec::new();
  for index in 0..zip.len() {
    let (name, symlink) = {
      let entry = zip.by_index(index)?;
      if !entry.is_file() {
        continue;
      }
      (
        entry.name()?.into_owned(),
        entry.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000),
      )
    };
    let Some(relative) = name.strip_prefix(&manifest.base_path) else {
      continue;
    };
    if !relative.starts_with("patches/") && !relative.starts_with("libraries/") {
      continue;
    }
    if symlink || safe_relative(relative).is_err() {
      log::warn!("modpack archive: skipped unusable component file {name}");
      continue;
    }
    let mut source = zip.by_name(&name)?;
    let mut hasher = Sha1::new();
    let size = std::io::copy(&mut source, &mut hasher).at(archive)?;
    pack_files.push(RemoteFile {
      path: relative.to_string(),
      key: FileKey {
        sha1: hex::encode(hasher.finalize()),
        size,
      },
      source: FileSource::ArchiveEntry {
        archive: archive.to_path_buf(),
        entry: name,
      },
      disabled: false,
      once: false,
    });
  }

  Ok((
    ArchiveFacts {
      game_version,
      loader: BaselineLoader {
        loader_type,
        version: loader_version,
      },
      overrides_paths: manifest.get_overrides_paths(),
      downloads: Vec::new(),
      // A MultiMC pack's recommendation is in its `instance.cfg`.
      recommended_memory_mb: None,
      optional: Vec::new(),
    },
    ComponentPack {
      mmc_pack,
      instance_cfg: manifest.cfg.into_iter().collect(),
      files: pack_files,
    },
  ))
}

/// What a platform archive's manifest says, independent of how its overrides
/// are read: the same for a downloaded archive and for one read through byte
/// ranges.
pub struct ArchiveFacts {
  pub game_version: String,
  pub loader: BaselineLoader,
  /// Archive directories holding overrides, in layering order.
  pub overrides_paths: Vec<String>,
  /// Files the manifest asks to download, with the platform's hash and size.
  pub downloads: Vec<RemoteFile>,
  /// Memory in MiB the manifest recommends, if it says.
  pub recommended_memory_mb: Option<u32>,
  /// The downloads the pack author marked optional.
  pub optional: Vec<OptionalFile>,
}

/// How many hash-less files are fetched at once while the remote is built.
const HASHLESS_CONCURRENCY: usize = 8;

/// Where a file the manifest gave no hash or size for is kept once fetched.
fn hashless_cache_path(root: &Path, url: &str, relative: &str) -> PathBuf {
  let name = hex::encode(Sha1::digest(format!("{url}\n{relative}").as_bytes()));
  remote_dir(root).join("files").join(name)
}

/// Turn the downloads a manifest asks for into remote files. A download with a
/// hash and size is described as is. One without is fetched now, into the
/// remote cache, and hashed, so that it compares and installs like any other
/// file: its key is only known afterwards. A file already fetched by an
/// earlier call is reused, which keeps a preview and the apply on one key.
async fn download_files<F, Fut>(
  root: &Path,
  downloads: Vec<ModpackDownload>,
  fetch: F,
) -> USTBLResult<Vec<RemoteFile>>
where
  F: Fn(DownloadParam) -> Fut,
  Fut: std::future::Future<Output = USTBLResult<()>>,
{
  use futures::stream::{StreamExt, TryStreamExt};

  let mut files = Vec::new();
  let mut hashless = Vec::new();
  for download in downloads {
    let Ok(relative) = download.param.dest.strip_prefix(root) else {
      continue;
    };
    let path = normalize_relative_path(&relative.to_string_lossy());
    match (download.param.sha1.clone(), download.size) {
      (Some(sha1), Some(size)) => files.push(RemoteFile {
        path,
        key: FileKey {
          sha1: sha1.to_lowercase(),
          size,
        },
        source: FileSource::Download(Box::new(download.param)),
        disabled: false,
        once: false,
      }),
      _ => hashless.push((path, download.param)),
    }
  }
  if hashless.is_empty() {
    return Ok(files);
  }
  log::info!(
    "modpack archive: fetching {} files that carry no hash or size",
    hashless.len()
  );
  let fetch = &fetch;
  let fetched: Vec<RemoteFile> = futures::stream::iter(hashless)
    .map(|(path, param)| async move {
      let cached = hashless_cache_path(root, param.src.as_str(), &path);
      fetch_hashless(root, &cached, param, fetch)
        .await
        .map(|key| RemoteFile {
          path,
          key,
          source: FileSource::Cached { path: cached },
          disabled: false,
          once: false,
        })
    })
    .buffer_unordered(HASHLESS_CONCURRENCY)
    .try_collect()
    .await?;
  files.extend(fetched);
  Ok(files)
}

/// Make sure `cached` holds the file of `param` and return its key. The
/// download is written under another name and moved into place whole, like an
/// archive. The manifest's hash, when it has one, is still checked.
async fn fetch_hashless<F, Fut>(
  root: &Path,
  cached: &Path,
  mut param: DownloadParam,
  fetch: &F,
) -> USTBLResult<FileKey>
where
  F: Fn(DownloadParam) -> Fut,
  Fut: std::future::Future<Output = USTBLResult<()>>,
{
  let expected = param.sha1.as_ref().map(|sha1| sha1.to_lowercase());
  super::ensure_path(root, cached)?;
  let part = part_path(cached);
  super::ensure_path(root, &part)?;
  let hash = |path: PathBuf| async move {
    tokio::task::spawn_blocking(move || hash_file(&path))
      .await
      .map_err(|e| USTBLError(e.to_string()))
  };
  if let Ok(Ok((sha1, size))) = hash(cached.to_path_buf()).await {
    if expected.as_ref().is_none_or(|expected| *expected == sha1) {
      return Ok(FileKey { sha1, size });
    }
  }
  remove_parts_of(root, cached);
  param.dest = part.clone();
  if let Err(error) = fetch(param).await {
    let _ = fs::remove_file(&part);
    return Err(error);
  }
  let key = match hash(part.clone()).await? {
    Ok((sha1, size)) => FileKey { sha1, size },
    Err(error) => {
      let _ = fs::remove_file(&part);
      return Err(USTBLError(error.to_string()));
    }
  };
  super::ensure_path(root, &part)?;
  super::ensure_path(root, cached)?;
  fs::rename(&part, cached).at_in(&part, root)?;
  Ok(key)
}

/// The loader a manifest declares. A pack that declares none is vanilla; a
/// loader the format names but the launcher cannot install is an error.
fn declared_loader(manifest: &dyn ModpackManifest) -> USTBLResult<(ModLoaderType, String)> {
  manifest
    .get_mod_loader_type_version()
    .map(|(loader_type, version)| (loader_type, canonical_loader_version(loader_type, &version)))
    .or_else(|error| {
      if error.0 == InstanceError::ModpackManifestParseError.to_string() {
        Ok((ModLoaderType::Unknown, String::new()))
      } else {
        Err(error)
      }
    })
}

/// The game and loader a manifest declares, when they are the followed line's.
/// Checked before anything is looked up or fetched for the pack.
fn manifest_line(
  manifest: &ManifestBox,
  origin: &InstanceOrigin,
) -> USTBLResult<(String, BaselineLoader)> {
  let game_version = manifest.get_client_version()?;
  let (loader_type, version) = declared_loader(manifest.as_ref())?;
  if game_version != origin.game_version
    || (loader_type != origin.loader_type && !origin.version_id.is_empty())
  {
    return Err(InstanceError::ModpackUpdateLineMismatch.into());
  }
  Ok((
    game_version,
    BaselineLoader {
      loader_type,
      version,
    },
  ))
}

/// Check the manifest against the followed line and look up its downloads.
pub async fn archive_facts(
  app: &AppHandle,
  manifest: &ManifestBox,
  root: &Path,
  origin: &InstanceOrigin,
) -> USTBLResult<ArchiveFacts> {
  let line = manifest_line(manifest, origin)?;
  let params_started = std::time::Instant::now();
  let downloads = manifest.get_download_params(app, root).await?;
  let facts = facts_of(
    manifest,
    line,
    downloads,
    |param| download_param(app, param),
    root,
  )
  .await?;
  log::info!(
    "modpack archive files: {} downloads, platform lookup elapsed_ms={}",
    facts.downloads.len(),
    params_started.elapsed().as_millis()
  );
  Ok(facts)
}

async fn facts_of<F, Fut>(
  manifest: &ManifestBox,
  (game_version, loader): (String, BaselineLoader),
  downloads: Vec<ModpackDownload>,
  fetch: F,
  root: &Path,
) -> USTBLResult<ArchiveFacts>
where
  F: Fn(DownloadParam) -> Fut,
  Fut: std::future::Future<Output = USTBLResult<()>>,
{
  // The same list the install dialog offers, so the picks made there apply.
  let optional = super::optional_list::optional_of_downloads(&downloads, root);
  Ok(ArchiveFacts {
    game_version,
    loader,
    overrides_paths: manifest.get_overrides_paths(),
    downloads: download_files(root, downloads, fetch).await?,
    recommended_memory_mb: manifest.recommended_memory_mb(),
    optional,
  })
}
/// The remote of a platform archive from its manifest facts and the files its
/// overrides contribute.
pub fn assemble_remote(
  latest: &LatestVersion,
  facts: ArchiveFacts,
  overrides: Vec<RemoteFile>,
) -> RemoteModpack {
  let (downloads, overrides) = read_disabled_mods(facts.downloads, overrides);
  // A download the pack ships as `x.jar.disabled` is listed as `x.jar` now.
  let optional = facts
    .optional
    .into_iter()
    .map(|mut file| {
      file.path = super::optional::without_disabled_suffix(file.path);
      file
    })
    .filter(|file| {
      downloads
        .iter()
        .any(|download| download.path.eq_ignore_ascii_case(&file.path))
    })
    .collect();
  RemoteModpack {
    version_id: latest.version_id.clone(),
    label: latest.label.clone(),
    game_version: facts.game_version,
    loader: facts.loader,
    components: None,
    component_pack: None,
    recommended_memory_mb: facts.recommended_memory_mb,
    files: merge_files(downloads, overrides),
    rules: Vec::new(),
    rules_manifest: false,
    disabled_authoritative: true,
    optional,
    path_index: Arc::new(std::sync::OnceLock::new()),
  }
}

// ---- light check --------------------------------------------------------------

/// How the line a followed campus instance sits on compares with the newest
/// publication, as seen from the project listing (no manifest is fetched).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CampusLineStatus {
  /// The line's newest version is the one the instance follows.
  Current,
  /// The line has a newer version: its id and label.
  Newer { id: i64, version_number: String },
  /// The project exists but has no line for this game version and loader.
  LineGone,
}

/// Match the followed line in a project listing, comparing the loader slug in
/// lower case like the platform does.
pub fn campus_line_status(lines: &[CampusLine], origin: &InstanceOrigin) -> CampusLineStatus {
  let Some(loader) = loader_slug(origin.loader_type) else {
    return CampusLineStatus::LineGone;
  };
  let Some(line) = lines.iter().find(|line| {
    line.game_version == origin.game_version && line.loader_type.to_lowercase() == loader
  }) else {
    return CampusLineStatus::LineGone;
  };
  if line.id.to_string() == origin.version_id {
    CampusLineStatus::Current
  } else {
    CampusLineStatus::Newer {
      id: line.id,
      version_number: line.version_number.clone(),
    }
  }
}

// ---- network ----------------------------------------------------------------

/// The client campus JSON endpoints are read through. Unlike the shared
/// client it accepts a gzipped response: the version detail is several
/// megabytes of JSON and the platform compresses it. Downloads and pack
/// Range reads keep using the shared client, which never asks for gzip.
pub fn campus_client(app: &AppHandle) -> reqwest::Client {
  app
    .try_state::<crate::utils::web::CampusClient>()
    .map(|client| client.0.clone())
    .unwrap_or_else(|| crate::utils::web::build_campus_client(app))
}

pub(super) fn remote_dir(root: &Path) -> PathBuf {
  root.join(UPDATE_DIR).join("remote")
}

#[derive(Deserialize)]
struct CampusLocation {
  url: String,
  method: String,
  #[serde(default)]
  headers: HashMap<String, String>,
}

/// Blobs and bundles are not served by the platform itself. It answers with the
/// cloud address plus signed request headers that stop working after a few
/// minutes. Returns the endpoint that hands those out for such a URL.
fn campus_location_url(src: &str) -> Option<String> {
  let rest = src.strip_prefix(CAMPUS_API)?.strip_prefix('/')?;
  let is_object =
    rest.starts_with("blobs/") || (rest.starts_with("versions/") && rest.ends_with("/bundle"));
  is_object.then(|| format!("{src}/location"))
}

/// Swap a campus object URL for the cloud address just before downloading, so
/// the signature is fresh however long the queue ahead of it took.
async fn resolve_campus_location(app: &AppHandle, param: &mut DownloadParam) -> USTBLResult<()> {
  let Some(endpoint) = campus_location_url(param.src.as_str()) else {
    return Ok(());
  };
  let client = campus_client(app);
  let location: CampusLocation = client
    .get(endpoint)
    .send()
    .await?
    .error_for_status()?
    .json()
    .await?;
  if !location.method.eq_ignore_ascii_case("GET") || !location.url.starts_with("https://") {
    return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
  }
  param.src = Url::parse(&location.url).map_err(|_| InstanceError::ModpackUpdateRemoteInvalid)?;
  param.custom_headers = Some(location.headers);
  Ok(())
}

/// Run one download to completion. Used for archives and staged files, which
/// are needed right away rather than queued as a background group.
pub async fn download_param(app: &AppHandle, mut param: DownloadParam) -> USTBLResult<()> {
  use crate::tasks::{download::DownloadTask, monitor::TaskMonitor};
  use std::{pin::Pin, time::Duration};

  resolve_campus_location(app, &mut param).await?;
  if param.filename.is_none() {
    param.filename = param
      .dest
      .file_name()
      .map(|name| name.to_string_lossy().into_owned());
  }
  if let Some(parent) = param.dest.parent() {
    fs::create_dir_all(parent).at(parent)?;
  }
  let dest = param.dest.clone();
  let monitor = app.state::<Pin<Box<TaskMonitor>>>();
  let task = DownloadTask::new(
    app.clone(),
    monitor.get_new_id(),
    None,
    param,
    Duration::from_secs(1),
  );
  let (future, _handle) = task
    .future(app.clone(), monitor.download_rate_limiter.clone())
    .await?;
  // The task reports a failed write as text; name the file for the known
  // file problems (a scanner removing it, no space) instead of the bare code.
  future
    .await
    .map_err(|error| USTBLError(crate::file_error::from_os_text(&error.0, &dest, None)))
}

async fn download_url(
  app: &AppHandle,
  url: &str,
  dest: &Path,
  sha1: Option<&str>,
) -> USTBLResult<()> {
  let mut param = *plain_download(url)?;
  param.dest = dest.to_path_buf();
  param.sha1 = sha1.map(str::to_lowercase);
  download_param(app, param).await
}

/// Marks a download in progress next to the archive it will become.
const PART_SUFFIX: &str = ".part";

/// The name a download of the archive at `path` is written under: one of its
/// own, so a cancelled earlier download whose writer is still winding down
/// cannot write into it.
fn part_path(path: &Path) -> PathBuf {
  let mut name = path.as_os_str().to_os_string();
  name.push(format!(".{}{PART_SUFFIX}", uuid::Uuid::new_v4().simple()));
  PathBuf::from(name)
}

/// Remove what earlier downloads of the archive at `path` left behind.
fn remove_parts_of(root: &Path, path: &Path) {
  let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
    return;
  };
  if super::ensure_path(root, dir).is_err() {
    return;
  }
  let prefix = format!("{}.", name.to_string_lossy());
  let Ok(entries) = fs::read_dir(dir) else {
    return;
  };
  for entry in entries.flatten() {
    let entry_name = entry.file_name().to_string_lossy().into_owned();
    if entry_name.starts_with(&prefix)
      && entry_name.ends_with(PART_SUFFIX)
      && super::ensure_path(root, &entry.path()).is_ok()
    {
      let _ = fs::remove_file(entry.path());
    }
  }
}

/// Download a modpack archive to `path`. It is written under another name and
/// moved into place once its SHA-1 has been verified, so `path` is either
/// missing or a whole archive: a cancelled download leaves nothing there for
/// the next preview to mistake for the archive.
pub(super) async fn download_archive(
  app: &AppHandle,
  url: &str,
  path: &Path,
  sha1: &str,
  root: &Path,
) -> USTBLResult<()> {
  super::ensure_path(root, path)?;
  let part = part_path(path);
  super::ensure_path(root, &part)?;
  remove_parts_of(root, path);
  if let Err(error) = download_url(app, url, &part, Some(sha1)).await {
    let _ = fs::remove_file(&part);
    return Err(error);
  }
  super::ensure_path(root, &part)?;
  super::ensure_path(root, path)?;
  fs::rename(&part, path).at_in(&part, root)?;
  Ok(())
}

async fn campus_get<T: serde::de::DeserializeOwned>(
  app: &AppHandle,
  path: &str,
) -> USTBLResult<Option<T>> {
  let client = campus_client(app);
  let response = client.get(format!("{CAMPUS_API}{path}")).send().await?;
  if response.status() == reqwest::StatusCode::NOT_FOUND {
    return Ok(None);
  }
  Ok(Some(response.error_for_status()?.json().await?))
}

/// The `detail` of the platform's answer to a project that no longer exists.
/// Only a 404 with exactly this text counts as deleted: the same status from a
/// reverse proxy, or any other 404 the platform itself returns, must not.
pub const PROJECT_GONE_DETAIL: &str = "整合包不存在";

/// Whether the answer to `GET /projects/{ref}` says the project was deleted.
/// The body is only examined on a 404.
pub fn is_project_gone_detail(status: u16, detail: Option<&Value>) -> bool {
  status == 404 && detail == Some(&Value::String(PROJECT_GONE_DETAIL.into()))
}

/// The `detail` field of an error body, used to classify a 404.
pub fn error_detail(body: Option<&Value>) -> Option<&Value> {
  body.and_then(|body| body.get("detail"))
}

/// Whether a project reference is worth asking about. Both the install flow
/// and publish adoption store the slug; the platform's `get_project` accepts a
/// slug or a numeric id alike, so any non-empty ref may be queried. The
/// strictness of the deletion check comes from the exact 404 detail, not from
/// the ref's shape.
pub fn campus_project_queryable(project_ref: &str) -> bool {
  !project_ref.is_empty()
}

/// Ask the platform whether a campus project was deleted. `None` when the
/// answer is anything but a confirmed deletion, including every error.
pub async fn campus_project_gone(app: &AppHandle, project_ref: &str) -> Option<bool> {
  if !campus_project_queryable(project_ref) {
    return None;
  }
  let client = campus_client(app);
  let response = client
    .get(format!("{CAMPUS_API}/projects/{project_ref}"))
    .send()
    .await
    .ok()?;
  let status = response.status().as_u16();
  if status != 404 {
    return if response.status().is_success() {
      Some(false)
    } else {
      None
    };
  }
  let detail = response.json::<Value>().await.ok()?.get("detail").cloned();
  Some(is_project_gone_detail(status, detail.as_ref()))
}

/// Fetch the project listing for the light check, from the primed listing of
/// the startup check when it holds the project. A 404 whose detail is the
/// deletion proof returns `None`; any other 404 is the line being gone.
pub async fn campus_project_for_light_check(
  app: &AppHandle,
  project_ref: &str,
) -> USTBLResult<Option<CampusProject>> {
  resolve_light_check_project(campus_listing(), project_ref, || {
    campus_project_single(app, project_ref)
  })
  .await
}

async fn campus_project_single(
  app: &AppHandle,
  project_ref: &str,
) -> USTBLResult<Option<CampusProject>> {
  let client = campus_client(app);
  let response = client
    .get(format!("{CAMPUS_API}/projects/{project_ref}"))
    .send()
    .await?;
  let status = response.status().as_u16();
  if status == 404 {
    let body = response.json::<Value>().await.ok();
    if is_project_gone_detail(status, error_detail(body.as_ref())) {
      return Ok(None);
    }
    return Err(InstanceError::ModpackUpdateLineGone.into());
  }
  Ok(Some(response.error_for_status()?.json().await?))
}

// ---- batched light check -------------------------------------------------------

/// How long a primed listing may answer light checks. The startup check of
/// all followed instances finishes well within this; a stale listing never
/// outlives it even if nobody clears it.
const LISTING_TTL: Duration = Duration::from_secs(60);

/// The project listing (`GET /projects`) fetched once for a batch of light
/// checks, so each followed campus instance does not ask the platform again.
#[derive(Default)]
pub struct CampusListing {
  slot: Mutex<Option<(Instant, Arc<Vec<CampusProject>>)>>,
}

impl CampusListing {
  pub fn store(&self, projects: Vec<CampusProject>) {
    if let Ok(mut slot) = self.slot.lock() {
      *slot = Some((Instant::now(), Arc::new(projects)));
    }
  }

  pub fn clear(&self) {
    if let Ok(mut slot) = self.slot.lock() {
      *slot = None;
    }
  }

  fn current(&self) -> Option<Arc<Vec<CampusProject>>> {
    let slot = self.slot.lock().ok()?;
    let (stored, projects) = slot.as_ref()?;
    (stored.elapsed() < LISTING_TTL).then(|| projects.clone())
  }
}

/// The listing shared by the startup check.
pub fn campus_listing() -> &'static CampusListing {
  static LISTING: OnceLock<CampusListing> = OnceLock::new();
  LISTING.get_or_init(CampusListing::default)
}

/// Find a project by the ref an instance stores: the slug, or the numeric id
/// like the platform's own lookup.
pub fn find_listed_project<'a>(
  projects: &'a [CampusProject],
  project_ref: &str,
) -> Option<&'a CampusProject> {
  if project_ref.is_empty() {
    return None;
  }
  let by_id = project_ref
    .bytes()
    .all(|byte| byte.is_ascii_digit())
    .then(|| project_ref.parse::<i64>().ok())
    .flatten();
  projects.iter().find(|project| match by_id {
    Some(id) => project.id == id,
    None => project.slug == project_ref,
  })
}

/// Answer a light check from the primed listing when it holds the project.
/// The listing hides projects without a published line, so a project missing
/// from it is not known to be deleted: it goes to `single`, the per-project
/// request that carries the deletion proof.
pub async fn resolve_light_check_project<F, Fut>(
  listing: &CampusListing,
  project_ref: &str,
  single: F,
) -> USTBLResult<Option<CampusProject>>
where
  F: FnOnce() -> Fut,
  Fut: std::future::Future<Output = USTBLResult<Option<CampusProject>>>,
{
  if let Some(projects) = listing.current() {
    if let Some(project) = find_listed_project(&projects, project_ref) {
      return Ok(Some(project.clone()));
    }
  }
  single().await
}

/// Fetch the listing with `fetch` and keep it for the coming light checks.
/// A failure only costs the saving: the checks fall back to one request per
/// project. Returns whether a listing is now held.
pub async fn prime_campus_listing_with<F, Fut>(listing: &CampusListing, fetch: F) -> bool
where
  F: FnOnce() -> Fut,
  Fut: std::future::Future<Output = USTBLResult<Vec<CampusProject>>>,
{
  let started = Instant::now();
  match fetch().await {
    Ok(projects) => {
      log::info!(
        "campus project listing for the startup check: {} projects in {} ms",
        projects.len(),
        started.elapsed().as_millis()
      );
      listing.store(projects);
      true
    }
    Err(error) => {
      log::warn!("campus project listing failed, checking per project: {error:?}");
      listing.clear();
      false
    }
  }
}

async fn fetch_campus_listing(app: &AppHandle) -> USTBLResult<Vec<CampusProject>> {
  let response = campus_client(app)
    .get(format!("{CAMPUS_API}/projects"))
    .send()
    .await?;
  Ok(response.error_for_status()?.json().await?)
}

/// Fetch the listing for the startup check. Never fails.
pub async fn prime_campus_listing(app: &AppHandle) -> bool {
  prime_campus_listing_with(campus_listing(), || fetch_campus_listing(app)).await
}

#[cfg(test)]
mod listing_tests;

#[cfg(test)]
mod project_gone_tests;

pub async fn campus_base_remote(
  app: &AppHandle,
  origin: &InstanceOrigin,
  root: &Path,
  name: &str,
) -> USTBLResult<RemoteModpack> {
  let id: i64 = origin
    .version_id
    .parse()
    .map_err(|_| InstanceError::ModpackUpdateRemoteInvalid)?;
  let version = campus_get::<CampusVersion>(app, &format!("/versions/{id}"))
    .await?
    .ok_or(InstanceError::ModpackUpdatePackUnavailable)?;
  let latest = LatestVersion {
    version_id: origin.version_id.clone(),
    label: version.version_number.clone(),
    payload: Some(Payload::Campus(Box::new(version))),
  };
  resolve_remote(app, origin, root, name, &latest).await
}

/// The newest version of the followed line, or `None` when there is nothing
/// newer than the current one. Cheap: no archive is downloaded.
pub async fn latest_version(
  app: &AppHandle,
  origin: &InstanceOrigin,
) -> USTBLResult<Option<LatestVersion>> {
  match origin.platform {
    OriginPlatform::Campus => {
      let slug = loader_slug(origin.loader_type).ok_or(InstanceError::ModpackUpdateUnsupported)?;
      let path = format!(
        "/projects/{}/lines/{}/{slug}",
        origin.project_id, origin.game_version
      );
      // A line the platform no longer lists is not "up to date": say so.
      let version = campus_get::<CampusVersion>(app, &path)
        .await?
        .ok_or(InstanceError::ModpackUpdateLineGone)?;
      if version.id.to_string() == origin.version_id {
        return Ok(None);
      }
      Ok(Some(LatestVersion {
        version_id: version.id.to_string(),
        label: version.version_number.clone(),
        payload: Some(Payload::Campus(Box::new(version))),
      }))
    }
    // A local import has no remote: nothing is asked and nothing is newer.
    OriginPlatform::Local => Ok(None),
    OriginPlatform::Modrinth => platform_latest(app, origin, OtherResourceSource::Modrinth).await,
    OriginPlatform::CurseForge => {
      platform_latest(app, origin, OtherResourceSource::CurseForge).await
    }
  }
}

async fn platform_latest(
  app: &AppHandle,
  origin: &InstanceOrigin,
  source: OtherResourceSource,
) -> USTBLResult<Option<LatestVersion>> {
  let packs = fetch_resource_version_packs(
    app.clone(),
    source,
    OtherResourceVersionPackQuery {
      resource_id: origin.project_id.clone(),
      mod_loader: ALL_FILTER.into(),
      game_versions: vec![origin.game_version.clone()],
    },
  )
  .await?;
  let items = packs.into_iter().flat_map(|pack| pack.items).collect();
  let Some(item) = select_update(items, origin.loader_type, &origin.version_id) else {
    return Ok(None);
  };
  if item.download_url.is_empty() || item.sha1.is_empty() {
    return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
  }
  Ok(Some(LatestVersion {
    version_id: item.file_id,
    label: item.name,
    payload: Some(Payload::Archive {
      url: item.download_url,
      sha1: item.sha1.to_lowercase(),
    }),
  }))
}

/// Fetch whatever the new version needs to be described file by file. The
/// parsed result is cached per version under the update folder, so a plan and
/// the apply right after it resolve the remote only once.
pub async fn resolve_remote(
  app: &AppHandle,
  origin: &InstanceOrigin,
  root: &Path,
  instance_name: &str,
  latest: &LatestVersion,
) -> USTBLResult<RemoteModpack> {
  let dir = remote_dir(root);
  super::ensure_path(root, &dir)?;
  fs::create_dir_all(&dir).at_in(&dir, root)?;
  let remote = if let Some(remote) = load_remote_cache(app, origin, root, latest) {
    remote
  } else {
    let payload = latest
      .payload
      .as_ref()
      .ok_or(InstanceError::ModpackUpdateRemoteInvalid)?;
    let (remote, archive) = match payload {
      Payload::Archive { sha1, .. } if origin.platform == OriginPlatform::Local => {
        // The import copied the archive here and nothing else has it: when it
        // is gone or changed there is nothing to fetch it from.
        let path = archive_path(root, sha1);
        let (actual, size) = tokio::task::spawn_blocking({
          let path = path.clone();
          move || hash_file(&path)
        })
        .await
        .map_err(|e| USTBLError(e.to_string()))?
        .map_err(|_| InstanceError::ModpackUpdateRemoteInvalid)?;
        if actual != *sha1 {
          return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
        }
        (
          local_remote(app, &path, root, instance_name, origin, latest).await?,
          Some((sha1.as_str(), size)),
        )
      }
      Payload::Archive { url, sha1 } => {
        let path = archive_path(root, sha1);
        let cached = tokio::task::spawn_blocking({
          let path = path.clone();
          let sha1 = sha1.clone();
          move || hash_file(&path).is_ok_and(|(actual, _)| actual == sha1)
        })
        .await
        .map_err(|e| USTBLError(e.to_string()))?;
        let download_started = std::time::Instant::now();
        if !cached {
          download_archive(app, url, &path, sha1, root).await?;
        }
        log::info!(
          "modpack archive ready: cached={cached} elapsed_ms={}",
          download_started.elapsed().as_millis()
        );
        let size = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        (
          remote_from_archive(app, &path, root, instance_name, origin, latest).await?,
          Some((sha1.as_str(), size)),
        )
      }
      Payload::Campus(version) => {
        let packs = PackSession::new(AppTransport::new(app.clone()), version.id);
        (campus_remote(version, &packs)?, None)
      }
    };
    let archive = archive.map(|(sha1, size)| (sha1.to_string(), size));
    let archive_ref = archive.as_ref().map(|(sha1, size)| (sha1.as_str(), *size));
    let cache = RemoteCache::new(origin, root, &remote, archive_ref);
    if let Err(error) = write_remote_cache(root, &cache) {
      log::warn!("cannot write modpack remote cache: {error:?}");
    }
    remote
  };
  if remote.game_version != origin.game_version
    || (remote.loader.loader_type != origin.loader_type && !origin.version_id.is_empty())
  {
    return Err(InstanceError::ModpackUpdateLineMismatch.into());
  }
  remote.validate(instance_name)?;
  Ok(remote)
}

#[cfg(test)]
mod tests;
