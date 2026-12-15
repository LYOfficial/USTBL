use super::super::range_zip::testing::{build_zip, BytesSource, TestEntry};
use super::super::sources::{LatestVersion, Payload};
use super::*;
use crate::instance::models::misc::{InstanceOrigin, ModLoaderType, OriginPlatform};
use crate::instance::modpack::core::baseline::{BaselineFile, BaselineLoader};
use crate::tasks::download::DownloadParam;

fn loader() -> BaselineLoader {
  BaselineLoader {
    loader_type: ModLoaderType::Fabric,
    version: "0.16.0".into(),
  }
}

fn origin() -> InstanceOrigin {
  InstanceOrigin {
    platform: OriginPlatform::Modrinth,
    project_id: "p".into(),
    version_id: "1".into(),
    game_version: "1.21.1".into(),
    loader_type: ModLoaderType::Fabric,
    follow: true,
    pack_format: None,
  }
}

fn latest() -> LatestVersion {
  LatestVersion {
    version_id: "2".into(),
    label: "2.0".into(),
    payload: Some(Payload::Archive {
      url: "https://cdn.example/pack.mrpack".into(),
      sha1: "ab".repeat(20),
    }),
  }
}

fn real_key(content: &[u8]) -> FileKey {
  FileKey {
    sha1: hex::encode(Sha1::digest(content)),
    size: content.len() as u64,
  }
}

/// The platform-side facts: one downloaded mod and the `overrides` layer.
fn facts() -> ArchiveFacts {
  ArchiveFacts {
    game_version: "1.21.1".into(),
    loader: loader(),
    overrides_paths: vec!["overrides".into()],
    recommended_memory_mb: None,
    optional: Vec::new(),
    downloads: vec![RemoteFile {
      path: "mods/a.jar".into(),
      key: real_key(b"jar-a"),
      source: FileSource::Download(Box::new(DownloadParam {
        src: "https://cdn.example/a.jar".parse().unwrap(),
        dest: PathBuf::new(),
        filename: None,
        sha1: None,
        custom_headers: None,
        transfer_options: Default::default(),
      })),
      disabled: false,
      once: false,
    }],
  }
}

fn instance_dir() -> PathBuf {
  let root = std::env::temp_dir().join(format!("ustbl-preview-{}", uuid::Uuid::new_v4()));
  std::fs::create_dir_all(&root).unwrap();
  root
}

fn write(root: &Path, path: &str, content: &[u8]) {
  let full = root.join(path);
  std::fs::create_dir_all(full.parent().unwrap()).unwrap();
  std::fs::write(full, content).unwrap();
}

fn baseline_of(files: &[(&str, &[u8], bool)]) -> ModpackBaseline {
  ModpackBaseline::build(
    &origin(),
    loader(),
    files
      .iter()
      .map(|(path, content, disabled)| BaselineFile::managed(path, real_key(content), *disabled))
      .collect(),
  )
}

/// The version's archive: `overrides/<path>` entries, stored.
fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
  let mut entries = vec![TestEntry::new("modrinth.index.json", b"{}")];
  entries.extend(
    files
      .iter()
      .map(|(path, content)| TestEntry::new(&format!("overrides/{path}"), content)),
  );
  build_zip(&entries, b"", false)
}

/// The full path: every entry hashed for real, then compared and finished
/// the way the apply does it.
async fn full_plan(
  root: &Path,
  baseline: &ModpackBaseline,
  files: &[(&str, &[u8])],
  contents: &BTreeMap<String, Vec<u8>>,
) -> (Prepared, RemoteModpack) {
  let overrides = files
    .iter()
    .map(|(path, content)| RemoteFile {
      path: path.to_string(),
      key: real_key(content),
      source: FileSource::ArchiveEntry {
        archive: PathBuf::from("pack.mrpack"),
        entry: format!("overrides/{path}"),
      },
      disabled: false,
      once: false,
    })
    .collect();
  let remote = assemble_remote(&latest(), facts(), overrides);
  remote.validate("pack").unwrap();
  let compared = compare(root, baseline, &remote).await.unwrap();
  let prepared = finish(compared, root, &remote, contents).unwrap();
  (prepared, remote)
}

