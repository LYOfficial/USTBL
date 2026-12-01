use super::*;
use crate::instance::helpers::modpack::baseline::{BaselineFile, BaselineLoader};
use crate::instance::models::misc::{InstanceOrigin, ModLoaderType, OriginPlatform};
use crate::instance::modpack_publish::commands::PreviousFile;
use crate::instance::modpack_update::change_core::scan_targets;
use crate::instance::modpack_update::diff::FileKey;
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

fn sha1_of(content: &str) -> String {
  hex::encode(Sha1::digest(content.as_bytes()))
}

fn root(files: &[(&str, &str)]) -> PathBuf {
  let root = std::env::temp_dir().join(format!("ustbl-publish-changes-{}", uuid::Uuid::new_v4()));
  for (path, content) in files {
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, content).unwrap();
  }
  root
}

fn disk(path: &str, disabled: bool) -> DiskFile {
  DiskFile {
    path: path.into(),
    disabled,
    conflict: false,
  }
}

fn listed(path: &str, content: &str, disabled: bool, once: bool) -> PreviousFile {
  PreviousFile {
    path: path.into(),
    sha1: sha1_of(content),
    size: content.len() as u64,
    disabled,
    once,
  }
}

fn release(files: Vec<PreviousFile>) -> PreviousRelease {
  PreviousRelease {
    files,
    rules: Vec::new(),
    rules_manifest: true,
    version_id: None,
    project_id: None,
  }
}

fn candidate(path: &str, sha1: &str, size: u64) -> PublishBaseCandidate {
  PublishBaseCandidate {
    path: path.into(),
    sha1: sha1.into(),
    size,
  }
}

#[test]
fn publish_base_selection_skips_invalid_and_unsupported_local_inputs() {
  let sha1 = "a".repeat(40);
  let remote = [candidate("config/a.cfg", &sha1, 3)];
  assert_eq!(
    select_publish_base(false, "../a.cfg", &sha1, Some(3), &remote),
    None
  );
  assert_eq!(
    select_publish_base(false, "mods/a.jar", &sha1, Some(3), &remote),
    None
  );
  assert_eq!(
    select_publish_base(
      false,
      "config/a.cfg",
      &sha1,
      Some(MAX_TEXT_SIZE as u64 + 1),
      &remote
    ),
    None
  );
}

#[test]
fn publish_base_selection_skips_cached_and_oversized_remote_files() {
  let sha1 = "a".repeat(40);
  let remote = [candidate("config/a.cfg", &sha1, 3)];
  assert_eq!(
    select_publish_base(true, "config/a.cfg", &sha1, Some(3), &remote),
    None
  );
  let oversized = [candidate("config/a.cfg", &sha1, MAX_TEXT_SIZE as u64 + 1)];
  assert_eq!(
    select_publish_base(false, "config/a.cfg", &sha1, Some(3), &oversized),
    None
  );
}

#[test]
fn publish_base_selection_requires_case_insensitive_path_and_matching_sha1() {
  let sha1 = "a".repeat(40);
  let remote = [candidate("Config/A.CFG", &sha1, 3)];
  assert_eq!(
    select_publish_base(false, "config/a.cfg", &sha1, Some(3), &remote),
    Some(0)
  );
  assert_eq!(
    select_publish_base(false, "config/a.cfg", &"b".repeat(40), Some(3), &remote),
    None
  );
}

fn run(
  root: &Path,
  files: &[DiskFile],
  previous: Option<&PreviousRelease>,
  ignored: &HashSet<String>,
) -> Vec<PublishChange> {
  let cache = Mutex::new(LocalScanCache::default());
  classify(root, &cache, files, previous, ignored).unwrap()
}

fn kinds(changes: &[PublishChange]) -> Vec<(String, ChangeClass)> {
  changes
    .iter()
    .map(|change| (change.path.clone(), change.kind))
    .collect()
}

#[test]
fn a_file_with_other_content_is_modified_whether_or_not_the_size_differs() {
  let root = root(&[
    ("config/longer.cfg", "version=2222"),
    ("config/same-size.cfg", "version=2"),
  ]);
  let previous = release(vec![
    listed("config/longer.cfg", "v=1", false, false),
    listed("config/same-size.cfg", "version=1", false, false),
  ]);
  let files = [
    disk("config/longer.cfg", false),
    disk("config/same-size.cfg", false),
  ];
  let changes = run(&root, &files, Some(&previous), &HashSet::new());
  assert_eq!(
    kinds(&changes),
    vec![
      ("config/longer.cfg".to_string(), ChangeClass::Modified),
      ("config/same-size.cfg".to_string(), ChangeClass::Modified),
    ]
  );
  assert_eq!(changes[0].previous_size, Some(3));
  assert_eq!(changes[0].local_size, Some(12));
  assert_eq!(changes[0].previous_sha1, Some(sha1_of("v=1")));
  let _ = fs::remove_dir_all(root);
}

