//! Remote patches are pinned by both component UID and version. The cache is
//! a fallback for unavailable metadata, never a substitute for shipped patches.
use super::resolve::Patch;
use crate::error::USTBLResult;
use crate::storage::{load_json_async, save_json_async};
use crate::utils::web::fetch_json_with_fallbacks;
use sha1::{Digest, Sha1};
use std::path::Path;
use tauri_plugin_http::reqwest::Client;
use url::Url;

pub(super) async fn fetch(
  client: &Client,
  cache: Option<&Path>,
  uid: &str,
  version: &str,
) -> USTBLResult<Patch> {
  let url = Url::parse(&format!(
    "https://meta.prismlauncher.org/v1/{uid}/{version}.json"
  ))?;
  let path = cache.map(|dir| {
    dir
      .join("prism-v1")
      .join(format!("{:x}.json", Sha1::digest(url.as_str().as_bytes())))
  });
  let result = fetch_json_with_fallbacks(client, &[url], 3).await;
  checked_patch(result, path.as_deref(), uid, version).await
}

async fn checked_patch(
  result: USTBLResult<Patch>,
  path: Option<&Path>,
  uid: &str,
  version: &str,
) -> USTBLResult<Patch> {
  match result {
    Ok(patch) => {
      // A valid response that declares unsupported features is authoritative.
      patch.check_identity(uid, Some(version))?;
      if let Some(path) = path {
        if let Err(e) = save_json_async(&patch, path).await {
          log::warn!("Cannot cache Prism patch {uid}/{version}: {e}");
        }
      }
      Ok(patch)
    }
    Err(error) => {
      if let Some(path) = path {
        if let Ok(patch) = load_json_async::<Patch>(path).await {
          if patch.check_identity(uid, Some(version)).is_ok() {
            log::info!("Using cached Prism patch {uid}/{version}");
            return Ok(patch);
          }
        }
      }
      Err(error)
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::error::USTBLError;
  use crate::storage::test_support::TempDir;

  #[tokio::test]
  async fn outage_only_reuses_a_valid_exact_patch() {
    let temp = TempDir::new("prism-cache");
    let path = temp.0.join("prism-v1/patch.json");
    let offline = || Err(USTBLError("offline".into()));
    let patch = serde_json::from_str(r#"{"uid":"net.minecraft","version":"1.12.2"}"#).unwrap();
    checked_patch(Ok(patch), Some(&path), "net.minecraft", "1.12.2")
      .await
      .unwrap();
    assert!(
      checked_patch(offline(), Some(&path), "net.minecraft", "1.12.2")
        .await
        .is_ok()
    );
    assert!(
      checked_patch(offline(), Some(&path), "net.minecraft", "1.12.1")
        .await
        .is_err()
    );
    assert!(checked_patch(offline(), Some(&path), "other", "1.12.2")
      .await
      .is_err());
    std::fs::write(&path, "{").unwrap();
    assert!(
      checked_patch(offline(), Some(&path), "net.minecraft", "1.12.2")
        .await
        .is_err()
    );
  }
}
