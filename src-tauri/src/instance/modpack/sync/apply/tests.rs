use super::*;
use crate::instance::models::misc::{ModLoaderType, OriginPlatform};
use crate::instance::modpack::core::baseline::BaselineFile;
use crate::instance::modpack::sync::diff::FileKey;
use crate::instance::modpack::sync::release;
use sha1::{Digest, Sha1};
use std::io::Write;

fn sha1_of(content: &[u8]) -> FileKey {
  FileKey {
    sha1: hex::encode(Sha1::digest(content)),
    size: content.len() as u64,
  }
}

fn loader(version: &str) -> BaselineLoader {
  BaselineLoader {
    loader_type: ModLoaderType::Fabric,
    version: version.into(),
  }
}

fn origin(version: &str) -> InstanceOrigin {
  InstanceOrigin {
    platform: OriginPlatform::Campus,
    project_id: "p".into(),
    version_id: version.into(),
    game_version: "1.21.1".into(),
    loader_type: ModLoaderType::Fabric,
    follow: true,
    pack_format: None,
  }
}

struct Root(PathBuf);

impl Root {
  fn new() -> Self {
    let root = std::env::temp_dir().join(format!("ustbl-apply-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    Self(root)
  }
  fn write(&self, path: &str, content: &str) {
    let file = self.0.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, content).unwrap();
  }
  fn read(&self, path: &str) -> Option<String> {
    fs::read_to_string(self.0.join(path)).ok()
  }
}

impl Drop for Root {
  fn drop(&mut self) {
    let _ = fs::remove_dir_all(&self.0);
  }
}

#[test]
fn finishing_an_update_keeps_the_memory_suggestion() {
  let root = Root::new();
  root.write(".ustbl-update/memory-suggestion.json", "{}");
  root.write(".ustbl-update/staging/mods/a.jar", "a");
  root.write(".ustbl-update/remote/v1.remote.json", "{}");
  for keep_backup in [true, false] {
    finish_cleanup(&root.0, keep_backup);
    assert!(root.read(".ustbl-update/memory-suggestion.json").is_some());
    assert!(!root.0.join(UPDATE_DIR).join("staging").exists());
    assert!(!root.0.join(UPDATE_DIR).join("remote").exists());
  }
}
#[derive(Default)]
struct FakeEnv {
  contents: BTreeMap<String, Vec<u8>>,
  fail_url: Option<String>,
  delay_url: Option<String>,
  fetched: Mutex<Vec<String>>,
  progress: Mutex<Vec<Progress>>,
  fail_commit: bool,
  switched: Mutex<Vec<String>>,
  restored: Mutex<Vec<String>>,
  committed: Mutex<Vec<String>>,
  root: PathBuf,
  cancel: std::sync::atomic::AtomicBool,
  cancel_after_fetches: Option<usize>,
  cancel_in_commit: bool,
  committing: std::sync::atomic::AtomicBool,
  download_limit: Option<usize>,
  slow_downloads: bool,
  downloads_in_flight: std::sync::atomic::AtomicUsize,
  downloads_peak: std::sync::atomic::AtomicUsize,
  hold_commit: Option<Arc<tokio::sync::Notify>>,
  before_commit_error: Option<String>,
  waiting_to_commit: std::sync::atomic::AtomicBool,
  /// Fails the journal write after the origin has committed.
  break_journal_after_commit: bool,
}

#[async_trait]
impl UpdateEnv for FakeEnv {
  fn download_concurrency(&self) -> usize {
    self.download_limit.unwrap_or(FETCH_CONCURRENCY)
  }
  fn cancel_requested(&self) -> bool {
    self.cancel.load(Ordering::SeqCst)
  }
  async fn cancelled(&self) {
    while !self.cancel_requested() {
      tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
  }
  async fn before_commit(&self) -> USTBLResult<()> {
    self.waiting_to_commit.store(true, Ordering::SeqCst);
    if let Some(error) = &self.before_commit_error {
      return Err(crate::error::USTBLError(error.clone()));
    }
    if let Some(hold) = &self.hold_commit {
      tokio::select! {
        () = hold.notified() => {}
        () = self.cancelled() => return Err(cancelled_error()),
      }
    }
    Ok(())
  }
  fn begin_commit(&self) -> USTBLResult<()> {
    if self.cancel_requested() {
      return Err(cancelled_error());
    }
    self.committing.store(true, Ordering::SeqCst);
    Ok(())
  }
  async fn fetch(&self, param: DownloadParam, _: Option<Arc<DownloadCounters>>) -> USTBLResult<()> {
    let (url, dest) = (param.src.as_str(), &param.dest);
    if self.fail_url.as_deref() == Some(url) {
      return Err(crate::error::USTBLError("network".into()));
    }
    if self.delay_url.as_deref() == Some(url) {
      tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    self.fetched.lock().unwrap().push(url.to_string());
    if self.slow_downloads {
      let now = self.downloads_in_flight.fetch_add(1, Ordering::SeqCst) + 1;
      self.downloads_peak.fetch_max(now, Ordering::SeqCst);
      tokio::time::sleep(std::time::Duration::from_millis(20)).await;
      self.downloads_in_flight.fetch_sub(1, Ordering::SeqCst);
    }
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(dest, &self.contents[url]).unwrap();
    // Like `DownloadTask`: a set sha1 is checked, and a mismatch fails.
    if let Some(sha1) = &param.sha1 {
      if hash_file(dest).unwrap().0 != *sha1 {
        return Err(crate::error::USTBLError("SHA1 mismatch".into()));
      }
    }
    if self.cancel_after_fetches == Some(self.fetched.lock().unwrap().len()) {
      self.cancel.store(true, Ordering::SeqCst);
    }
    Ok(())
  }
  async fn switch_loader(&self, loader: &BaselineLoader) -> USTBLResult<()> {
    self.switched.lock().unwrap().push(loader.version.clone());
    fs::write(self.root.join("ustblcfg.json"), "switched").unwrap();
    Ok(())
  }
  async fn restore_components(&self, pack: &ComponentPack, staged: &Path) -> USTBLResult<()> {
    for file in &pack.files {
      let bytes = fs::read(staged.join(&file.path)).unwrap();
      self.restored.lock().unwrap().push(format!(
        "{}={}",
        file.path,
        String::from_utf8(bytes).unwrap()
      ));
    }
    fs::write(self.root.join("pack.json"), "client-restored").unwrap();
    fs::write(self.root.join("pack.jar"), "jar-restored").unwrap();
    fs::write(self.root.join(COMPONENTS_FILE_NAME), "components-restored").unwrap();
    fs::write(self.root.join(SNAPSHOT_FILE_NAME), "snapshot-restored").unwrap();
    Ok(())
  }
  async fn commit_origin(&self, version_id: &str) -> USTBLResult<()> {
    if self.fail_commit {
      return Err(crate::error::USTBLError("commit".into()));
    }
    if self.cancel_in_commit {
      self.cancel.store(true, Ordering::SeqCst);
    }
    if self.break_journal_after_commit {
      crate::storage::protect_write(&journal_path(&self.root));
    }
    let mut current = Instance {
      version_path: self.root.clone(),
      name: "pack".into(),
      ..Default::default()
    };
    current.origin = Some(origin(version_id));
    fs::write(
      self.root.join(INSTANCE_CONFIG_FILE),
      serde_json::to_vec(&current).unwrap(),
    )
    .unwrap();
    self.committed.lock().unwrap().push(version_id.into());
    Ok(())
  }
  fn report(&self, progress: Progress) {
    self.progress.lock().unwrap().push(progress);
  }
}

/// Instance at version 1: keep.jar and old.jar are managed, edited.cfg too.
fn setup() -> Root {
  let root = Root::new();
  root.write("mods/old.jar", "old");
  root.write("mods/gone.jar", "gone");
  root.write("ustblcfg.json", "cfg-v1");
  root.write("pack.json", "client-v1");
  root
}

fn url_file(path: &str, content: &str, env: &mut FakeEnv) -> RemoteFile {
  let url = format!("https://example.com/{path}");
  env
    .contents
    .insert(url.clone(), content.as_bytes().to_vec());
  RemoteFile {
    path: path.into(),
    key: sha1_of(content.as_bytes()),
    source: FileSource::Download(Box::new(DownloadParam {
      src: url.parse().unwrap(),
      dest: PathBuf::new(),
      filename: None,
      sha1: None,
      custom_headers: None,
      transfer_options: Default::default(),
    })),
    disabled: false,
    once: false,
  }
}

fn request(
  root: &Root,
  files: Vec<RemoteFile>,
  operations: Vec<Operation>,
  new_loader: &str,
) -> UpdateRequest {
  let next_baseline = files
    .iter()
    .map(|file| {
      crate::instance::modpack::core::baseline::BaselineFile::managed(
        &file.path,
        file.key.clone(),
        false,
      )
    })
    .collect();
  UpdateRequest {
    ignores: None,
    optional: None,
    root: root.0.clone(),
    instance_name: "pack".into(),
    operations,
    remote: RemoteModpack {
      version_id: "2".into(),
      label: "2".into(),
      game_version: "1.21.1".into(),
      loader: loader(new_loader),
      components: None,
      component_pack: None,
      recommended_memory_mb: None,
      files,
      rules: Vec::new(),
      rules_manifest: false,
      disabled_authoritative: false,
      optional: Vec::new(),
      path_index: Arc::new(OnceLock::new()),
    },
    origin: origin("1"),
    previous_loader: loader("0.15.0"),
    components: None,
    component_fingerprint: None,
    restore_components: false,
    merged_contents: BTreeMap::new(),
    base_texts: BTreeMap::new(),
    next_baseline,
    plan_hash: "test-plan".into(),
  }
}

fn write_op(file: &RemoteFile) -> Operation {
  Operation {
    path: file.path.clone(),
    write: Some(file.key.clone()),
    final_disabled: false,
    rename: false,
    write_local: false,
    prune_dirs: Vec::new(),
  }
}

fn remove_op(path: &str) -> Operation {
  Operation {
    path: path.into(),
    write: None,
    final_disabled: false,
    rename: false,
    write_local: false,
    prune_dirs: Vec::new(),
  }
}

fn with_component_pack(request: &mut UpdateRequest, env: &mut FakeEnv) {
  let patch = url_file("patches/com.example.json", "patch-bytes", env);
  request.remote.component_pack = Some(ComponentPack {
    mmc_pack: serde_json::json!({ "components": [], "formatVersion": 1 }),
    instance_cfg: BTreeMap::new(),
    files: vec![patch],
  });
  request.restore_components = true;
}

#[tokio::test]
async fn a_component_pack_is_fetched_and_restored_instead_of_switching_the_loader() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let mut update = request(&root, Vec::new(), Vec::new(), "0.16.0");
  with_component_pack(&mut update, &mut env);

  apply(&env, update).await.unwrap();

  assert_eq!(
    env.restored.lock().unwrap().as_slice(),
    ["patches/com.example.json=patch-bytes"]
  );
  assert!(env.switched.lock().unwrap().is_empty());
  assert_eq!(root.read("pack.json").as_deref(), Some("client-restored"));
  assert!(!root.0.join(UPDATE_DIR).join("components").exists());
}

#[tokio::test]
async fn a_failed_restore_commit_puts_the_client_files_back() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    fail_commit: true,
    ..Default::default()
  };
  let mut update = request(&root, Vec::new(), Vec::new(), "0.16.0");
  with_component_pack(&mut update, &mut env);

  assert!(apply(&env, update).await.is_err());

  assert_eq!(root.read("pack.json").as_deref(), Some("client-v1"));
  // The jar did not exist before, so it must not be left behind.
  assert_eq!(root.read("pack.jar"), None);
  assert!(!journal_path(&root.0).exists());
}

/// An instance that was rebuilt from a component pack before: it has the
/// client json, jar, component files and a baseline with the old fingerprint.
async fn rebuilt_instance(root: &Root) {
  root.write("pack.jar", "jar-v1");
  root.write(COMPONENTS_FILE_NAME, "components-v1");
  root.write(SNAPSHOT_FILE_NAME, "snapshot-v1");
  ModpackBaseline::build(&origin("1"), loader("0.15.0"), Vec::new())
    .with_components(vec![ComponentRef {
      uid: "net.minecraft".into(),
      version: "1.7.10".into(),
    }])
    .with_component_fingerprint(Some("old-fingerprint".into()))
    .save(&root.0)
    .await
    .unwrap();
}

#[tokio::test]
async fn an_update_rebuilds_the_profile_with_the_files_and_records_the_new_fingerprint() {
  let root = setup();
  rebuilt_instance(&root).await;
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let new = url_file("mods/new.jar", "new", &mut env);
  let operations = vec![write_op(&new), remove_op("mods/gone.jar")];
  let mut update = request(&root, vec![new], operations, "0.16.0");
  with_component_pack(&mut update, &mut env);
  update.component_fingerprint = Some("new-fingerprint".into());

  apply(&env, update).await.unwrap();

  assert_eq!(root.read("mods/new.jar").as_deref(), Some("new"));
  assert_eq!(root.read("mods/gone.jar"), None);
  assert_eq!(root.read("pack.json").as_deref(), Some("client-restored"));
  assert_eq!(
    env.restored.lock().unwrap().as_slice(),
    ["patches/com.example.json=patch-bytes"]
  );
  assert!(env.switched.lock().unwrap().is_empty());
  let baseline = ModpackBaseline::load(&root.0).await.unwrap();
  assert_eq!(baseline.origin.version_id, "2");
  assert_eq!(
    baseline.component_fingerprint.as_deref(),
    Some("new-fingerprint")
  );
}