#[test]
fn a_file_the_release_lacks_is_added_and_only_added_files_are_not_scanned() {
  let root = root(&[("mods/new.jar", "new"), ("mods/old.jar", "old")]);
  let previous = release(vec![listed("mods/old.jar", "old", false, false)]);
  let files = [disk("mods/new.jar", false), disk("mods/old.jar", false)];
  let targets = scan_targets(&files, &previous.files);
  assert_eq!(targets.keys().collect::<Vec<_>>(), vec!["mods/old.jar"]);
  let changes = run(&root, &files, Some(&previous), &HashSet::new());
  assert_eq!(
    kinds(&changes),
    vec![("mods/new.jar".to_string(), ChangeClass::Added)]
  );
  assert_eq!(changes[0].previous_sha1, None);
  assert_eq!(changes[0].local_size, Some(3));
  let _ = fs::remove_dir_all(root);
}

#[test]
fn same_content_with_another_enabled_state_is_toggled() {
  let root = root(&[("mods/off.jar.disabled", "jar"), ("mods/on.jar", "jar")]);
  let previous = release(vec![
    listed("mods/off.jar", "jar", false, false),
    listed("mods/on.jar", "jar", true, false),
  ]);
  let files = [disk("mods/off.jar", true), disk("mods/on.jar", false)];
  let changes = run(&root, &files, Some(&previous), &HashSet::new());
  assert_eq!(
    kinds(&changes),
    vec![
      ("mods/off.jar".to_string(), ChangeClass::Toggled),
      ("mods/on.jar".to_string(), ChangeClass::Toggled),
    ]
  );
  assert_eq!(changes[0].local_size, Some(3));
  let _ = fs::remove_dir_all(root);
}

#[test]
fn a_changed_first_install_file_is_its_own_kind() {
  let root = root(&[
    ("config/changed.cfg", "b=2"),
    ("config/same.cfg", "a=1"),
    ("config/other-size.cfg", "a=1111"),
  ]);
  let previous = release(vec![
    listed("config/changed.cfg", "b=1", false, true),
    listed("config/same.cfg", "a=1", false, true),
    listed("config/other-size.cfg", "a=1", false, true),
  ]);
  let files = [
    disk("config/changed.cfg", false),
    disk("config/same.cfg", false),
    disk("config/other-size.cfg", false),
  ];
  let changes = run(&root, &files, Some(&previous), &HashSet::new());
  assert_eq!(
    kinds(&changes),
    vec![
      ("config/changed.cfg".to_string(), ChangeClass::OnceChanged),
      (
        "config/other-size.cfg".to_string(),
        ChangeClass::OnceChanged
      ),
    ]
  );
  let _ = fs::remove_dir_all(root);
}

#[test]
fn files_equal_to_the_release_are_not_listed() {
  let root = root(&[("config/a.cfg", "a=1"), ("mods/b.jar.disabled", "b")]);
  let previous = release(vec![
    listed("config/a.cfg", "a=1", false, false),
    listed("mods/b.jar", "b", true, false),
  ]);
  let files = [disk("config/a.cfg", false), disk("mods/b.jar", true)];
  assert!(run(&root, &files, Some(&previous), &HashSet::new()).is_empty());
  let _ = fs::remove_dir_all(root);
}

#[test]
fn a_new_project_or_a_line_without_a_version_has_only_additions() {
  let root = root(&[("config/a.cfg", "a=1"), ("mods/b.jar", "b")]);
  let files = [disk("config/a.cfg", false), disk("mods/b.jar", false)];
  let empty = release(Vec::new());
  for previous in [None, Some(&empty)] {
    let changes = run(&root, &files, previous, &HashSet::new());
    assert_eq!(
      kinds(&changes),
      vec![
        ("config/a.cfg".to_string(), ChangeClass::Added),
        ("mods/b.jar".to_string(), ChangeClass::Added),
      ]
    );
  }
  let _ = fs::remove_dir_all(root);
}

