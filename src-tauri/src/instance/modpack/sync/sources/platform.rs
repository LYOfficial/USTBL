//! Check the followed game/loader line, not just the HTTP status of a listing.
use super::*;
use crate::instance::modpack::core::keys::is_sha1;

async fn listing(
  app: &AppHandle,
  query: &OtherResourceVersionPackQuery,
  origin: &InstanceOrigin,
  platform: &OtherResourceSource,
  source: ContentSource,
) -> USTBLResult<Vec<OtherResourceFileInfo>> {
  let packs = match platform {
    OtherResourceSource::Modrinth => modrinth::versions_from(app, query, source).await?,
    OtherResourceSource::CurseForge
      if source == ContentSource::Official && !curseforge::misc::has_official_api_key() =>
    {
      return curseforge::website::recent(
        app,
        query.resource_id.parse()?,
        &origin.game_version,
        &origin.version_id,
        |v| loader_matches(v.loader.as_deref(), origin.loader_type),
      )
      .await;
    }
    OtherResourceSource::CurseForge => curseforge::versions_from(app, query, &[source]).await?,
    _ => return Err(InstanceError::ModpackUpdateUnsupported.into()),
  };
  let mut items: Vec<_> = packs
    .into_iter()
    .filter(|p| p.name == origin.game_version)
    .flat_map(|p| p.items)
    .collect();
  // Older recommended installs could store the Modrinth slug instead of its
  // canonical project ID. Verify that alias before comparing the listing.
  if origin.platform == OriginPlatform::Modrinth
    && !items.is_empty()
    && items.iter().all(|v| v.resource_id != origin.project_id)
  {
    let project = modrinth::fetch_remote_resource_by_id_modrinth(app, &origin.project_id).await?;
    if project.slug == origin.project_id && !project.id.is_empty() {
      for item in items.iter_mut().filter(|v| v.resource_id == project.id) {
        item.resource_id.clone_from(&origin.project_id);
      }
    }
  }
  Ok(items)
}

fn candidate(
  items: &[OtherResourceFileInfo],
  origin: &InstanceOrigin,
) -> Option<OtherResourceFileInfo> {
  let mut item = select_update(items, origin.loader_type, &origin.version_id)?;
  // The website and API can describe the same file with different timestamp
  // precision. Only borrow a digest for that exact file of that project.
  if item.sha1.is_empty() || item.download_url.is_empty() {
    if let Some(other) = items.iter().find(|other| {
      other.file_id == item.file_id
        && other.resource_id == origin.project_id
        && other.file_name == item.file_name
        && !other.update_excluded
        && !other.download_url.is_empty()
        && is_sha1(&other.sha1)
    }) {
      item.sha1.clone_from(&other.sha1);
      item.download_url.clone_from(&other.download_url);
    }
  }
  Some(item)
}

pub(super) async fn latest(
  app: &AppHandle,
  origin: &InstanceOrigin,
  platform: OtherResourceSource,
) -> USTBLResult<Option<LatestVersion>> {
  let query = OtherResourceVersionPackQuery {
    resource_id: origin.project_id.clone(),
    mod_loader: ALL_FILTER.into(),
    game_versions: vec![origin.game_version.clone()],
  };
  let public =
    platform == OtherResourceSource::CurseForge && !curseforge::misc::has_official_api_key();
  check_sources(origin, &content_source_priority(app), public, |source| {
    listing(app, &query, origin, &platform, source)
  })
  .await
}