#[tokio::test]
async fn a_version_with_only_new_components_still_rebuilds_the_profile() {
  let root = setup();
  rebuilt_instance(&root).await;
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  // The loader did not change either: only the component pack differs.
  let mut update = request(&root, Vec::new(), Vec::new(), "0.15.0");
  with_component_pack(&mut update, &mut env);
  update.component_fingerprint = Some("new-fingerprint".into());

  apply(&env, update).await.unwrap();

  assert_eq!(root.read("pack.json").as_deref(), Some("client-restored"));
  assert_eq!(env.restored.lock().unwrap().len(), 1);
  let baseline = ModpackBaseline::load(&root.0).await.unwrap();
  assert_eq!(baseline.origin.version_id, "2");
  assert_eq!(
    baseline.component_fingerprint.as_deref(),
    Some("new-fingerprint")
  );
}

#[tokio::test]
async fn a_version_without_a_rebuild_keeps_the_recorded_fingerprint() {
  let root = setup();
  rebuilt_instance(&root).await;
  let env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let mut update = request(&root, Vec::new(), Vec::new(), "0.15.0");
  update.component_fingerprint = Some("old-fingerprint".into());

  apply(&env, update).await.unwrap();

  assert!(env.restored.lock().unwrap().is_empty());
  assert_eq!(root.read("pack.json").as_deref(), Some("client-v1"));
  let baseline = ModpackBaseline::load(&root.0).await.unwrap();
  assert_eq!(
    baseline.component_fingerprint.as_deref(),
    Some("old-fingerprint")
  );
}

#[tokio::test]
async fn a_failed_rebuild_puts_every_profile_file_and_the_baseline_back() {
  let root = setup();
  rebuilt_instance(&root).await;
  let before = fs::read(root.0.join(BASELINE_FILE_NAME)).unwrap();
  let mut env = FakeEnv {
    root: root.0.clone(),
    fail_commit: true,
    ..Default::default()
  };
  let new = url_file("mods/new.jar", "new", &mut env);
  let operations = vec![write_op(&new), remove_op("mods/gone.jar")];
  let mut update = request(&root, vec![new], operations, "0.16.0");
  with_component_pack(&mut update, &mut env);
  update.component_fingerprint = Some("new-fingerprint".into());

  assert!(apply(&env, update).await.is_err());

  assert_eq!(root.read("pack.json").as_deref(), Some("client-v1"));
  assert_eq!(root.read("pack.jar").as_deref(), Some("jar-v1"));
  assert_eq!(
    root.read(COMPONENTS_FILE_NAME).as_deref(),
    Some("components-v1")
  );
  assert_eq!(
    root.read(SNAPSHOT_FILE_NAME).as_deref(),
    Some("snapshot-v1")
  );
  assert_eq!(fs::read(root.0.join(BASELINE_FILE_NAME)).unwrap(), before);
  assert_eq!(root.read("mods/new.jar"), None);
  assert_eq!(root.read("mods/gone.jar").as_deref(), Some("gone"));
  assert!(!journal_path(&root.0).exists());
}

#[tokio::test]
async fn rolling_back_the_last_update_restores_the_previous_profile() {
  let root = setup();
  rebuilt_instance(&root).await;
  let before = fs::read(root.0.join(BASELINE_FILE_NAME)).unwrap();
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let mut update = request(&root, Vec::new(), Vec::new(), "0.15.0");
  with_component_pack(&mut update, &mut env);
  update.component_fingerprint = Some("new-fingerprint".into());
  apply(&env, update).await.unwrap();
  assert_eq!(root.read("pack.json").as_deref(), Some("client-restored"));

  assert!(roll_back_last(&root.0).unwrap());

  assert_eq!(root.read("pack.json").as_deref(), Some("client-v1"));
  assert_eq!(root.read("pack.jar").as_deref(), Some("jar-v1"));
  assert_eq!(
    root.read(COMPONENTS_FILE_NAME).as_deref(),
    Some("components-v1")
  );
  assert_eq!(
    root.read(SNAPSHOT_FILE_NAME).as_deref(),
    Some("snapshot-v1")
  );
  assert_eq!(fs::read(root.0.join(BASELINE_FILE_NAME)).unwrap(), before);
  let baseline = ModpackBaseline::load(&root.0).await.unwrap();
  assert_eq!(
    baseline.component_fingerprint.as_deref(),
    Some("old-fingerprint")
  );
}

fn ignores_with(path: &str, start: usize, end: usize) -> super::super::ignores::Ignores {
  use super::super::ignores::{IgnoreEntry, Ignores, Region};
  Ignores {
    files: BTreeMap::from([(
      path.to_string(),
      IgnoreEntry {
        base_sha1: "aa".into(),
        whole: false,
        regions: vec![Region { start, end }],
      },
    )]),
    ..Default::default()
  }
}

fn ignores_update(
  from: &super::super::ignores::Ignores,
  to: &super::super::ignores::Ignores,
) -> Option<super::super::ignores::IgnoresUpdate> {
  Some(super::super::ignores::IgnoresUpdate {
    from: from.clone(),
    to: to.clone(),
  })
}

#[tokio::test]
async fn the_new_ignores_are_written_with_the_update_and_an_empty_set_removes_the_file() {
  use super::super::ignores;
  let root = setup();
  let env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let first = ignores_with("config/a.toml", 1, 2);
  let none = ignores::Ignores::default();
  let mut update = request(&root, Vec::new(), Vec::new(), "0.16.0");
  update.ignores = ignores_update(&none, &first);
  apply(&env, update).await.unwrap();
  assert_eq!(ignores::read(&root.0), first);

  let mut update = request(&root, Vec::new(), Vec::new(), "0.16.0");
  update.origin = origin("2");
  update.ignores = ignores_update(&first, &none);
  apply(&env, update).await.unwrap();
  assert!(!root.0.join(UPDATE_DIR).join(ignores::IGNORES_FILE).exists());
}

#[tokio::test]
async fn a_failed_update_puts_the_ignores_back() {
  use super::super::ignores;
  let root = setup();
  let env = FakeEnv {
    root: root.0.clone(),
    fail_commit: true,
    ..Default::default()
  };
  let before = ignores_with("config/a.toml", 1, 2);
  ignores::write(&root.0, &before).unwrap();
  let mut update = request(&root, Vec::new(), Vec::new(), "0.16.0");
  update.ignores = ignores_update(&before, &ignores_with("config/a.toml", 5, 6));
  assert!(apply(&env, update).await.is_err());
  assert_eq!(ignores::read(&root.0), before);

  // Without a file before, the failed update leaves none behind.
  ignores::remove(&root.0);
  let mut update = request(&root, Vec::new(), Vec::new(), "0.16.0");
  update.ignores = ignores_update(&ignores::Ignores::default(), &before);
  assert!(apply(&env, update).await.is_err());
  assert!(!root.0.join(UPDATE_DIR).join(ignores::IGNORES_FILE).exists());
}

#[tokio::test]
async fn ignores_changed_since_the_plan_make_the_update_stale() {
  use super::super::ignores;
  let root = setup();
  let env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  ignores::write(&root.0, &ignores_with("config/a.toml", 1, 2)).unwrap();
  let mut update = request(&root, Vec::new(), Vec::new(), "0.16.0");
  update.ignores = ignores_update(&ignores::Ignores::default(), &ignores::Ignores::default());
  assert!(apply(&env, update).await.is_err());
  assert!(env.committed.lock().unwrap().is_empty());
  assert_eq!(root.read("pack.json").as_deref(), Some("client-v1"));
}
#[tokio::test]
async fn applies_changes_keeps_a_backup_and_leaves_no_residue() {
  let root = setup();
  root.write("mods/old.jar.disabled", "old-disabled");
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let new = url_file("mods/new.jar", "new", &mut env);
  let updated = url_file("mods/old.jar", "old-v2", &mut env);
  // old.jar is updated while its disabled variant is on disk too; the
  // update clears both slots and writes the new enabled file.
  let operations = vec![
    write_op(&new),
    write_op(&updated),
    remove_op("mods/gone.jar"),
  ];

  apply(
    &env,
    request(&root, vec![new, updated], operations, "0.16.0"),
  )
  .await
  .unwrap();

  assert_eq!(root.read("mods/new.jar").as_deref(), Some("new"));
  assert_eq!(root.read("mods/old.jar").as_deref(), Some("old-v2"));
  assert_eq!(root.read("mods/old.jar.disabled"), None);
  assert_eq!(root.read("mods/gone.jar"), None);
  assert_eq!(env.switched.lock().unwrap().as_slice(), ["0.16.0"]);
  assert_eq!(env.committed.lock().unwrap().as_slice(), ["2"]);
  let baseline = ModpackBaseline::load(&root.0).await.unwrap();
  assert_eq!(baseline.origin.version_id, "2");
  assert_eq!(baseline.files.len(), 2);
  let last = root.0.join(UPDATE_DIR).join("last-backup/files");
  assert_eq!(
    fs::read_to_string(last.join("mods/old.jar")).unwrap(),
    "old"
  );
  assert_eq!(
    fs::read_to_string(last.join("mods/gone.jar")).unwrap(),
    "gone"
  );
  assert_eq!(
    fs::read_to_string(last.join("mods/old.jar.disabled")).unwrap(),
    "old-disabled"
  );
  assert!(!root.0.join(UPDATE_DIR).join("staging").exists());
  assert!(!journal_path(&root.0).exists());
  assert!(UpdateGuard::acquire(&root.0).is_ok());

  // The previous update can be taken back once.
  assert!(can_roll_back_last(&root.0));
  assert!(roll_back_last(&root.0).unwrap());
  assert_eq!(root.read("mods/new.jar"), None);
  assert_eq!(root.read("mods/old.jar").as_deref(), Some("old"));
  assert_eq!(root.read("mods/gone.jar").as_deref(), Some("gone"));
  assert_eq!(
    root.read("mods/old.jar.disabled").as_deref(),
    Some("old-disabled")
  );
  assert!(!can_roll_back_last(&root.0));
  assert!(!roll_back_last(&root.0).unwrap());
}

#[tokio::test]
async fn the_optional_record_is_written_kept_and_taken_back_with_the_update() {
  use super::super::optional::{self, OptionalFile, OptionalRecord};
  let root = setup();
  let old = OptionalRecord {
    known: vec![OptionalFile {
      key: "k:1".into(),
      path: "mods/a.jar".into(),
      name: "a.jar".into(),
    }],
    ..Default::default()
  };
  optional::write(&root.0, &old).unwrap();
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let new = url_file("mods/new.jar", "new", &mut env);
  let mut update = request(&root, vec![new.clone()], vec![write_op(&new)], "0.15.0");
  let mut record = old.clone();
  record.selected = vec!["k:1".into()];
  update.optional = Some(record.clone());

  apply(&env, update).await.unwrap();

  assert_eq!(optional::read(&root.0).selected, record.selected);
  assert!(roll_back_last(&root.0).unwrap());
  let back = optional::read(&root.0);
  assert_eq!(back.known, old.known);
  assert!(back.selected.is_empty());
}

#[tokio::test]
async fn the_component_chain_is_carried_into_the_new_baseline() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let new = url_file("mods/new.jar", "new", &mut env);
  let operations = vec![write_op(&new)];
  let mut update = request(&root, vec![new], operations, "0.16.0");
  let chain = vec![ComponentRef {
    uid: "net.minecraft".into(),
    version: "1.7.10".into(),
  }];
  update.components = Some(chain.clone());

  apply(&env, update).await.unwrap();

  let baseline = ModpackBaseline::load(&root.0).await.unwrap();
  assert_eq!(baseline.component_refs(), Some(chain));
}

#[tokio::test]
async fn a_failed_download_touches_nothing() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let good = url_file("mods/a.jar", "a", &mut env);
  let bad = url_file("mods/b.jar", "b", &mut env);
  env.fail_url = Some("https://example.com/mods/b.jar".into());
  let operations = vec![write_op(&good), write_op(&bad), remove_op("mods/gone.jar")];

  assert!(
    apply(&env, request(&root, vec![good, bad], operations, "0.15.0"))
      .await
      .is_err()
  );

  assert_eq!(root.read("mods/gone.jar").as_deref(), Some("gone"));
  assert_eq!(root.read("mods/a.jar"), None);
  assert!(!journal_path(&root.0).exists());
  // A failure before the journal keeps verified files for the next attempt.
  assert!(staging_dir(&root.0).exists());
  assert!(env.switched.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_run_cancelled_before_it_starts_fetches_and_writes_nothing() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let file = url_file("mods/a.jar", "a", &mut env);
  let operations = vec![write_op(&file), remove_op("mods/gone.jar")];
  env.cancel.store(true, Ordering::SeqCst);

  let error = apply(&env, request(&root, vec![file], operations, "0.15.0"))
    .await
    .unwrap_err();

  assert_eq!(
    error.0,
    InstanceError::ModpackInstallInterrupted.to_string()
  );
  assert!(env.fetched.lock().unwrap().is_empty());
  assert!(!env.committing.load(Ordering::SeqCst));
  assert!(!journal_path(&root.0).exists());
  assert_eq!(root.read("mods/gone.jar").as_deref(), Some("gone"));
}

#[tokio::test]
async fn a_cancel_while_fetching_stops_before_the_journal_even_when_every_file_arrived() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let first = url_file("mods/a.jar", "a", &mut env);
  let second = url_file("mods/b.jar", "b", &mut env);
  env.cancel_after_fetches = Some(1);
  let operations = vec![
    write_op(&first),
    write_op(&second),
    remove_op("mods/gone.jar"),
  ];

  assert!(apply(
    &env,
    request(&root, vec![first, second], operations, "0.15.0")
  )
  .await
  .is_err());

  assert!(!env.committing.load(Ordering::SeqCst));
  assert!(!journal_path(&root.0).exists());
  assert!(env.committed.lock().unwrap().is_empty());
  assert_eq!(root.read("mods/gone.jar").as_deref(), Some("gone"));
  assert_eq!(root.read("mods/a.jar"), None);
}

