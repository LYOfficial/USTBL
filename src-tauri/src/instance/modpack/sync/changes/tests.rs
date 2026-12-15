use super::*;
use crate::instance::models::misc::{InstanceOrigin, ModLoaderType, OriginPlatform};
use crate::instance::modpack::core::base_store;
use crate::instance::modpack::core::baseline::{BaselineFile, BaselineLoader};
use crate::instance::modpack::export;
use crate::instance::modpack::sync::release::{self, ReleaseFile};
use crate::instance::modpack::sync::remote::{RemoteRule, RuleKind, RuleState};
use sha1::{Digest, Sha1};
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

const TEN: &str = "a=1\nb=2\nc=3\nd=4\ne=5\nf=6\ng=7\nh=8\ni=9\nj=10\n";

fn key(content: &str) -> FileKey {
  FileKey {
    sha1: hex::encode(Sha1::digest(content.as_bytes())),
    size: content.len() as u64,
  }
}

fn origin() -> InstanceOrigin {
  InstanceOrigin {
    platform: OriginPlatform::Campus,
    project_id: "p".into(),
    version_id: "7".into(),
    game_version: "1.21.1".into(),
    loader_type: ModLoaderType::Fabric,
    follow: true,
    pack_format: None,
  }
}

fn instance(files: &[(&str, &str)]) -> PathBuf {
  let root = std::env::temp_dir().join(format!("ustbl-change-detail-{}", uuid::Uuid::new_v4()));
  fs::create_dir_all(&root).unwrap();
  for (path, content) in files {
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, content).unwrap();
  }
  root
}

fn baseline_with(files: Vec<BaselineFile>) -> ModpackBaseline {
  ModpackBaseline::build(
    &origin(),
    BaselineLoader {
      loader_type: ModLoaderType::Fabric,
      version: "0.16".into(),
    },
    files,
  )
}

fn baseline_of(managed: &[(&str, &str)]) -> ModpackBaseline {
  baseline_with(
    managed
      .iter()
      .map(|(path, content)| BaselineFile::managed(path, key(content), false))
      .collect(),
  )
}

fn release_file(path: &str, content: &str, disabled: bool, once: bool) -> ReleaseFile {
  let key = key(content);
  ReleaseFile {
    path: path.into(),
    sha1: key.sha1,
    size: key.size,
    disabled,
    once,
  }
}

fn release_of(files: Vec<ReleaseFile>, rules: Vec<RemoteRule>) -> Release {
  Release {
    schema: release::RELEASE_SCHEMA,
    version_id: "7".into(),
    label: "v7".into(),
    files,
    rules,
    rules_manifest: true,
  }
}

fn name_of(root: &Path) -> String {
  root.file_name().unwrap().to_string_lossy().into_owned()
}

async fn detail(
  root: &Path,
  baseline: &ModpackBaseline,
  release: &Release,
) -> Vec<ChangeDetailEntry> {
  let listed = export::list_files_at(root, &name_of(root)).unwrap();
  classify(root, baseline, release, &listed).await.unwrap()
}

fn find<'a>(entries: &'a [ChangeDetailEntry], path: &str) -> Option<&'a ChangeDetailEntry> {
  entries.iter().find(|entry| entry.path == path)
}

fn ignore_range(root: &Path, baseline: &ModpackBaseline, start: usize, end: usize) {
  let file = &baseline.files[0];
  ignores::add(
    root,
    baseline,
    &file.path,
    &file.sha1,
    Some(ignores::Region { start, end }),
  )
  .unwrap();
}

