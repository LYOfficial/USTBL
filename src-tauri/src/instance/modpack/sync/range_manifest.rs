//! Discover a platform manifest without downloading the entire archive.

use super::range_zip::{read_listing, HttpSource, RangeSource, ZipListing};
use crate::error::USTBLResult;
use crate::instance::models::misc::InstanceError;
use crate::instance::modpack::formats::manifest::{
  parse_platform_manifest_entry, ManifestBox, PLATFORM_MANIFEST_ENTRIES,
};
use crate::tasks::download::{source_urls, DownloadParam};
use tauri::{AppHandle, Manager};
use tauri_plugin_http::reqwest;

const MAX_MANIFEST_BYTES: u64 = 32 * 1024 * 1024;

pub(super) fn archive_source(
  app: &AppHandle,
  param: &DownloadParam,
  known_len: Option<u64>,
) -> HttpSource {
  HttpSource::new(
    app.state::<reqwest::Client>().inner().clone(),
    source_urls(app, param),
    known_len,
  )
}

pub(super) struct RangedManifest {
  pub listing: ZipListing,
  pub manifest: ManifestBox,
  // The raw entry is needed to reconstruct the manifest from the listing cache.
  pub entry: &'static str,
  pub bytes: Vec<u8>,
}

pub(super) async fn read_manifest(source: &dyn RangeSource) -> USTBLResult<RangedManifest> {
  let listing = read_listing(source).await?;
  for name in PLATFORM_MANIFEST_ENTRIES {
    let Some(entry) = listing.find(name) else {
      continue;
    };
    let bytes = listing
      .read_entry_bytes(source, entry, MAX_MANIFEST_BYTES)
      .await?;
    if let Some(manifest) = parse_platform_manifest_entry(name, &bytes) {
      return Ok(RangedManifest {
        listing,
        manifest,
        entry: name,
        bytes,
      });
    }
  }
  Err(InstanceError::ModpackManifestParseError.into())
}