#[tokio::test]
async fn a_cancel_after_the_commit_point_does_not_stop_the_run() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    cancel_in_commit: true,
    ..Default::default()
  };
  let file = url_file("mods/a.jar", "a", &mut env);
  let operations = vec![write_op(&file), remove_op("mods/gone.jar")];
  let update = request(&root, vec![file], operations, "0.15.0");

  apply(&env, update).await.unwrap();

  assert!(env.cancel_requested());
  assert!(env.committing.load(Ordering::SeqCst));
  assert_eq!(root.read("mods/a.jar").as_deref(), Some("a"));
  assert_eq!(root.read("mods/gone.jar"), None);
}

#[tokio::test]
async fn a_retry_reuses_verified_staging_files_for_the_same_plan() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let good = url_file("mods/a.jar", "a", &mut env);
  let bad = url_file("mods/b.jar", "b", &mut env);
  env.fail_url = Some("https://example.com/mods/b.jar".into());
  let operations = vec![write_op(&good), write_op(&bad)];

  assert!(apply(
    &env,
    request(
      &root,
      vec![good.clone(), bad.clone()],
      operations.clone(),
      "0.16.0"
    )
  )
  .await
  .is_err());
  assert_eq!(
    env.fetched.lock().unwrap().as_slice(),
    ["https://example.com/mods/a.jar"]
  );

  env.fail_url = None;
  env.progress.lock().unwrap().clear();
  apply(&env, request(&root, vec![good, bad], operations, "0.16.0"))
    .await
    .unwrap();
  let fetching: Vec<_> = env
    .progress
    .lock()
    .unwrap()
    .iter()
    .copied()
    .filter(|progress| progress.stage == Stage::Fetching)
    .collect();
  assert_eq!((fetching[0].done, fetching[0].bytes_done), (1, 1));
  assert_eq!((fetching[0].total, fetching[0].bytes_total), (2, 2));
  let last = fetching.last().unwrap();
  assert_eq!((last.done, last.bytes_done), (2, 2));
  assert_eq!(
    env.fetched.lock().unwrap().as_slice(),
    [
      "https://example.com/mods/a.jar",
      "https://example.com/mods/b.jar"
    ]
  );
}

#[tokio::test]
async fn a_failed_fetch_drains_in_flight_writes_before_releasing_the_lock() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    fail_url: Some("https://example.com/mods/bad.jar".into()),
    delay_url: Some("https://example.com/mods/slow.jar".into()),
    ..Default::default()
  };
  let bad = url_file("mods/bad.jar", "bad", &mut env);
  let slow = url_file("mods/slow.jar", "slow", &mut env);
  let operations = vec![write_op(&bad), write_op(&slow)];
  assert!(
    apply(&env, request(&root, vec![bad, slow], operations, "0.15.0"))
      .await
      .is_err()
  );
  assert_eq!(
    fs::read(staging_dir(&root.0).join("mods/slow.jar")).unwrap(),
    b"slow"
  );
  assert!(UpdateGuard::acquire(&root.0).is_ok());
  assert_eq!(root.read("mods/slow.jar"), None);
}

#[tokio::test]
async fn a_changed_plan_clears_old_staging_before_fetching() {
  let root = setup();
  fs::create_dir_all(staging_dir(&root.0).join("mods")).unwrap();
  fs::write(staging_dir(&root.0).join("mods/old.jar"), "old").unwrap();
  write_staging_meta(
    &root.0,
    &StagingMeta {
      version_id: "old-version".into(),
      plan_hash: "old-plan".into(),
    },
  )
  .unwrap();
  let mut env = FakeEnv {
    root: root.0.clone(),
    fail_url: Some("https://example.com/mods/new.jar".into()),
    ..Default::default()
  };
  let new = url_file("mods/new.jar", "new", &mut env);

  let operations = vec![write_op(&new)];
  assert!(apply(&env, request(&root, vec![new], operations, "0.16.0"))
    .await
    .is_err());
  assert!(!staging_dir(&root.0).join("mods/old.jar").exists());
  assert_eq!(
    read_staging_meta(&root.0).unwrap().unwrap(),
    StagingMeta {
      version_id: "2".into(),
      plan_hash: "test-plan".into(),
    }
  );
}

#[tokio::test]
async fn corrupt_downloads_are_rejected_before_anything_changes() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let mut file = url_file("mods/a.jar", "a", &mut env);
  file.key = sha1_of(b"something else");
  let operations = vec![write_op(&file), remove_op("mods/gone.jar")];

  let error = apply(&env, request(&root, vec![file], operations, "0.15.0"))
    .await
    .unwrap_err();

  assert_eq!(error.0, "SHA1 mismatch");
  assert_eq!(root.read("mods/gone.jar").as_deref(), Some("gone"));
  assert_eq!(root.read("mods/a.jar"), None);
}

#[tokio::test]
async fn a_download_of_the_wrong_size_is_rejected_without_hashing_it_again() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let mut file = url_file("mods/a.jar", "a", &mut env);
  // The sha1 matches, so only the size check can catch this.
  file.key.size += 1;
  let operations = vec![write_op(&file), remove_op("mods/gone.jar")];

  let error = apply(&env, request(&root, vec![file], operations, "0.15.0"))
    .await
    .unwrap_err();

  assert_eq!(
    error.0,
    InstanceError::ModpackUpdateVerifyFailed.to_string()
  );
  assert_eq!(root.read("mods/gone.jar").as_deref(), Some("gone"));
  assert_eq!(root.read("mods/a.jar"), None);
  assert!(!staging_dir(&root.0).join("mods/a.jar").exists());
}

fn archive_files(archive: &Path, count: usize) -> Vec<RemoteFile> {
  let mut zip = zip::ZipWriter::new(fs::File::create(archive).unwrap());
  let mut files = Vec::new();
  for index in 0..count {
    let (entry, content) = (
      format!("overrides/config/{index}.toml"),
      format!("v{index}"),
    );
    zip
      .start_file(&entry, zip::write::SimpleFileOptions::default())
      .unwrap();
    zip.write_all(content.as_bytes()).unwrap();
    files.push(RemoteFile {
      path: format!("config/{index}.toml"),
      key: sha1_of(content.as_bytes()),
      source: FileSource::ArchiveEntry {
        archive: archive.to_path_buf(),
        entry,
      },
      disabled: false,
      once: false,
    });
  }
  zip.finish().unwrap();
  files
}

#[test]
fn archive_entries_are_batched_per_archive_and_cut_by_count_and_bytes() {
  let root = Root::new();
  let (first, second) = (root.0.join("a.zip"), root.0.join("b.zip"));
  let mut files = archive_files(&first, ARCHIVE_UNIT_FILES * 2 + 1);
  files.extend(archive_files(&second, 2));
  let to_fetch: Vec<(&RemoteFile, PathBuf)> = files.iter().map(|f| (f, PathBuf::new())).collect();

  let sizes: Vec<(PathBuf, usize)> = archive_units(&to_fetch)
    .into_iter()
    .map(|unit| match unit {
      FetchUnit::Archive(archive, files) => (archive, files.len()),
      _ => panic!("only archive units"),
    })
    .collect();
  assert_eq!(
    sizes,
    vec![
      (first.clone(), ARCHIVE_UNIT_FILES),
      (first.clone(), ARCHIVE_UNIT_FILES),
      (first, 1),
      (second, 2),
    ]
  );

  let mut big = archive_files(&root.0.join("c.zip"), 3);
  for file in &mut big {
    file.key.size = ARCHIVE_UNIT_BYTES / 2 + 1;
  }
  let to_fetch: Vec<(&RemoteFile, PathBuf)> = big.iter().map(|f| (f, PathBuf::new())).collect();
  let counts: Vec<usize> = archive_units(&to_fetch)
    .iter()
    .map(FetchUnit::file_count)
    .collect();
  assert_eq!(counts, vec![1, 1, 1]);
}

#[tokio::test]
async fn many_archive_entries_are_applied_across_unit_boundaries() {
  let root = setup();
  let archive = root.0.join("pack.zip");
  let files = archive_files(&archive, ARCHIVE_UNIT_FILES + 6);
  let env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let operations: Vec<Operation> = files.iter().map(write_op).collect();

  apply(&env, request(&root, files, operations, "0.15.0"))
    .await
    .unwrap();

  for index in [
    0,
    ARCHIVE_UNIT_FILES - 1,
    ARCHIVE_UNIT_FILES,
    ARCHIVE_UNIT_FILES + 5,
  ] {
    assert_eq!(
      root.read(&format!("config/{index}.toml")),
      Some(format!("v{index}"))
    );
  }
  let progress = env.progress.lock().unwrap();
  let fetching: Vec<usize> = progress
    .iter()
    .filter(|p| matches!(p.stage, Stage::Fetching))
    .map(|p| p.done)
    .collect();
  assert!(fetching.windows(2).all(|pair| pair[0] <= pair[1]));
  assert_eq!(fetching.last(), Some(&(ARCHIVE_UNIT_FILES + 6)));
  let applied: Vec<_> = progress
    .iter()
    .filter(|p| p.stage == Stage::Applying)
    .collect();
  assert_eq!(applied.first().unwrap().done, 0);
  assert_eq!(applied.last().unwrap().done, ARCHIVE_UNIT_FILES + 6);
  assert!(applied.windows(2).all(|w| w[0].done < w[1].done));
  assert!(progress.iter().all(|p| p.speed == 0));
}

#[test]
fn a_stopped_archive_unit_extracts_nothing_more() {
  let root = Root::new();
  let archive = root.0.join("pack.zip");
  let files = archive_files(&archive, 3);
  let entries = |dir: &str| -> Vec<(String, PathBuf, FileKey)> {
    files
      .iter()
      .map(|file| match &file.source {
        FileSource::ArchiveEntry { entry, .. } => (
          entry.clone(),
          root.0.join(dir).join(&file.path),
          file.key.clone(),
        ),
        _ => unreachable!(),
      })
      .collect()
  };

  let stop = AtomicBool::new(true);
  let error = extract_entries(&archive, entries("stopped"), &stop).unwrap_err();
  assert_eq!(error.0, cancelled_error().0);
  assert!(!root.0.join("stopped/config/0.toml").exists());

  stop.store(false, Ordering::SeqCst);
  extract_entries(&archive, entries("done"), &stop).unwrap();
  assert!(root.0.join("done/config/2.toml").is_file());
}
#[tokio::test]
async fn corrupt_archive_entries_are_rejected_while_extracting() {
  let root = setup();
  let archive = root.0.join("pack.zip");
  {
    let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
    zip
      .start_file(
        "overrides/config/a.toml",
        zip::write::SimpleFileOptions::default(),
      )
      .unwrap();
    zip.write_all(b"from-zip").unwrap();
    zip.finish().unwrap();
  }
  let env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  for key in [
    sha1_of(b"something else"),
    FileKey {
      size: 99,
      ..sha1_of(b"from-zip")
    },
  ] {
    let file = RemoteFile {
      path: "config/a.toml".into(),
      key,
      source: FileSource::ArchiveEntry {
        archive: archive.clone(),
        entry: "overrides/config/a.toml".into(),
      },
      disabled: false,
      once: false,
    };
    let operations = vec![write_op(&file), remove_op("mods/gone.jar")];

    let error = apply(&env, request(&root, vec![file], operations, "0.15.0"))
      .await
      .unwrap_err();

    assert_eq!(
      error.0,
      InstanceError::ModpackUpdateVerifyFailed.to_string()
    );
    assert_eq!(root.read("mods/gone.jar").as_deref(), Some("gone"));
    assert_eq!(root.read("config/a.toml"), None);
    assert!(!staging_dir(&root.0).join("config/a.toml").exists());
  }
}

#[tokio::test]
async fn archive_entries_are_read_in_order_across_archives_and_verified() {
  let root = setup();
  let (first, second) = (root.0.join("a.zip"), root.0.join("b.zip"));
  let mut files = archive_files(&first, ARCHIVE_UNIT_FILES + 3);
  let others = archive_files(&second, 2);
  files.insert(1, others[1].clone());
  let env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let scratch = root.0.join("scratch");
  let refs: Vec<&RemoteFile> = files.iter().collect();

  let contents = read_remote_files(&env, &scratch, &refs).await.unwrap();

  let expected: Vec<Vec<u8>> = files
    .iter()
    .map(|file| {
      let index = file
        .path
        .trim_start_matches("config/")
        .trim_end_matches(".toml");
      format!("v{index}").into_bytes()
    })
    .collect();
  assert_eq!(contents, expected);
  assert!(!scratch.exists());

  for bad in [
    sha1_of(b"something else"),
    FileKey {
      size: 99,
      ..files[3].key.clone()
    },
    FileKey {
      size: 1,
      ..files[3].key.clone()
    },
  ] {
    let mut tampered = files.clone();
    tampered[3].key = bad;
    let refs: Vec<&RemoteFile> = tampered.iter().collect();
    let error = read_remote_files(&env, &scratch, &refs).await.unwrap_err();
    assert_eq!(
      error.0,
      InstanceError::ModpackUpdateVerifyFailed.to_string()
    );
  }
}

#[tokio::test]
async fn retry_rechecks_sha1_and_size_and_fetches_only_missing_or_bad_files() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let files = vec![
    url_file("mods/good.jar", "good", &mut env),
    url_file("mods/hash.jar", "hash", &mut env),
    url_file("mods/size.jar", "size", &mut env),
    url_file("mods/missing.jar", "missing", &mut env),
    url_file("manifest.json", "{}", &mut env),
  ];
  write_staging_meta(
    &root.0,
    &StagingMeta {
      version_id: "2".into(),
      plan_hash: "test-plan".into(),
    },
  )
  .unwrap();
  root.write(".ustbl-update/staging/mods/good.jar", "good");
  root.write(".ustbl-update/staging/mods/hash.jar", "evil");
  root.write(".ustbl-update/staging/mods/size.jar", "s");
  root.write(".ustbl-update/staging/manifest.json", "{}");
  let operations = files.iter().map(write_op).collect();
  apply(&env, request(&root, files, operations, "0.15.0"))
    .await
    .unwrap();
  let mut fetched = env.fetched.lock().unwrap().clone();
  fetched.sort();
  assert_eq!(
    fetched,
    [
      "https://example.com/mods/hash.jar",
      "https://example.com/mods/missing.jar",
      "https://example.com/mods/size.jar",
    ]
  );
  assert_eq!(root.read("manifest.json").as_deref(), Some("{}"));
}