#[tokio::test]
async fn classifies_every_release_and_added_file_kind() {
  let root = instance(&[
    ("config/edited.toml", "local"),
    ("config/once.toml", "changed"),
    ("mods/toggle.jar.disabled", "toggle"),
    ("mods/new.jar", "new"),
    ("config/new.toml", "new-config"),
    ("saves/world.dat", "save"),
    ("config/cache/new.toml", "cache"),
  ]);
  let baseline = baseline_of(&[
    ("config/edited.toml", "base"),
    ("mods/toggle.jar", "toggle"),
    ("config/deleted.toml", "deleted"),
  ]);
  let release = release_of(
    vec![
      release_file("config/edited.toml", "base", false, false),
      release_file("config/once.toml", "original", false, true),
      release_file("mods/toggle.jar", "toggle", false, false),
      release_file("config/deleted.toml", "deleted", false, false),
    ],
    vec![RemoteRule {
      path: "config/cache".into(),
      kind: RuleKind::Dir,
      state: RuleState::Ignore,
    }],
  );

  let entries = detail(&root, &baseline, &release).await;
  assert_eq!(
    find(&entries, "config/edited.toml").unwrap().class,
    ChangeClass::Modified
  );
  let once = find(&entries, "config/once.toml").unwrap();
  assert_eq!(once.class, ChangeClass::OnceChanged);
  assert!(!once.counted);
  assert_eq!(
    find(&entries, "config/deleted.toml").unwrap().class,
    ChangeClass::Deleted
  );
  let toggled = find(&entries, "mods/toggle.jar").unwrap();
  assert_eq!(toggled.class, ChangeClass::Toggled);
  assert!(toggled.counted && toggled.toggled);
  let added = find(&entries, "mods/new.jar").unwrap();
  assert_eq!(added.class, ChangeClass::Added);
  assert!(added.counted);
  let config = find(&entries, "config/new.toml").unwrap();
  assert_eq!(config.class, ChangeClass::Added);
  assert!(!config.counted);
  assert_eq!(
    find(&entries, "saves/world.dat").unwrap().class,
    ChangeClass::AddedExcluded
  );
  assert_eq!(
    find(&entries, "config/cache/new.toml").unwrap().class,
    ChangeClass::AddedExcluded
  );
  assert!(find(&entries, "mods/toggle.jar.disabled").is_none());

  let edited = &baseline
    .files
    .iter()
    .find(|file| file.path == "config/edited.toml")
    .unwrap();
  ignores::add(&root, &baseline, "config/edited.toml", &edited.sha1, None).unwrap();
  let entries = detail(&root, &baseline, &release).await;
  assert!(find(&entries, "config/edited.toml").is_none());
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_toggle_is_judged_against_the_release_not_the_baseline() {
  // The baseline recorded the player's switched-off state; the release
  // says the file ships enabled.
  let root = instance(&[("mods/a.jar.disabled", "a"), ("mods/b.jar", "b")]);
  let baseline = baseline_with(vec![
    BaselineFile::managed("mods/a.jar", key("a"), true),
    BaselineFile::managed("mods/b.jar", key("b"), true),
  ]);
  let release = release_of(
    vec![
      release_file("mods/a.jar", "a", false, false),
      release_file("mods/b.jar", "b", true, false),
    ],
    vec![],
  );
  let entries = detail(&root, &baseline, &release).await;
  assert_eq!(
    find(&entries, "mods/a.jar").unwrap().class,
    ChangeClass::Toggled
  );
  assert_eq!(
    find(&entries, "mods/b.jar").unwrap().class,
    ChangeClass::Toggled
  );
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_toggle_only_the_release_sees_carries_the_baseline_and_can_be_ignored() {
  // The baseline recorded the player's switched-off state, so the old local
  // change list has nothing here; only the release says it ships enabled.
  let root = instance(&[("mods/a.jar.disabled", "a")]);
  let baseline = baseline_with(vec![BaselineFile::managed("mods/a.jar", key("a"), true)]);
  let release = release_of(vec![release_file("mods/a.jar", "a", false, false)], vec![]);
  release::write(&root, &release).await.unwrap();
  assert!(local_changes(&root, &baseline, false)
    .await
    .unwrap()
    .is_empty());

  let entries = detail(&root, &baseline, &release).await;
  let toggled = find(&entries, "mods/a.jar").unwrap();
  assert_eq!(toggled.class, ChangeClass::Toggled);
  assert!(toggled.disabled);
  let base = toggled.baseline.clone().unwrap();
  assert_eq!(base, key("a"));
  assert_eq!(count(&root, &baseline).await.unwrap(), 1);

  ignores::add(&root, &baseline, "mods/a.jar", &base.sha1, None).unwrap();
  assert!(find(&detail(&root, &baseline, &release).await, "mods/a.jar").is_none());
  assert_eq!(count(&root, &baseline).await.unwrap(), 0);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_file_that_only_differs_in_line_endings_is_neither_listed_nor_counted() {
  let root = instance(&[("config/a.toml", "a=1\r\nb=2\r\n")]);
  let baseline = baseline_of(&[("config/a.toml", "a=1\nb=2\n")]);
  base_store::store(&root, &baseline.files[0], b"a=1\nb=2\n").unwrap();
  let release = Release::from_baseline(&baseline, "7");
  assert!(detail(&root, &baseline, &release).await.is_empty());
  assert_eq!(count(&root, &baseline).await.unwrap(), 0);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn ignored_spots_hide_a_change_only_when_they_cover_all_of_it() {
  let local = TEN.replace("b=2", "b=20").replace("i=9", "i=90");
  let root = instance(&[("config/a.toml", &local)]);
  let baseline = baseline_of(&[("config/a.toml", TEN)]);
  base_store::store(&root, &baseline.files[0], TEN.as_bytes()).unwrap();
  let release = Release::from_baseline(&baseline, "7");
  assert_eq!(count(&root, &baseline).await.unwrap(), 1);

  ignore_range(&root, &baseline, 1, 2);
  let entries = detail(&root, &baseline, &release).await;
  let entry = find(&entries, "config/a.toml").unwrap();
  assert_eq!(entry.class, ChangeClass::Modified);
  let hunks = entry.hunks.as_ref().unwrap();
  assert_eq!(hunks.len(), 1);
  assert_eq!((hunks[0].edits[0].start, hunks[0].edits[0].end), (8, 9));
  assert_eq!(count(&root, &baseline).await.unwrap(), 1);

  ignore_range(&root, &baseline, 8, 9);
  assert!(detail(&root, &baseline, &release).await.is_empty());
  assert_eq!(count(&root, &baseline).await.unwrap(), 0);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn files_under_the_hard_blacklist_are_not_listed_or_counted() {
  let root = instance(&[("mods/.connector/lib.jar", "x"), ("mods/new.jar", "n")]);
  let baseline = baseline_of(&[]);
  let release = Release::from_baseline(&baseline, "7");
  let entries = detail(&root, &baseline, &release).await;
  assert_eq!(entries.len(), 1);
  assert_eq!(entries[0].path, "mods/new.jar");
  assert_eq!(count(&root, &baseline).await.unwrap(), 1);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_suggested_path_the_last_release_mentioned_is_added_not_excluded() {
  let root = instance(&[
    ("saves/old.dat", "old"),
    ("saves/new.dat", "new"),
    ("fonts/new.ttf", "font"),
  ]);
  let baseline = baseline_of(&[]);
  let release = release_of(
    vec![release_file("saves/old.dat", "old", false, false)],
    vec![],
  );
  let entries = detail(&root, &baseline, &release).await;
  assert_eq!(
    find(&entries, "saves/new.dat").unwrap().class,
    ChangeClass::Added
  );
  assert_eq!(
    find(&entries, "fonts/new.ttf").unwrap().class,
    ChangeClass::AddedExcluded
  );
  assert!(find(&entries, "saves/old.dat").is_none());
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_dormant_baseline_entry_that_reappears_is_added_and_can_be_ignored() {
  let root = instance(&[("mods/a.jar", "a"), ("mods/dormant.jar", "d")]);
  let baseline = baseline_with(vec![
    BaselineFile::managed("mods/a.jar", key("a"), false),
    BaselineFile::dormant("mods/dormant.jar", Some(key("d")), false),
  ]);
  let release = Release::from_baseline(&baseline, "7");
  let entries = detail(&root, &baseline, &release).await;
  let added = find(&entries, "mods/dormant.jar").unwrap();
  assert_eq!(added.class, ChangeClass::Added);
  assert!(added.counted);
  assert_eq!(count(&root, &baseline).await.unwrap(), 1);

  let listed = export::list_files_at(&root, &name_of(&root)).unwrap();
  ignore_added_file(&root, &baseline, &release, &listed, "mods/dormant.jar")
    .await
    .unwrap();
  assert!(find(
    &detail(&root, &baseline, &release).await,
    "mods/dormant.jar"
  )
  .is_none());
  assert_eq!(count(&root, &baseline).await.unwrap(), 0);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn without_a_release_record_added_mods_are_counted() {
  let root = instance(&[
    ("mods/a.jar", "a"),
    ("mods/extra.jar", "e"),
    ("config/x.toml", "x"),
  ]);
  let baseline = baseline_of(&[("mods/a.jar", "a")]);
  assert!(release::read(&root).is_none());
  assert_eq!(count(&root, &baseline).await.unwrap(), 1);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_release_record_of_another_version_is_treated_as_missing() {
  let root = instance(&[("mods/a.jar", "a")]);
  let baseline = baseline_of(&[("mods/a.jar", "a")]);
  let mut stale = release_of(
    vec![release_file("mods/ghost.jar", "g", false, false)],
    vec![],
  );
  stale.version_id = "6".into();
  release::write(&root, &stale).await.unwrap();
  assert_eq!(count(&root, &baseline).await.unwrap(), 0);
  stale.version_id = "7".into();
  release::write(&root, &stale).await.unwrap();
  // Now the ghost is a deleted file of the current release, and `a.jar` is new.
  assert_eq!(count(&root, &baseline).await.unwrap(), 2);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn the_count_and_the_list_agree_on_which_added_files_count() {
  let root = instance(&[
    ("mods/new.jar", "n"),
    ("mods/off.jar.disabled", "o"),
    ("mods/VoxelMods/v.json", "v"),
    ("mods/.connector/c.jar", "c"),
    ("resourcepacks/p.zip", "p"),
    ("shaderpacks/s.zip", "s"),
    ("config/x.toml", "x"),
    ("saves/w.dat", "w"),
  ]);
  let baseline = baseline_of(&[]);
  let release = Release::from_baseline(&baseline, "7");
  let counted_added = |entries: &[ChangeDetailEntry]| -> BTreeSet<String> {
    entries
      .iter()
      .filter(|entry| entry.counted && entry.class == ChangeClass::Added)
      .map(|entry| entry.path.clone())
      .collect()
  };
  let from_list = counted_added(&detail(&root, &baseline, &release).await);
  let listed = export::list_content_files(&root, &name_of(&root)).unwrap();
  let ignored = ignores::read_valid_for_release(&root, &baseline, &release);
  let from_count = counted_added(
    &compute_changes(
      &root,
      &baseline,
      &release,
      &ignored,
      &listed.all,
      &listed.suggested,
      false,
    )
    .await
    .unwrap(),
  );
  assert_eq!(from_list, from_count);
  assert_eq!(
    from_list,
    BTreeSet::from([
      "mods/new.jar".to_string(),
      "mods/off.jar".to_string(),
      "resourcepacks/p.zip".to_string(),
      "shaderpacks/s.zip".to_string(),
    ])
  );
  assert_eq!(count(&root, &baseline).await.unwrap(), 4);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn an_added_file_ignore_keeps_the_disk_spelling_and_needs_an_added_file() {
  let root = instance(&[("mods/Foo.jar", "f"), ("mods/a.jar", "a")]);
  let baseline = baseline_of(&[("mods/a.jar", "a")]);
  let release = Release::from_baseline(&baseline, "7");
  let listed = export::list_files_at(&root, &name_of(&root)).unwrap();

  for refused in ["mods/a.jar", "mods/missing.jar"] {
    assert_eq!(
      ignore_added_file(&root, &baseline, &release, &listed, refused).await,
      Err(IgnoreError::Mismatch)
    );
  }
  ignore_added_file(&root, &baseline, &release, &listed, "mods/foo.jar.disabled")
    .await
    .unwrap();
  assert_eq!(
    ignores::read(&root).added,
    BTreeSet::from(["mods/Foo.jar".to_string()])
  );
  assert_eq!(count(&root, &baseline).await.unwrap(), 0);
  // Ignoring it twice is stale: it is no longer an added file in the list.
  assert_eq!(
    ignore_added_file(&root, &baseline, &release, &listed, "mods/Foo.jar").await,
    Err(IgnoreError::Mismatch)
  );
  ignores::undo(&root, &baseline, "MODS/FOO.JAR", None).unwrap();
  assert_eq!(count(&root, &baseline).await.unwrap(), 1);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn added_entries_carry_the_nearest_ignore_or_delete_rule() {
  let root = instance(&[
    ("config/ignored/a.toml", "i"),
    ("config/deleted/a.toml", "d"),
    ("other/free.toml", "f"),
  ]);
  let baseline = baseline_of(&[]);
  let release = release_of(
    vec![],
    vec![
      RemoteRule {
        path: "config".into(),
        kind: RuleKind::Dir,
        state: RuleState::Ignore,
      },
      RemoteRule {
        path: "config/deleted".into(),
        kind: RuleKind::Dir,
        state: RuleState::Delete,
      },
      RemoteRule {
        path: "config/ignored/a.toml".into(),
        kind: RuleKind::File,
        state: RuleState::Ignore,
      },
    ],
  );
  let entries = detail(&root, &baseline, &release).await;
  assert_eq!(
    find(&entries, "config/ignored/a.toml").unwrap().rule,
    Some(RuleState::Ignore)
  );
  assert_eq!(
    find(&entries, "config/deleted/a.toml").unwrap().rule,
    Some(RuleState::Delete)
  );
  assert_eq!(find(&entries, "other/free.toml").unwrap().rule, None);
  assert_eq!(count(&root, &baseline).await.unwrap(), 0);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn schema_one_records_are_invisible_to_lists_details_and_counts() {
  let root = instance(&[("config/a.toml", "local"), ("mods/new.jar", "new")]);
  let baseline = baseline_of(&[("config/a.toml", "base")]);
  let release = Release::from_baseline(&baseline, "7");
  let old = serde_json::json!({
    "schema": 1,
    "files": {
      "config/a.toml": {
        "baseSha1": baseline.files[0].sha1,
        "whole": true,
        "regions": []
      }
    },
    "added": ["mods/new.jar"]
  });
  fs::create_dir_all(root.join(".ustbl-update")).unwrap();
  fs::write(
    root.join(".ustbl-update/ignores.json"),
    serde_json::to_vec_pretty(&old).unwrap(),
  )
  .unwrap();

  assert!(ignores::read(&root).is_empty());
  assert!(ignores::list_for_release(&root, &baseline, &release).is_empty());
  let entries = detail(&root, &baseline, &release).await;
  assert_eq!(
    find(&entries, "config/a.toml").unwrap().class,
    ChangeClass::Modified
  );
  assert_eq!(
    find(&entries, "mods/new.jar").unwrap().class,
    ChangeClass::Added
  );
  assert_eq!(count(&root, &baseline).await.unwrap(), 2);

  ignores::add(
    &root,
    &baseline,
    "config/a.toml",
    &baseline.files[0].sha1,
    None,
  )
  .unwrap();
  let overwritten = ignores::read(&root);
  assert_eq!(overwritten.schema, 2);
  assert!(overwritten.files.contains_key("config/a.toml"));
  assert!(overwritten.added.is_empty());
  let _ = fs::remove_dir_all(root);
}
