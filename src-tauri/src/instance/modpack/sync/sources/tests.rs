use super::*;
use std::io::Write;

#[test]
fn only_campus_blobs_and_bundles_are_located() {
  assert_eq!(
    campus_location_url(&format!("{CAMPUS_API}/blobs/abc")).as_deref(),
    Some("https://www.ustb.world/api/modpacks/blobs/abc/location")
  );
  assert_eq!(
    campus_location_url(&format!("{CAMPUS_API}/versions/7/bundle")).as_deref(),
    Some("https://www.ustb.world/api/modpacks/versions/7/bundle/location")
  );
  assert!(campus_location_url(&format!("{CAMPUS_API}/projects")).is_none());
  assert!(campus_location_url(&format!("{CAMPUS_API}/versions/7")).is_none());
  assert!(campus_location_url("https://cdn.example/blobs/abc").is_none());
  assert!(campus_location_url("https://www.ustb.world/api/modpacksx/blobs/a").is_none());
}

fn item(id: &str, date: &str, loader: Option<&str>) -> OtherResourceFileInfo {
  OtherResourceFileInfo {
    file_id: id.into(),
    name: format!("v{id}"),
    file_date: date.into(),
    loader: loader.map(Into::into),
    ..Default::default()
  }
}

#[test]
fn newest_file_wins_and_the_current_one_is_not_an_update() {
  let items = vec![
    item("a", "2024-01-01T00:00:00Z", Some("fabric")),
    item("c", "2024-03-01T00:00:00Z", Some("fabric")),
    item("b", "2024-02-01T00:00:00Z", Some("fabric")),
  ];
  let update = select_update(items.clone(), ModLoaderType::Fabric, "a").unwrap();
  assert_eq!(update.file_id, "c");
  assert!(select_update(items.clone(), ModLoaderType::Fabric, "c").is_none());
  // An unlisted current file (deleted upstream) still moves to the newest.
  assert_eq!(
    select_update(items, ModLoaderType::Fabric, "gone")
      .unwrap()
      .file_id,
    "c"
  );
}

#[test]
fn an_older_listing_than_the_current_file_is_not_a_downgrade() {
  let items = vec![
    item("old", "2024-01-01T00:00:00Z", None),
    item("cur", "2024-02-01T00:00:00Z", None),
  ];
  assert!(select_update(items, ModLoaderType::Fabric, "cur").is_none());
}

#[test]
fn other_loaders_are_ignored_but_unlabelled_files_are_kept() {
  let items = vec![
    item("fabric", "2024-01-01T00:00:00Z", Some("Fabric")),
    item("forge", "2024-05-01T00:00:00Z", Some("forge")),
    item("blank", "2024-02-01T00:00:00Z", Some("")),
  ];
  assert_eq!(
    select_update(items.clone(), ModLoaderType::Fabric, "x")
      .unwrap()
      .file_id,
    "blank"
  );
  assert_eq!(
    select_update(items.clone(), ModLoaderType::LegacyForge, "x")
      .unwrap()
      .file_id,
    "forge"
  );
  assert!(select_update(vec![], ModLoaderType::Fabric, "x").is_none());
}

fn excluded(id: &str, date: &str) -> OtherResourceFileInfo {
  OtherResourceFileInfo {
    update_excluded: true,
    ..item(id, date, None)
  }
}

#[test]
fn excluded_files_are_never_selected_as_the_update() {
  // The newest file is a server pack: the older client pack wins.
  let items = vec![
    item("client", "2024-01-01T00:00:00Z", None),
    excluded("server", "2024-02-01T00:00:00Z"),
  ];
  assert_eq!(
    select_update(items.clone(), ModLoaderType::Fabric, "old")
      .unwrap()
      .file_id,
    "client"
  );
  // Current is the client pack and only a newer excluded file exists.
  assert!(select_update(items, ModLoaderType::Fabric, "client").is_none());
}

#[test]
fn a_newer_additional_file_does_not_hide_or_replace_the_primary() {
  let items = vec![
    item("v2", "2024-03-01T00:00:00Z", None),
    excluded("v2", "2024-03-01T00:00:00Z"),
    item("v1", "2024-01-01T00:00:00Z", None),
    excluded("v1", "2024-01-01T00:00:00Z"),
  ];
  assert!(select_update(items.clone(), ModLoaderType::Fabric, "v2").is_none());
  let update = select_update(items, ModLoaderType::Fabric, "v1").unwrap();
  assert_eq!(update.file_id, "v2");
  assert!(!update.update_excluded);
}

#[test]
fn nothing_is_selected_when_every_file_is_excluded() {
  let items = vec![
    excluded("a", "2024-01-01T00:00:00Z"),
    excluded("b", "2024-02-01T00:00:00Z"),
  ];
  assert!(select_update(items, ModLoaderType::Fabric, "x").is_none());
}

#[test]
fn same_date_selection_ignores_excluded_files_in_any_order() {
  let date = "2024-01-01T00:00:00Z";
  for items in [
    vec![item("main", date, None), excluded("extra", date)],
    vec![excluded("extra", date), item("main", date, None)],
  ] {
    assert_eq!(
      select_update(items, ModLoaderType::Fabric, "x")
        .unwrap()
        .file_id,
      "main"
    );
  }
}

fn campus(files: serde_json::Value) -> CampusVersion {
  serde_json::from_value(serde_json::json!({
    "id": 7,
    "version_number": "1.2.0",
    "game_version": "1.21.1",
    "loader_type": "neoforge",
    "loader_version": "21.1.5",
    "manifest": { "format": "ustbl.modpack/3", "files": files },
  }))
  .unwrap()
}