#[tokio::test]
async fn changing_either_version_or_plan_discards_staged_components_and_files() {
  for (version, plan) in [("1", "test-plan"), ("2", "old-plan")] {
    let root = setup();
    let mut env = FakeEnv {
      root: root.0.clone(),
      ..Default::default()
    };
    let file = url_file("mods/a.jar", "a", &mut env);
    write_staging_meta(
      &root.0,
      &StagingMeta {
        version_id: version.into(),
        plan_hash: plan.into(),
      },
    )
    .unwrap();
    root.write(".ustbl-update/staging/mods/a.jar", "a");
    root.write(".ustbl-update/components/old.json", "old");
    apply(
      &env,
      request(&root, vec![file.clone()], vec![write_op(&file)], "0.15.0"),
    )
    .await
    .unwrap();
    assert_eq!(env.fetched.lock().unwrap().len(), 1);
    assert!(!components_dir(&root.0).exists());
  }
}

#[tokio::test]
async fn component_staging_survives_a_pre_journal_failure_and_is_verified_on_retry() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let mut update = request(&root, Vec::new(), Vec::new(), "0.15.0");
  with_component_pack(&mut update, &mut env);
  let bad = url_file("patches/other.json", "other", &mut env);
  update
    .remote
    .component_pack
    .as_mut()
    .unwrap()
    .files
    .push(bad);
  env.fail_url = Some("https://example.com/patches/other.json".into());
  assert!(apply(&env, update).await.is_err());
  assert_eq!(recover(&root.0).unwrap(), Recovery::Nothing);
  assert!(components_dir(&root.0)
    .join("patches/com.example.json")
    .exists());
  env.fail_url = None;
  let mut update = request(&root, Vec::new(), Vec::new(), "0.15.0");
  with_component_pack(&mut update, &mut env);
  let other = url_file("patches/other.json", "other", &mut env);
  update
    .remote
    .component_pack
    .as_mut()
    .unwrap()
    .files
    .push(other);
  apply(&env, update).await.unwrap();
  assert_eq!(
    env
      .fetched
      .lock()
      .unwrap()
      .iter()
      .filter(|url| url.ends_with("com.example.json"))
      .count(),
    1
  );
  assert_eq!(env.restored.lock().unwrap().len(), 2);
}

#[test]
fn journal_recovery_clears_staging_for_both_rollback_and_committed_transactions() {
  for state in [JournalState::Committing, JournalState::Committed] {
    let root = setup();
    write_staging_meta(
      &root.0,
      &StagingMeta {
        version_id: "2".into(),
        plan_hash: "test-plan".into(),
      },
    )
    .unwrap();
    root.write(".ustbl-update/staging/mods/a.jar", "a");
    root.write(".ustbl-update/components/a.json", "a");
    interrupted(&root, state);
    assert_ne!(recover(&root.0).unwrap(), Recovery::Nothing);
    assert!(!staging_dir(&root.0).exists());
    assert!(!staging_meta_path(&root.0).exists());
    assert!(!components_dir(&root.0).exists());
  }
}

#[tokio::test]
async fn a_failure_after_the_files_moved_restores_everything() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    fail_commit: true,
    ..Default::default()
  };
  let new = url_file("mods/new.jar", "new", &mut env);
  let updated = url_file("mods/old.jar", "old-v2", &mut env);
  let operations = vec![
    write_op(&new),
    write_op(&updated),
    remove_op("mods/gone.jar"),
  ];

  assert!(apply(
    &env,
    request(&root, vec![new, updated], operations, "0.16.0")
  )
  .await
  .is_err());

  assert_eq!(root.read("mods/old.jar").as_deref(), Some("old"));
  assert_eq!(root.read("mods/gone.jar").as_deref(), Some("gone"));
  assert_eq!(root.read("mods/new.jar"), None);
  assert_eq!(root.read("ustblcfg.json").as_deref(), Some("cfg-v1"));
  assert_eq!(root.read(BASELINE_FILE_NAME), None);
  assert!(!journal_path(&root.0).exists());
  assert!(!backup_dir(&root.0).exists());
}

/// Build the on-disk state of an update that died after moving one file.
fn interrupted(root: &Root, state: JournalState) {
  let backup = backup_dir(&root.0);
  fs::create_dir_all(backup.join("files/mods")).unwrap();
  fs::create_dir_all(backup.join("meta")).unwrap();
  fs::copy(
    root.0.join("ustblcfg.json"),
    backup.join("meta/ustblcfg.json"),
  )
  .unwrap();
  fs::rename(
    root.0.join("mods/old.jar"),
    backup.join("files/mods/old.jar"),
  )
  .unwrap();
  root.write("mods/old.jar", "half-written");
  root.write("mods/new.jar", "new");
  root.write("ustblcfg.json", "cfg-v2");
  let journal = Journal {
    schema: JOURNAL_SCHEMA,
    state,
    from_version: "1".into(),
    to_version: "2".into(),
    ops: vec![
      JournalOp {
        path: "mods/old.jar".into(),
        had_original: true,
        moves_disabled: false,
        writes_enabled: Some(true),
        writes_disabled: false,
        pruned_dirs: Vec::new(),
      },
      JournalOp {
        path: "mods/new.jar".into(),
        had_original: false,
        moves_disabled: false,
        writes_enabled: Some(true),
        writes_disabled: false,
        pruned_dirs: Vec::new(),
      },
      JournalOp {
        path: "mods/gone.jar".into(),
        had_original: true,
        moves_disabled: false,
        writes_enabled: Some(false),
        writes_disabled: false,
        pruned_dirs: Vec::new(),
      },
    ],
    meta_present: vec!["ustblcfg.json".into()],
    meta_absent: vec![BASELINE_FILE_NAME.into()],
  };
  write_journal(&root.0, &journal).unwrap();
  root.write(BASELINE_FILE_NAME, "{}");
}

#[test]
fn recovery_undoes_an_update_that_died_mid_commit() {
  let root = setup();
  interrupted(&root, JournalState::Committing);
  // gone.jar had been moved to the backup before the crash as well.
  let backup = backup_dir(&root.0).join("files/mods/gone.jar");
  fs::rename(root.0.join("mods/gone.jar"), backup).unwrap();

  assert_eq!(recover(&root.0).unwrap(), Recovery::RolledBack);

  assert_eq!(root.read("mods/old.jar").as_deref(), Some("old"));
  assert_eq!(root.read("mods/gone.jar").as_deref(), Some("gone"));
  assert_eq!(root.read("mods/new.jar"), None);
  assert_eq!(root.read("ustblcfg.json").as_deref(), Some("cfg-v1"));
  assert_eq!(root.read(BASELINE_FILE_NAME), None);
  assert!(!journal_path(&root.0).exists());
  assert_eq!(recover(&root.0).unwrap(), Recovery::Nothing);
}

#[test]
fn recovery_never_undoes_a_committed_update() {
  let root = setup();
  interrupted(&root, JournalState::Committed);

  assert_eq!(recover(&root.0).unwrap(), Recovery::CleanedUp);

  assert_eq!(root.read("mods/old.jar").as_deref(), Some("half-written"));
  assert_eq!(root.read("mods/new.jar").as_deref(), Some("new"));
  assert_eq!(root.read("ustblcfg.json").as_deref(), Some("cfg-v2"));
  assert!(last_backup_dir(&root.0).join("files/mods/old.jar").exists());
  assert!(!journal_path(&root.0).exists());
}

#[test]
fn recovery_refuses_a_journal_that_names_paths_outside_the_instance() {
  let victim_dir = Root::new();
  victim_dir.write("victim.txt", "keep");
  let victim = victim_dir.0.join("victim.txt");
  let absolute = victim.to_string_lossy().replace('\\', "/");
  let op = |path: &str, pruned: &[&str]| JournalOp {
    path: path.into(),
    had_original: false,
    moves_disabled: false,
    writes_enabled: Some(true),
    writes_disabled: false,
    pruned_dirs: pruned.iter().map(|dir| dir.to_string()).collect(),
  };
  let escaping = format!(
    "../{}/victim.txt",
    victim_dir.0.file_name().unwrap().to_string_lossy()
  );
  let cases: Vec<(&str, Vec<JournalOp>, Vec<String>, Vec<String>)> = vec![
    ("absolute op", vec![op(&absolute, &[])], vec![], vec![]),
    (
      "windows drive",
      vec![op("C:/Windows/x", &[])],
      vec![],
      vec![],
    ),
    (
      "backslash",
      vec![op("mods\\..\\..\\x", &[])],
      vec![],
      vec![],
    ),
    ("parent dir", vec![op(&escaping, &[])], vec![], vec![]),
    (
      "update dir",
      vec![op(".ustbl-update/journal.json", &[])],
      vec![],
      vec![],
    ),
    (
      "update dir case",
      vec![op(".USTBL-Update/backup/x", &[])],
      vec![],
      vec![],
    ),
    (
      "update dir dots",
      vec![op(".ustbl-update./x", &[])],
      vec![],
      vec![],
    ),
    (
      "pruned dir",
      vec![op("mods/a.jar", &["../outside"])],
      vec![],
      vec![],
    ),
    ("meta present", vec![], vec![escaping.clone()], vec![]),
    ("meta absent", vec![], vec![], vec![absolute.clone()]),
    ("meta nested", vec![], vec![], vec!["config/x.json".into()]),
  ];
  for (label, ops, meta_present, meta_absent) in cases {
    let root = setup();
    let journal = Journal {
      schema: JOURNAL_SCHEMA,
      state: JournalState::Committing,
      from_version: "1".into(),
      to_version: "2".into(),
      ops,
      meta_present,
      meta_absent,
    };
    // The planted "backup" the old rollback would have moved out.
    root.write(".ustbl-update/backup/files/mods/a.jar", "planted");
    write_journal(&root.0, &journal).unwrap();

    assert!(recover(&root.0).is_err(), "{label}");

    assert_eq!(fs::read_to_string(&victim).unwrap(), "keep", "{label}");
    assert!(
      !victim_dir.0.parent().unwrap().join("outside").exists(),
      "{label}"
    );
    assert_eq!(root.read("mods/old.jar").as_deref(), Some("old"), "{label}");
    assert!(journal_path(&root.0).is_file(), "{label}");
    assert!(
      backup_dir(&root.0).join("files/mods/a.jar").is_file(),
      "{label}"
    );
  }
}
#[cfg(any(windows, unix))]
fn dir_link(link: &Path, target: &Path) -> bool {
  #[cfg(windows)]
  {
    std::process::Command::new("cmd")
      .args(["/c", "mklink", "/J"])
      .arg(link)
      .arg(target)
      .status()
      .map(|status| status.success())
      .unwrap_or(false)
  }
  #[cfg(unix)]
  {
    std::os::unix::fs::symlink(target, link).is_ok()
  }
}

#[cfg(any(windows, unix))]
fn unlink_dir_link(link: &Path) {
  // Removing the link itself never traverses into its target.
  #[cfg(windows)]
  let _ = fs::remove_dir(link);
  #[cfg(unix)]
  let _ = fs::remove_file(link);
}

#[cfg(any(windows, unix))]
fn single_op_journal(path: &str, had_original: bool) -> Journal {
  Journal {
    schema: JOURNAL_SCHEMA,
    state: JournalState::Committing,
    from_version: "1".into(),
    to_version: "2".into(),
    ops: vec![JournalOp {
      path: path.into(),
      had_original,
      moves_disabled: false,
      writes_enabled: Some(true),
      writes_disabled: false,
      pruned_dirs: Vec::new(),
    }],
    meta_present: Vec::new(),
    meta_absent: Vec::new(),
  }
}

/// A lexically safe journal path can still escape the instance when a
/// directory on the way is a junction or a symlink. Recovery must refuse
/// before touching anything outside, and finish once the link is removed.
#[cfg(any(windows, unix))]
#[test]
fn recovery_refuses_to_cross_a_junction_inside_the_instance() {
  let victim_dir = Root::new();
  victim_dir.write("planted.toml", "keep");
  let root = setup();
  fs::create_dir_all(update_dir(&root.0)).unwrap();
  if !dir_link(&root.0.join("config"), &victim_dir.0) {
    println!("cannot create a junction or symlink for this test");
    return;
  }
  write_journal(&root.0, &single_op_journal("config/planted.toml", false)).unwrap();

  let error = recover(&root.0).unwrap_err();
  assert!(error.0.contains("reparse point"), "{error:?}");

  assert_eq!(victim_dir.read("planted.toml").as_deref(), Some("keep"));
  assert_eq!(root.read("mods/old.jar").as_deref(), Some("old"));
  assert!(journal_path(&root.0).is_file());

  unlink_dir_link(&root.0.join("config"));
  assert_eq!(recover(&root.0).unwrap(), Recovery::RolledBack);
  assert_eq!(root.read("mods/old.jar").as_deref(), Some("old"));
  assert_eq!(root.read("config/planted.toml"), None);
}

/// The backup directory is part of the attack surface too: moving a planted
/// "backup" into the instance through a junction would delete its outside
/// source and pull untrusted bytes in.
#[cfg(any(windows, unix))]
#[test]
fn recovery_refuses_a_junction_in_the_backup_dir() {
  let victim_dir = Root::new();
  victim_dir.write("files/mods/old.jar", "outside-backup");
  let root = setup();
  fs::create_dir_all(update_dir(&root.0)).unwrap();
  if !dir_link(&backup_dir(&root.0), &victim_dir.0) {
    println!("cannot create a junction or symlink for this test");
    return;
  }
  write_journal(&root.0, &single_op_journal("mods/old.jar", true)).unwrap();

  let error = recover(&root.0).unwrap_err();
  assert!(error.0.contains("reparse point"), "{error:?}");

  assert_eq!(
    victim_dir.read("files/mods/old.jar").as_deref(),
    Some("outside-backup")
  );
  assert_eq!(root.read("mods/old.jar").as_deref(), Some("old"));
  assert!(journal_path(&root.0).is_file());
}