#[test]
fn paths_match_the_release_without_regard_to_case() {
  let root = root(&[("Config/A.cfg", "a=2")]);
  let previous = release(vec![listed("config/a.cfg", "a=1", false, false)]);
  let files = [disk("Config/A.cfg", false)];
  let changes = run(&root, &files, Some(&previous), &HashSet::new());
  assert_eq!(
    kinds(&changes),
    vec![("Config/A.cfg".to_string(), ChangeClass::Modified)]
  );
  let _ = fs::remove_dir_all(root);
}

#[test]
fn the_players_ignore_is_a_mark_on_the_entry() {
  let root = root(&[("config/a.cfg", "a=2"), ("config/b.cfg", "b=2")]);
  let previous = release(vec![listed("config/a.cfg", "a=1", false, false)]);
  let files = [disk("config/a.cfg", false), disk("config/b.cfg", false)];
  let ignored = HashSet::from(["config/a.cfg".to_string(), "config/b.cfg".to_string()]);
  let changes = run(&root, &files, Some(&previous), &ignored);
  assert!(changes.iter().all(|change| change.local_ignored));
  let plain = run(&root, &files, Some(&previous), &HashSet::new());
  assert!(plain.iter().all(|change| !change.local_ignored));
  let _ = fs::remove_dir_all(root);
}

fn baseline_with(path: &str, sha1: &str) -> ModpackBaseline {
  let origin = InstanceOrigin {
    platform: OriginPlatform::Campus,
    project_id: "p".into(),
    version_id: "1".into(),
    game_version: "1.21.1".into(),
    loader_type: ModLoaderType::Fabric,
    follow: true,
    pack_format: None,
  };
  let loader = BaselineLoader {
    loader_type: ModLoaderType::Fabric,
    version: "1".into(),
  };
  ModpackBaseline::build(
    &origin,
    loader,
    vec![BaselineFile::managed(
      path,
      FileKey {
        sha1: sha1.into(),
        size: 1,
      },
      false,
    )],
  )
}

#[test]
fn the_ignore_list_covers_managed_and_added_files_and_needs_a_baseline() {
  let root = root(&[]);
  let baseline = baseline_with("config/Managed.cfg", "aa");
  let stored = ignores::Ignores {
    files: BTreeMap::from([(
      "config/Managed.cfg".to_string(),
      ignores::IgnoreEntry {
        base_sha1: "aa".into(),
        whole: true,
        regions: Vec::new(),
      },
    )]),
    added: BTreeSet::from(["mods/added.jar.disabled".to_string()]),
    ..Default::default()
  };
  ignores::write(&root, &stored).unwrap();
  assert_eq!(
    locally_ignored(&root, Some(&baseline)),
    HashSet::from([
      "config/managed.cfg".to_string(),
      "mods/added.jar".to_string()
    ])
  );
  assert!(locally_ignored(&root, None).is_empty());
  let _ = fs::remove_dir_all(root);
}

fn keep_base(root: &Path, path: &str, content: &str) -> String {
  let file = BaselineFile::managed(
    path,
    FileKey {
      sha1: sha1_of(content),
      size: content.len() as u64,
    },
    false,
  );
  base_store::store(root, &file, content.as_bytes()).unwrap();
  file.sha1
}

#[test]
fn the_diff_runs_from_the_kept_previous_text_to_the_disk_text() {
  let root = root(&[("config/a.cfg", "a=1\r\nb=3\r\n")]);
  let sha1 = keep_base(&root, "config/a.cfg", "a=1\nb=2\n");
  let hunks = file_diff(&root, "config/a.cfg", &sha1)
    .unwrap()
    .hunks
    .unwrap();
  assert_eq!(hunks.len(), 1);
  let texts: Vec<_> = hunks[0]
    .lines
    .iter()
    .map(|line| line.text.as_str())
    .collect();
  assert_eq!(texts, vec!["a=1", "b=2", "b=3"]);
  let _ = fs::remove_dir_all(root);
}

#[test]
fn text_that_differs_only_in_normalized_noise_has_no_hunks() {
  let root = root(&[("config/a.cfg", "a=1\r\n")]);
  let sha1 = keep_base(&root, "config/a.cfg", "a=1\n");
  let hunks = file_diff(&root, "config/a.cfg", &sha1)
    .unwrap()
    .hunks
    .unwrap();
  assert!(hunks.is_empty());
  let _ = fs::remove_dir_all(root);
}

#[test]
fn the_diff_reads_the_disabled_variant_of_a_switched_off_file() {
  let root = root(&[("mods/a.properties.disabled", "k=2\n")]);
  let sha1 = keep_base(&root, "mods/a.properties", "k=1\n");
  let hunks = file_diff(&root, "mods/a.properties", &sha1)
    .unwrap()
    .hunks
    .unwrap();
  assert_eq!(hunks.len(), 1);
  let _ = fs::remove_dir_all(root);
}