#[test]
fn disabled_once_and_rules_ride_along() {
  let sha = "a".repeat(40);
  let mut version = campus(serde_json::json!([
    {"path": "mods/a.jar", "size": 1, "sha1": sha, "source": {"kind": "pack"}, "disabled": true},
    {"path": "config/first.toml", "size": 1, "sha1": sha, "source": {"kind": "pack"}, "once": true},
  ]));
  version.manifest.rules = serde_json::from_value(serde_json::json!([
    {"path": "config/yes_steve_model/cache", "kind": "dir", "state": "ignore"},
    {"path": "resourcepacks/old.zip", "kind": "file", "state": "delete"},
  ]))
  .unwrap();

  let remote = campus_remote(&version, &session()).unwrap();

  assert!(remote.rules_manifest && remote.disabled_authoritative);
  assert_eq!(remote.files[0].path, "mods/a.jar");
  assert!(remote.files[0].disabled && !remote.files[0].once);
  assert_eq!(remote.files[1].path, "config/first.toml");
  assert!(remote.files[1].once && !remote.files[1].disabled);
  assert_eq!(
    remote.rules,
    vec![
      super::super::remote::RemoteRule {
        path: "config/yes_steve_model/cache".into(),
        kind: super::super::remote::RuleKind::Dir,
        state: super::super::remote::RuleState::Ignore,
      },
      super::super::remote::RemoteRule {
        path: "resourcepacks/old.zip".into(),
        kind: super::super::remote::RuleKind::File,
        state: super::super::remote::RuleState::Delete,
      },
    ]
  );
  // Unknown kinds or states are not a manifest.
  version.manifest.rules = serde_json::from_value(serde_json::json!([
    {"path": "config", "kind": "tree", "state": "ignore"},
  ]))
  .unwrap();
  assert!(campus_remote(&version, &session()).is_err());
  version.manifest.rules = serde_json::from_value(serde_json::json!([
    {"path": "config", "kind": "dir", "state": "ship"},
  ]))
  .unwrap();
  assert!(campus_remote(&version, &session()).is_err());
}

/// Packs are never touched by these tests; they only check the mapping.
struct NoTransport;

#[async_trait::async_trait]
impl crate::instance::modpack::sync::packs::PackTransport for NoTransport {
  async fn locate(
    &self,
    _: i64,
    _: &[String],
  ) -> Result<
    crate::instance::modpack::sync::packs::Located,
    crate::instance::modpack::sync::packs::TransportError,
  > {
    unreachable!()
  }
  async fn read_range(
    &self,
    _: &crate::instance::modpack::sync::packs::PackLocation,
    _: u64,
    _: u64,
    _: &Path,
  ) -> Result<(), crate::instance::modpack::sync::packs::TransportError> {
    unreachable!()
  }
}

fn session() -> Arc<PackSession> {
  PackSession::new(Arc::new(NoTransport), 7)
}

#[test]
fn campus_versions_map_every_source_kind() {
  let sha = "a".repeat(40);
  let version = campus(serde_json::json!([
    {"path": "mods/r.jar", "size": 1, "sha1": sha, "source": {"kind": "remote", "url": "https://cdn.example/r.jar"}},
    {"path": "mods/b.jar", "size": 2, "sha1": sha.to_uppercase(), "source": {"kind": "pack"}},
    {"path": "mods/server.jar", "size": 4, "sha1": sha, "env": {"client": "unsupported", "server": "required"}, "source": {"kind": "pack"}},
  ]));
  let packs = session();

  let remote = campus_remote(&version, &packs).unwrap();

  assert_eq!(remote.version_id, "7");
  assert_eq!(remote.label, "1.2.0");
  assert_eq!(remote.loader.loader_type, ModLoaderType::NeoForge);
  assert_eq!(remote.loader.version, "21.1.5");
  let paths: Vec<_> = remote.files.iter().map(|f| f.path.as_str()).collect();
  assert_eq!(paths, ["mods/r.jar", "mods/b.jar"]);
  assert_eq!(remote.files[1].key.sha1, sha);
  match &remote.files[0].source {
    FileSource::Download(param) => assert_eq!(param.src.as_str(), "https://cdn.example/r.jar"),
    other => panic!("{other:?}"),
  }
  match &remote.files[1].source {
    FileSource::Pack(found) => assert!(Arc::ptr_eq(found, &packs)),
    other => panic!("{other:?}"),
  }
}

#[test]
fn native_cleanroom_and_relauncher_forge_follow_different_campus_lines() {
  let mut version = campus(serde_json::json!([]));
  version.game_version = "1.12.2".into();
  version.loader_type = loader_slug(ModLoaderType::Cleanroom).unwrap().into();
  version.loader_version = "0.6.13-alpha".into();
  let remote = campus_remote(&version, &session()).unwrap();
  assert_eq!(remote.loader.loader_type, ModLoaderType::Cleanroom);
  assert_eq!(remote.loader.version, "0.6.13-alpha");
  let lines = [
    CampusLine {
      id: 7,
      version_number: "1.2.0".into(),
      game_version: version.game_version.clone(),
      loader_type: "cleanroom".into(),
    },
    CampusLine {
      id: 6,
      version_number: "1.1.0".into(),
      game_version: version.game_version.clone(),
      loader_type: "forge".into(),
    },
  ];
  let mut origin = origin_with(OriginPlatform::Campus, "6");
  origin.game_version = version.game_version;
  origin.loader_type = ModLoaderType::Forge;
  assert_eq!(
    campus_line_status(&lines, &origin),
    CampusLineStatus::Current
  );
  origin.loader_type = ModLoaderType::Cleanroom;
  assert!(matches!(
    campus_line_status(&lines, &origin),
    CampusLineStatus::Newer { id: 7, .. }
  ));
}