/// The update commit shares the refusal: nothing may be written through a
/// junction, the failed run leaves the journal for the next recovery, and
/// removing the junction lets recovery put the instance back.
#[cfg(any(windows, unix))]
#[tokio::test]
async fn an_update_refuses_to_write_through_a_junction() {
  let victim_dir = Root::new();
  let root = setup();
  if !dir_link(&root.0.join("config"), &victim_dir.0) {
    println!("cannot create a junction or symlink for this test");
    return;
  }
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let new = url_file("config/new.toml", "new", &mut env);
  let operations = vec![write_op(&new)];
  // Same loader: the run reaches `commit_files` without a loader switch.
  let error = apply(&env, request(&root, vec![new], operations, "0.15.0"))
    .await
    .unwrap_err();
  assert!(error.0.contains("reparse point"), "{error:?}");

  assert!(!victim_dir.0.join("new.toml").exists());
  assert_eq!(victim_dir.read("config/new.toml"), None);
  assert_eq!(root.read("mods/old.jar").as_deref(), Some("old"));
  assert_eq!(root.read("ustblcfg.json").as_deref(), Some("cfg-v1"));
  assert!(journal_path(&root.0).is_file());

  unlink_dir_link(&root.0.join("config"));
  assert_eq!(recover(&root.0).unwrap(), Recovery::RolledBack);
  assert_eq!(root.read("mods/old.jar").as_deref(), Some("old"));
  assert_eq!(root.read("config/new.toml"), None);
}

/// A junction where the update directory itself should be stops the run
/// before the first download, journal or backup write.
#[cfg(any(windows, unix))]
#[tokio::test]
async fn an_update_refuses_a_junction_where_the_update_dir_should_be() {
  let victim_dir = Root::new();
  let root = setup();
  if !dir_link(&update_dir(&root.0), &victim_dir.0) {
    println!("cannot create a junction or symlink for this test");
    return;
  }
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let new = url_file("mods/new.jar", "new", &mut env);
  let operations = vec![write_op(&new)];
  let error = apply(&env, request(&root, vec![new], operations, "0.16.0"))
    .await
    .unwrap_err();
  assert!(error.0.contains("reparse point"), "{error:?}");

  assert_eq!(fs::read_dir(&victim_dir.0).unwrap().count(), 0);
  assert_eq!(root.read("mods/old.jar").as_deref(), Some("old"));
  assert_eq!(root.read("mods/gone.jar").as_deref(), Some("gone"));
}

#[test]
fn unlink_is_refused_while_an_update_is_mid_flight() {
  let root = setup();
  // No journal: unlinking is safe.
  assert!(ensure_unlink_safe(&root.0).is_ok());
  // A leftover journal means the instance sits between two versions.
  interrupted(&root, JournalState::Committing);
  let error = ensure_unlink_safe(&root.0).unwrap_err();
  assert_eq!(
    error.0,
    InstanceError::ModpackUpdateUnlinkPending.to_string()
  );
  // Once recovered, unlinking is safe again.
  assert_eq!(recover(&root.0).unwrap(), Recovery::RolledBack);
  assert!(ensure_unlink_safe(&root.0).is_ok());
}

#[tokio::test]
async fn only_one_update_runs_per_instance() {
  let root = setup();
  let env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let _held = UpdateGuard::acquire(&root.0).unwrap();
  assert!(UpdateGuard::while_idle(&root.0, || panic!("launch entered during update")).is_err());

  let error = apply(&env, request(&root, vec![], vec![], "0.15.0"))
    .await
    .unwrap_err();

  assert_eq!(error.0, InstanceError::ModpackUpdateBusy.to_string());
  drop(_held);
  assert_eq!(UpdateGuard::while_idle(&root.0, || 42).unwrap(), 42);
}

#[tokio::test]
async fn rename_ops_flip_variants_and_roll_back_cleanly() {
  let root = setup();
  // A managed enabled file flips to disabled; a disabled one flips back.
  root.write("mods/off.jar.disabled", "off");
  let env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let operations = vec![
    Operation {
      path: "mods/old.jar".into(),
      write: None,
      final_disabled: true,
      rename: true,
      write_local: false,
      prune_dirs: Vec::new(),
    },
    Operation {
      path: "mods/off.jar".into(),
      write: None,
      final_disabled: false,
      rename: true,
      write_local: false,
      prune_dirs: Vec::new(),
    },
  ];
  let mut update = request(&root, Vec::new(), operations, "0.16.0");
  // The baseline records the flipped states.
  update.next_baseline = vec![
    crate::instance::modpack::core::baseline::BaselineFile::managed(
      "mods/old.jar",
      sha1_of(b"old"),
      true,
    ),
    crate::instance::modpack::core::baseline::BaselineFile::managed(
      "mods/off.jar",
      sha1_of(b"off"),
      false,
    ),
  ];
  apply(&env, update).await.unwrap();

  assert_eq!(root.read("mods/old.jar"), None);
  assert_eq!(root.read("mods/old.jar.disabled").as_deref(), Some("old"));
  assert_eq!(root.read("mods/off.jar").as_deref(), Some("off"));
  assert_eq!(root.read("mods/off.jar.disabled"), None);

  assert!(roll_back_last(&root.0).unwrap());
  assert_eq!(root.read("mods/old.jar").as_deref(), Some("old"));
  assert_eq!(root.read("mods/old.jar.disabled"), None);
  assert_eq!(root.read("mods/off.jar"), None);
  assert_eq!(root.read("mods/off.jar.disabled").as_deref(), Some("off"));
}

#[tokio::test]
async fn delete_rule_ops_prune_empty_dirs_and_the_rollback_recreates_them() {
  let root = Root::new();
  root.write("mods/old/a.jar", "a");
  root.write("mods/old/sub/b.jar.disabled", "b");
  root.write("mods/old/keep.jar", "keep");
  root.write("ustblcfg.json", "cfg-v1");
  root.write("pack.json", "client-v1");
  let env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let delete = |path: &str| Operation {
    path: path.into(),
    write: None,
    final_disabled: false,
    rename: false,
    write_local: false,
    prune_dirs: vec!["mods/old".into()],
  };
  let operations = vec![delete("mods/old/a.jar"), delete("mods/old/sub/b.jar")];

  apply(&env, request(&root, Vec::new(), operations, "0.16.0"))
    .await
    .unwrap();

  assert_eq!(root.read("mods/old/a.jar"), None);
  assert_eq!(root.read("mods/old/sub/b.jar.disabled"), None);
  // sub emptied out and went with its file; mods/old stays: keep.jar lives.
  assert!(!root.0.join("mods/old/sub").exists());
  assert_eq!(root.read("mods/old/keep.jar").as_deref(), Some("keep"));

  assert!(roll_back_last(&root.0).unwrap());
  assert_eq!(root.read("mods/old/a.jar").as_deref(), Some("a"));
  assert_eq!(
    root.read("mods/old/sub/b.jar.disabled").as_deref(),
    Some("b")
  );
}

#[tokio::test]
async fn a_mid_apply_failure_rolls_back_the_new_actions() {
  let root = Root::new();
  root.write("mods/old/a.jar", "a");
  root.write("mods/dormant.jar", "stale");
  root.write("mods/flip.jar", "flip");
  root.write("ustblcfg.json", "cfg-v1");
  root.write("pack.json", "client-v1");
  let mut env = FakeEnv {
    root: root.0.clone(),
    fail_commit: true,
    ..Default::default()
  };
  // A remanage conflict answered "take remote": stale content is replaced.
  let remanaged = url_file("mods/dormant.jar", "fresh", &mut env);
  let delete = Operation {
    path: "mods/old/a.jar".into(),
    write: None,
    final_disabled: false,
    rename: false,
    write_local: false,
    prune_dirs: vec!["mods/old".into()],
  };
  let flip = Operation {
    path: "mods/flip.jar".into(),
    write: None,
    final_disabled: true,
    rename: true,
    write_local: false,
    prune_dirs: Vec::new(),
  };
  let operations = vec![write_op(&remanaged), delete, flip];
  let old_release = release::Release {
    schema: release::RELEASE_SCHEMA,
    version_id: "1".into(),
    label: "old".into(),
    files: Vec::new(),
    rules: Vec::new(),
    rules_manifest: false,
  };
  release::write(&root.0, &old_release).await.unwrap();

  assert!(
    apply(&env, request(&root, vec![remanaged], operations, "0.16.0"))
      .await
      .is_err()
  );

  assert_eq!(root.read("mods/old/a.jar").as_deref(), Some("a"));
  assert_eq!(root.read("mods/dormant.jar").as_deref(), Some("stale"));
  assert_eq!(root.read("mods/flip.jar").as_deref(), Some("flip"));
  assert_eq!(root.read("mods/flip.jar.disabled"), None);
  assert_eq!(release::read(&root.0), Some(old_release));
  assert!(root.0.join("mods/old").exists());
  assert!(!journal_path(&root.0).exists());
}

#[tokio::test]
async fn files_can_come_from_an_archive() {
  let root = setup();
  let archive = root.0.join("pack.zip");
  {
    let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
    zip
      .start_file(
        "overrides/config/a.toml",
        zip::write::SimpleFileOptions::default(),
      )
      .unwrap();
    zip.write_all(b"from-zip").unwrap();
    zip.finish().unwrap();
  }
  let env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let file = RemoteFile {
    path: "config/a.toml".into(),
    key: sha1_of(b"from-zip"),
    source: FileSource::ArchiveEntry {
      archive,
      entry: "overrides/config/a.toml".into(),
    },
    disabled: false,
    once: false,
  };
  let operations = vec![write_op(&file)];

  apply(&env, request(&root, vec![file], operations, "0.15.0"))
    .await
    .unwrap();

  assert_eq!(root.read("config/a.toml").as_deref(), Some("from-zip"));
  assert!(env.switched.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_file_fetched_ahead_of_planning_is_copied_from_the_cache_and_verified() {
  let root = setup();
  let cached = root.0.join("cached.bin");
  fs::write(&cached, b"fetched-early").unwrap();
  let env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let file = RemoteFile {
    path: "mods/early.jar".into(),
    key: sha1_of(b"fetched-early"),
    source: FileSource::Cached {
      path: cached.clone(),
    },
    disabled: false,
    once: false,
  };
  let operations = vec![write_op(&file)];
  apply(
    &env,
    request(&root, vec![file.clone()], operations, "0.15.0"),
  )
  .await
  .unwrap();
  assert_eq!(
    root.read("mods/early.jar").as_deref(),
    Some("fetched-early")
  );
  assert!(cached.is_file());

  // A cached file that no longer matches its key is refused, not installed.
  fs::write(&cached, b"changed").unwrap();
  let root = setup();
  let env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let operations = vec![write_op(&file)];
  assert!(
    apply(&env, request(&root, vec![file], operations, "0.15.0"))
      .await
      .is_err()
  );
  assert_eq!(root.read("mods/early.jar"), None);
}

#[tokio::test]
async fn a_disabled_ship_is_written_at_the_disabled_name() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let mut off = url_file("mods/off.jar", "off", &mut env);
  off.disabled = true;
  let on = url_file("mods/on.jar", "on", &mut env);
  let mut operations = vec![write_op(&off), write_op(&on)];
  operations[0].final_disabled = true;

  let mut update = request(&root, vec![off, on], operations, "0.15.0");
  update.remote.disabled_authoritative = true;

  apply(&env, update).await.unwrap();

  assert_eq!(root.read("mods/off.jar.disabled").as_deref(), Some("off"));
  assert_eq!(root.read("mods/off.jar"), None);
  assert_eq!(root.read("mods/on.jar").as_deref(), Some("on"));
  assert_eq!(root.read("mods/on.jar.disabled"), None);
}

/// A platform whose single delta pack holds one stored file at offset 0.
struct OneFilePack(Vec<u8>);

#[async_trait]
impl crate::instance::modpack::sync::packs::PackTransport for OneFilePack {
  async fn locate(
    &self,
    _: i64,
    sha1s: &[String],
  ) -> Result<
    crate::instance::modpack::sync::packs::Located,
    crate::instance::modpack::sync::packs::TransportError,
  > {
    use crate::instance::modpack::sync::packs::{EntryLocation, Located, PackLocation, STORED};
    let entry = EntryLocation {
      pack: 1,
      data_offset: 0,
      compress_type: STORED,
      compressed_size: self.0.len() as u64,
      size: self.0.len() as u64,
      crc32: {
        let mut crc = flate2::Crc::new();
        crc.update(&self.0);
        crc.sum()
      },
    };
    Ok(Located {
      packs: vec![PackLocation {
        id: 1,
        url: "https://cloud.example/p".into(),
        method: "GET".into(),
        headers: Default::default(),
      }],
      entries: sha1s.iter().map(|sha1| (sha1.clone(), entry)).collect(),
    })
  }
  async fn read_range(
    &self,
    _: &crate::instance::modpack::sync::packs::PackLocation,
    _: u64,
    _: u64,
    dest: &Path,
  ) -> Result<(), crate::instance::modpack::sync::packs::TransportError> {
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(dest, &self.0).unwrap();
    Ok(())
  }
}

/// A platform whose pack holds `files`, keyed by their real sha1. `gaps[i]`
/// inserts that many filler bytes between entry i and entry i+1, so the
/// groups can be steered around the merge thresholds. Range reads are
/// counted, and the peak number of them in flight at once is tracked; each
/// read sleeps briefly so the peak reflects real overlap.
struct MultiFilePack {
  pack: Vec<u8>,
  entries: BTreeMap<String, crate::instance::modpack::sync::packs::EntryLocation>,
  ranges: Mutex<Vec<(u64, u64)>>,
  /// Version id and number of sha1s of every locate.
  locates: Mutex<Vec<(i64, usize)>>,
  flying: std::sync::atomic::AtomicUsize,
  peak: std::sync::atomic::AtomicUsize,
}

impl MultiFilePack {
  fn new(files: &[(&str, &[u8])]) -> Self {
    Self::spaced(files, &[])
  }

  fn spaced(files: &[(&str, &[u8])], gaps: &[usize]) -> Self {
    use crate::instance::modpack::sync::packs::{EntryLocation, DEFLATED};
    use std::io::Write;
    let mut pack = Vec::new();
    let mut entries = BTreeMap::new();
    for (index, (sha1, data)) in files.iter().enumerate() {
      let mut encoder =
        flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
      encoder.write_all(data).unwrap();
      let compressed = encoder.finish().unwrap();
      let mut crc = flate2::Crc::new();
      crc.update(data);
      entries.insert(
        sha1.to_string(),
        EntryLocation {
          pack: 1,
          data_offset: pack.len() as u64,
          compress_type: DEFLATED,
          compressed_size: compressed.len() as u64,
          size: data.len() as u64,
          crc32: crc.sum(),
        },
      );
      pack.extend(compressed);
      if let Some(gap) = gaps.get(index) {
        pack.extend(vec![0u8; *gap]);
      }
    }
    Self {
      pack,
      entries,
      ranges: Mutex::default(),
      locates: Mutex::default(),
      flying: std::sync::atomic::AtomicUsize::new(0),
      peak: std::sync::atomic::AtomicUsize::new(0),
    }
  }
}

#[async_trait]
impl crate::instance::modpack::sync::packs::PackTransport for MultiFilePack {
  async fn locate(
    &self,
    version_id: i64,
    sha1s: &[String],
  ) -> Result<
    crate::instance::modpack::sync::packs::Located,
    crate::instance::modpack::sync::packs::TransportError,
  > {
    use crate::instance::modpack::sync::packs::{Located, PackLocation};
    self.locates.lock().unwrap().push((version_id, sha1s.len()));
    Ok(Located {
      packs: vec![PackLocation {
        id: 1,
        url: "https://cloud.example/p".into(),
        method: "GET".into(),
        headers: Default::default(),
      }],
      entries: sha1s
        .iter()
        .map(|sha1| (sha1.clone(), self.entries[sha1]))
        .collect(),
    })
  }
  async fn read_range(
    &self,
    _: &crate::instance::modpack::sync::packs::PackLocation,
    start: u64,
    length: u64,
    dest: &Path,
  ) -> Result<(), crate::instance::modpack::sync::packs::TransportError> {
    let flying = self
      .flying
      .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
      + 1;
    self
      .peak
      .fetch_max(flying, std::sync::atomic::Ordering::SeqCst);
    self.ranges.lock().unwrap().push((start, length));
    // Give the other groups a chance to overlap with this read.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    let (start, length) = (start as usize, length as usize);
    fs::write(dest, &self.pack[start..start + length]).unwrap();
    self
      .flying
      .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    Ok(())
  }
}

/// Pack files for `contents` on `session`, keyed by their real sha1s, and
/// the matching RemoteFile list.
fn pack_remote_files(contents: &[(&str, &[u8])], session: &Arc<PackSession>) -> Vec<RemoteFile> {
  contents
    .iter()
    .map(|(path, data)| RemoteFile {
      path: path.to_string(),
      key: sha1_of(data),
      source: FileSource::Pack(session.clone()),
      disabled: false,
      once: false,
    })
    .collect()
}

fn sha1s_of<'a>(contents: &[(&str, &'a [u8])]) -> Vec<(String, &'a [u8])> {
  contents
    .iter()
    .map(|(_, data)| (hex::encode(Sha1::digest(data)), *data))
    .collect()
}

