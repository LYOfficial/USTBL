use super::*;

use crate::instance::models::misc::ModLoaderType;
use crate::instance::modpack_core::keys::FileKey;
use crate::instance::modpack_core::rules::RemoteRule;
use crate::instance::modpack_update::remote::{RemoteModpack, RuleKind, RuleState};
use std::path::PathBuf;

pub(in crate::instance::modpack_publish) fn instance_dir(files: &[(&str, &str)]) -> PathBuf {
  let root = std::env::temp_dir().join(format!("ustbl-publish-test-{}", uuid::Uuid::new_v4()));
  for (path, content) in files {
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, content).unwrap();
  }
  root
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
  #[cfg(windows)]
  let _ = fs::remove_dir(link);
  #[cfg(unix)]
  let _ = fs::remove_file(link);
}

#[test]
fn adopted_instances_stay_locked_after_unlinking() {
  let mut instance = Instance::default();
  adopt_instance_identity(
    &mut instance,
    InstanceOrigin {
      platform: OriginPlatform::Campus,
      project_id: "project".into(),
      version_id: "version".into(),
      game_version: "1.21.1".into(),
      loader_type: ModLoaderType::Unknown,
      follow: true,
      pack_format: None,
    },
    "1.0.0".into(),
  );
  assert!(instance.isolation_locked);

  instance.origin = None;
  instance.modpack_version = None;
  let global = crate::launcher_config::models::GameConfig {
    version_isolation: false,
    ..Default::default()
  };
  assert_eq!(
    crate::instance::helpers::misc::resolve_isolation(&instance, &global),
    (
      true,
      crate::instance::helpers::misc::IsolationSource::Locked
    )
  );
}

fn published(files: &[(&str, &str, bool, bool)], rules: Vec<RemoteRule>) -> RemoteModpack {
  use crate::instance::modpack_update::remote::{FileSource, RemoteFile};
  use sha1::Digest;
  RemoteModpack {
    version_id: "2".into(),
    label: "2".into(),
    game_version: "1.21.1".into(),
    loader: BaselineLoader {
      loader_type: crate::instance::models::misc::ModLoaderType::Fabric,
      version: "0.16.0".into(),
    },
    components: None,
    component_pack: None,
    recommended_memory_mb: None,
    files: files
      .iter()
      .map(|(path, content, disabled, once)| RemoteFile {
        path: path.to_string(),
        key: FileKey {
          sha1: hex::encode(sha1::Sha1::digest(content.as_bytes())),
          size: content.len() as u64,
        },
        source: FileSource::ArchiveEntry {
          archive: std::path::PathBuf::new(),
          entry: path.to_string(),
        },
        disabled: *disabled,
        once: *once,
      })
      .collect(),
    rules,
    rules_manifest: true,
    disabled_authoritative: true,
    optional: Vec::new(),
    path_index: Default::default(),
  }
}

fn first_install() -> ModpackBaseline {
  let origin = followed(OriginPlatform::Campus, "p", "1.21.1");
  ModpackBaseline::build(
    &origin,
    BaselineLoader {
      loader_type: origin.loader_type,
      version: "0.16.0".into(),
    },
    Vec::new(),
  )
}

fn rule(path: &str, kind: RuleKind, state: RuleState) -> RemoteRule {
  RemoteRule {
    path: path.into(),
    kind,
    state,
  }
}