async fn preview(
  root: &Path,
  baseline: &ModpackBaseline,
  bytes: Vec<u8>,
) -> (PreviewRun, BytesSource, ZipListing) {
  let source = BytesSource::new(bytes);
  let listing = read_listing(&source).await.unwrap();
  let remote = preview_remote(
    facts(),
    &latest(),
    &listing,
    &source,
    root,
    "pack",
    baseline,
  )
  .await
  .unwrap();
  let run = run_preview(root, baseline, remote, &listing, &source, false)
    .await
    .unwrap();
  (run, source, listing)
}

fn listed(run: &PreviewRun, path: &str) -> (FileKey, bool) {
  let file = run
    .remote
    .files
    .iter()
    .find(|file| file.path == path)
    .unwrap();
  match &file.source {
    FileSource::Listed { exact, .. } => (file.key.clone(), *exact),
    other => panic!("{other:?}"),
  }
}

#[test]
fn the_synthetic_key_is_a_stable_sha1_shaped_value_of_the_entry() {
  let key = synthetic_key("config/a.toml", 7, 12);
  assert_eq!(key.sha1.len(), 40);
  assert!(key.sha1.bytes().all(|b| b.is_ascii_hexdigit()));
  assert_eq!(key, synthetic_key("config/a.toml", 7, 12));
  assert_ne!(key, synthetic_key("config/b.toml", 7, 12));
  assert_ne!(key, synthetic_key("config/a.toml", 8, 12));
  assert_ne!(key.sha1, real_key(b"x").sha1);
}