#[tokio::test]
async fn neighbouring_pack_files_are_fetched_with_one_range_request() {
  let root = setup();
  let env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let contents: [(&str, &[u8]); 3] = [
    ("mods/a.jar", b"alpha"),
    ("mods/b.jar", b"beta"),
    ("mods/c.jar", b"gamma"),
  ];
  let sha1s = sha1s_of(&contents);
  let transport = Arc::new(MultiFilePack::new(
    &sha1s
      .iter()
      .map(|(sha1, data)| (sha1.as_str(), *data))
      .collect::<Vec<(&str, &[u8])>>(),
  ));
  let session = PackSession::new(transport.clone(), 3);
  let remote_files = pack_remote_files(&contents, &session);
  let operations = remote_files.iter().map(write_op).collect();

  apply(&env, request(&root, remote_files, operations, "0.15.0"))
    .await
    .unwrap();

  // Three entries back to back in one pack: a single merged range.
  assert_eq!(transport.ranges.lock().unwrap().len(), 1);
  assert_eq!(root.read("mods/a.jar").as_deref(), Some("alpha"));
  assert_eq!(root.read("mods/b.jar").as_deref(), Some("beta"));
  assert_eq!(root.read("mods/c.jar").as_deref(), Some("gamma"));
}

#[tokio::test]
async fn pack_files_interrupted_by_another_source_still_merge() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  // The two pack files sit at the ends of the operation list, with a
  // download between them: they are not neighbours in `to_fetch`, but they
  // are neighbours in the pack.
  let contents: [(&str, &[u8]); 2] = [("mods/a.jar", b"alpha"), ("mods/c.jar", b"gamma")];
  let sha1s = sha1s_of(&contents);
  let transport = Arc::new(MultiFilePack::new(
    &sha1s
      .iter()
      .map(|(sha1, data)| (sha1.as_str(), *data))
      .collect::<Vec<(&str, &[u8])>>(),
  ));
  let session = PackSession::new(transport.clone(), 3);
  let pack_files = pack_remote_files(&contents, &session);
  let download = url_file("mods/b.jar", "beta", &mut env);
  let remote_files = vec![pack_files[0].clone(), download, pack_files[1].clone()];
  let operations = remote_files.iter().map(write_op).collect();

  apply(&env, request(&root, remote_files, operations, "0.15.0"))
    .await
    .unwrap();

  // Both pack files are read with one merged request despite the download
  // between them in the operation list.
  assert_eq!(transport.ranges.lock().unwrap().len(), 1);
  assert_eq!(root.read("mods/a.jar").as_deref(), Some("alpha"));
  assert_eq!(root.read("mods/b.jar").as_deref(), Some("beta"));
  assert_eq!(root.read("mods/c.jar").as_deref(), Some("gamma"));
}

async fn peak_downloads(limit: Option<usize>, count: usize) -> usize {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    download_limit: limit,
    slow_downloads: true,
    ..Default::default()
  };
  let files: Vec<RemoteFile> = (0..count)
    .map(|index| {
      url_file(
        &format!("mods/m{index}.jar"),
        &format!("m{index}"),
        &mut env,
      )
    })
    .collect();
  let operations = files.iter().map(write_op).collect();

  apply(&env, request(&root, files, operations, "0.15.0"))
    .await
    .unwrap();

  assert_eq!(root.read("mods/m0.jar").as_deref(), Some("m0"));
  assert_eq!(env.fetched.lock().unwrap().len(), count);
  env.downloads_peak.load(Ordering::SeqCst)
}

#[tokio::test]
async fn downloads_follow_the_download_concurrency() {
  assert_eq!(peak_downloads(Some(3), 20).await, 3);
  assert_eq!(peak_downloads(Some(1), 5).await, 1);
  assert_eq!(peak_downloads(Some(20), 20).await, 20);
  // A zero setting must not stall the fetch.
  assert_eq!(peak_downloads(Some(0), 4).await, 1);
}

#[tokio::test]
async fn pack_groups_keep_their_own_limit_whatever_the_download_setting() {
  let root = setup();
  let env = FakeEnv {
    root: root.0.clone(),
    download_limit: Some(64),
    ..Default::default()
  };
  let owned: Vec<(String, Vec<u8>)> = (0..24)
    .map(|index| {
      (
        format!("mods/p{index}.jar"),
        format!("pack-{index}").into_bytes(),
      )
    })
    .collect();
  let contents: Vec<(&str, &[u8])> = owned
    .iter()
    .map(|(path, data)| (path.as_str(), data.as_slice()))
    .collect();
  let sha1s = sha1s_of(&contents);
  let gap = crate::instance::modpack::sync::packs::MERGE_GAP as usize + 1;
  let transport = Arc::new(MultiFilePack::spaced(
    &sha1s
      .iter()
      .map(|(sha1, data)| (sha1.as_str(), *data))
      .collect::<Vec<(&str, &[u8])>>(),
    &vec![gap; contents.len() - 1],
  ));
  let session = PackSession::new(transport.clone(), 3);
  let remote_files = pack_remote_files(&contents, &session);
  let operations = remote_files.iter().map(write_op).collect();

  apply(&env, request(&root, remote_files, operations, "0.15.0"))
    .await
    .unwrap();

  let peak = transport.peak.load(Ordering::SeqCst);
  assert!(peak > 1 && peak <= FETCH_CONCURRENCY, "peak was {peak}");
}
/// Drive `run` until the env reports that it waits to commit.
async fn until_waiting_to_commit<T: std::fmt::Debug>(
  run: &mut std::pin::Pin<Box<impl std::future::Future<Output = T>>>,
  env: &FakeEnv,
) {
  for _ in 0..1000 {
    tokio::select! {
      result = &mut *run => panic!("finished before the commit wait: {result:?}"),
      () = tokio::time::sleep(std::time::Duration::from_millis(2)) => {}
    }
    if env.waiting_to_commit.load(Ordering::SeqCst) {
      return;
    }
  }
  panic!("never reached the commit wait");
}

#[tokio::test]
async fn files_are_staged_while_the_commit_waits_and_nothing_is_written_to_the_instance() {
  let root = setup();
  let hold = Arc::new(tokio::sync::Notify::new());
  let mut env = FakeEnv {
    root: root.0.clone(),
    hold_commit: Some(hold.clone()),
    ..Default::default()
  };
  let file = url_file("mods/a.jar", "a", &mut env);
  let operations = vec![write_op(&file), remove_op("mods/gone.jar")];
  let mut run = Box::pin(apply(
    &env,
    request(&root, vec![file], operations, "0.15.0"),
  ));

  until_waiting_to_commit(&mut run, &env).await;

  // Fetched and verified into staging; the instance and the journal are
  // untouched, and the run is still cancellable.
  assert_eq!(
    fs::read_to_string(staging_dir(&root.0).join("mods/a.jar")).unwrap(),
    "a"
  );
  assert_eq!(root.read("mods/a.jar"), None);
  assert_eq!(root.read("mods/gone.jar").as_deref(), Some("gone"));
  assert!(!journal_path(&root.0).exists());
  assert!(!env.committing.load(Ordering::SeqCst));
  assert!(env.switched.lock().unwrap().is_empty());

  hold.notify_one();
  run.await.unwrap();

  assert_eq!(root.read("mods/a.jar").as_deref(), Some("a"));
  assert_eq!(root.read("mods/gone.jar"), None);
  assert!(env.committing.load(Ordering::SeqCst));
}

#[tokio::test]
async fn a_failed_commit_wait_writes_nothing_and_keeps_the_staged_files_for_a_retry() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    before_commit_error: Some("MODPACK_INSTALL_INTERRUPTED".into()),
    ..Default::default()
  };
  let file = url_file("mods/a.jar", "a", &mut env);
  let operations = vec![write_op(&file), remove_op("mods/gone.jar")];

  let error = apply(
    &env,
    request(&root, vec![file.clone()], operations.clone(), "0.15.0"),
  )
  .await
  .unwrap_err();

  assert_eq!(error.0, "MODPACK_INSTALL_INTERRUPTED");
  assert_eq!(root.read("mods/a.jar"), None);
  assert_eq!(root.read("mods/gone.jar").as_deref(), Some("gone"));
  assert_eq!(root.read("pack.json").as_deref(), Some("client-v1"));
  assert!(!journal_path(&root.0).exists());
  assert!(!env.committing.load(Ordering::SeqCst));
  assert!(env.switched.lock().unwrap().is_empty());
  assert!(env.committed.lock().unwrap().is_empty());
  // The retry finds the file already staged and fetches nothing.
  let fetched = env.fetched.lock().unwrap().len();
  let retry = FakeEnv {
    root: root.0.clone(),
    contents: env.contents.clone(),
    ..Default::default()
  };
  apply(&retry, request(&root, vec![file], operations, "0.15.0"))
    .await
    .unwrap();
  assert_eq!(fetched, 1);
  assert!(retry.fetched.lock().unwrap().is_empty());
  assert_eq!(root.read("mods/a.jar").as_deref(), Some("a"));
}

