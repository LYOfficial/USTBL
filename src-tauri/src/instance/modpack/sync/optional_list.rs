//! The optional files of a modpack version, listed before any instance exists.

use super::optional::{self, OptionalFile};
use super::range_manifest::{archive_source, read_manifest};
use super::sources::{download_archive, plain_download};
use crate::error::{USTBLError, USTBLResult};
use crate::instance::modpack::formats::manifest::{parse_platform_manifest, ManifestBox};
use std::path::Path;
use tauri::AppHandle;

/// List the optional files of the archive at `url`. The manifest is read by
/// byte ranges when the server allows it, and from a downloaded copy of the
/// archive otherwise. Metadata of the files is only asked of the platform when
/// the manifest marks some as optional.
#[tauri::command]
pub async fn list_modpack_optional_files(
  app: AppHandle,
  url: String,
  sha1: String,
) -> USTBLResult<Vec<OptionalFile>> {
  let manifest = match ranged_manifest(&app, &url).await {
    Ok(manifest) => manifest,
    Err(error) => {
      log::info!("modpack optional files: range read failed, downloading the archive: {error:?}");
      downloaded_manifest(&app, &url, &sha1).await?
    }
  };
  optional_of_manifest(&app, manifest).await
}

/// List the optional files of an archive the user picked from disk.
#[tauri::command]
pub async fn list_local_modpack_optional_files(
  app: AppHandle,
  path: String,
) -> USTBLResult<Vec<OptionalFile>> {
  let manifest = tokio::task::spawn_blocking(move || {
    let file = std::fs::File::open(&path)?;
    parse_platform_manifest(&file)
  })
  .await
  .map_err(|e| USTBLError(e.to_string()))?;
  // A MultiMC pack has no manifest of this kind and no optional files; an
  // archive that is no pack at all is refused by the import itself.
  let Ok(manifest) = manifest else {
    return Ok(Vec::new());
  };
  optional_of_manifest(&app, manifest).await
}

async fn optional_of_manifest(
  app: &AppHandle,
  manifest: ManifestBox,
) -> USTBLResult<Vec<OptionalFile>> {
  if !manifest.has_optional_files() {
    return Ok(Vec::new());
  }
  let root = Path::new("instance");
  let downloads = manifest.get_download_params(app, root).await?;
  Ok(optional::optional_of_downloads(&downloads, root))
}

async fn ranged_manifest(app: &AppHandle, url: &str) -> USTBLResult<ManifestBox> {
  let param = plain_download(url)?;
  let source = archive_source(app, &param, None);
  Ok(read_manifest(&source).await?.manifest)
}

async fn downloaded_manifest(app: &AppHandle, url: &str, sha1: &str) -> USTBLResult<ManifestBox> {
  let dir = std::env::temp_dir().join(format!("ustbl-optional-{}", uuid::Uuid::new_v4()));
  std::fs::create_dir_all(&dir)?;
  let archive = dir.join("pack.zip");
  let manifest = async {
    download_archive(app, url, &archive, sha1, &dir, None).await?;
    let file = std::fs::File::open(&archive)?;
    parse_platform_manifest(&file)
  }
  .await;
  let _ = std::fs::remove_dir_all(&dir);
  manifest.map_err(|error: USTBLError| error)
}

#[cfg(test)]
mod tests {
  use super::super::range_zip::testing::{build_zip, BytesSource, TestEntry};
  use super::*;

  const MRPACK: &str = r#"{
    "formatVersion": 1, "game": "minecraft", "versionId": "1", "name": "pack",
    "dependencies": { "minecraft": "1.20.1", "fabric-loader": "0.15.0" },
    "files": [
      { "path": "mods/req.jar", "hashes": { "sha1": "a", "sha512": "b" },
        "env": { "client": "required", "server": "required" },
        "downloads": ["https://cdn.modrinth.com/data/AAAA1111/versions/v1/req.jar"], "fileSize": 3 },
      { "path": "mods/opt.jar", "hashes": { "sha1": "a", "sha512": "b" },
        "env": { "client": "optional", "server": "required" },
        "downloads": ["https://cdn.modrinth.com/data/BBBB2222/versions/v1/opt.jar"], "fileSize": 3 }
    ]
  }"#;

  #[tokio::test]
  async fn the_manifest_is_read_by_ranges_and_lists_the_optional_files() {
    let zip = build_zip(
      &[
        TestEntry::new("overrides/config/a.toml", b"x"),
        TestEntry::new("modrinth.index.json", MRPACK.as_bytes()),
      ],
      b"",
      false,
    );
    let source = BytesSource::new(zip);
    let manifest = read_manifest(&source).await.unwrap().manifest;
    assert!(manifest.has_optional_files());
  }

  #[tokio::test]
  async fn an_archive_without_a_manifest_is_refused() {
    let zip = build_zip(&[TestEntry::new("readme.txt", b"x")], b"", false);
    assert!(read_manifest(&BytesSource::new(zip)).await.is_err());
  }
}