#[test]
fn campus_component_chain_is_read_in_canonical_order() {
  let mut version = campus(serde_json::json!([]));
  assert!(campus_remote(&version, &session())
    .unwrap()
    .components
    .is_none());

  version.manifest.components = serde_json::from_value(serde_json::json!({
    "mmcPack": {
      "formatVersion": 1,
      "components": [
        {"uid": "net.minecraftforge", "version": "10.13.4.1614", "cachedName": "Forge"},
        {"uid": "net.minecraft", "version": "1.7.10", "important": true},
      ],
    },
    "instanceCfg": {"name": "GTNH"},
    "patches": [{"uid": "com.example.loader", "blob": "a".repeat(40), "size": 5}],
    "libraries": [{"path": "libraries/boot-1.jar", "blob": "b".repeat(40), "size": 3}],
  }))
  .unwrap();
  let published = version.manifest.components.as_ref().unwrap();
  assert_eq!(published.patches[0].uid, "com.example.loader");
  assert_eq!(published.libraries[0].path, "libraries/boot-1.jar");
  assert_eq!(published.instance_cfg["name"], "GTNH");
  let chain = campus_remote(&version, &session())
    .unwrap()
    .components
    .unwrap();
  let uids: Vec<_> = chain.iter().map(|c| c.uid.as_str()).collect();
  assert_eq!(uids, ["net.minecraft", "net.minecraftforge"]);
  assert_eq!(chain[1].version, "10.13.4.1614");
}

#[test]
fn retired_source_kinds_malformed_hashes_and_unknown_loaders_are_invalid() {
  let sha = "a".repeat(40);
  for source in [
    serde_json::json!({"kind": "bundle"}),
    serde_json::json!({"kind": "blob"}),
    serde_json::json!({"kind": "remote"}),
  ] {
    let version = campus(serde_json::json!([
      {"path": "a", "size": 1, "sha1": sha, "source": source},
    ]));
    assert!(campus_remote(&version, &session()).is_err());
  }
  // Anything but /3 is refused before any file is looked at.
  let mut old = campus(serde_json::json!([]));
  old.manifest.format = "ustbl.modpack/2".into();
  assert!(campus_remote(&old, &session()).is_err());
  let short = campus(serde_json::json!([
    {"path": "a", "size": 1, "sha1": "abc", "source": {"kind": "pack"}},
  ]));
  assert!(campus_remote(&short, &session()).is_err());

  let mut odd = campus(serde_json::json!([]));
  odd.loader_type = "quilt".into();
  assert!(campus_remote(&odd, &session()).is_err());
}

#[test]
fn overrides_replace_downloads_of_the_same_path() {
  let file = |path: &str, sha1: &str, kind: bool| RemoteFile {
    path: path.into(),
    key: FileKey {
      sha1: sha1.into(),
      size: 1,
    },
    source: if kind {
      FileSource::ArchiveEntry {
        archive: PathBuf::new(),
        entry: path.into(),
      }
    } else {
      FileSource::Download(plain_download("https://example.com/x").unwrap())
    },
    disabled: false,
    once: false,
  };
  let merged = merge_files(
    vec![file("a", "1", false), file("b", "2", false)],
    vec![file("a", "3", true)],
  );
  assert_eq!(merged.len(), 2);
  assert_eq!(merged[0].key.sha1, "3");
  assert!(matches!(merged[0].source, FileSource::ArchiveEntry { .. }));
}

#[test]
fn paths_differing_only_in_case_are_folded_when_their_content_is_the_same() {
  let file = |path: &str, sha1: &str| RemoteFile {
    path: path.into(),
    key: FileKey {
      sha1: sha1.into(),
      size: 1,
    },
    source: FileSource::ArchiveEntry {
      archive: PathBuf::new(),
      entry: path.into(),
    },
    disabled: false,
    once: false,
  };
  let same = merge_files(
    Vec::new(),
    vec![
      file("config/Pack[ABC]/lang/zh_CN.lang", "1"),
      file("config/Pack[abc]/lang/zh_CN.lang", "1"),
      file("config/other.cfg", "2"),
    ],
  );
  let paths: Vec<&str> = same.iter().map(|file| file.path.as_str()).collect();
  assert_eq!(
    paths,
    ["config/Pack[ABC]/lang/zh_CN.lang", "config/other.cfg"]
  );

  // Different content is left for `validate` to refuse.
  let different = merge_files(
    Vec::new(),
    vec![file("config/A.cfg", "1"), file("config/a.cfg", "2")],
  );
  assert_eq!(different.len(), 2);
}

fn origin_with(platform: OriginPlatform, version_id: &str) -> InstanceOrigin {
  InstanceOrigin {
    platform,
    project_id: "p".into(),
    version_id: version_id.into(),
    game_version: "1.21.1".into(),
    loader_type: ModLoaderType::Fabric,
    follow: true,
    pack_format: None,
  }
}

fn archive_version(version_id: &str, sha1: &str) -> LatestVersion {
  LatestVersion {
    version_id: version_id.into(),
    label: version_id.into(),
    payload: Some(Payload::Archive {
      url: "https://cdn.example/pack.zip".into(),
      sha1: sha1.into(),
    }),
  }
}

fn remote_for_test() -> RemoteModpack {
  RemoteModpack {
    version_id: "7".into(),
    label: "1.2.0".into(),
    game_version: "1.21.1".into(),
    loader: BaselineLoader {
      loader_type: ModLoaderType::Fabric,
      version: "0.16.0".into(),
    },
    components: None,
    component_pack: None,
    recommended_memory_mb: None,
    files: vec![
      RemoteFile {
        path: "mods/a.jar".into(),
        key: FileKey {
          sha1: "aa".repeat(20),
          size: 3,
        },
        source: FileSource::Download(plain_download("https://cdn.example/a.jar").unwrap()),
        disabled: false,
        once: false,
      },
      RemoteFile {
        path: "config/b.txt".into(),
        key: FileKey {
          sha1: "bb".repeat(20),
          size: 5,
        },
        source: FileSource::ArchiveEntry {
          archive: PathBuf::from("/tmp/pack.zip"),
          entry: "overrides/config/b.txt".into(),
        },
        disabled: false,
        once: false,
      },
    ],
    rules: Vec::new(),
    rules_manifest: false,
    disabled_authoritative: false,
    optional: Vec::new(),
    path_index: Arc::new(std::sync::OnceLock::new()),
  }
}