fn why(root: &Path, path: &str, sha1: &str) -> Option<PublishDiffUnavailable> {
  let diff = file_diff(root, path, sha1).unwrap();
  assert!(diff.hunks.is_none(), "{path}");
  diff.unavailable
}

#[test]
fn the_diff_says_when_the_previous_text_is_not_kept() {
  let root = root(&[("config/a.cfg", "a=2\n")]);
  assert_eq!(
    why(&root, "config/a.cfg", &sha1_of("a=1\n")),
    Some(PublishDiffUnavailable::BaseMissing)
  );
  let _ = fs::remove_dir_all(root);
}

#[test]
fn the_diff_names_the_reason_a_file_is_not_text_or_missing() {
  let root = root(&[
    ("mods/a.jar", "jar"),
    ("config/b.cfg", "x"),
    ("config/zero.cfg", "a\0b"),
  ]);
  fs::write(root.join("config/latin.cfg"), b"a=\xE4").unwrap();
  let sha1 = keep_base(&root, "config/b.cfg", "x");
  assert_eq!(
    why(&root, "mods/a.jar", &sha1),
    Some(PublishDiffUnavailable::NotTextType)
  );
  assert_eq!(
    why(&root, "config/zero.cfg", &sha1),
    Some(PublishDiffUnavailable::Binary)
  );
  assert_eq!(
    why(&root, "config/latin.cfg", &sha1),
    Some(PublishDiffUnavailable::NotUtf8)
  );
  assert_eq!(
    why(&root, "config/gone.cfg", &sha1),
    Some(PublishDiffUnavailable::LocalMissing)
  );
  let _ = fs::remove_dir_all(root);
}

#[test]
fn the_diff_names_a_text_file_over_the_size_limit() {
  let big = "a".repeat(MAX_TEXT_SIZE + 1);
  let root = root(&[("config/big.cfg", &big)]);
  let sha1 = keep_base(&root, "config/big.cfg", "a");
  assert_eq!(
    why(&root, "config/big.cfg", &sha1),
    Some(PublishDiffUnavailable::TooLarge)
  );
  let _ = fs::remove_dir_all(root);
}
#[test]
fn the_diff_refuses_paths_outside_the_instance_and_names_that_are_not_a_sha1() {
  let root = root(&[("config/a.cfg", "a")]);
  let sha1 = keep_base(&root, "config/a.cfg", "a");
  for path in [
    "../outside.cfg",
    "config/../../outside.cfg",
    "/etc/passwd",
    "C:/Windows/win.ini",
    "config\\a.cfg",
    "",
  ] {
    assert!(file_diff(&root, path, &sha1).is_err(), "{path}");
  }
  for name in ["", "../base/x", "zz", &sha1[..39], &format!("{sha1}0")] {
    assert!(file_diff(&root, "config/a.cfg", name).is_err(), "{name}");
  }
  let _ = fs::remove_dir_all(root);
}

/// `cargo test --lib publish::changes::tests::timing -- --ignored --nocapture`
/// with USTBL_BENCH_FILES set: a synthetic instance, cold then warm.
#[test]
#[ignore]
fn timing() {
  let count: usize = std::env::var("USTBL_BENCH_FILES")
    .ok()
    .and_then(|value| value.parse().ok())
    .unwrap_or(5000);
  let root = std::env::temp_dir().join(format!("ustbl-bench-{}", uuid::Uuid::new_v4()));
  let mut files = Vec::new();
  let mut listed_files = Vec::new();
  for index in 0..count {
    let path = format!("mods/dir{}/file{index}.jar", index % 50);
    let content = format!("{index:>8}").repeat(8192);
    let target = root.join(&path);
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::write(&target, &content).unwrap();
    if index % 10 != 0 {
      listed_files.push(PreviousFile {
        path: path.clone(),
        sha1: sha1_of(if index % 7 == 0 { "other" } else { &content }),
        size: content.len() as u64,
        disabled: false,
        once: false,
      });
    }
    files.push(disk(&path, false));
  }
  let previous = release(listed_files);
  let cache = Mutex::new(LocalScanCache::default());
  for round in ["cold", "warm"] {
    let started = std::time::Instant::now();
    let changes = classify(&root, &cache, &files, Some(&previous), &HashSet::new()).unwrap();
    println!(
      "{round}: {} files, {} changes, {:?}",
      count,
      changes.len(),
      started.elapsed()
    );
  }
  let _ = fs::remove_dir_all(root);
}