async fn check_sources<F: std::future::Future<Output = USTBLResult<Vec<OtherResourceFileInfo>>>>(
  origin: &InstanceOrigin,
  priority: &[ContentSource],
  public: bool,
  fetch: impl Fn(ContentSource) -> F,
) -> USTBLResult<Option<LatestVersion>> {
  let mut items = vec![];
  let mut failure = None;
  let mut current_seen = false;
  let mut official_answered = false;
  for &source in priority {
    match fetch(source).await {
      Ok(mut page) => {
        let public_page = public && source == ContentSource::Official;
        let original_len = page.len();
        page.retain_mut(|v| {
          if v.resource_id != origin.project_id || v.file_id.is_empty() {
            return false;
          }
          let Ok(date) = chrono::DateTime::parse_from_rfc3339(&v.file_date) else {
            return false;
          };
          v.file_date = date
            .to_utc()
            .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
          true
        });
        if original_len > 0 && page.is_empty() {
          failure = Some(InstanceError::ModpackUpdateRemoteInvalid.into());
          continue;
        }
        let contains_current = page.iter().any(|v| {
          v.file_id == origin.version_id
            && !v.update_excluded
            && loader_matches(v.loader.as_deref(), origin.loader_type)
        });
        current_seen |= contains_current;
        official_answered |= !public_page
          && source == ContentSource::Official
          && page
            .iter()
            .any(|v| !v.update_excluded && loader_matches(v.loader.as_deref(), origin.loader_type));
        items.extend(page);
        // Recheck a mirror miss (including a stale list showing only the
        // installed file). A bounded public page is not a deletion proof.
        if contains_current {
          match candidate(&items, origin) {
            None if source == ContentSource::Official => break,
            Some(v) if is_sha1(&v.sha1) && !v.download_url.is_empty() => break,
            _ => {}
          }
        }
      }
      Err(e) => failure = Some(e),
    }
  }
  // A stale mirror without the installed file could otherwise offer an older
  // version as an upgrade when the authoritative lookup failed.
  if items.is_empty() && failure.is_none() && !public {
    return Ok(None);
  }
  if !current_seen && !official_answered && (!origin.version_id.is_empty() || items.is_empty()) {
    return Err(failure.unwrap_or_else(|| InstanceError::ModpackUpdateRemoteInvalid.into()));
  }
  let Some(item) = candidate(&items, origin) else {
    return Ok(None);
  };
  let payload = if origin.platform == OriginPlatform::CurseForge && item.sha1.is_empty() {
    Payload::CurseForgeFile {
      project: origin.project_id.parse()?,
      file: item.file_id.parse()?,
    }
  } else {
    if item.download_url.is_empty() || !is_sha1(&item.sha1) {
      return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
    }
    Payload::Archive {
      url: item.download_url,
      sha1: item.sha1.to_lowercase(),
    }
  };
  Ok(Some(LatestVersion {
    version_id: item.file_id,
    label: item.name,
    payload: Some(payload),
  }))
}

impl LatestVersion {
  /// Only preparing, installing or applying a plan can download a hashless
  /// archive. A light check never reaches this method.
  pub(crate) async fn with_archive(
    mut self,
    app: &AppHandle,
    root: &Path,
    origin: &InstanceOrigin,
    reporter: &dyn UpdateEnv,
  ) -> USTBLResult<Self> {
    let Some(Payload::CurseForgeFile { project, file }) = self.payload else {
      return Ok(self);
    };
    let (url, size) =
      curseforge::website::archive(app, project, file, &origin.game_version).await?;
    let sha1 = stage_original(root, &url, size, |param| {
      download_tracked(app, param, None, Some(reporter))
    })
    .await?;
    self.payload = Some(Payload::Archive { url, sha1 });
    Ok(self)
  }
}

async fn stage_original<F: std::future::Future<Output = USTBLResult<()>>>(
  root: &Path,
  url: &str,
  size: u64,
  fetch: impl Fn(DownloadParam) -> F,
) -> USTBLResult<String> {
  let cached = hashless_cache_path(root, url, "modpack.zip");
  let key = fetch_hashless(root, &cached, *plain_download(url)?, Some(size), &fetch).await?;
  let sha1 = key.sha1;
  let dest = archive_path(root, &sha1);
  super::super::ensure_path(root, &dest)?;
  // Preserve the cache name for apply. A hard link avoids copying a large
  // archive twice; other filesystems use the normal atomic staging path.
  if !dest.exists() && fs::hard_link(&cached, &dest).is_err() {
    let root = root.to_owned();
    let digest = sha1.clone();
    tokio::task::spawn_blocking(move || {
      super::super::local_update::stage_archive(&cached, &root, &digest)
    })
    .await??;
  }
  Ok(sha1)
}

#[cfg(test)]
mod tests {
  use super::*;
  use ContentSource::{Mcim, Official};