#[tokio::test]
async fn a_run_can_be_abandoned_while_it_waits_to_commit() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    hold_commit: Some(Arc::new(tokio::sync::Notify::new())),
    ..Default::default()
  };
  let file = url_file("mods/a.jar", "a", &mut env);
  let operations = vec![write_op(&file), remove_op("mods/gone.jar")];
  let mut run = Box::pin(apply(
    &env,
    request(&root, vec![file], operations, "0.15.0"),
  ));

  until_waiting_to_commit(&mut run, &env).await;
  env.cancel.store(true, Ordering::SeqCst);
  let error = run.await.unwrap_err();

  assert_eq!(error.0, cancelled_error().0);
  assert_eq!(root.read("mods/a.jar"), None);
  assert_eq!(root.read("mods/gone.jar").as_deref(), Some("gone"));
  assert!(!journal_path(&root.0).exists());
  assert!(!env.committing.load(Ordering::SeqCst));
}
#[tokio::test]
async fn distant_groups_are_fetched_concurrently() {
  let root = setup();
  let env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  // Six entries with a gap over MERGE_GAP between every two: six groups.
  let contents: [(&str, &[u8]); 6] = [
    ("mods/a.jar", b"alpha"),
    ("mods/b.jar", b"beta"),
    ("mods/c.jar", b"gamma"),
    ("mods/d.jar", b"delta"),
    ("mods/e.jar", b"epsilon"),
    ("mods/f.jar", b"zeta"),
  ];
  let sha1s = sha1s_of(&contents);
  let gap = crate::instance::modpack::sync::packs::MERGE_GAP as usize + 1;
  let transport = Arc::new(MultiFilePack::spaced(
    &sha1s
      .iter()
      .map(|(sha1, data)| (sha1.as_str(), *data))
      .collect::<Vec<(&str, &[u8])>>(),
    &[gap, gap, gap, gap, gap],
  ));
  let session = PackSession::new(transport.clone(), 3);
  let remote_files = pack_remote_files(&contents, &session);
  let operations = remote_files.iter().map(write_op).collect();

  apply(&env, request(&root, remote_files, operations, "0.15.0"))
    .await
    .unwrap();

  let ranges = transport.ranges.lock().unwrap();
  // No merging possible across the gaps: one read per entry.
  assert_eq!(ranges.len(), 6);
  // But the groups run side by side.
  let peak = transport.peak.load(std::sync::atomic::Ordering::SeqCst);
  assert!(peak > 1, "expected concurrent groups, peak was {peak}");
  assert!(peak <= FETCH_CONCURRENCY);
  drop(ranges);
  for (path, data) in contents {
    assert_eq!(
      root.read(path).as_deref(),
      Some(std::str::from_utf8(data).unwrap())
    );
  }
}

#[tokio::test]
async fn files_can_come_from_the_platform_packs() {
  let root = setup();
  let env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let session = PackSession::new(std::sync::Arc::new(OneFilePack(b"from-pack".to_vec())), 3);
  let file = RemoteFile {
    path: "config/p.toml".into(),
    key: sha1_of(b"from-pack"),
    source: FileSource::Pack(session),
    disabled: false,
    once: false,
  };
  let operations = vec![write_op(&file)];

  apply(&env, request(&root, vec![file], operations, "0.15.0"))
    .await
    .unwrap();

  assert_eq!(root.read("config/p.toml").as_deref(), Some("from-pack"));
}

const CACHED_FILES: [(&str, &[u8]); 3] = [
  ("mods/a.jar", b"alpha"),
  ("mods/b.jar", b"beta"),
  ("mods/c.jar", b"gamma"),
];
const CACHED_COMPONENTS: [(&str, &[u8]); 2] = [
  ("patches/com.example.json", b"patch-bytes"),
  ("libraries/l.jar", b"lib"),
];

/// A pack holding every file of `CACHED_FILES` and `CACHED_COMPONENTS`.
fn cached_pack() -> Arc<MultiFilePack> {
  let sha1s: Vec<_> = sha1s_of(&CACHED_FILES)
    .into_iter()
    .chain(sha1s_of(&CACHED_COMPONENTS))
    .collect();
  Arc::new(MultiFilePack::new(
    &sha1s
      .iter()
      .map(|(sha1, data)| (sha1.as_str(), *data))
      .collect::<Vec<(&str, &[u8])>>(),
  ))
}

/// An update restoring the component pack whose files are pack files of
/// version 3, except the second file of each list, which is in version 4.
fn two_version_request(root: &Root, transport: &Arc<MultiFilePack>) -> UpdateRequest {
  let three = PackSession::new(transport.clone(), 3);
  let four = PackSession::new(transport.clone(), 4);
  let mut files = pack_remote_files(&CACHED_FILES, &three);
  files[1].source = FileSource::Pack(four.clone());
  let mut component = pack_remote_files(&CACHED_COMPONENTS, &three);
  component[1].source = FileSource::Pack(four);
  let operations = files.iter().map(write_op).collect();
  let mut update = request(root, files, operations, "0.16.0");
  update.remote.component_pack = Some(ComponentPack {
    mmc_pack: serde_json::json!({ "components": [], "formatVersion": 1 }),
    instance_cfg: BTreeMap::new(),
    files: component,
  });
  update.restore_components = true;
  update
}

/// `remote` written to the remote cache and read back the way
/// `load_remote_cache` does, with sessions on `transport`. Also returns how
/// many sessions were made.
fn through_remote_cache(
  root: &Root,
  remote: &RemoteModpack,
  transport: &Arc<MultiFilePack>,
) -> (RemoteModpack, usize) {
  use crate::instance::modpack::sync::sources::RemoteCache;
  let cache = RemoteCache::new(&origin("2"), &root.0, remote, None);
  let bytes = serde_json::to_vec(&cache).unwrap();
  let back: RemoteCache = serde_json::from_slice(&bytes).unwrap();
  let made = std::cell::Cell::new(0);
  let remote = RemoteModpack::from_stored(back.remote, |version_id| {
    made.set(made.get() + 1);
    PackSession::new(transport.clone(), version_id)
  });
  (remote, made.get())
}

#[test]
fn a_remote_read_back_from_the_cache_has_one_pack_session_per_version() {
  let root = Root::new();
  let transport = cached_pack();
  let update = two_version_request(&root, &transport);

  let (remote, made) = through_remote_cache(&root, &update.remote, &transport);

  assert_eq!(made, 2);
  let files: Vec<&RemoteFile> = remote
    .files
    .iter()
    .chain(&remote.component_pack.as_ref().unwrap().files)
    .collect();
  let sessions: Vec<_> = pack_sessions(&files)
    .into_iter()
    .map(|(session, wanted)| (session.version_id(), wanted.len()))
    .collect();
  assert_eq!(sessions, [(3, 3), (4, 2)]);
}

#[tokio::test]
async fn an_update_read_back_from_the_cache_locates_each_version_once() {
  let root = setup();
  let env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let transport = cached_pack();
  let mut update = two_version_request(&root, &transport);
  update.remote = through_remote_cache(&root, &update.remote, &transport).0;

  apply(&env, update).await.unwrap();

  assert_eq!(
    transport.locates.lock().unwrap().as_slice(),
    [(3, 3), (4, 2)]
  );
  for (path, data) in CACHED_FILES {
    assert_eq!(
      root.read(path).as_deref(),
      Some(std::str::from_utf8(data).unwrap())
    );
  }
  assert_eq!(
    env.restored.lock().unwrap().as_slice(),
    [
      "patches/com.example.json=patch-bytes",
      "libraries/l.jar=lib"
    ]
  );
}

#[tokio::test]
async fn unsafe_remote_paths_are_refused() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let file = url_file("../evil.jar", "x", &mut env);
  let operations = vec![write_op(&file)];

  assert!(
    apply(&env, request(&root, vec![file], operations, "0.15.0"))
      .await
      .is_err()
  );
  assert!(!root.0.parent().unwrap().join("evil.jar").exists());
}

#[tokio::test]
async fn a_preview_remote_is_never_applied() {
  let root = setup();
  let env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let file = RemoteFile {
    path: "config/a.toml".into(),
    key: FileKey {
      sha1: "ab".repeat(20),
      size: 3,
    },
    source: FileSource::Listed {
      entry: "overrides/config/a.toml".into(),
      exact: false,
    },
    disabled: false,
    once: false,
  };
  let operations = vec![write_op(&file)];

  assert!(
    apply(&env, request(&root, vec![file], operations, "0.15.0"))
      .await
      .is_err()
  );
  assert!(!root.0.join("config/a.toml").exists());
}

/// "Take remote" on every conflict leaves no modified file. The 2 that
/// remain are the two mods `setup()` puts in the instance (`mods/old.jar`,
/// `mods/gone.jar`), which the new release does not list, so they read as
/// added files.
#[tokio::test]
async fn taking_every_remote_side_leaves_only_preexisting_added_files() {
  use crate::instance::modpack::core::baseline::BaselineFile;
  use crate::instance::modpack::sync::diff::ConflictChoice;
  use crate::instance::modpack::sync::plan::{count_local_changes, prepare_with_contents, resolve};
  use crate::instance::modpack::sync::resolution::selected_hunk_contents;

  let root = setup();
  root.write("mods/a.jar", "a1-edited");
  root.write("mods/b.jar", "b1");
  // Edited here with Windows line endings; the new version changes the same line.
  root.write("config/c.toml", "x = 2\r\ny = 1\r\n");
  let base_text = "x = 1\ny = 1\n";
  let files: Vec<BaselineFile> = [
    ("mods/a.jar", "a1"),
    ("mods/b.jar", "b1"),
    ("config/c.toml", base_text),
  ]
  .iter()
  .map(|(path, content)| BaselineFile::managed(path, sha1_of(content.as_bytes()), false))
  .collect();
  base_store::store(&root.0, &files[2], base_text.as_bytes()).unwrap();
  let installed = ModpackBaseline::build(&origin("1"), loader("0.15.0"), files);

  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let remote_text = "x = 3\ny = 1\n";
  let remote_files = vec![
    url_file("mods/a.jar", "a2", &mut env),
    url_file("mods/b.jar", "b2", &mut env),
    url_file("config/c.toml", remote_text, &mut env),
  ];
  let mut update = request(&root, remote_files, Vec::new(), "0.15.0");
  let contents = BTreeMap::from([("config/c.toml".to_string(), remote_text.as_bytes().to_vec())]);
  let prepared = prepare_with_contents(&root.0, &installed, &update.remote, &contents)
    .await
    .unwrap();
  assert_eq!(prepared.diff.conflicts.len(), 2);
  assert!(prepared
    .diff
    .conflicts
    .iter()
    .any(|conflict| conflict.path == "config/c.toml" && !conflict.hunks.is_empty()));

  // What the update dialog sends for "take remote for all".
  let mut choices = BTreeMap::new();
  for conflict in &prepared.diff.conflicts {
    if conflict.hunks.is_empty() {
      choices.insert(conflict.path.clone(), ConflictChoice::TakeRemote);
    }
    for index in 0..conflict.hunks.len() {
      choices.insert(
        format!("{}#{index}", conflict.path),
        ConflictChoice::TakeRemote,
      );
    }
  }
  update.merged_contents = selected_hunk_contents(&prepared, &mut choices).unwrap();
  update.operations = resolve(&prepared, &choices);
  update.next_baseline = prepared.next_baseline.clone();

  apply(&env, update).await.unwrap();

  let baseline = ModpackBaseline::load(&root.0).await.unwrap();
  assert_eq!(count_local_changes(&root.0, &baseline).await.unwrap(), 2);
  assert_eq!(root.read("mods/a.jar").as_deref(), Some("a2"));
  assert_eq!(root.read("mods/b.jar").as_deref(), Some("b2"));
  assert_eq!(root.read("config/c.toml").as_deref(), Some(remote_text));
}

/// A text conflict answered "keep local" block by block still has its new
/// base cached, so the local-change list can show the line diff instead of
/// `BaseMissing`.
#[tokio::test]
async fn keeping_local_hunks_still_caches_the_new_base() {
  use crate::instance::modpack::core::baseline::BaselineFile;
  use crate::instance::modpack::sync::diff::ConflictChoice;
  use crate::instance::modpack::sync::plan::{
    count_local_changes, local_changes, prepare_with_contents, resolve,
  };
  use crate::instance::modpack::sync::resolution::selected_hunk_contents;

  let root = setup();
  root.write("config/c.toml", "x = 2\ny = 1\n");
  let base_text = "x = 1\ny = 1\n";
  let remote_text = "x = 3\ny = 1\n";
  let key = sha1_of(base_text.as_bytes());
  let installed = ModpackBaseline::build(
    &origin("1"),
    loader("0.15.0"),
    vec![BaselineFile::managed("config/c.toml", key.clone(), false)],
  );
  base_store::store(&root.0, &installed.files[0], base_text.as_bytes()).unwrap();

  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let remote_files = vec![url_file("config/c.toml", remote_text, &mut env)];
  let mut update = request(&root, remote_files, Vec::new(), "0.15.0");
  let contents = BTreeMap::from([("config/c.toml".to_string(), remote_text.as_bytes().to_vec())]);
  let prepared = prepare_with_contents(&root.0, &installed, &update.remote, &contents)
    .await
    .unwrap();
  assert_eq!(prepared.diff.conflicts.len(), 1);
  assert!(!prepared.diff.conflicts[0].hunks.is_empty());

  // Keep every local block, as the dialog sends for per-hunk choices.
  let mut choices = BTreeMap::new();
  for index in 0..prepared.diff.conflicts[0].hunks.len() {
    choices.insert(format!("config/c.toml#{index}"), ConflictChoice::KeepLocal);
  }
  update.merged_contents = selected_hunk_contents(&prepared, &mut choices).unwrap();
  update.operations = resolve(&prepared, &choices);
  update.next_baseline = prepared.next_baseline.clone();
  update.base_texts = contents.clone();

  apply(&env, update).await.unwrap();

  let baseline = ModpackBaseline::load(&root.0).await.unwrap();
  // The kept file and the two mods from setup() that the release lacks.
  assert_eq!(count_local_changes(&root.0, &baseline).await.unwrap(), 3);
  let changes = local_changes(&root.0, &baseline, true).await.unwrap();
  assert_eq!(changes.len(), 1);
  assert_eq!(changes[0].path, "config/c.toml");
  assert!(changes[0].hunks.is_some());
  assert_eq!(changes[0].no_diff, None);
}