fn archive_file(path: &str, content: &str, from_download: bool) -> RemoteFile {
  RemoteFile {
    path: path.into(),
    key: FileKey {
      sha1: hex::encode(Sha1::digest(content.as_bytes())),
      size: content.len() as u64,
    },
    source: if from_download {
      FileSource::Download(plain_download(&format!("https://cdn.example/{content}")).unwrap())
    } else {
      FileSource::ArchiveEntry {
        archive: PathBuf::from("/tmp/pack.zip"),
        entry: format!("overrides/{path}"),
      }
    },
    disabled: false,
    once: false,
  }
}

fn platform_remote(downloads: Vec<RemoteFile>, overrides: Vec<RemoteFile>) -> RemoteModpack {
  let (downloads, overrides) = read_disabled_mods(downloads, overrides);
  RemoteModpack {
    files: merge_files(downloads, overrides),
    rules_manifest: false,
    disabled_authoritative: true,
    ..remote_for_test()
  }
}

#[test]
fn disabled_mods_of_an_archive_are_read_as_disabled_mods() {
  let remote = platform_remote(
    vec![archive_file("mods/dl.jar.disabled", "dl", true)],
    vec![
      archive_file("mods/ov.JAR.DISABLED", "ov", false),
      archive_file("mods/on.jar", "on", false),
    ],
  );

  remote.validate("pack").unwrap();
  let state = |path: &str| {
    let file = remote.file_of(path).unwrap();
    (file.path.clone(), remote.ship_of(path).unwrap().disabled)
  };
  assert_eq!(state("mods/dl.jar"), ("mods/dl.jar".into(), Some(true)));
  assert_eq!(state("mods/ov.jar"), ("mods/ov.JAR".into(), Some(true)));
  assert_eq!(state("mods/on.jar"), ("mods/on.jar".into(), Some(false)));
  assert_eq!(remote.files.len(), 3);
  // A download is still fetched, an override still read out of the archive.
  assert!(matches!(
    remote.file_of("mods/dl.jar").unwrap().source,
    FileSource::Download(_)
  ));
  assert!(matches!(
    remote.file_of("mods/ov.jar").unwrap().source,
    FileSource::ArchiveEntry { .. }
  ));
}

#[test]
fn an_archive_carrying_both_spellings_keeps_the_enabled_one() {
  for (disabled_is_download, enabled_is_download) in
    [(true, true), (true, false), (false, true), (false, false)]
  {
    let disabled = archive_file("mods/a.jar.disabled", "off", disabled_is_download);
    let enabled = archive_file("mods/a.jar", "on", enabled_is_download);
    let (downloads, overrides): (Vec<_>, Vec<_>) = [disabled, enabled]
      .into_iter()
      .partition(|file| matches!(file.source, FileSource::Download(_)));

    let remote = platform_remote(downloads, overrides);

    remote.validate("pack").unwrap();
    assert_eq!(remote.files.len(), 1);
    assert_eq!(remote.files[0].path, "mods/a.jar");
    assert!(!remote.files[0].disabled);
    assert_eq!(remote.files[0].key, archive_file("x", "on", true).key);
  }
}

#[test]
fn a_disabled_suffix_outside_mods_is_skipped() {
  let remote = platform_remote(
    vec![archive_file("resourcepacks/p.zip.disabled", "p", true)],
    vec![
      archive_file("config/a.toml.disabled", "c", false),
      archive_file("mods/.disabled", "e", false),
      archive_file("modsx/b.jar.disabled", "m", false),
      archive_file("mods/keep.jar", "k", false),
    ],
  );

  remote.validate("pack").unwrap();
  let paths: Vec<_> = remote.files.iter().map(|file| file.path.as_str()).collect();
  assert_eq!(paths, ["mods/keep.jar"]);
}