#[tokio::test]
async fn the_mapping_covers_every_branch() {
  let root = instance_dir();
  let theirs = b"remote content";
  let padding = vec![7u8; 300 * 1024];
  let files: Vec<(&str, &[u8])> = vec![
    // Local file equals the entry.
    ("config/same.toml", theirs),
    // Local was edited, the baseline copy equals the entry.
    ("config/edited-with-copy.toml", theirs),
    // Local was edited, no copy, same size as the baseline: read for real.
    ("config/edited-no-copy.dat", theirs),
    // Different size than the baseline and the local file.
    ("config/new-size.toml", b"a much longer remote content"),
    // Only the disabled variant of a mod is there.
    ("mods/b.jar", b"jar-b!"),
    // Nothing local, nothing in the baseline.
    ("config/added.toml", b"added"),
    // Past the tail the first request reads, so that a read shows as a request.
    ("config/zz-padding.bin", &padding),
  ];
  write(&root, "config/same.toml", theirs);
  write(&root, "config/edited-with-copy.toml", b"local edit!!!!!");
  write(&root, "config/edited-no-copy.dat", b"local edit!!!!!");
  write(&root, "config/new-size.toml", b"old");
  write(&root, "mods/b.jar.disabled", b"jar-b!");
  let baseline = baseline_of(&[
    ("config/same.toml", theirs, false),
    ("config/edited-with-copy.toml", theirs, false),
    ("config/edited-no-copy.dat", b"other content!", false),
    ("config/new-size.toml", b"old", false),
    ("mods/b.jar", b"jar-b!", true),
  ]);
  base_store::store(
    &root,
    &BaselineFile::managed("config/edited-with-copy.toml", real_key(theirs), false),
    theirs,
  )
  .unwrap();

  let bytes = archive(&files);
  let source = BytesSource::new(bytes);
  let listing = read_listing(&source).await.unwrap();
  let remote = preview_remote(
    facts(),
    &latest(),
    &listing,
    &source,
    &root,
    "pack",
    &baseline,
  )
  .await
  .unwrap();
  let key_of = |path: &str| {
    let file = remote.files.iter().find(|file| file.path == path).unwrap();
    match &file.source {
      FileSource::Listed { exact, .. } => (file.key.clone(), *exact),
      other => panic!("{other:?}"),
    }
  };
  assert_eq!(key_of("config/same.toml"), (real_key(theirs), true));
  assert_eq!(
    key_of("config/edited-with-copy.toml"),
    (real_key(theirs), true)
  );
  assert_eq!(
    key_of("config/edited-no-copy.dat"),
    (real_key(theirs), true)
  );
  assert_eq!(key_of("mods/b.jar"), (real_key(b"jar-b!"), true));
  for path in ["config/new-size.toml", "config/added.toml"] {
    let (key, exact) = key_of(path);
    let content = files.iter().find(|(p, _)| *p == path).unwrap().1;
    assert!(!exact, "{path}");
    assert_eq!(key.size, content.len() as u64);
    assert_ne!(key, real_key(content));
  }
  // Only the one entry nothing could settle was read: the tail and the
  // directory come in one request, then a header and the data.
  assert_eq!(source.requests(), 1 + 2);
  // The downloaded mod keeps the platform's key.
  assert_eq!(
    remote
      .files
      .iter()
      .find(|f| f.path == "mods/a.jar")
      .unwrap()
      .key,
    real_key(b"jar-a")
  );
  let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_preview_cannot_be_applied_or_stored() {
  let root = instance_dir();
  let baseline = baseline_of(&[]);
  let (run, _, _) = preview(&root, &baseline, archive(&[("config/a.toml", b"a")])).await;
  assert!(run.remote.has_listed_files());
  assert!(super::super::remote::StoredRemoteModpack::from(&run.remote).has_listed_files());
  let json = serde_json::to_string(&super::super::remote::StoredRemoteModpack::from(
    &run.remote,
  ))
  .unwrap();
  let back: super::super::remote::StoredRemoteModpack = serde_json::from_str(&json).unwrap();
  assert!(back.has_listed_files());
  let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn the_preview_plan_shows_what_the_full_plan_shows() {
  let root = instance_dir();
  let files: Vec<(&str, &[u8])> = vec![
    ("config/unchanged.toml", b"same"),
    ("config/updated.toml", b"new version of the file"),
    ("config/added.toml", b"added"),
    ("config/local-wins.toml", b"remote wins"),
  ];
  write(&root, "config/unchanged.toml", b"same");
  write(&root, "config/updated.toml", b"old");
  write(&root, "config/local-wins.toml", b"edited locally");
  write(&root, "config/removed.toml", b"gone");
  write(&root, "mods/a.jar", b"jar-a");
  let baseline = baseline_of(&[
    ("config/unchanged.toml", b"same", false),
    ("config/updated.toml", b"old", false),
    ("config/local-wins.toml", b"orig", false),
    ("config/removed.toml", b"gone", false),
  ]);
  let (run, _, _) = preview(&root, &baseline, archive(&files)).await;
  let (full, _) = full_plan(&root, &baseline, &files, &BTreeMap::new()).await;

  assert_ne!(run.prepared.plan_hash, full.plan_hash);
  assert_eq!(
    shape(&run.prepared, &run.loader_change),
    shape(&full, &None)
  );
  assert!(!full.diff.changes.is_empty() && !full.diff.conflicts.is_empty());
  let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn conflicting_text_is_fetched_given_its_real_key_and_merged() {
  let root = instance_dir();
  let base: &[u8] = b"a=1\nb=2\nc=3\nd=4\ne=5\nf=6\ng=7\n";
  let local: &[u8] = b"a=1\nb=2\nc=3\nd=4\ne=5\nf=6\ng=local\n";
  let remote_text: &[u8] = b"a=remote\nb=2\nc=3\nd=4\ne=5\nf=6\ng=7\n";
  write(&root, "config/merge.properties", local);
  let baseline = baseline_of(&[("config/merge.properties", base, false)]);
  base_store::store(
    &root,
    &BaselineFile::managed("config/merge.properties", real_key(base), false),
    base,
  )
  .unwrap();
  let files: Vec<(&str, &[u8])> = vec![("config/merge.properties", remote_text)];

  let (run, _, _) = preview(&root, &baseline, archive(&files)).await;
  // Merged automatically, with the real key from the fetched content.
  assert_eq!(run.prepared.diff.auto_merged.len(), 1);
  assert!(run.prepared.diff.conflicts.is_empty());
  assert_eq!(
    listed(&run, "config/merge.properties"),
    (real_key(remote_text), true)
  );
  let contents = BTreeMap::from([("config/merge.properties".to_string(), remote_text.to_vec())]);
  let (full, _) = full_plan(&root, &baseline, &files, &contents).await;
  assert_eq!(
    run.prepared.merged_contents, full.merged_contents,
    "the merged bytes are the same"
  );
  assert_eq!(shape(&run.prepared, &None), shape(&full, &None));
  let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn line_conflicts_keep_their_blocks_in_the_preview() {
  let root = instance_dir();
  let base: &[u8] = b"x=1\n";
  let local: &[u8] = b"x=local\n";
  let remote_text: &[u8] = b"x=remote\n";
  write(&root, "config/clash.properties", local);
  let baseline = baseline_of(&[("config/clash.properties", base, false)]);
  base_store::store(
    &root,
    &BaselineFile::managed("config/clash.properties", real_key(base), false),
    base,
  )
  .unwrap();
  let files: Vec<(&str, &[u8])> = vec![("config/clash.properties", remote_text)];
  let (run, _, _) = preview(&root, &baseline, archive(&files)).await;
  let contents = BTreeMap::from([("config/clash.properties".to_string(), remote_text.to_vec())]);
  let (full, _) = full_plan(&root, &baseline, &files, &contents).await;
  assert_eq!(run.prepared.diff.conflicts.len(), 1);
  assert!(!run.prepared.diff.conflicts[0].hunks.is_empty());
  assert_eq!(
    run.prepared.diff.conflicts[0].hunks,
    full.diff.conflicts[0].hunks
  );
  assert_eq!(shape(&run.prepared, &None), shape(&full, &None));
  assert_eq!(
    run.prepared.conflict_sources.keys().collect::<Vec<_>>(),
    full.conflict_sources.keys().collect::<Vec<_>>()
  );
  let _ = std::fs::remove_dir_all(root);
}

async fn accepted(
  root: &Path,
  baseline: &ModpackBaseline,
  bytes: &[u8],
  files: &[(&str, &[u8])],
  contents: &BTreeMap<String, Vec<u8>>,
  confirmed: &str,
) -> bool {
  let path = root.join("pack.mrpack");
  std::fs::write(&path, bytes).unwrap();
  let (full, _) = full_plan(root, baseline, files, contents).await;
  let accepted = accepts(
    facts(),
    &latest(),
    &path,
    root,
    "pack",
    baseline,
    false,
    &[],
    confirmed,
    &full,
    &None,
  )
  .await;
  let _ = std::fs::remove_file(path);
  accepted
}

#[tokio::test]
async fn the_apply_accepts_the_hash_of_the_preview_it_rebuilds() {
  let root = instance_dir();
  let files: Vec<(&str, &[u8])> = vec![
    ("config/updated.toml", b"new version of the file"),
    ("config/added.toml", b"added"),
  ];
  write(&root, "config/updated.toml", b"old");
  let baseline = baseline_of(&[("config/updated.toml", b"old", false)]);
  let bytes = archive(&files);
  let (run, _, _) = preview(&root, &baseline, bytes.clone()).await;
  let confirmed = run.prepared.plan_hash.clone();

  assert!(
    accepted(
      &root,
      &baseline,
      &bytes,
      &files,
      &BTreeMap::new(),
      &confirmed
    )
    .await
  );
  // A hash from some other state is refused.
  assert!(
    !accepted(
      &root,
      &baseline,
      &bytes,
      &files,
      &BTreeMap::new(),
      "0".repeat(40).as_str()
    )
    .await
  );
  // So is the preview of the instance as it was before the player changed a file.
  write(&root, "config/updated.toml", b"edited after the preview");
  assert!(
    !accepted(
      &root,
      &baseline,
      &bytes,
      &files,
      &BTreeMap::new(),
      &confirmed
    )
    .await
  );
  let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_full_plan_that_shows_something_else_is_not_accepted() {
  let root = instance_dir();
  let files: Vec<(&str, &[u8])> = vec![("config/added.toml", b"added")];
  let baseline = baseline_of(&[]);
  let bytes = archive(&files);
  let (run, _, _) = preview(&root, &baseline, bytes.clone()).await;
  let path = root.join("pack.mrpack");
  std::fs::write(&path, &bytes).unwrap();
  // The full plan of a different instance state.
  write(&root, "config/added.toml", b"in the way");
  let (full, _) = full_plan(&root, &baseline, &files, &BTreeMap::new()).await;
  write(&root, "config/added.toml", b"in the way");
  std::fs::remove_file(root.join("config/added.toml")).unwrap();
  let accepted = accepts(
    facts(),
    &latest(),
    &path,
    &root,
    "pack",
    &baseline,
    false,
    &[],
    &run.prepared.plan_hash,
    &full,
    &None,
  )
  .await;
  assert!(!accepted);
  let _ = std::fs::remove_dir_all(root);
}

#[test]
fn override_entries_follow_the_zip_crate_listing() {
  use crate::instance::modpack::formats::manifest::list_override_entries;
  use std::io::Write;
  let root = instance_dir();
  let path = root.join("pack.zip");
  let mut writer = zip::ZipWriter::new(File::create(&path).unwrap());
  let options = zip::write::SimpleFileOptions::default();
  for name in [
    "modrinth.index.json",
    "overrides/config/a.toml",
    "overrides/ustblcfg.json",
    "overrides/install_profile.json",
    "overrides/config/.ustbl-update/nested.txt",
    "client-overrides/config/a.toml",
    "client-overrides/mods/c.jar",
    "server-overrides/config/s.toml",
  ] {
    writer.start_file(name, options).unwrap();
    writer.write_all(b"x").unwrap();
  }
  writer.add_directory("overrides/empty/", options).unwrap();
  writer.finish().unwrap();

  let bytes = std::fs::read(&path).unwrap();
  let listing = tokio::runtime::Builder::new_current_thread()
    .build()
    .unwrap()
    .block_on(read_listing(&BytesSource::new(bytes)))
    .unwrap();
  let layers = vec!["overrides".to_string(), "client-overrides".to_string()];
  let mine = override_entries(&listing, &layers, "pack").unwrap();
  let theirs = list_override_entries(&File::open(&path).unwrap(), &layers, "pack").unwrap();
  assert!(!mine.contains_key("install_profile.json"));
  assert!(mine.contains_key("config/.ustbl-update/nested.txt"));
  assert_eq!(
    mine
      .iter()
      .map(|(path, entry)| (path.clone(), entry.name.clone()))
      .collect::<BTreeMap<_, _>>(),
    theirs
  );
  let _ = std::fs::remove_dir_all(root);
}

#[test]
fn symlinks_and_escaping_paths_in_overrides_are_errors() {
  let run = |entries: Vec<TestEntry>| {
    let listing = tokio::runtime::Builder::new_current_thread()
      .build()
      .unwrap()
      .block_on(read_listing(&BytesSource::new(build_zip(
        &entries, b"", false,
      ))))
      .unwrap();
    override_entries(&listing, &["overrides".to_string()], "pack")
  };
  assert!(run(vec![TestEntry::new("overrides/link", b"t").mode(0o120777)]).is_err());
  assert!(run(vec![TestEntry::new("overrides/../evil", b"t")]).is_err());
  assert!(run(vec![TestEntry::new(
    "overrides/.ustbl-update/journal.json",
    b"t"
  )])
  .is_err());
  assert!(run(vec![TestEntry::new("overrides/.USTBL-Update/x", b"t")]).is_err());
  assert!(run(vec![TestEntry::new(
    "overrides/config/.ustbl-update/x",
    b"t"
  )])
  .is_ok());
  assert!(run(vec![TestEntry::new("overrides/ok", b"t")]).is_ok());
}