/// A conflict nobody answered takes the new version, whole or by block.
#[tokio::test]
async fn unanswered_conflicts_take_the_new_version() {
  use crate::instance::modpack::core::baseline::BaselineFile;
  use crate::instance::modpack::sync::plan::{prepare_with_contents, resolve};
  use crate::instance::modpack::sync::resolution::selected_hunk_contents;

  let root = setup();
  root.write("config/c.toml", "x = 2\ny = 1\n");
  let base_text = "x = 1\ny = 1\n";
  let remote_text = "x = 3\ny = 1\n";
  let installed = ModpackBaseline::build(
    &origin("1"),
    loader("0.15.0"),
    vec![BaselineFile::managed(
      "config/c.toml",
      sha1_of(base_text.as_bytes()),
      false,
    )],
  );
  base_store::store(&root.0, &installed.files[0], base_text.as_bytes()).unwrap();

  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let remote_files = vec![url_file("config/c.toml", remote_text, &mut env)];
  let mut update = request(&root, remote_files, Vec::new(), "0.15.0");
  let contents = BTreeMap::from([("config/c.toml".to_string(), remote_text.as_bytes().to_vec())]);
  let prepared = prepare_with_contents(&root.0, &installed, &update.remote, &contents)
    .await
    .unwrap();
  assert!(!prepared.diff.conflicts[0].hunks.is_empty());

  let mut choices = BTreeMap::new();
  update.merged_contents = selected_hunk_contents(&prepared, &mut choices).unwrap();
  update.operations = resolve(&prepared, &choices);
  update.next_baseline = prepared.next_baseline.clone();
  update.base_texts = contents;
  apply(&env, update).await.unwrap();

  assert_eq!(root.read("config/c.toml").as_deref(), Some(remote_text));
}

/// An automatically merged text file keeps its line diff in the
/// local-change list as well: the new base survives the update.
#[tokio::test]
async fn an_auto_merged_file_keeps_its_line_diff() {
  use crate::instance::modpack::core::baseline::BaselineFile;
  use crate::instance::modpack::sync::plan::{
    count_local_changes, local_changes, prepare_with_contents,
  };

  let root = setup();
  // Local edits line 1, the new version edits line 3: they merge cleanly.
  root.write("config/c.toml", "x = 2\ny = 1\nz = 1\n");
  let base_text = "x = 1\ny = 1\nz = 1\n";
  let remote_text = "x = 1\ny = 1\nz = 3\n";
  let key = sha1_of(base_text.as_bytes());
  let installed = ModpackBaseline::build(
    &origin("1"),
    loader("0.15.0"),
    vec![BaselineFile::managed("config/c.toml", key.clone(), false)],
  );
  base_store::store(&root.0, &installed.files[0], base_text.as_bytes()).unwrap();

  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let remote_files = vec![url_file("config/c.toml", remote_text, &mut env)];
  let mut update = request(&root, remote_files, Vec::new(), "0.15.0");
  let contents = BTreeMap::from([("config/c.toml".to_string(), remote_text.as_bytes().to_vec())]);
  let prepared = prepare_with_contents(&root.0, &installed, &update.remote, &contents)
    .await
    .unwrap();
  assert!(prepared.diff.conflicts.is_empty());
  assert_eq!(prepared.diff.auto_merged.len(), 1);

  update.merged_contents = prepared.merged_contents.clone();
  update.operations = crate::instance::modpack::sync::plan::resolve(&prepared, &BTreeMap::new());
  update.next_baseline = prepared.next_baseline.clone();
  // The command fetched these bytes while the file was still a text
  // conflict, before `finish` merged it, and passes them on for the base
  // cache.
  update.base_texts = contents.clone();

  apply(&env, update).await.unwrap();

  assert_eq!(
    root.read("config/c.toml").as_deref(),
    Some("x = 2\ny = 1\nz = 3\n")
  );
  let baseline = ModpackBaseline::load(&root.0).await.unwrap();
  // The kept file and the two mods from setup() that the release lacks.
  assert_eq!(count_local_changes(&root.0, &baseline).await.unwrap(), 3);
  let changes = local_changes(&root.0, &baseline, true).await.unwrap();
  assert_eq!(changes.len(), 1);
  assert_eq!(changes[0].path, "config/c.toml");
  let hunks = changes[0].hunks.as_ref().expect("line diff expected");
  assert!(hunks
    .iter()
    .any(|hunk| hunk.lines.iter().any(|line| line.text == "x = 2")));
  assert_eq!(changes[0].no_diff, None);
}

#[tokio::test]
async fn a_restored_file_is_backed_up_and_rolls_back_with_its_ignore_record() {
  use crate::instance::modpack::core::baseline::BaselineFile;
  use crate::instance::modpack::sync::ignores;
  use crate::instance::modpack::sync::plan::{prepare_with_contents, resolve};

  let root = setup();
  root.write("config/c.toml", "x = 2\n");
  let base_text = "x = 1\n";
  let installed = ModpackBaseline::build(
    &origin("1"),
    loader("0.15.0"),
    vec![BaselineFile::managed(
      "config/c.toml",
      sha1_of(base_text.as_bytes()),
      false,
    )],
  );
  base_store::store(&root.0, &installed.files[0], base_text.as_bytes()).unwrap();
  ignores::add(
    &root.0,
    &installed,
    "config/c.toml",
    &installed.files[0].sha1,
    None,
  )
  .unwrap();

  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let remote_files = vec![url_file("config/c.toml", base_text, &mut env)];
  let mut update = request(&root, remote_files, Vec::new(), "0.15.0");
  let prepared = prepare_with_contents(&root.0, &installed, &update.remote, &BTreeMap::new())
    .await
    .unwrap();
  assert_eq!(prepared.diff.changes.len(), 1);
  assert!(prepared.diff.changes[0].restored);
  update.operations = resolve(&prepared, &BTreeMap::new());
  update.merged_contents = prepared.merged_contents.clone();
  update.next_baseline = prepared.next_baseline.clone();
  update.ignores = ignores::plan_update(&root.0, &prepared, &update.remote);
  update.plan_hash = prepared.plan_hash.clone();

  apply(&env, update).await.unwrap();

  assert_eq!(root.read("config/c.toml").as_deref(), Some(base_text));
  assert_eq!(
    root
      .0
      .join(UPDATE_DIR)
      .join("last-backup/files/config/c.toml")
      .is_file(),
    true
  );
  assert_eq!(
    fs::read_to_string(
      root
        .0
        .join(UPDATE_DIR)
        .join("last-backup/files/config/c.toml")
    )
    .unwrap(),
    "x = 2\n"
  );
  assert!(ignores::read(&root.0).files.is_empty());

  assert!(roll_back_last(&root.0).unwrap());
  assert_eq!(root.read("config/c.toml").as_deref(), Some("x = 2\n"));
  let restored = ignores::read(&root.0);
  assert!(restored.files["config/c.toml"].whole);
}

#[test]
fn a_failed_file_operation_names_the_file_relative_to_the_instance() {
  let root = setup();
  let from = root.0.join("mods").join("missing.jar");
  let to = root
    .0
    .join(".ustbl-update")
    .join("backup")
    .join("missing.jar");
  let error = move_file(&root.0, &from, &to).unwrap_err();
  let parsed = crate::file_error::parse(&error.to_string()).unwrap();
  assert_eq!(parsed.kind, crate::file_error::FileErrorKind::Missing);
  assert_eq!(
    parsed.file,
    Path::new("mods").join("missing.jar").display().to_string()
  );

  fs::create_dir_all(staging_meta_path(&root.0)).unwrap();
  let error = read_staging_meta(&root.0).unwrap_err();
  let parsed = crate::file_error::parse(&error.to_string()).unwrap();
  assert!(parsed.file.starts_with(".ustbl-update"));
}

#[tokio::test]
async fn a_managed_file_edited_while_the_update_waits_is_not_overwritten() {
  let root = setup();
  let hold = Arc::new(tokio::sync::Notify::new());
  let mut env = FakeEnv {
    root: root.0.clone(),
    hold_commit: Some(hold.clone()),
    ..Default::default()
  };
  let updated = url_file("mods/old.jar", "old-v2", &mut env);
  let mut run = Box::pin(apply(
    &env,
    request(
      &root,
      vec![updated.clone()],
      vec![write_op(&updated)],
      "0.15.0",
    ),
  ));
  until_waiting_to_commit(&mut run, &env).await;
  root.write("mods/old.jar", "local-edit");
  hold.notify_one();

  let result = run.await;

  let stale: crate::error::USTBLError = InstanceError::ModpackUpdateStale.into();
  assert!(matches!(&result, Err(error) if error.0 == stale.0));
  assert_eq!(root.read("mods/old.jar").as_deref(), Some("local-edit"));
  assert!(env.committed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_committed_journal_write_does_not_roll_back_the_result() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    break_journal_after_commit: true,
    ..Default::default()
  };
  let updated = url_file("mods/old.jar", "old-v2", &mut env);
  let operations = vec![write_op(&updated), remove_op("mods/gone.jar")];

  apply(&env, request(&root, vec![updated], operations, "0.16.0"))
    .await
    .unwrap();

  assert_eq!(root.read("mods/old.jar").as_deref(), Some("old-v2"));
  assert_eq!(root.read("mods/gone.jar"), None);
  let journal = fs::read(last_backup_dir(&root.0).join(LAST_JOURNAL_NAME)).unwrap();
  let journal: Journal = serde_json::from_slice(&journal).unwrap();
  assert_eq!(journal.state, JournalState::Committing);
}

#[test]
fn recovery_treats_a_committing_journal_with_the_target_origin_as_committed() {
  let root = setup();
  root.write("mods/old.jar", "new");
  let mut current = Instance {
    version_path: root.0.clone(),
    ..Default::default()
  };
  current.origin = Some(origin("2"));
  fs::write(
    root.0.join(INSTANCE_CONFIG_FILE),
    serde_json::to_vec(&current).unwrap(),
  )
  .unwrap();
  fs::create_dir_all(update_dir(&root.0)).unwrap();
  write_journal(
    &root.0,
    &Journal {
      schema: JOURNAL_SCHEMA,
      state: JournalState::Committing,
      from_version: "1".into(),
      to_version: "2".into(),
      ops: Vec::new(),
      meta_present: Vec::new(),
      meta_absent: Vec::new(),
    },
  )
  .unwrap();

  assert_eq!(recover(&root.0).unwrap(), Recovery::CleanedUp);
  assert_eq!(root.read("mods/old.jar").as_deref(), Some("new"));
}

#[tokio::test]
async fn a_failed_commit_keeps_the_base_copy_the_restored_baseline_needs() {
  let root = setup();
  let old_text = b"a=1\n";
  root.write("config/a.properties", "a=1\n");
  let old_file = BaselineFile::managed("config/a.properties", sha1_of(old_text), false);
  ModpackBaseline::build(&origin("1"), loader("0.15.0"), vec![old_file.clone()])
    .save(&root.0)
    .await
    .unwrap();
  base_store::store(&root.0, &old_file, old_text).unwrap();
  let mut env = FakeEnv {
    root: root.0.clone(),
    fail_commit: true,
    ..Default::default()
  };
  let updated = url_file("config/a.properties", "a=2\n", &mut env);

  assert!(apply(
    &env,
    request(
      &root,
      vec![updated.clone()],
      vec![write_op(&updated)],
      "0.15.0"
    ),
  )
  .await
  .is_err());

  let restored = ModpackBaseline::load(&root.0).await.unwrap();
  assert_eq!(restored.origin.version_id, "1");
  assert_eq!(root.read("config/a.properties").as_deref(), Some("a=1\n"));
  assert_eq!(
    base_store::load(&root.0, &old_file.sha1)
      .unwrap()
      .as_deref(),
    Some(old_text.as_slice())
  );
}

#[test]
fn a_failed_cleanup_is_a_successful_committed_recovery_and_does_not_block_unlink() {
  let root = setup();
  fs::create_dir_all(update_dir(&root.0)).unwrap();
  write_journal(
    &root.0,
    &Journal {
      schema: JOURNAL_SCHEMA,
      state: JournalState::Committed,
      from_version: "1".into(),
      to_version: "2".into(),
      ops: Vec::new(),
      meta_present: Vec::new(),
      meta_absent: Vec::new(),
    },
  )
  .unwrap();
  root.write(".ustbl-update/remote", "not a directory");

  assert_eq!(recover(&root.0).unwrap(), Recovery::CleanedUp);
  assert!(!journal_path(&root.0).exists());
  assert!(root.0.join(UPDATE_DIR).join("remote").exists());
  assert_eq!(recover(&root.0).unwrap(), Recovery::Nothing);
  assert!(ensure_unlink_safe(&root.0).is_ok());
}

#[tokio::test]
async fn a_backup_for_another_target_version_is_not_offered_for_rollback() {
  let root = setup();
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let updated = url_file("mods/old.jar", "old-v2", &mut env);
  apply(
    &env,
    request(
      &root,
      vec![updated.clone()],
      vec![write_op(&updated)],
      "0.15.0",
    ),
  )
  .await
  .unwrap();
  let config = root.0.join(INSTANCE_CONFIG_FILE);
  let mut current: Instance = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
  current.origin = Some(origin("3"));
  fs::write(&config, serde_json::to_vec(&current).unwrap()).unwrap();

  assert!(!can_roll_back_last(&root.0));
  assert!(!roll_back_last(&root.0).unwrap());
  assert_eq!(root.read("mods/old.jar").as_deref(), Some("old-v2"));
}

#[tokio::test]
async fn a_failed_previous_backup_rotation_still_commits_the_update() {
  let root = setup();
  // A file at `trash` makes retiring the old backup fail without depending on
  // an OS-specific open-handle lock.
  root.write(".ustbl-update/trash", "blocked");
  root.write(".ustbl-update/last-backup/journal.json", "old journal");
  let mut env = FakeEnv {
    root: root.0.clone(),
    ..Default::default()
  };
  let updated = url_file("mods/old.jar", "old-v2", &mut env);

  apply(
    &env,
    request(
      &root,
      vec![updated.clone()],
      vec![write_op(&updated)],
      "0.15.0",
    ),
  )
  .await
  .unwrap();

  assert_eq!(root.read("mods/old.jar").as_deref(), Some("old-v2"));
  assert!(!journal_path(&root.0).exists());
  assert!(!can_roll_back_last(&root.0));
}
