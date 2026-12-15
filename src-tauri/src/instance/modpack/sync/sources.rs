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
use crate::instance::models::misc::{
  InstanceError, InstanceOrigin, ModLoaderType, OriginPlatform, PackFormat,
};
use crate::instance::modpack::components::files::{PackFiles, ZipFiles};
use crate::instance::modpack::core::baseline::{
  canonical_loader_version, components_of_mmc_pack, hash_file, normalize_relative_path,
  BaselineLoader,
};
use crate::instance::modpack::formats::curseforge::CurseForgeManifest;
use crate::instance::modpack::formats::manifest::{
  list_override_entries, parse_platform_manifest, ManifestBox, ModpackDownload, ModpackManifest,
};
use crate::instance::modpack::formats::multimc::MultiMcManifest;
use crate::resource::commands::fetch_resource_version_packs;
use crate::resource::models::{
  OtherResourceFileInfo, OtherResourceSource, OtherResourceVersionPackQuery,
};
use crate::tasks::download::{DownloadParam, DownloadTransferOptions};
use crate::utils::fs::safe_relative;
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

mod archives;
mod campus;
mod light_check;
mod network;

pub use archives::*;
pub use campus::*;
pub use light_check::*;
pub use network::*;

pub use crate::instance::campus_api::{campus_client, CampusLine, CampusProject, CAMPUS_API};
use crate::instance::campus_api::{campus_get, campus_project_single};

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
    ModLoaderType::LiteLoader | ModLoaderType::Quilt | ModLoaderType::Cleanroom => None,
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
fn select_update(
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
pub(super) async fn latest_version(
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
pub(super) async fn resolve_remote(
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