#[test]
fn remote_cache_round_trips_and_matches_only_the_same_version_and_root() {
  let root = std::env::temp_dir().join(format!("ustbl-remote-cache-{}", uuid::Uuid::new_v4()));
  fs::create_dir_all(&root).unwrap();
  let origin = origin_with(OriginPlatform::Modrinth, "7");
  let version = archive_version("7", "cc".repeat(20).as_str());
  let sha1 = "cc".repeat(20);
  fs::create_dir_all(remote_dir(&root)).unwrap();
  fs::write(archive_path(&root, &sha1), b"zip-bytes").unwrap();

  let cache = RemoteCache::new(&origin, &root, &remote_for_test(), Some((&sha1, 9)));
  assert!(cache.matches(&origin, &root, &version));

  // Round trip through JSON.
  let bytes = serde_json::to_vec(&cache).unwrap();
  let back: RemoteCache = serde_json::from_slice(&bytes).unwrap();
  assert!(back.matches(&origin, &root, &version));

  // Another version id, platform or root does not match.
  assert!(!back.matches(&origin, &root, &archive_version("8", &sha1)));
  let other_platform = origin_with(OriginPlatform::CurseForge, "7");
  assert!(!back.matches(&other_platform, &root, &version));
  let other_root = root.join("moved");
  assert!(!back.matches(&origin, &other_root, &version));

  // The archive must still be there with the same size.
  fs::write(archive_path(&root, &sha1), b"changed").unwrap();
  assert!(!back.matches(&origin, &root, &version));
  let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_download_gets_a_part_name_of_its_own_and_old_parts_are_swept() {
  let root = std::env::temp_dir().join(format!("ustbl-archive-part-{}", uuid::Uuid::new_v4()));
  let sha1 = "dd".repeat(20);
  fs::create_dir_all(remote_dir(&root)).unwrap();
  let archive = archive_path(&root, &sha1);

  let (first, second) = (part_path(&archive), part_path(&archive));
  assert_ne!(first, second);
  assert_eq!(first.parent(), archive.parent());
  assert!(first
    .file_name()
    .unwrap()
    .to_string_lossy()
    .starts_with(&format!("{sha1}.zip.")));
  assert!(first.to_string_lossy().ends_with(PART_SUFFIX));

  // The finished archive, another version's parts and the cache are kept.
  let other = archive_path(&root, &"ee".repeat(20));
  let other_part = part_path(&other);
  let cache = remote_cache_path(&root, "v1");
  for path in [&first, &second, &archive, &other, &other_part, &cache] {
    fs::write(path, b"x").unwrap();
  }
  remove_parts_of(&root, &archive);
  assert!(!first.exists() && !second.exists());
  for path in [&archive, &other, &other_part, &cache] {
    assert!(path.exists(), "{path:?} must stay");
  }
  let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_campus_remote_cache_needs_no_archive() {
  let root = std::env::temp_dir().join(format!("ustbl-remote-cache-{}", uuid::Uuid::new_v4()));
  fs::create_dir_all(&root).unwrap();
  let origin = origin_with(OriginPlatform::Campus, "7");
  let version = LatestVersion {
    version_id: "7".into(),
    label: "1.2.0".into(),
    payload: None,
  };
  let cache = RemoteCache::new(&origin, &root, &remote_for_test(), None);
  assert!(cache.matches(&origin, &root, &version));
  assert!(!cache.matches(
    &origin,
    &root,
    &archive_version("7", "cc".repeat(20).as_str())
  ));
  let _ = fs::remove_dir_all(&root);
}

#[test]
fn archive_entries_are_hashed_without_extracting() {
  let path = std::env::temp_dir().join(format!("ustbl-src-test-{}.zip", uuid::Uuid::new_v4()));
  {
    let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
    zip
      .start_file("overrides/a.txt", zip::write::SimpleFileOptions::default())
      .unwrap();
    zip.write_all(b"hello").unwrap();
    zip.finish().unwrap();
  }
  let mut zip = zip::ZipArchive::new(File::open(&path).unwrap()).unwrap();
  let key = hash_zip_entry(&mut zip, &path, "overrides/a.txt").unwrap();
  drop(zip);
  let _ = fs::remove_file(&path);
  assert_eq!(key.size, 5);
  assert_eq!(key.sha1, "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d");
}

fn manifest_download(
  root: &Path,
  relative: &str,
  sha1: Option<&str>,
  size: Option<u64>,
) -> ModpackDownload {
  let mut param = *plain_download(&format!("https://cdn.example/{relative}")).unwrap();
  param.dest = root.join(relative);
  param.sha1 = sha1.map(str::to_string);
  ModpackDownload {
    param,
    size,
    optional: false,
    select_key: String::new(),
  }
}

fn hashless_root() -> PathBuf {
  let root = std::env::temp_dir().join(format!("ustbl-hashless-{}", uuid::Uuid::new_v4()));
  fs::create_dir_all(&root).unwrap();
  root
}

const HELLO_SHA1: &str = "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d";

#[tokio::test]
async fn downloads_missing_a_hash_or_size_are_fetched_and_keyed() {
  let root = hashless_root();
  let calls = Mutex::new(Vec::new());
  let fetch = |param: DownloadParam| {
    calls.lock().unwrap().push(param.src.to_string());
    async move {
      fs::create_dir_all(param.dest.parent().unwrap()).unwrap();
      fs::write(&param.dest, b"hello").unwrap();
      Ok(())
    }
  };
  let files = download_files(
    &root,
    vec![
      manifest_download(&root, "mods/full.jar", Some(&"AB".repeat(20)), Some(7)),
      manifest_download(&root, "mods/no-sha.jar", None, Some(5)),
      manifest_download(&root, "mods/no-size.jar", Some(HELLO_SHA1), None),
      manifest_download(&root, "mods/neither.jar", None, None),
    ],
    fetch,
  )
  .await
  .unwrap();

  // The complete one is described as is and never fetched.
  let by_path: HashMap<_, _> = files.iter().map(|f| (f.path.as_str(), f)).collect();
  assert_eq!(files.len(), 4);
  let full = by_path["mods/full.jar"];
  assert!(matches!(full.source, FileSource::Download(_)));
  assert_eq!(full.key.sha1, "ab".repeat(20));
  assert_eq!(full.key.size, 7);
  for name in ["mods/no-sha.jar", "mods/no-size.jar", "mods/neither.jar"] {
    let file = by_path[name];
    assert_eq!(file.key.sha1, HELLO_SHA1, "{name}");
    assert_eq!(file.key.size, 5, "{name}");
    let FileSource::Cached { path } = &file.source else {
      panic!("{name} is not cached");
    };
    assert_eq!(fs::read(path).unwrap(), b"hello");
  }
  let mut fetched = calls.lock().unwrap().clone();
  fetched.sort();
  assert_eq!(fetched.len(), 3);
  assert!(!fetched.iter().any(|url| url.ends_with("full.jar")));
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_file_fetched_before_is_reused_and_a_stale_one_is_fetched_again() {
  let root = hashless_root();
  let count = Mutex::new(0usize);
  let content = Mutex::new(b"hello".to_vec());
  let fetch = |param: DownloadParam| {
    *count.lock().unwrap() += 1;
    let bytes = content.lock().unwrap().clone();
    async move {
      fs::create_dir_all(param.dest.parent().unwrap()).unwrap();
      fs::write(&param.dest, bytes).unwrap();
      Ok(())
    }
  };
  let ask = |sha1: Option<&str>| vec![manifest_download(&root, "mods/a.jar", sha1, None)];

  let first = download_files(&root, ask(None), &fetch).await.unwrap();
  let again = download_files(&root, ask(None), &fetch).await.unwrap();
  assert_eq!(*count.lock().unwrap(), 1);
  assert_eq!(first[0].key, again[0].key);

  // The manifest's own hash disagrees with the kept file: fetch anew.
  *content.lock().unwrap() = b"new".to_vec();
  let wanted = hex::encode(Sha1::digest(b"new"));
  let renewed = download_files(&root, ask(Some(&wanted)), &fetch)
    .await
    .unwrap();
  assert_eq!(*count.lock().unwrap(), 2);
  assert_eq!(renewed[0].key.sha1, wanted);
  assert_eq!(renewed[0].key.size, 3);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_hashless_file_must_match_the_declared_size_on_download_and_reuse() {
  let root = crate::storage::test_support::TempDir::new("hashless-size");
  let ask = || vec![manifest_download(&root.0, "mods/a.jar", None, Some(5))];
  let fetch = |bytes: &'static [u8]| {
    move |param: DownloadParam| async move {
      fs::create_dir_all(param.dest.parent().unwrap()).unwrap();
      fs::write(param.dest, bytes).unwrap();
      Ok(())
    }
  };
  assert_eq!(
    download_files(&root.0, ask(), fetch(b"bad")).await.err(),
    Some(InstanceError::ModpackUpdateVerifyFailed.into())
  );
  let files = download_files(&root.0, ask(), fetch(b"hello"))
    .await
    .unwrap();
  let FileSource::Cached { path } = &files[0].source else {
    panic!()
  };
  fs::write(path, b"truncated").unwrap();
  let repaired = download_files(&root.0, ask(), fetch(b"hello"))
    .await
    .unwrap();
  assert_eq!(repaired[0].key.sha1, HELLO_SHA1);
  assert_eq!(fs::read(path).unwrap(), b"hello");
}

#[tokio::test]
async fn a_failed_download_of_a_hashless_file_is_an_error_and_leaves_no_file() {
  let root = hashless_root();
  let fetch = |param: DownloadParam| async move {
    fs::create_dir_all(param.dest.parent().unwrap()).unwrap();
    fs::write(&param.dest, b"partial").unwrap();
    Err::<(), _>(USTBLError("boom".into()))
  };
  let result = download_files(
    &root,
    vec![manifest_download(&root, "mods/a.jar", None, None)],
    fetch,
  )
  .await;
  assert!(result.is_err());
  let files_dir = remote_dir(&root).join("files");
  assert!(fs::read_dir(&files_dir).unwrap().next().is_none());
  let _ = fs::remove_dir_all(root);
}

#[test]
fn a_remote_cache_with_a_missing_kept_file_is_not_a_hit() {
  let root = hashless_root();
  let kept = root.join("kept.bin");
  fs::write(&kept, b"hello").unwrap();
  let mut remote = remote_for_test();
  remote.files.push(RemoteFile {
    path: "mods/a.jar".into(),
    key: FileKey {
      sha1: HELLO_SHA1.into(),
      size: 5,
    },
    source: FileSource::Cached { path: kept.clone() },
    disabled: false,
    once: false,
  });
  let stored = super::super::remote::StoredRemoteModpack::from(&remote);
  assert!(stored.cached_files_present());
  fs::write(&kept, b"hi").unwrap();
  assert!(!stored.cached_files_present());
  fs::remove_file(&kept).unwrap();
  assert!(!stored.cached_files_present());
  let _ = fs::remove_dir_all(root);
}

// ---- local import ----

fn local_zip(entries: &[(&str, &[u8])]) -> PathBuf {
  let path = std::env::temp_dir().join(format!("ustbl-local-{}.zip", uuid::Uuid::new_v4()));
  let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
  for (name, content) in entries {
    zip
      .start_file(*name, zip::write::SimpleFileOptions::default())
      .unwrap();
    zip.write_all(content).unwrap();
  }
  zip.finish().unwrap();
  path
}

fn local_origin() -> InstanceOrigin {
  InstanceOrigin {
    game_version: "1.20.1".into(),
    loader_type: ModLoaderType::Unknown,
    follow: false,
    ..origin_with(OriginPlatform::Local, "")
  }
}

fn local_version() -> LatestVersion {
  LatestVersion {
    version_id: "ab".repeat(20),
    label: "1.0".into(),
    payload: Some(Payload::Archive {
      url: String::new(),
      sha1: "ab".repeat(20),
    }),
  }
}

/// `local_remote` without the platform lookups: the downloads are given.
async fn offline_remote(
  archive: &Path,
  root: &Path,
  downloads: Vec<ModpackDownload>,
) -> USTBLResult<RemoteModpack> {
  let (origin, latest) = (local_origin(), local_version());
  match LocalPack::open(archive)? {
    LocalPack::Platform(manifest) => {
      let line = manifest_line(&manifest, &origin)?;
      remote_from_downloads(
        &manifest,
        line,
        downloads,
        |_| async { Ok(()) },
        archive,
        root,
        "inst",
        &latest,
      )
      .await
    }
    LocalPack::MultiMc(facts, pack) => multimc_remote(facts, pack, archive, "inst", &latest).await,
  }
}

fn mrpack_index(dependencies: &str) -> String {
  format!(r#"{{"versionId":"1","name":"test","files":[],"dependencies":{{{dependencies}}}}}"#)
}

fn curseforge_manifest(loaders: &str) -> String {
  format!(
    r#"{{"name":"cf","version":"2","author":"a","overrides":"overrides","minecraft":{{"version":"1.20.1","modLoaders":[{loaders}]}},"files":[]}}"#
  )
}

fn mmc_pack_json(loader: &str) -> String {
  format!(
    r#"{{"formatVersion":1,"components":[{{"uid":"net.minecraft","version":"1.20.1","important":true}}{loader}]}}"#
  )
}

fn file_of<'a>(remote: &'a RemoteModpack, path: &str) -> &'a RemoteFile {
  remote
    .files
    .iter()
    .find(|file| file.path == path)
    .unwrap_or_else(|| panic!("{path} missing from {:?}", remote.files))
}

#[tokio::test]
async fn a_local_mrpack_is_described_by_its_manifest_and_overrides() {
  let root = hashless_root();
  let index = mrpack_index(r#""minecraft":"1.20.1","fabric-loader":"0.15.0""#);
  let archive = local_zip(&[
    ("modrinth.index.json", index.as_bytes()),
    ("overrides/config/a.cfg", b"hello"),
    ("overrides/mods/own.jar", b"jar"),
    ("server-overrides/config/server.cfg", b"no"),
  ]);
  let listed = manifest_download(&root, "mods/listed.jar", Some(HELLO_SHA1), Some(5));
  let shadowed = manifest_download(&root, "config/a.cfg", Some(&"cd".repeat(20)), Some(9));
  let remote = offline_remote(&archive, &root, vec![listed, shadowed])
    .await
    .unwrap();

  assert_eq!(remote.game_version, "1.20.1");
  assert_eq!(
    (remote.loader.loader_type, remote.loader.version.as_str()),
    (ModLoaderType::Fabric, "0.15.0")
  );
  assert_eq!(remote.version_id, "ab".repeat(20));
  assert!(remote.component_pack.is_none() && remote.components.is_none());
  assert!(matches!(
    file_of(&remote, "mods/listed.jar").source,
    FileSource::Download(_)
  ));
  // An override wins over a download of the same path.
  let shadow = file_of(&remote, "config/a.cfg");
  assert!(matches!(shadow.source, FileSource::ArchiveEntry { .. }));
  assert_eq!(shadow.key.sha1, HELLO_SHA1);
  assert!(remote.files.iter().all(|f| f.path != "config/server.cfg"));
  assert_eq!(remote.files.len(), 3);
  let _ = fs::remove_file(archive);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_local_curseforge_pack_declares_its_loader_and_a_loaderless_pack_is_vanilla() {
  let root = hashless_root();
  let manifest = curseforge_manifest(r#"{"id":"forge-47.1.0","primary":true}"#);
  let archive = local_zip(&[
    ("manifest.json", manifest.as_bytes()),
    ("overrides/options.txt", b"x"),
  ]);
  let remote = offline_remote(&archive, &root, Vec::new()).await.unwrap();
  assert_eq!(
    (remote.loader.loader_type, remote.loader.version.as_str()),
    (ModLoaderType::Forge, "47.1.0")
  );
  assert_eq!(remote.files.len(), 1);
  let _ = fs::remove_file(archive);

  let manifest = curseforge_manifest("");
  let archive = local_zip(&[("manifest.json", manifest.as_bytes())]);
  let vanilla = offline_remote(&archive, &root, Vec::new()).await.unwrap();
  assert_eq!(vanilla.loader.loader_type, ModLoaderType::Unknown);
  assert!(vanilla.loader.version.is_empty());
  let _ = fs::remove_file(archive);

  let index = mrpack_index(r#""minecraft":"1.20.1""#);
  let archive = local_zip(&[("modrinth.index.json", index.as_bytes())]);
  let vanilla = offline_remote(&archive, &root, Vec::new()).await.unwrap();
  assert_eq!(vanilla.loader.loader_type, ModLoaderType::Unknown);
  let _ = fs::remove_file(archive);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn quilt_is_refused_for_the_platform_formats_but_kept_for_multimc() {
  let root = hashless_root();
  let index = mrpack_index(r#""minecraft":"1.20.1","quilt-loader":"0.20.0""#);
  let mrpack = local_zip(&[("modrinth.index.json", index.as_bytes())]);
  let manifest = curseforge_manifest(r#"{"id":"quilt-0.20.0","primary":true}"#);
  let curseforge = local_zip(&[("manifest.json", manifest.as_bytes())]);
  let liteloader = curseforge_manifest(r#"{"id":"liteloader-1.0","primary":true}"#);
  let lite = local_zip(&[("manifest.json", liteloader.as_bytes())]);
  for archive in [&mrpack, &curseforge, &lite] {
    let error = offline_remote(archive, &root, Vec::new())
      .await
      .unwrap_err();
    assert_eq!(error.0, InstanceError::UnsupportedModLoader.to_string());
    let _ = fs::remove_file(archive);
  }

  let pack = mmc_pack_json(r#",{"uid":"org.quiltmc.quilt-loader","version":"0.20.0"}"#);
  let archive = local_zip(&[
    ("mmc-pack.json", pack.as_bytes()),
    ("instance.cfg", b"name=Quilty\n"),
  ]);
  let remote = offline_remote(&archive, &root, Vec::new()).await.unwrap();
  assert_eq!(remote.loader.loader_type, ModLoaderType::Quilt);
  let _ = fs::remove_file(archive);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_picked_archive_tells_its_format_and_game_version() {
  let index = mrpack_index(r#""minecraft":"1.20.1","fabric-loader":"0.15.0""#);
  let mrpack = local_zip(&[("modrinth.index.json", index.as_bytes())]);
  let manifest = curseforge_manifest(r#"{"id":"forge-47.1.0","primary":true}"#);
  let curseforge = local_zip(&[("manifest.json", manifest.as_bytes())]);
  let pack = mmc_pack_json(r#",{"uid":"net.fabricmc.fabric-loader","version":"0.15.0"}"#);
  let multimc = local_zip(&[
    ("mmc-pack.json", pack.as_bytes()),
    ("instance.cfg", b"name=Pack\n"),
  ]);
  let other = local_zip(&[("readme.txt", b"no pack")]);
  for (archive, format) in [
    (&mrpack, PackFormat::Modrinth),
    (&curseforge, PackFormat::CurseForge),
    (&multimc, PackFormat::MultiMc),
  ] {
    let facts = local_pack_facts(archive).await.unwrap();
    assert_eq!(facts.format, format);
    assert_eq!(facts.game_version, "1.20.1");
    assert_eq!(detect_pack_format(archive), Some(format));
  }
  assert!(local_pack_facts(&other).await.is_err());
  assert_eq!(detect_pack_format(&other), None);
  assert_eq!(detect_pack_format(Path::new("missing.zip")), None);
  for archive in [mrpack, curseforge, multimc, other] {
    let _ = fs::remove_file(archive);
  }
}

#[tokio::test]
async fn a_multimc_pack_becomes_a_component_pack_with_its_shipped_files() {
  let root = hashless_root();
  let pack = mmc_pack_json(r#",{"uid":"net.fabricmc.fabric-loader","version":"0.15.0"}"#);
  for base in ["", "Pack/"] {
    let name = |rest: &str| format!("{base}{rest}");
    let entries = [
      (name("mmc-pack.json"), pack.as_bytes().to_vec()),
      (
        name("instance.cfg"),
        b"name=Pack\nJvmArgs=-Xmx2G\n".to_vec(),
      ),
      (
        name("patches/net.fabricmc.fabric-loader.json"),
        b"{\"uid\":1}".to_vec(),
      ),
      (name("libraries/custom.jar"), b"hello".to_vec()),
      (name("patches/../../evil.json"), b"x".to_vec()),
      (name(".minecraft/mods/m.jar"), b"jar".to_vec()),
      (name(".minecraft/config/c.cfg"), b"cfg".to_vec()),
    ];
    let refs: Vec<(&str, &[u8])> = entries
      .iter()
      .map(|(name, content)| (name.as_str(), content.as_slice()))
      .collect();
    let archive = local_zip(&refs);
    let remote = offline_remote(&archive, &root, Vec::new()).await.unwrap();

    assert_eq!(remote.game_version, "1.20.1");
    assert_eq!(
      (remote.loader.loader_type, remote.loader.version.as_str()),
      (ModLoaderType::Fabric, "0.15.0")
    );
    let mut paths: Vec<&str> = remote.files.iter().map(|f| f.path.as_str()).collect();
    paths.sort();
    assert_eq!(paths, ["config/c.cfg", "mods/m.jar"], "base {base:?}");
    let chain = remote.components.as_ref().unwrap();
    assert!(chain.iter().any(|c| c.uid == "net.fabricmc.fabric-loader"));
    let component_pack = remote.component_pack.as_ref().unwrap();
    let mut shipped: Vec<&str> = component_pack
      .files
      .iter()
      .map(|f| f.path.as_str())
      .collect();
    shipped.sort();
    assert_eq!(
      shipped,
      [
        "libraries/custom.jar",
        "patches/net.fabricmc.fabric-loader.json"
      ]
    );
    let library = component_pack
      .files
      .iter()
      .find(|f| f.path == "libraries/custom.jar")
      .unwrap();
    assert_eq!(
      (library.key.sha1.as_str(), library.key.size),
      (HELLO_SHA1, 5)
    );
    assert_eq!(component_pack.instance_cfg["name"], "Pack");
    assert_eq!(component_pack.instance_cfg["JvmArgs"], "-Xmx2G");
    // The pack is kept as shipped, flags the typed manifest does not model included.
    assert_eq!(component_pack.mmc_pack["components"][0]["important"], true);

    // What the update engine stores between planning and applying.
    let origin = local_origin();
    let cache = RemoteCache::new(&origin, &root, &remote, Some((&"ab".repeat(20), 1)));
    let bytes = serde_json::to_vec(&cache).unwrap();
    let cache: RemoteCache = serde_json::from_slice(&bytes).unwrap();
    let restored = RemoteModpack::from_stored(cache.remote, |_| unreachable!());
    assert_eq!(restored.component_pack.unwrap().files.len(), 2);
    assert_eq!(restored.files.len(), 2);
    let _ = fs::remove_file(archive);
  }
  let _ = fs::remove_dir_all(root);
}

/// A picked archive is untrusted. A file it ships or asks for that would land
/// in the update folder, or outside the instance, must not get through: the
/// install validates the remote before it writes anything.
#[tokio::test]
async fn a_local_pack_cannot_reach_the_update_folder_or_leave_the_instance() {
  let root = hashless_root();
  let index = mrpack_index(r#""minecraft":"1.20.1""#);
  for planted in [
    ".ustbl-update/journal.json",
    ".USTBL-UPDATE/backup/files/x.bat",
  ] {
    let entry = format!("overrides/{planted}");
    let archive = local_zip(&[
      ("modrinth.index.json", index.as_bytes()),
      (entry.as_str(), br#"{"state":"committing"}"#),
    ]);
    let checked = offline_remote(&archive, &root, Vec::new())
      .await
      .and_then(|remote| remote.validate("inst"));
    assert!(checked.is_err(), "{planted} was accepted");
    let _ = fs::remove_file(archive);
  }

  let archive = local_zip(&[("modrinth.index.json", index.as_bytes())]);
  let escaping = manifest_download(&root, "../escape.jar", Some(HELLO_SHA1), Some(5));
  let checked = offline_remote(&archive, &root, vec![escaping])
    .await
    .and_then(|remote| remote.validate("inst"));
  assert!(checked.is_err(), "a path leaving the instance was accepted");

  // An absolute path replaces the instance root when joined; such a file is
  // not one of the instance's and is left out.
  let outside = std::env::temp_dir().join(format!("ustbl-outside-{}.jar", uuid::Uuid::new_v4()));
  let mut absolute = manifest_download(&root, "mods/a.jar", Some(HELLO_SHA1), Some(5));
  absolute.param.dest = outside.clone();
  let remote = offline_remote(&archive, &root, vec![absolute])
    .await
    .unwrap();
  assert!(remote.files.is_empty(), "{:?}", remote.files);
  assert!(!outside.exists());
  let _ = fs::remove_file(archive);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn an_archive_that_is_none_of_the_formats_is_refused() {
  let root = hashless_root();
  let archive = local_zip(&[("readme.txt", b"hi")]);
  assert!(offline_remote(&archive, &root, Vec::new()).await.is_err());
  // A broken manifest of a known format is not mistaken for a MultiMC pack.
  let broken = local_zip(&[("modrinth.index.json", b"{")]);
  assert!(offline_remote(&broken, &root, Vec::new()).await.is_err());
  // A MultiMC pack without a game version is refused as well.
  let no_game = local_zip(&[
    ("mmc-pack.json", br#"{"formatVersion":1,"components":[]}"#),
    ("instance.cfg", b"name=x\n"),
  ]);
  assert!(offline_remote(&no_game, &root, Vec::new()).await.is_err());
  for path in [archive, broken, no_game] {
    let _ = fs::remove_file(path);
  }
  let _ = fs::remove_dir_all(root);
}