  fn origin() -> InstanceOrigin {
    InstanceOrigin {
      platform: OriginPlatform::CurseForge,
      project_id: "925200".into(),
      version_id: "10".into(),
      game_version: "1.21.1".into(),
      loader_type: ModLoaderType::NeoForge,
      follow: true,
      pack_format: None,
    }
  }
  fn item(id: &str, date: &str) -> OtherResourceFileInfo {
    OtherResourceFileInfo {
      resource_id: "925200".into(),
      file_id: id.into(),
      file_date: date.into(),
      file_name: format!("{id}.zip"),
      loader: Some("NeoForge".into()),
      ..Default::default()
    }
  }

  #[tokio::test]
  async fn stale_mirror_does_not_hide_an_unhashed_client_release_or_download_it_in_a_check() {
    for order in [[Mcim, Official], [Official, Mcim]] {
      let latest = check_sources(&origin(), &order, true, |source| async move {
        let mut files = vec![item("10", "2026-12-07T00:00:00Z")];
        if source == Official {
          files.push(item("11", "2026-12-08T00:00:00Z"));
        }
        Ok(files)
      })
      .await
      .unwrap()
      .unwrap();
      assert!(matches!(
        latest.payload,
        Some(Payload::CurseForgeFile {
          project: 925200,
          file: 11
        })
      ));
    }
  }

  #[tokio::test]
  async fn merge_uses_only_an_exact_digest_and_accounts_for_timestamp_precision() {
    let latest = check_sources(&origin(), &[Official, Mcim], true, |source| async move {
      let mut files = vec![item("10", "2026-12-08T00:00:00Z")];
      if source == Official {
        files.push(item("11", "2026-12-08T00:00:00.63Z"));
      } else {
        let mut api = item("11", "2026-12-08T00:00:00.630Z");
        api.sha1 = "ab".repeat(20);
        api.download_url = "https://example.com/11.zip".into();
        files.push(api);
      }
      Ok(files)
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(latest.archive_ref().unwrap().0, "ab".repeat(20));
    let mut other = item("11", "2026-12-07");
    other.file_name = "other.zip".into();
    other.download_url = "https://example.com/other.zip".into();
    other.sha1 = "ab".repeat(20);
    assert!(candidate(&[item("11", "2026-12-08"), other], &origin())
      .unwrap()
      .sha1
      .is_empty());
  }

  #[tokio::test]
  async fn missing_current_and_failed_authority_cannot_trigger_a_downgrade() {
    let check = check_sources(&origin(), &[Mcim, Official], true, |source| async move {
      if source == Mcim {
        Ok(vec![item("9", "2026-12-06T00:00:00Z")])
      } else {
        Err(USTBLError("offline".into()))
      }
    })
    .await;
    assert!(check.is_err());
  }

  #[tokio::test]
  async fn preview_stages_only_the_checked_original_and_apply_reuses_it() {
    let temp = crate::storage::test_support::TempDir::new("cf-original");
    let url = "https://www.curseforge.com/api/v1/mods/925200/files/10130060/download";
    let fetch = |p: DownloadParam| async move {
      assert_eq!(p.src.as_str(), url);
      fs::create_dir_all(p.dest.parent().unwrap()).unwrap();
      fs::write(p.dest, b"hello").unwrap();
      Ok(())
    };
    assert!(stage_original(&temp.0, url, 6, fetch).await.is_err());
    let digest = stage_original(&temp.0, url, 5, fetch).await.unwrap();
    assert_eq!(digest, "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d");
    assert_eq!(fs::read(archive_path(&temp.0, &digest)).unwrap(), b"hello");
    let reused = stage_original(&temp.0, url, 5, |_| async { panic!("downloaded twice") })
      .await
      .unwrap();
    assert_eq!(digest, reused);
  }

  #[tokio::test]
  async fn an_empty_modrinth_listing_retries_and_all_failures_are_not_up_to_date() {
    let origin = InstanceOrigin {
      platform: OriginPlatform::Modrinth,
      ..origin()
    };
    let latest = check_sources(&origin, &[Mcim, Official], false, |s| async move {
      if s == Mcim {
        return Ok(Vec::new());
      }
      let mut next = item("11", "2026-12-08T00:00:00Z");
      next.sha1 = "ab".repeat(20);
      next.download_url = "https://example.org/new.mrpack".into();
      Ok(vec![item("10", "2026-12-07T00:00:00Z"), next])
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(latest.version_id, "11");
    assert!(check_sources(&origin, &[Official, Mcim], false, |_| async {
      Err(USTBLError("offline".into()))
    })
    .await
    .is_err());
  }
}