#[tokio::test]
async fn a_release_the_disk_matches_is_a_fast_forward_that_records_every_state() {
  let root = instance_dir(&[
    ("mods/a.jar", "a"),
    ("mods/b.jar.disabled", "b"),
    ("config/once.toml", "o"),
    ("config/cache/x", "ignored"),
  ]);
  let remote = published(
    &[
      ("mods/a.jar", "a", false, false),
      ("mods/b.jar", "b", true, false),
      ("config/once.toml", "o", false, true),
    ],
    vec![rule("config/cache", RuleKind::Dir, RuleState::Ignore)],
  );

  let compared = compare(&root, &first_install(), &remote).await.unwrap();

  assert!(is_fast_forward(&compared));
  let entry = |path: &str| {
    compared
      .next_baseline
      .iter()
      .find(|file| file.path == path)
      .unwrap()
  };
  assert!(entry("mods/a.jar").is_managed());
  assert!(entry("mods/b.jar").is_managed() && entry("mods/b.jar").disabled);
  // A once-only file is remembered but not managed.
  assert!(!entry("config/once.toml").is_managed());
  assert!(compared
    .next_baseline
    .iter()
    .all(|f| f.path != "config/cache/x"));
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_red_target_still_on_disk_or_a_changed_file_blocks_the_adoption() {
  let root = instance_dir(&[("mods/a.jar", "a"), ("old/stale.zip", "z")]);
  let delete = published(
    &[("mods/a.jar", "a", false, false)],
    vec![rule("old/stale.zip", RuleKind::File, RuleState::Delete)],
  );
  let compared = compare(&root, &first_install(), &delete).await.unwrap();
  assert!(!is_fast_forward(&compared));

  // The same target gone from disk is fine.
  fs::remove_file(root.join("old/stale.zip")).unwrap();
  let compared = compare(&root, &first_install(), &delete).await.unwrap();
  assert!(is_fast_forward(&compared));
  assert!(is_fast_forward_after_delete_rules(&compared, &delete));

  // A file that no longer matches what was published.
  fs::write(root.join("mods/a.jar"), "edited").unwrap();
  let compared = compare(&root, &first_install(), &delete).await.unwrap();
  assert!(!is_fast_forward(&compared));
  assert!(!is_fast_forward_after_delete_rules(&compared, &delete));
  let _ = fs::remove_dir_all(root);
}

#[test]
fn delete_rule_targets_include_enabled_and_disabled_variants() {
  let root = instance_dir(&[("mods/a.jar.disabled", "a")]);
  let compared = Compared {
    diff: crate::instance::modpack_update::diff::Diff {
      changes: vec![crate::instance::modpack_update::diff::FileChange {
        path: "mods/a.jar".into(),
        kind: crate::instance::modpack_core::keys::ChangeKind::Delete,
        remote: None,
        local_size: Some(1),
        restored: false,
      }],
      ..Default::default()
    },
    next_baseline: Vec::new(),
    variants: Default::default(),
    both_variants: Vec::new(),
    prune_dirs: Default::default(),
    restored_locals: Default::default(),
    restored_writes: Default::default(),
    ignores: Default::default(),
    ignores_on_disk: Default::default(),
    restore_components: false,
  };
  let remote = published(
    &[],
    vec![rule("mods/a.jar", RuleKind::File, RuleState::Delete)],
  );
  let paths = publish_delete_paths(&root, &compared, &remote).unwrap();
  assert_eq!(paths, ["mods/a.jar.disabled"]);
  let _ = fs::remove_dir_all(root);
}

#[test]
fn delete_rule_fast_forward_only_ignores_its_own_delete_changes() {
  let root = instance_dir(&[("old/stale.zip", "z")]);
  let compared = Compared {
    diff: crate::instance::modpack_update::diff::Diff {
      changes: vec![crate::instance::modpack_update::diff::FileChange {
        path: "old/stale.zip".into(),
        kind: crate::instance::modpack_core::keys::ChangeKind::Delete,
        remote: None,
        local_size: Some(1),
        restored: false,
      }],
      ..Default::default()
    },
    next_baseline: Vec::new(),
    variants: Default::default(),
    both_variants: Vec::new(),
    prune_dirs: Default::default(),
    restored_locals: Default::default(),
    restored_writes: Default::default(),
    ignores: Default::default(),
    ignores_on_disk: Default::default(),
    restore_components: false,
  };
  let delete = published(
    &[],
    vec![rule("old/stale.zip", RuleKind::File, RuleState::Delete)],
  );
  assert!(is_fast_forward_after_delete_rules(&compared, &delete));

  let ignore = published(
    &[],
    vec![rule("old/stale.zip", RuleKind::File, RuleState::Ignore)],
  );
  assert!(!is_fast_forward_after_delete_rules(&compared, &ignore));

  let unmentioned = published(&[], Vec::new());
  assert!(!is_fast_forward_after_delete_rules(&compared, &unmentioned));
  let _ = fs::remove_dir_all(root);
}

#[test]
fn publish_deleted_files_are_backed_up_before_removal() {
  let root = instance_dir(&[("config/old.txt", "old")]);
  let count = backup_and_delete_publish_files(&root, &["config/old.txt".into()]).unwrap();
  assert_eq!(count, 1);
  assert!(!root.join("config/old.txt").exists());
  assert_eq!(
    fs::read_to_string(root.join(".ustbl-update/publish-deleted/config/old.txt")).unwrap(),
    "old"
  );
  let _ = fs::remove_dir_all(root);
}

#[test]
fn backup_failure_does_not_remove_any_publish_delete_file() {
  let root = instance_dir(&[("config/old.txt", "old")]);
  let result = backup_and_delete_publish_files(
    &root,
    &["config/old.txt".into(), "config/missing.txt".into()],
  );
  assert!(result.is_err());
  assert!(root.join("config/old.txt").exists());
  let _ = fs::remove_dir_all(root);
}

/// Opens `path` so other handles may read it but may not delete it.
#[cfg(windows)]
fn hold_against_removal(path: &Path) -> fs::File {
  use std::os::windows::fs::OpenOptionsExt;
  const FILE_SHARE_READ: u32 = 0x1;
  fs::OpenOptions::new()
    .read(true)
    .share_mode(FILE_SHARE_READ)
    .open(path)
    .unwrap()
}

#[cfg(windows)]
#[test]
fn every_publish_delete_is_backed_up_before_the_first_removal() {
  let root = instance_dir(&[("config/a.txt", "a"), ("config/b.txt", "b")]);
  let held = hold_against_removal(&root.join("config/b.txt"));

  let result =
    backup_and_delete_publish_files(&root, &["config/a.txt".into(), "config/b.txt".into()]);

  assert!(result.is_err());
  let backup = root.join(".ustbl-update/publish-deleted");
  assert_eq!(
    fs::read_to_string(backup.join("config/a.txt")).unwrap(),
    "a"
  );
  assert_eq!(
    fs::read_to_string(backup.join("config/b.txt")).unwrap(),
    "b"
  );
  drop(held);
  let _ = fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn a_failed_publish_delete_midway_restores_the_files_it_removed() {
  let root = instance_dir(&[("config/a.txt", "a"), ("config/b.txt", "b")]);
  let held = hold_against_removal(&root.join("config/b.txt"));

  let result =
    backup_and_delete_publish_files(&root, &["config/a.txt".into(), "config/b.txt".into()]);

  assert!(result.is_err());
  assert_eq!(fs::read_to_string(root.join("config/a.txt")).unwrap(), "a");
  assert_eq!(fs::read_to_string(root.join("config/b.txt")).unwrap(), "b");
  drop(held);
  let _ = fs::remove_dir_all(root);
}

#[test]
fn the_current_adoption_can_delete_with_its_own_pending_marker() {
  let root = instance_dir(&[("config/old.txt", "old")]);
  fs::create_dir_all(root.join(".ustbl-update")).unwrap();
  fs::write(root.join(".ustbl-update/adopt-pending.json"), "{}").unwrap();

  assert_eq!(
    backup_and_delete_publish_files_for_adoption(&root, &["config/old.txt".into()]).unwrap(),
    1
  );
  assert!(!root.join("config/old.txt").exists());
  let _ = fs::remove_dir_all(root);
}

#[test]
fn a_pending_restore_prevents_a_later_publish_from_clearing_its_backup() {
  let root = instance_dir(&[("config/old.txt", "old"), ("config/new.txt", "new")]);
  backup_and_delete_publish_files(&root, &["config/old.txt".into()]).unwrap();
  fs::write(root.join(".ustbl-update/adopt-pending.json"), "{}").unwrap();

  assert!(backup_and_delete_publish_files(&root, &["config/new.txt".into()]).is_err());
  assert!(root
    .join(".ustbl-update/publish-deleted/config/old.txt")
    .exists());
  assert_eq!(
    fs::read_to_string(root.join("config/new.txt")).unwrap(),
    "new"
  );
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn an_identity_write_failure_keeps_the_pending_marker_until_a_retry_succeeds() {
  let root = instance_dir(&[]);
  let pending = AdoptionPending {
    schema: ADOPTION_PENDING_SCHEMA,
    phase: AdoptionPhase::Finalizing,
    paths: Vec::new(),
    origin: followed(OriginPlatform::Campus, "p", "1.21.1"),
    label: "2".into(),
  };
  write_adoption_pending(&root, &pending).unwrap();

  assert!(commit_adoption_identity(&root, &pending, |_, _| async {
    Err(USTBLError("write failed".into()))
  })
  .await
  .is_err());
  assert!(adopt_pending_path(&root).exists());

  commit_adoption_identity(&root, &pending, |_, _| async { Ok(()) })
    .await
    .unwrap();
  assert!(!adopt_pending_path(&root).exists());
  let _ = fs::remove_dir_all(root);
}

#[cfg(any(windows, unix))]
#[test]
fn publish_deletes_refuse_a_junction_to_outside_the_instance() {
  let root = instance_dir(&[("config/old.txt", "local")]);
  let outside = instance_dir(&[("old.txt", "outside")]);
  fs::create_dir_all(root.join(".ustbl-update")).unwrap();
  let link = root.join(".ustbl-update/publish-deleted");
  if !dir_link(&link, &outside) {
    println!("cannot create a junction or symlink for this test");
    return;
  }

  let result = backup_and_delete_publish_files(&root, &["config/old.txt".into()]);

  assert!(result.is_err());
  assert_eq!(
    fs::read_to_string(outside.join("old.txt")).unwrap(),
    "outside"
  );
  assert_eq!(
    fs::read_to_string(root.join("config/old.txt")).unwrap(),
    "local"
  );
  unlink_dir_link(&link);
  let _ = fs::remove_dir_all(root);
  let _ = fs::remove_dir_all(outside);
}

#[cfg(any(windows, unix))]
#[test]
fn publish_restore_refuses_to_read_a_backup_through_a_junction() {
  let root = instance_dir(&[]);
  let outside = instance_dir(&[("config/old.txt", "outside-backup")]);
  fs::create_dir_all(root.join(".ustbl-update")).unwrap();
  let link = root.join(".ustbl-update/publish-deleted");
  if !dir_link(&link, &outside) {
    println!("cannot create a junction or symlink for this test");
    return;
  }

  let result = restore_publish_deletes(&root, &["config/old.txt".into()]);

  assert!(result.is_err());
  assert!(!root.join("config/old.txt").exists());
  assert_eq!(
    fs::read_to_string(outside.join("config/old.txt")).unwrap(),
    "outside-backup"
  );
  unlink_dir_link(&link);
  let _ = fs::remove_dir_all(root);
  let _ = fs::remove_dir_all(outside);
}

#[cfg(any(windows, unix))]
#[test]
fn adoption_metadata_refuses_a_junction_at_the_update_dir() {
  let root = instance_dir(&[]);
  let outside = instance_dir(&[("adopt-pending.json", "outside")]);
  let link = root.join(".ustbl-update");
  if !dir_link(&link, &outside) {
    println!("cannot create a junction or symlink for this test");
    return;
  }
  let pending = AdoptionPending {
    schema: ADOPTION_PENDING_SCHEMA,
    phase: AdoptionPhase::Deleting,
    paths: Vec::new(),
    origin: followed(OriginPlatform::Campus, "p", "1.21.1"),
    label: "2".into(),
  };

  let result = write_adoption_pending(&root, &pending);

  assert!(result.is_err());
  assert_eq!(
    fs::read_to_string(outside.join("adopt-pending.json")).unwrap(),
    "outside"
  );
  unlink_dir_link(&link);
  let _ = fs::remove_dir_all(root);
  let _ = fs::remove_dir_all(outside);
}

#[test]
fn ignored_local_files_are_not_publish_delete_targets() {
  let root = instance_dir(&[("config/old.txt", "old")]);
  let compared = Compared {
    diff: crate::instance::modpack_update::diff::Diff {
      changes: vec![crate::instance::modpack_update::diff::FileChange {
        path: "config/old.txt".into(),
        kind: crate::instance::modpack_core::keys::ChangeKind::Delete,
        remote: None,
        local_size: Some(3),
        restored: false,
      }],
      ..Default::default()
    },
    next_baseline: Vec::new(),
    variants: Default::default(),
    both_variants: Vec::new(),
    prune_dirs: Default::default(),
    restored_locals: Default::default(),
    restored_writes: Default::default(),
    ignores: Default::default(),
    ignores_on_disk: Default::default(),
    restore_components: false,
  };
  let remote = published(
    &[],
    vec![rule("config/old.txt", RuleKind::File, RuleState::Ignore)],
  );
  assert!(publish_delete_paths(&root, &compared, &remote)
    .unwrap()
    .is_empty());
  let _ = fs::remove_dir_all(root);
}

fn followed(platform: OriginPlatform, project: &str, version: &str) -> InstanceOrigin {
  InstanceOrigin {
    platform,
    project_id: project.into(),
    version_id: "1".into(),
    game_version: version.into(),
    loader_type: crate::instance::models::misc::ModLoaderType::LegacyForge,
    follow: true,
    pack_format: None,
  }
}

#[test]
fn only_an_unidentified_or_same_line_instance_adopts_the_release() {
  use crate::instance::models::misc::ModLoaderType::{Fabric, LegacyForge};
  assert!(may_follow(None, "gtnh", "1.7.10", LegacyForge));

  let same = followed(OriginPlatform::Campus, "gtnh", "1.7.10");
  assert!(may_follow(Some(&same), "gtnh", "1.7.10", LegacyForge));
  assert!(!may_follow(Some(&same), "other", "1.7.10", LegacyForge));
  assert!(!may_follow(Some(&same), "gtnh", "1.7.10", Fabric));
  assert!(!may_follow(
    Some(&followed(OriginPlatform::Campus, "gtnh", "1.12.2")),
    "gtnh",
    "1.7.10",
    LegacyForge
  ));
  // A pack that follows Modrinth keeps doing so.
  assert!(!may_follow(
    Some(&followed(OriginPlatform::Modrinth, "gtnh", "1.7.10")),
    "gtnh",
    "1.7.10",
    LegacyForge
  ));
}

#[test]
fn a_local_import_has_no_identity_to_keep() {
  use crate::instance::models::misc::ModLoaderType::{Fabric, LegacyForge};
  // Whatever line the imported pack was on, the release may take it over.
  let local = followed(OriginPlatform::Local, "some-pack", "1.12.2");
  assert!(may_follow(Some(&local), "gtnh", "1.7.10", LegacyForge));
  assert!(may_follow(Some(&local), "gtnh", "1.7.10", Fabric));
  assert_eq!(
    adopt_action(Some(&local), "gtnh", "1.7.10", LegacyForge, false),
    Adoption::Followed
  );
}

#[test]
fn a_deleted_previous_project_lets_the_publish_take_over() {
  use crate::instance::models::misc::ModLoaderType::LegacyForge;
  let stale = followed(OriginPlatform::Campus, "old", "1.7.10");
  // Previous campus project is gone: the instance joins the new one.
  assert_eq!(
    adopt_action(Some(&stale), "gtnh", "1.7.10", LegacyForge, true),
    Adoption::Followed
  );
  // Previous campus project is still there or unknown: identity stays.
  assert_eq!(
    adopt_action(Some(&stale), "gtnh", "1.7.10", LegacyForge, false),
    Adoption::KeptOther
  );
  // A modrinth identity is never taken over, gone or not.
  let external = followed(OriginPlatform::Modrinth, "old", "1.7.10");
  assert_eq!(
    adopt_action(Some(&external), "gtnh", "1.7.10", LegacyForge, true),
    Adoption::KeptOther
  );
  // Same project, no question asked.
  let same = followed(OriginPlatform::Campus, "gtnh", "1.7.10");
  assert_eq!(
    adopt_action(Some(&same), "gtnh", "1.7.10", LegacyForge, false),
    Adoption::Followed
  );
  // No identity at all adopts too.
  assert_eq!(
    adopt_action(None, "gtnh", "1.7.10", LegacyForge, false),
    Adoption::Followed
  );
}
