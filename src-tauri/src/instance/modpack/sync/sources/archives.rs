//! Modpack archives: downloading, caching and reading them into a remote
//! modpack, for platform packs and local imports alike.

use super::*;
use crate::storage::{write_atomic, Durability};

/// A version's parsed remote, cached under the update folder. The archive of
/// an Archive version is also kept next to it; a hit skips re-downloading,
/// re-hashing and re-parsing it.
pub(super) const REMOTE_CACHE_SCHEMA: u32 = 2;

pub(super) fn remote_cache_path(root: &Path, version_id: &str) -> PathBuf {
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
  pub remote: super::super::remote::StoredRemoteModpack,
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
      remote: super::super::remote::StoredRemoteModpack::from(remote),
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
  (super::super::ensure_path(root, &path).is_ok() && path.is_file()).then_some(path)
}

/// The cache of `version`, when one exists that describes it fetched into `root`.
pub fn matching_remote_cache(
  origin: &InstanceOrigin,
  root: &Path,
  version: &LatestVersion,
) -> Option<RemoteCache> {
  let path = remote_cache_path(root, &version.version_id);
  super::super::ensure_path(root, &path).ok()?;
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
  super::super::ensure_path(root, &path)?;
  if let Some(parent) = path.parent() {
    super::super::ensure_path(root, parent)?;
    fs::create_dir_all(parent)?;
  }
  write_atomic(
    &path,
    &serde_json::to_vec_pretty(cache)?,
    Durability::NoSync,
  )
}

/// SHA-1 and size of one entry of an open archive, streamed.
pub(super) fn hash_zip_entry(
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
pub(super) fn merge_files(
  downloads: Vec<RemoteFile>,
  overrides: Vec<RemoteFile>,
) -> Vec<RemoteFile> {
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
pub(super) fn read_disabled_mods(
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

pub(super) async fn remote_from_manifest(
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
pub(super) async fn remote_from_downloads<F, Fut>(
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
pub(super) async fn hash_overrides(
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
pub(super) enum LocalPack {
  /// Modrinth or CurseForge: the manifest lists downloads, the overrides ship the rest.
  Platform(ManifestBox),
  /// MultiMC: a component chain plus the files of its game folder.
  MultiMc(ArchiveFacts, ComponentPack),
}

impl LocalPack {
  pub(super) fn open(archive: &Path) -> USTBLResult<Self> {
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
pub(super) fn platform_format(archive: &Path) -> PackFormat {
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

pub(super) async fn multimc_remote(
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
pub(super) fn multimc_pack(archive: &Path) -> USTBLResult<(ArchiveFacts, ComponentPack)> {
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
pub(super) const HASHLESS_CONCURRENCY: usize = 8;

/// Where a file the manifest gave no hash or size for is kept once fetched.
pub(super) fn hashless_cache_path(root: &Path, url: &str, relative: &str) -> PathBuf {
  let name = hex::encode(Sha1::digest(format!("{url}\n{relative}").as_bytes()));
  remote_dir(root).join("files").join(name)
}

/// Turn the downloads a manifest asks for into remote files. A download with a
/// hash and size is described as is. One without is fetched now, into the
/// remote cache, and hashed, so that it compares and installs like any other
/// file: its key is only known afterwards. A file already fetched by an
/// earlier call is reused, which keeps a preview and the apply on one key.
pub(super) async fn download_files<F, Fut>(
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
      _ => hashless.push((path, download.param, download.size)),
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
    .map(|(path, param, size)| async move {
      let cached = hashless_cache_path(root, param.src.as_str(), &path);
      fetch_hashless(root, &cached, param, size, fetch)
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
pub(super) async fn fetch_hashless<F, Fut>(
  root: &Path,
  cached: &Path,
  mut param: DownloadParam,
  expected_size: Option<u64>,
  fetch: &F,
) -> USTBLResult<FileKey>
where
  F: Fn(DownloadParam) -> Fut,
  Fut: std::future::Future<Output = USTBLResult<()>>,
{
  let expected = param.sha1.as_ref().map(|sha1| sha1.to_lowercase());
  let matches = |sha1: &str, size| {
    expected.as_deref().is_none_or(|want| want == sha1)
      && expected_size.is_none_or(|want| want == size)
  };
  super::super::ensure_path(root, cached)?;
  let part = part_path(cached);
  super::super::ensure_path(root, &part)?;
  let hash = |path: PathBuf| async move {
    tokio::task::spawn_blocking(move || hash_file(&path))
      .await
      .map_err(|e| USTBLError(e.to_string()))
  };
  if let Ok(Ok((sha1, size))) = hash(cached.to_path_buf()).await {
    if matches(&sha1, size) {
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
    Ok((sha1, size)) if matches(&sha1, size) => FileKey { sha1, size },
    Ok(_) => {
      let _ = fs::remove_file(&part);
      return Err(InstanceError::ModpackUpdateVerifyFailed.into());
    }
    Err(error) => {
      let _ = fs::remove_file(&part);
      return Err(USTBLError(error.to_string()));
    }
  };
  super::super::ensure_path(root, &part)?;
  super::super::ensure_path(root, cached)?;
  fs::rename(&part, cached).at_in(&part, root)?;
  Ok(key)
}

/// The loader a manifest declares. A pack that declares none is vanilla; a
/// loader the format names but the launcher cannot install is an error.
pub(super) fn declared_loader(
  manifest: &dyn ModpackManifest,
) -> USTBLResult<(ModLoaderType, String)> {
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
pub(super) fn manifest_line(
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

pub(super) async fn facts_of<F, Fut>(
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
  let optional = super::super::optional::optional_of_downloads(&downloads, root);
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
      file.path = super::super::optional::without_disabled_suffix(file.path);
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
