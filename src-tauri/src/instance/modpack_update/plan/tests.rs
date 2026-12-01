use super::*;
use crate::instance::helpers::modpack::baseline::{
  components_of_mmc_pack, BaselineFile, BaselineLoader, ComponentRef,
};
use crate::instance::models::misc::{InstanceOrigin, ModLoaderType, OriginPlatform};
use crate::instance::modpack_update::diff::{ChangeKind, ConflictKind};
use crate::instance::modpack_update::remote::{ComponentPack, FileSource, RemoteFile};
use sha1::Digest;
use std::{fs, path::PathBuf};

fn key(content: &str) -> FileKey {
  FileKey {
    sha1: hex::encode(Sha1::digest(content.as_bytes())),
    size: content.len() as u64,
  }
}

fn loader() -> BaselineLoader {
  BaselineLoader {
    loader_type: ModLoaderType::Fabric,
    version: "0.16.0".into(),
  }
}

fn baseline(files: &[(&str, &str)]) -> ModpackBaseline {
  let origin = InstanceOrigin {
    platform: OriginPlatform::Campus,
    project_id: "p".into(),
    version_id: "1".into(),
    game_version: "1.21.1".into(),
    loader_type: ModLoaderType::Fabric,
    follow: true,
    pack_format: None,
  };
  ModpackBaseline::build(
    &origin,
    loader(),
    files
      .iter()
      .map(|(path, content)| BaselineFile::managed(path, key(content), false))
      .collect(),
  )
}

fn remote(files: &[(&str, &str)]) -> RemoteModpack {
  remote_with_rules(files, Vec::new())
}

fn remote_with_rules(files: &[(&str, &str)], rules: Vec<RemoteRule>) -> RemoteModpack {
  RemoteModpack {
    version_id: "2".into(),
    label: "2".into(),
    game_version: "1.21.1".into(),
    loader: loader(),
    components: None,
    component_pack: None,
    recommended_memory_mb: None,
    files: files
      .iter()
      .map(|(path, content)| RemoteFile {
        path: path.to_string(),
        key: key(content),
        source: FileSource::ArchiveEntry {
          archive: PathBuf::new(),
          entry: path.to_string(),
        },
        disabled: false,
        once: false,
      })
      .collect(),
    rules,
    rules_manifest: true,
    disabled_authoritative: true,
    optional: Vec::new(),
    path_index: std::sync::Arc::new(std::sync::OnceLock::new()),
  }
}

fn instance(files: &[(&str, &str)]) -> PathBuf {
  let root = std::env::temp_dir().join(format!("ustbl-plan-test-{}", uuid::Uuid::new_v4()));
  for (path, content) in files {
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, content).unwrap();
  }
  root
}

fn rule(path: &str, kind: RuleKind, state: RuleState) -> RemoteRule {
  RemoteRule {
    path: path.into(),
    kind,
    state,
  }
}

#[tokio::test]
async fn fresh_install_single_comparison_preserves_rules_and_whole_file_choices() {
  let root = instance(&[
    ("config/a.toml", "value = 1\n"),
    ("config/once.toml", "keep = 1\n"),
    ("cache/old", "delete"),
    ("ignored/local", "keep"),
  ]);
  let baseline = baseline(&[]);
  let mut remote = remote_with_rules(
    &[
      ("config/a.toml", "value = 2\n"),
      ("config/once.toml", "keep = 2\n"),
      ("mods/new.jar", "jar"),
    ],
    vec![
      rule("cache", RuleKind::Dir, RuleState::Delete),
      rule("ignored", RuleKind::Dir, RuleState::Ignore),
    ],
  );
  remote
    .files
    .iter_mut()
    .find(|file| file.path == "config/once.toml")
    .unwrap()
    .once = true;
  let compared = compare(&root, &baseline, &remote).await.unwrap();
  let prepared = finish(compared, &root, &remote, &BTreeMap::new()).unwrap();
  assert!(prepared
    .diff
    .conflicts
    .iter()
    .all(|conflict| conflict.baseline.is_none() && conflict.hunks.is_empty()));
  let choices = prepared
    .diff
    .conflicts
    .iter()
    .map(|conflict| (conflict.path.clone(), ConflictChoice::TakeRemote))
    .collect();
  let operations = resolve(&prepared, &choices);
  assert!(operations
    .iter()
    .any(|op| op.path == "config/a.toml" && op.write == Some(key("value = 2\n"))));
  assert!(operations
    .iter()
    .any(|op| op.path == "mods/new.jar" && op.write.is_some()));
  assert!(operations
    .iter()
    .any(|op| op.path == "cache/old" && op.write.is_none()));
  assert!(!operations
    .iter()
    .any(|op| op.path == "config/once.toml" || op.path == "ignored/local"));
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn untouched_files_update_and_edited_ones_conflict() {
  let root = instance(&[("mods/a.jar", "a1-edited"), ("mods/b.jar", "b1")]);
  let baseline = baseline(&[("mods/a.jar", "a1"), ("mods/b.jar", "b1")]);
  let remote = remote(&[
    ("mods/a.jar", "a2"),
    ("mods/b.jar", "b2"),
    ("mods/c.jar", "c2"),
  ]);

  let prepared = prepare_with_contents(&root, &baseline, &remote, &BTreeMap::new())
    .await
    .unwrap();

  let changes: Vec<_> = prepared
    .diff
    .changes
    .iter()
    .map(|c| (c.path.as_str(), c.kind))
    .collect();
  assert_eq!(
    changes,
    [
      ("mods/b.jar", ChangeKind::Update),
      ("mods/c.jar", ChangeKind::Add)
    ]
  );
  assert_eq!(prepared.diff.conflicts.len(), 1);
  assert_eq!(
    prepared.diff.conflicts[0].kind,
    ConflictKind::ModifiedLocallyChangedRemotely
  );
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn the_plan_hash_follows_the_instance_and_the_remote() {
  let root = instance(&[("mods/a.jar", "a1")]);
  let baseline = baseline(&[("mods/a.jar", "a1")]);
  let remote_v2 = remote(&[("mods/a.jar", "a2")]);

  let first = prepare_with_contents(&root, &baseline, &remote_v2, &BTreeMap::new())
    .await
    .unwrap()
    .plan_hash;
  let again = prepare_with_contents(&root, &baseline, &remote_v2, &BTreeMap::new())
    .await
    .unwrap()
    .plan_hash;
  assert_eq!(first, again);

  fs::write(root.join("mods/a.jar"), "a1-edited").unwrap();
  let edited = prepare_with_contents(&root, &baseline, &remote_v2, &BTreeMap::new())
    .await
    .unwrap()
    .plan_hash;
  assert_ne!(first, edited);

  let mut other = remote(&[("mods/a.jar", "a2")]);
  other.version_id = "3".into();
  assert_ne!(
    first,
    prepare_with_contents(&root.clone(), &baseline, &other, &BTreeMap::new())
      .await
      .unwrap()
      .plan_hash
  );

  let prepared = prepare_with_contents(&root, &baseline, &remote_v2, &BTreeMap::new())
    .await
    .unwrap();
  let plain = plan_hash(
    &remote_v2,
    &prepared.diff,
    &prepared.next_baseline,
    &Ignores::default(),
    false,
  );
  let mut with_added_ignore = Ignores::default();
  with_added_ignore.added.insert("mods/unmanaged.jar".into());
  assert_ne!(
    plain,
    plan_hash(
      &remote_v2,
      &prepared.diff,
      &prepared.next_baseline,
      &with_added_ignore,
      false
    )
  );
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_pack_identical_to_the_baseline_has_nothing_to_do() {
  let root = instance(&[("mods/a.jar", "a1")]);
  let prepared = prepare_with_contents(
    &root,
    &baseline(&[("mods/a.jar", "a1")]),
    &remote(&[("mods/a.jar", "a1")]),
    &BTreeMap::new(),
  )
  .await
  .unwrap();
  assert!(prepared.diff.is_empty());
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn cached_text_baseline_ignores_line_ending_only_local_change() {
  let root = instance(&[("config/a.toml", "a=1\r\n")]);
  let baseline = baseline(&[("config/a.toml", "a=1\n")]);
  let baseline_bytes = b"a=1\n";
  let sha1 = hex::encode(Sha1::digest(baseline_bytes));
  std::fs::create_dir_all(crate::instance::helpers::modpack::base_store::base_dir(
    &root,
  ))
  .unwrap();
  std::fs::write(
    crate::instance::helpers::modpack::base_store::base_path(&root, &sha1),
    baseline_bytes,
  )
  .unwrap();
  assert_eq!(baseline.files[0].sha1, sha1);
  let prepared = prepare_with_contents(
    &root,
    &baseline,
    &remote(&[("config/a.toml", "a=2\n")]),
    &BTreeMap::new(),
  )
  .await
  .unwrap();
  assert!(prepared.diff.conflicts.is_empty());
  assert_eq!(prepared.diff.changes.len(), 1);
  let _ = fs::remove_dir_all(root);
}

/// A baseline built the way `create_instance` does for a component pack: the
/// chain comes from the `mmc-pack.json` kept in the profile snapshot.
fn component_baseline(snapshot_pack: &serde_json::Value) -> ModpackBaseline {
  baseline(&[("mods/a.jar", "a1")]).with_components(components_of_mmc_pack(snapshot_pack))
}

#[tokio::test]
async fn recovered_base_enables_conflict_blocks() {
  let root = std::env::temp_dir().join(format!("ustbl-base-plan-{}", uuid::Uuid::new_v4()));
  fs::create_dir_all(root.join("config")).unwrap();
  fs::write(root.join("config/a.properties"), "key=local\n").unwrap();
  let installed = baseline(&[("config/a.properties", "key=base\n")]);
  let remote = remote(&[("config/a.properties", "key=remote\n")]);
  let contents = BTreeMap::from([("config/a.properties".into(), b"key=remote\n".to_vec())]);
  let missing = prepare_with_contents(&root, &installed, &remote, &contents)
    .await
    .unwrap();
  assert!(missing.diff.conflicts[0].hunks.is_empty());
  base_store::store(&root, &installed.files[0], b"key=base\n").unwrap();
  let recovered = prepare_with_contents(&root, &installed, &remote, &contents)
    .await
    .unwrap();
  assert_eq!(recovered.diff.conflicts[0].hunks.len(), 1);
  assert_eq!(recovered.diff.conflicts[0].hunks[0].base, vec!["key=base"]);
  let _ = fs::remove_dir_all(root);
}

fn chain_of(pack: &serde_json::Value) -> Option<Vec<ComponentRef>> {
  Some(components_of_mmc_pack(pack))
}

fn gtnh_pack(forge: &str) -> serde_json::Value {
  serde_json::json!({
    "formatVersion": 1,
    "components": [
      {"uid": "net.minecraft", "version": "1.7.10", "important": true},
      {"uid": "net.minecraftforge", "version": forge, "cachedName": "Forge"},
    ]
  })
}

#[test]
fn a_changed_component_chain_requires_a_reinstall() {
  let installed = component_baseline(&gtnh_pack("10.13.4.1614"));
  let mut remote = remote(&[("mods/a.jar", "a2")]);

  remote.components = chain_of(&gtnh_pack("10.13.4.1615"));
  assert!(requires_reinstall(&installed, &remote, false));

  let mut extra = gtnh_pack("10.13.4.1614");
  extra["components"]
    .as_array_mut()
    .unwrap()
    .push(serde_json::json!({"uid": "org.lwjgl3", "version": "3.3.1"}));
  remote.components = chain_of(&extra);
  assert!(requires_reinstall(&installed, &remote, false));
}

#[test]
fn an_unchanged_chain_or_no_chain_updates_files_in_place() {
  let installed = component_baseline(&gtnh_pack("10.13.4.1614"));
  let mut remote = remote(&[("mods/a.jar", "a2")]);

  // Same chain, listed in another order and with different labels.
  remote.components = chain_of(&serde_json::json!({
    "components": [
      {"uid": "net.minecraftforge", "version": "10.13.4.1614"},
      {"uid": "net.minecraft", "version": "1.7.10", "cachedName": "Minecraft"},
    ]
  }));
  assert!(!requires_reinstall(&installed, &remote, false));

  remote.components = None;
  assert!(!requires_reinstall(&installed, &remote, false));
}

#[test]
fn a_chain_for_an_instance_without_one_requires_a_reinstall() {
  let plain = baseline(&[("mods/a.jar", "a1")]);
  let mut remote = remote(&[("mods/a.jar", "a2")]);
  assert!(!requires_reinstall(&plain, &remote, false));
  remote.components = chain_of(&gtnh_pack("10.13.4.1614"));
  assert!(requires_reinstall(&plain, &remote, false));
}

fn change(uid: &str, from: Option<&str>, to: Option<&str>) -> ComponentChange {
  ComponentChange {
    uid: uid.into(),
    from: from.map(Into::into),
    to: to.map(Into::into),
  }
}

#[test]
fn component_changes_list_versions_additions_and_removals() {
  let installed = component_baseline(&gtnh_pack("10.13.4.1614"));
  let mut remote = remote(&[("mods/a.jar", "a2")]);

  remote.components = chain_of(&gtnh_pack("10.13.4.1615"));
  assert_eq!(
    component_changes(&installed, &remote),
    vec![change(
      "net.minecraftforge",
      Some("10.13.4.1614"),
      Some("10.13.4.1615")
    )]
  );

  let mut extra = gtnh_pack("10.13.4.1614");
  extra["components"]
    .as_array_mut()
    .unwrap()
    .push(serde_json::json!({"uid": "org.lwjgl3", "version": "3.3.1"}));
  remote.components = chain_of(&extra);
  assert_eq!(
    component_changes(&installed, &remote),
    vec![change("org.lwjgl3", None, Some("3.3.1"))]
  );

  // The installed chain has a component the new one dropped.
  let with_lwjgl = component_baseline(&extra);
  remote.components = chain_of(&gtnh_pack("10.13.4.1614"));
  assert_eq!(
    component_changes(&with_lwjgl, &remote),
    vec![change("org.lwjgl3", Some("3.3.1"), None)]
  );
}

#[test]
fn component_changes_are_empty_without_a_difference_or_a_chain() {
  let installed = component_baseline(&gtnh_pack("10.13.4.1614"));
  let mut remote = remote(&[("mods/a.jar", "a2")]);
  remote.components = chain_of(&serde_json::json!({
    "components": [
      {"uid": "net.minecraftforge", "version": "10.13.4.1614"},
      {"uid": "net.minecraft", "version": "1.7.10"},
    ]
  }));
  assert!(component_changes(&installed, &remote).is_empty());
  remote.components = None;
  assert!(component_changes(&installed, &remote).is_empty());

  // An instance without a recorded chain gets every component as new.
  let plain = baseline(&[("mods/a.jar", "a1")]);
  remote.components = chain_of(&gtnh_pack("10.13.4.1614"));
  assert_eq!(component_changes(&plain, &remote).len(), 2);
}

fn lwjgl3ify_pack(forge: &str, patch: &str) -> ComponentPack {
  let mut mmc_pack = gtnh_pack(forge);
  mmc_pack["components"]
    .as_array_mut()
    .unwrap()
    .push(serde_json::json!({"uid": "me.eigenraven.lwjgl3ify.forgepatches", "version": ""}));
  ComponentPack {
    mmc_pack,
    instance_cfg: BTreeMap::new(),
    files: vec![
      pack_file("patches/me.eigenraven.lwjgl3ify.forgepatches.json", patch),
      pack_file("libraries/lwjgl3ify-forgePatches.jar", "lib-1"),
    ],
  }
}

fn pack_file(path: &str, content: &str) -> RemoteFile {
  RemoteFile {
    path: path.to_string(),
    key: key(content),
    source: FileSource::ArchiveEntry {
      archive: PathBuf::new(),
      entry: path.to_string(),
    },
    disabled: false,
    once: false,
  }
}

fn with_cfg(mut pack: ComponentPack, cfg: &[(&str, &str)]) -> ComponentPack {
  pack.instance_cfg = cfg
    .iter()
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect();
  pack
}

fn remote_with_pack(pack: ComponentPack) -> RemoteModpack {
  let mut remote = remote(&[("mods/a.jar", "a1")]);
  remote.components = chain_of(&pack.mmc_pack);
  remote.component_pack = Some(pack);
  remote
}

/// The baseline an update leaves behind after it rebuilt the instance from `pack`.
fn rebuilt_from(pack: &ComponentPack) -> ModpackBaseline {
  baseline(&[("mods/a.jar", "a1")])
    .with_components(components_of_mmc_pack(&pack.mmc_pack))
    .with_component_fingerprint(Some(pack.fingerprint()))
}

#[test]
fn the_fingerprint_ignores_order_and_display_keys() {
  let pack = with_cfg(
    lwjgl3ify_pack("10.13.4.1614", "patch-1"),
    &[("name", "GTNH"), ("MinMemAlloc", "1024")],
  );
  let mut shuffled = with_cfg(
    lwjgl3ify_pack("10.13.4.1614", "patch-1"),
    &[
      ("name", "Renamed"),
      ("notes", "hello"),
      ("IconKey", "flame"),
      ("MaxMemAlloc", "8192"),
      // Only counts while the override is on.
      ("JvmArgs", "-Xss4m"),
    ],
  );
  shuffled.files.reverse();
  shuffled.mmc_pack["components"]
    .as_array_mut()
    .unwrap()
    .reverse();
  assert_eq!(pack.fingerprint(), shuffled.fingerprint());
  assert_eq!(pack.fingerprint().len(), 40);
}

#[test]
fn the_fingerprint_follows_what_decides_the_rebuilt_profile() {
  let base = lwjgl3ify_pack("10.13.4.1614", "patch-1");
  let fingerprint = base.fingerprint();

  // A patch shipped by the pack.
  assert_ne!(
    fingerprint,
    lwjgl3ify_pack("10.13.4.1614", "patch-2").fingerprint()
  );
  // A local library.
  let mut library = lwjgl3ify_pack("10.13.4.1614", "patch-1");
  library.files[1] = pack_file("libraries/lwjgl3ify-forgePatches.jar", "lib-2");
  assert_ne!(fingerprint, library.fingerprint());
  let mut added = lwjgl3ify_pack("10.13.4.1614", "patch-1");
  added.files.push(pack_file("libraries/other.jar", "x"));
  assert_ne!(fingerprint, added.fingerprint());
  // The chain.
  assert_ne!(
    fingerprint,
    lwjgl3ify_pack("10.13.4.1615", "patch-1").fingerprint()
  );
  // The launch arguments of instance.cfg.
  let overridden = with_cfg(
    lwjgl3ify_pack("10.13.4.1614", "patch-1"),
    &[("OverrideJavaArgs", "true"), ("JvmArgs", "-Xss4m")],
  );
  assert_ne!(fingerprint, overridden.fingerprint());
  let changed = with_cfg(
    lwjgl3ify_pack("10.13.4.1614", "patch-1"),
    &[("OverrideJavaArgs", "TRUE"), ("JvmArgs", "-Xss8m")],
  );
  assert_ne!(overridden.fingerprint(), changed.fingerprint());
  // The same arguments with the override off do nothing.
  let off = with_cfg(
    lwjgl3ify_pack("10.13.4.1614", "patch-1"),
    &[("OverrideJavaArgs", "false"), ("JvmArgs", "-Xss8m")],
  );
  assert_eq!(fingerprint, off.fingerprint());
}

#[test]
fn a_component_pack_that_differs_is_rebuilt_in_place() {
  let installed_pack = lwjgl3ify_pack("10.13.4.1614", "patch-1");
  let installed = rebuilt_from(&installed_pack);

  // Same chain, a patch changed.
  let remote = remote_with_pack(lwjgl3ify_pack("10.13.4.1614", "patch-2"));
  assert_eq!(
    component_action(&installed, &remote, false),
    ComponentAction::Restore
  );
  assert!(!requires_reinstall(&installed, &remote, false));
  assert!(components_changed(&installed, &remote));

  // Same Minecraft version, another Forge: the chain differs and is rebuilt.
  let remote = remote_with_pack(lwjgl3ify_pack("10.13.4.1615", "patch-1"));
  assert_eq!(
    component_action(&installed, &remote, false),
    ComponentAction::Restore
  );

  // Launch arguments changed.
  let remote = remote_with_pack(with_cfg(
    lwjgl3ify_pack("10.13.4.1614", "patch-1"),
    &[("OverrideJavaArgs", "true"), ("JvmArgs", "-Dx=1")],
  ));
  assert_eq!(
    component_action(&installed, &remote, false),
    ComponentAction::Restore
  );
}

#[test]
fn an_identical_component_pack_is_left_alone() {
  let pack = lwjgl3ify_pack("10.13.4.1614", "patch-1");
  let installed = rebuilt_from(&pack);
  let remote = remote_with_pack(lwjgl3ify_pack("10.13.4.1614", "patch-1"));
  assert_eq!(
    component_action(&installed, &remote, false),
    ComponentAction::Keep
  );
  assert!(!components_changed(&installed, &remote));
}

#[test]
fn a_baseline_without_a_fingerprint_is_rebuilt_once() {
  let pack = lwjgl3ify_pack("10.13.4.1614", "patch-1");
  let installed = rebuilt_from(&pack).with_component_fingerprint(None);
  let remote = remote_with_pack(pack);
  assert_eq!(
    component_action(&installed, &remote, false),
    ComponentAction::Restore
  );
}

#[test]
fn a_loader_change_alone_rebuilds_instead_of_switching() {
  let pack = lwjgl3ify_pack("10.13.4.1614", "patch-1");
  let installed = rebuilt_from(&pack);
  let mut remote = remote_with_pack(pack);
  remote.loader.version = "0.16.1".into();
  assert_eq!(
    component_action(&installed, &remote, false),
    ComponentAction::Restore
  );
}

#[test]
fn another_minecraft_version_still_needs_a_reinstall() {
  let installed = rebuilt_from(&lwjgl3ify_pack("10.13.4.1614", "patch-1"));
  let mut next = lwjgl3ify_pack("10.13.4.1614", "patch-1");
  next.mmc_pack["components"][0]["version"] = "1.12.2".into();
  let remote = remote_with_pack(next);
  assert_eq!(
    component_action(&installed, &remote, false),
    ComponentAction::Reinstall
  );
  // A fresh instance has nothing to lose, whatever the version.
  assert_eq!(
    component_action(&installed, &remote, true),
    ComponentAction::Restore
  );
}

#[test]
fn component_actions_for_instances_without_a_chain_or_a_pack() {
  let pack = lwjgl3ify_pack("10.13.4.1614", "patch-1");
  // Installed without a chain, the version brings one: reinstall, but a
  // fresh instance restores it.
  let plain = baseline(&[("mods/a.jar", "a1")]);
  let remote = remote_with_pack(pack.clone());
  assert_eq!(
    component_action(&plain, &remote, false),
    ComponentAction::Reinstall
  );
  assert_eq!(
    component_action(&plain, &remote, true),
    ComponentAction::Restore
  );
  // The version brings no chain: nothing to do with the profile.
  let installed = rebuilt_from(&pack);
  let no_chain = self::remote(&[("mods/a.jar", "a2")]);
  assert_eq!(
    component_action(&installed, &no_chain, false),
    ComponentAction::Keep
  );
  assert!(!components_changed(&installed, &no_chain));
}

#[tokio::test]
async fn a_version_that_only_changes_its_components_has_a_plan_to_apply() {
  let root = instance(&[("mods/a.jar", "a1")]);
  let installed_pack = lwjgl3ify_pack("10.13.4.1614", "patch-1");
  let installed = rebuilt_from(&installed_pack);

  let same = remote_with_pack(installed_pack);
  let unchanged = prepare_with_contents(&root, &installed, &same, &BTreeMap::new())
    .await
    .unwrap();
  assert!(unchanged.diff.is_empty());
  assert!(!unchanged.restore_components);

  let moved = remote_with_pack(lwjgl3ify_pack("10.13.4.1614", "patch-2"));
  let rebuilding = prepare_with_contents(&root, &installed, &moved, &BTreeMap::new())
    .await
    .unwrap();
  // No file differs, and the plan still says the profile is rebuilt.
  assert!(rebuilding.diff.is_empty());
  assert!(rebuilding.restore_components);
  assert_ne!(unchanged.plan_hash, rebuilding.plan_hash);

  // The same remote against a baseline that already holds it: nothing to do.
  let caught_up = rebuilt_from(moved.component_pack.as_ref().unwrap());
  let settled = prepare_with_contents(&root, &caught_up, &moved, &BTreeMap::new())
    .await
    .unwrap();
  assert!(!settled.restore_components);
  assert_ne!(settled.plan_hash, rebuilding.plan_hash);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn only_managed_files_that_differ_count_as_local_changes() {
  let root = std::env::temp_dir().join(format!("ustbl-plan-test-{}", uuid::Uuid::new_v4()));
  fs::create_dir_all(root.join("mods")).unwrap();
  fs::write(root.join("mods/same.jar"), "same").unwrap();
  fs::write(root.join("mods/edited.jar"), "edited-by-player").unwrap();
  fs::write(root.join("mods/off.jar.disabled"), "off").unwrap();
  // Not listed in the baseline: counted as an added mod.
  fs::write(root.join("mods/mine.jar"), "mine").unwrap();
  let installed = baseline(&[
    ("mods/same.jar", "same"),
    ("mods/edited.jar", "original"),
    ("mods/off.jar", "off"),
    ("mods/gone.jar", "gone"),
  ]);

  // edited, switched off, deleted, and the mod the player added
  assert_eq!(count_local_changes(&root, &installed).await.unwrap(), 4);
  fs::remove_file(root.join("mods/mine.jar")).unwrap();
  assert_eq!(count_local_changes(&root, &installed).await.unwrap(), 3);
  let clean = baseline(&[
    ("mods/same.jar", "same"),
    ("mods/edited.jar", "edited-by-player"),
    ("mods/off.jar", "off"),
  ]);
  // `off.jar` still sits at the other variant than the baseline recorded.
  assert_eq!(count_local_changes(&root, &clean).await.unwrap(), 1);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn local_change_count_ignores_cached_text_formatting_noise() {
  let root = instance(&[("config/a.toml", "a=1\r\n")]);
  let baseline_bytes = b"a=1\n";
  let baseline_sha1 = hex::encode(Sha1::digest(baseline_bytes));
  let baseline = baseline(&[("config/a.toml", "a=1\n")]);
  fs::create_dir_all(crate::instance::helpers::modpack::base_store::base_dir(
    &root,
  ))
  .unwrap();
  fs::write(
    crate::instance::helpers::modpack::base_store::base_path(&root, &baseline_sha1),
    baseline_bytes,
  )
  .unwrap();
  assert_eq!(count_local_changes(&root, &baseline).await.unwrap(), 0);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn local_changes_list_kinds_and_text_diffs() {
  let root = instance(&[
    ("config/a.toml", "a=1\r\nb=3\r\n"),
    ("config/b.toml", "x=1\n"),
    ("mods/a.jar", "changed"),
  ]);
  let base_text = b"a=1\nb=2\n";
  let base_sha1 = hex::encode(Sha1::digest(base_text));
  fs::create_dir_all(crate::instance::helpers::modpack::base_store::base_dir(
    &root,
  ))
  .unwrap();
  fs::write(
    crate::instance::helpers::modpack::base_store::base_path(&root, &base_sha1),
    base_text,
  )
  .unwrap();
  let installed = baseline(&[
    ("config/a.toml", "a=1\nb=2\n"),
    // No kept copy of the installed text.
    ("config/b.toml", "x=0\n"),
    ("mods/a.jar", "original"),
    ("mods/gone.jar", "gone"),
  ]);

  let changes = local_changes(&root, &installed, true).await.unwrap();
  let by_path: BTreeMap<_, _> = changes.iter().map(|c| (c.path.as_str(), c)).collect();
  assert_eq!(by_path.len(), 4);

  let text = by_path["config/a.toml"];
  assert_eq!(text.kind, LocalChangeKind::Modified);
  let hunks = text.hunks.as_ref().unwrap();
  let rendered: Vec<String> = hunks[0]
    .lines
    .iter()
    .map(|line| format!("{:?}:{}", line.kind, line.text))
    .collect();
  assert_eq!(rendered, ["Context:a=1", "Delete:b=2", "Add:b=3"]);

  assert_eq!(
    by_path["config/b.toml"].no_diff,
    Some(NoDiffReason::BaseMissing)
  );
  assert_eq!(
    by_path["mods/a.jar"].no_diff,
    Some(NoDiffReason::NotTextType)
  );
  assert_eq!(by_path["mods/gone.jar"].kind, LocalChangeKind::Deleted);

  // Without diffs the same files are listed, only lighter.
  let light = local_changes(&root, &installed, false).await.unwrap();
  assert_eq!(light.len(), 4);
  assert!(light.iter().all(|change| change.hunks.is_none()));
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_modified_non_text_file_says_which_check_failed() {
  let root = instance(&[]);
  fs::create_dir_all(root.join("config")).unwrap();
  fs::write(root.join("config/bin.toml"), b"a\0b").unwrap();
  fs::write(root.join("config/latin.toml"), b"a=\xE4\n").unwrap();
  fs::write(
    root.join("config/big.toml"),
    vec![b'a'; text::MAX_TEXT_SIZE + 1],
  )
  .unwrap();
  let installed = baseline(&[
    ("config/bin.toml", "x=0\n"),
    ("config/latin.toml", "x=0\n"),
    ("config/big.toml", "x=0\n"),
  ]);
  let changes = local_changes(&root, &installed, true).await.unwrap();
  let by_path: BTreeMap<_, _> = changes.iter().map(|c| (c.path.as_str(), c)).collect();
  assert_eq!(
    by_path["config/bin.toml"].no_diff,
    Some(NoDiffReason::Binary)
  );
  assert_eq!(
    by_path["config/latin.toml"].no_diff,
    Some(NoDiffReason::NotUtf8)
  );
  assert_eq!(
    by_path["config/big.toml"].no_diff,
    Some(NoDiffReason::TooLarge)
  );
  let _ = fs::remove_dir_all(root);
}

/// A base line list, replaced wholesale on disk and/or upstream. Each side
/// is 3000 short lines, so the LCS middle is ~9M cells: past the budget the
/// merge must degrade instead of building the matrix.
fn big_text(tag: &str) -> String {
  (0..3000).map(|n| format!("{tag}{n}\n")).collect()
}

fn store_base(root: &Path, baseline: &ModpackBaseline, content: &str) {
  let file = &baseline.files[0];
  base_store::store(root, file, content.as_bytes()).unwrap();
}

#[tokio::test]
async fn a_huge_one_sided_text_edit_still_updates() {
  let base = big_text("b");
  let local = big_text("local");
  let root = instance(&[("config/a.txt", &local)]);
  let installed = baseline(&[("config/a.txt", &base)]);
  store_base(&root, &installed, &base);
  // The new version did not touch the file; only the local side moved.
  let remote = remote(&[("config/a.txt", &base)]);
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();
  // The local edit simply stays: no conflict, nothing auto-taken.
  assert!(prepared.diff.conflicts.is_empty());
  assert!(prepared.diff.auto_merged.is_empty());
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn huge_two_sided_text_edits_degrade_to_one_whole_file_conflict() {
  let base = big_text("b");
  let local = big_text("local");
  let remote_text = big_text("remote");
  let root = instance(&[("config/a.txt", &local)]);
  let installed = baseline(&[("config/a.txt", &base)]);
  store_base(&root, &installed, &base);
  let remote = remote(&[("config/a.txt", &remote_text)]);
  let contents = BTreeMap::from([("config/a.txt".to_string(), remote_text.as_bytes().to_vec())]);
  let prepared = prepare_with_contents(&root, &installed, &remote, &contents)
    .await
    .unwrap();
  // No InvalidText, no aborted update: exactly one conflict the user answers.
  assert_eq!(prepared.diff.conflicts.len(), 1);
  assert_eq!(prepared.diff.conflicts[0].hunks.len(), 1);
  let hunk = &prepared.diff.conflicts[0].hunks[0];
  assert_eq!(hunk.local.len(), 3000);
  assert_eq!(hunk.remote.len(), 3000);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn ignore_rules_retire_managed_files_and_keep_dormant_ones() {
  let root = instance(&[("mods/cache.jar", "c1"), ("mods/keep.jar", "k1")]);
  let installed = baseline(&[("mods/cache.jar", "c1"), ("mods/keep.jar", "k1")]);
  let mut remote = remote(&[("mods/keep.jar", "k1")]);
  remote.rules = vec![rule("mods/cache.jar", RuleKind::File, RuleState::Ignore)];
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();
  assert_eq!(
    prepared
      .diff
      .changes
      .iter()
      .map(|change| (change.path.as_str(), change.kind))
      .collect::<Vec<_>>(),
    [("mods/cache.jar", ChangeKind::Retire)]
  );
  let entries: BTreeMap<_, _> = prepared
    .next_baseline
    .iter()
    .map(|entry| (entry.path.as_str(), entry))
    .collect();
  assert!(!entries["mods/cache.jar"].is_managed());
  assert_eq!(entries["mods/cache.jar"].key(), Some(key("c1")));
  assert!(entries["mods/keep.jar"].is_managed());
  // The file is still on disk afterwards; the next update keeps ignoring it.
  let mut dormant_baseline = installed.clone();
  dormant_baseline.files = prepared.next_baseline.clone();
  let again = prepare_with_contents(&root, &dormant_baseline, &remote, &BTreeMap::new())
    .await
    .unwrap();
  assert!(again.diff.changes.is_empty());
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn delete_rules_clear_covered_files_and_spare_the_rest() {
  let root = instance(&[
    ("mods/old/a.jar", "a1"),
    ("mods/old/b.jar.disabled", "b1"),
    ("mods/old/keep.jar", "k1"),
    ("mods/ship.jar", "s1"),
  ]);
  let installed = baseline(&[("mods/ship.jar", "s1")]);
  let mut remote = remote(&[("mods/ship.jar", "s2"), ("mods/old/keep.jar", "k1")]);
  remote.rules = vec![
    rule("mods/old", RuleKind::Dir, RuleState::Delete),
    // A shipped file and a more specific file rule beat the dir rule.
    rule("mods/old/keep.jar", RuleKind::File, RuleState::Ignore),
  ];
  // keep.jar is shipped, so the file rule never fires; ship the ignore one
  // off the files list for the coverage check.
  remote.files.retain(|file| file.path != "mods/old/keep.jar");
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();
  let changes: BTreeMap<_, _> = prepared
    .diff
    .changes
    .iter()
    .map(|change| (change.path.as_str(), change.kind))
    .collect();
  assert_eq!(changes["mods/old/a.jar"], ChangeKind::Delete);
  assert_eq!(changes["mods/old/b.jar"], ChangeKind::Delete);
  // keep.jar sits under an ignore rule without a baseline entry: nothing to
  // retire and it is never deleted.
  assert!(!changes.contains_key("mods/old/keep.jar"));
  assert_eq!(changes["mods/ship.jar"], ChangeKind::Update);
  // The prune map points at the rule directory.
  assert_eq!(
    prepared.prune_dirs["mods/old/a.jar"],
    vec!["mods/old".to_string()]
  );
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn unmentioned_managed_files_are_dropped_while_dormant_ones_stay() {
  let root = instance(&[("mods/a.jar", "a1"), ("mods/edited.jar", "mine")]);
  let mut installed = baseline(&[("mods/a.jar", "a1"), ("mods/edited.jar", "e1")]);
  installed.files.push(BaselineFile::dormant(
    "mods/gone.jar",
    Some(key("g1")),
    false,
  ));
  let remote = remote(&[]);
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();
  let changes: BTreeMap<_, _> = prepared
    .diff
    .changes
    .iter()
    .map(|change| (change.path.as_str(), change.kind))
    .collect();
  assert_eq!(changes["mods/a.jar"], ChangeKind::Delete);
  assert!(!changes.contains_key("mods/gone.jar"));
  assert_eq!(prepared.diff.conflicts.len(), 1);
  assert_eq!(
    prepared.diff.conflicts[0].kind,
    ConflictKind::ModifiedLocallyRemovedRemotely
  );
  assert_eq!(prepared.diff.conflicts[0].path, "mods/edited.jar");
  // The dormant entry survives untouched.
  assert!(prepared
    .next_baseline
    .iter()
    .any(|entry| entry.path == "mods/gone.jar" && !entry.is_managed()));
  assert!(prepared
    .next_baseline
    .iter()
    .all(|entry| entry.path != "mods/a.jar" && entry.path != "mods/edited.jar"));
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn both_variants_are_reported_and_block_the_involved_paths() {
  let root = std::env::temp_dir().join(format!("ustbl-plan-test-{}", uuid::Uuid::new_v4()));
  fs::create_dir_all(root.join("mods")).unwrap();
  fs::write(root.join("mods/a.jar"), "a1").unwrap();
  fs::write(root.join("mods/a.jar.disabled"), "a1-off").unwrap();
  fs::write(root.join("mods/free.jar"), "f1").unwrap();
  fs::write(root.join("mods/free.jar.disabled"), "f1-off").unwrap();
  let installed = baseline(&[("mods/a.jar", "a1")]);
  let mut remote = remote(&[("mods/a.jar", "a2")]);
  remote.rules = vec![rule("mods/free.jar", RuleKind::File, RuleState::Delete)];
  let compared = compare(&root, &installed, &remote).await.unwrap();
  // The shipped path with both variants is refused; the delete-rule one is
  // still cleared.
  assert_eq!(compared.both_variants, ["mods/a.jar".to_string()]);
  assert!(compared
    .diff
    .changes
    .iter()
    .any(|change| change.path == "mods/free.jar" && change.kind == ChangeKind::Delete));
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_dormant_file_managed_again_conflicts_or_updates_by_content() {
  let root = instance(&[("mods/a.jar", "mine"), ("mods/b.jar", "b1")]);
  let mut installed = baseline(&[]);
  installed.files = vec![
    BaselineFile::dormant("mods/a.jar", Some(key("a1")), false),
    BaselineFile::dormant("mods/b.jar", Some(key("b1")), false),
  ];
  let remote = remote(&[("mods/a.jar", "a2"), ("mods/b.jar", "b2")]);
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();
  // a.jar differs from both recorded and shipped: remanage conflict.
  assert_eq!(prepared.diff.conflicts.len(), 1);
  assert_eq!(prepared.diff.conflicts[0].kind, ConflictKind::Remanage);
  assert_eq!(prepared.diff.conflicts[0].path, "mods/a.jar");
  // b.jar kept the recorded content: updated without asking.
  assert_eq!(prepared.diff.changes.len(), 1);
  assert_eq!(prepared.diff.changes[0].path, "mods/b.jar");
  assert_eq!(prepared.diff.changes[0].kind, ChangeKind::Update);
  // Both become managed entries of the new version.
  for entry in &prepared.next_baseline {
    assert!(entry.is_managed());
    assert_eq!(
      entry.key(),
      Some(key(match entry.path.as_str() {
        "mods/a.jar" => "a2",
        "mods/b.jar" => "b2",
        other => panic!("{other}"),
      }))
    );
  }
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn first_install_skips_ignored_files_and_marks_once_ones_dormant() {
  let root = instance(&[]);
  let installed = baseline(&[]);
  let mut remote = remote(&[
    ("mods/a.jar", "a1"),
    ("mods/skip.jar", "s1"),
    ("config/first.toml", "f1"),
  ]);
  remote.files[1].disabled = true;
  remote.files[2].once = true;
  remote.rules = vec![rule("mods/skip.jar", RuleKind::File, RuleState::Ignore)];
  // A file rule may not overlap a shipped file; drop skip.jar from files.
  remote.files.retain(|file| file.path != "mods/skip.jar");
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();
  let changes: BTreeMap<_, _> = prepared
    .diff
    .changes
    .iter()
    .map(|change| (change.path.as_str(), change.kind))
    .collect();
  assert_eq!(changes["mods/a.jar"], ChangeKind::Add);
  assert_eq!(changes["config/first.toml"], ChangeKind::Add);
  assert!(!changes.contains_key("mods/skip.jar"));
  let entries: BTreeMap<_, _> = prepared
    .next_baseline
    .iter()
    .map(|entry| (entry.path.as_str(), entry))
    .collect();
  assert!(entries["mods/a.jar"].is_managed());
  // once: written by the install, recorded dormant.
  let once = entries["config/first.toml"];
  assert!(!once.is_managed());
  assert_eq!(once.key(), Some(key("f1")));
  // The ignored file never enters the baseline.
  assert!(!entries.contains_key("mods/skip.jar"));
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_disabled_ship_writes_the_disabled_variant_and_records_it() {
  let root = instance(&[]);
  let installed = baseline(&[]);
  let mut remote = remote(&[("mods/a.jar", "a1")]);
  remote.files[0].disabled = true;
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();
  assert_eq!(prepared.variants["mods/a.jar"], true);
  let entry = prepared
    .next_baseline
    .iter()
    .find(|entry| entry.path == "mods/a.jar")
    .unwrap();
  assert!(entry.disabled);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_disabled_flip_is_a_change_without_a_content_write() {
  let root = instance(&[("mods/a.jar", "a1")]);
  let installed = baseline(&[("mods/a.jar", "a1")]);
  // The new version ships the same content but disabled.
  let mut remote = remote(&[("mods/a.jar", "a1")]);
  remote.files[0].disabled = true;
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();
  assert_eq!(prepared.diff.changes.len(), 1);
  assert_eq!(prepared.diff.changes[0].kind, ChangeKind::Disable);
  assert_eq!(prepared.diff.changes[0].remote, None);
  let entry = prepared
    .next_baseline
    .iter()
    .find(|entry| entry.path == "mods/a.jar")
    .unwrap();
  assert!(entry.disabled);
  let _ = fs::remove_dir_all(root);
}

/// A Modrinth/CurseForge archive: not a `/3` manifest, but its `disabled`
/// flags are read from `.disabled` files and count.
fn platform_remote(files: &[(&str, &str)], disabled: &[&str]) -> RemoteModpack {
  let mut remote = remote(files);
  remote.rules_manifest = false;
  for file in &mut remote.files {
    file.disabled = disabled.contains(&file.path.as_str());
  }
  remote.validate("pack").unwrap();
  remote
}

fn entry<'a>(prepared: &'a Prepared, path: &str) -> &'a BaselineFile {
  prepared
    .next_baseline
    .iter()
    .find(|entry| entry.path == path)
    .unwrap()
}

#[tokio::test]
async fn a_platform_pack_installs_a_disabled_mod_at_the_disabled_name() {
  let root = instance(&[]);
  let installed = baseline(&[]);
  let remote = platform_remote(
    &[("mods/a.jar", "a1"), ("mods/b.jar", "b1")],
    &["mods/a.jar"],
  );
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();

  assert_eq!(prepared.variants["mods/a.jar"], true);
  assert_eq!(prepared.variants["mods/b.jar"], false);
  assert!(entry(&prepared, "mods/a.jar").disabled);
  assert!(!entry(&prepared, "mods/b.jar").disabled);
  let operations = resolve(&prepared, &BTreeMap::new());
  let operation = |path: &str| operations.iter().find(|op| op.path == path).unwrap();
  assert_eq!(operation("mods/a.jar").write, Some(key("a1")));
  assert!(operation("mods/a.jar").final_disabled);
  assert!(!operation("mods/b.jar").final_disabled);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_platform_update_enables_a_mod_the_player_left_alone() {
  let root = instance(&[("mods/a.jar.disabled", "a1")]);
  let installed = vec![BaselineFile::managed("mods/a.jar", key("a1"), true)];
  let mut installed_pack = baseline(&[]);
  installed_pack.files = installed;
  let remote = platform_remote(&[("mods/a.jar", "a2")], &[]);
  let prepared = prepare_with_contents(&root, &installed_pack, &remote, &BTreeMap::new())
    .await
    .unwrap();

  assert_eq!(prepared.variants["mods/a.jar"], false);
  assert!(!entry(&prepared, "mods/a.jar").disabled);
  let operations = resolve(&prepared, &BTreeMap::new());
  assert_eq!(operations.len(), 1);
  assert_eq!(operations[0].write, Some(key("a2")));
  assert!(!operations[0].final_disabled);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_platform_update_keeps_the_state_the_player_chose() {
  // (file the player has, disabled in the pack's old version, disabled in the new one)
  for (disk, was_disabled, now_disabled) in [
    ("mods/a.jar", true, true),
    ("mods/a.jar", true, false),
    ("mods/a.jar.disabled", false, false),
    ("mods/a.jar.disabled", false, true),
  ] {
    let root = instance(&[(disk, "a1")]);
    let mut installed = baseline(&[]);
    installed.files = vec![BaselineFile::managed("mods/a.jar", key("a1"), was_disabled)];
    let new_disabled: &[&str] = if now_disabled { &["mods/a.jar"] } else { &[] };
    let remote = platform_remote(&[("mods/a.jar", "a2")], new_disabled);
    let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
      .await
      .unwrap();

    let player_disabled = disk.ends_with(".disabled");
    assert_eq!(prepared.variants["mods/a.jar"], player_disabled, "{disk}");
    let operations = resolve(&prepared, &BTreeMap::new());
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0].write, Some(key("a2")));
    assert_eq!(operations[0].final_disabled, player_disabled, "{disk}");
    let _ = fs::remove_dir_all(root);
  }
}

/// §7.2: the local-change scan reads the hash cache; the update preview
/// hashes the files itself, so a poisoned or stale entry can never leak
/// into the plan the apply step trusts.
#[tokio::test]
async fn prepare_hashes_the_instance_itself_instead_of_trusting_the_cache() {
  let root = instance(&[("mods/a.jar", "a1")]);
  let installed = baseline(&[("mods/a.jar", "a1")]);
  let remote = remote(&[("mods/a.jar", "a2")]);

  // Prime the cache with a state that does not match the disk: the file is
  // "edited" according to the entry the scan now holds.
  record_states(
    scan_cache(),
    &root,
    &BTreeMap::from([(
      "mods/a.jar".to_string(),
      LocalState::Present(key("a1-edited")),
    )]),
  );
  // The scan trusts the entry while the stat holds...
  assert_eq!(count_local_changes(&root, &installed).await.unwrap(), 1);
  // ...but the preview hashes the file itself: it matches the baseline, so
  // the update is a plain update without a conflict.
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();
  assert!(prepared.diff.conflicts.is_empty());
  assert_eq!(prepared.diff.changes.len(), 1);
  assert_eq!(prepared.diff.changes[0].kind, ChangeKind::Update);
  let _ = fs::remove_dir_all(root);
}

/// The disabled state is settled however the content conflict is answered:
/// keeping the local content still renames the file to the outcome variant,
/// and the baseline records it (§5.2).
async fn prepare_content_conflict(root: &Path) -> Prepared {
  let installed = baseline(&[("mods/a.jar", "a1")]);
  let mut remote = remote(&[("mods/a.jar", "a2")]);
  remote.files[0].disabled = true;
  prepare_with_contents(root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap()
}

fn content_conflict(prepared: &Prepared) -> &Conflict {
  assert_eq!(prepared.diff.conflicts.len(), 1);
  let conflict = &prepared.diff.conflicts[0];
  assert_eq!(conflict.path, "mods/a.jar");
  assert_eq!(conflict.kind, ConflictKind::ModifiedLocallyChangedRemotely);
  assert_eq!(conflict.remote_disabled, Some(true));
  conflict
}

#[tokio::test]
async fn a_kept_local_conflict_still_settles_the_disabled_variant() {
  let root = instance(&[("mods/a.jar", "a1-edited")]);
  let prepared = prepare_content_conflict(&root).await;
  content_conflict(&prepared);
  let entry = prepared
    .next_baseline
    .iter()
    .find(|entry| entry.path == "mods/a.jar")
    .unwrap();
  assert!(entry.is_managed() && entry.disabled);

  let choices = BTreeMap::from([("mods/a.jar".to_string(), ConflictChoice::KeepLocal)]);
  let operations = resolve(&prepared, &choices);
  assert_eq!(operations.len(), 1);
  assert!(operations[0].rename);
  assert_eq!(operations[0].write, None);
  assert!(operations[0].final_disabled);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn an_unanswered_conflict_takes_the_new_version() {
  let root = instance(&[("mods/a.jar", "a1-edited")]);
  let prepared = prepare_content_conflict(&root).await;
  let operations = resolve(&prepared, &BTreeMap::new());
  assert_eq!(operations.len(), 1);
  assert!(!operations[0].rename);
  assert_eq!(operations[0].write, Some(key("a2")));
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_taken_remote_conflict_writes_the_disabled_variant() {
  let root = instance(&[("mods/a.jar", "a1-edited")]);
  let prepared = prepare_content_conflict(&root).await;
  content_conflict(&prepared);
  let entry = prepared
    .next_baseline
    .iter()
    .find(|entry| entry.path == "mods/a.jar")
    .unwrap();
  assert!(entry.is_managed() && entry.disabled);

  let choices = BTreeMap::from([("mods/a.jar".to_string(), ConflictChoice::TakeRemote)]);
  let operations = resolve(&prepared, &choices);
  assert_eq!(operations.len(), 1);
  assert!(!operations[0].rename);
  assert_eq!(operations[0].write, Some(key("a2")));
  assert!(operations[0].final_disabled);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_remanage_conflict_settles_the_disabled_variant_too() {
  let root = instance(&[("mods/a.jar.disabled", "mine")]);
  let mut installed = baseline(&[]);
  installed.files = vec![BaselineFile::dormant("mods/a.jar", Some(key("a1")), true)];
  let mut remote = remote(&[("mods/a.jar", "a2")]);
  remote.files[0].disabled = false;
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();

  assert_eq!(prepared.diff.conflicts.len(), 1);
  let conflict = &prepared.diff.conflicts[0];
  assert_eq!(conflict.kind, ConflictKind::Remanage);
  // The player kept the recorded state, so the remote's enabled one wins.
  assert_eq!(conflict.remote_disabled, Some(false));
  let entry = prepared
    .next_baseline
    .iter()
    .find(|entry| entry.path == "mods/a.jar")
    .unwrap();
  assert!(entry.is_managed() && !entry.disabled);

  let keep = BTreeMap::from([("mods/a.jar".to_string(), ConflictChoice::KeepLocal)]);
  let operations = resolve(&prepared, &keep);
  assert_eq!(operations.len(), 1);
  assert!(operations[0].rename);
  assert!(!operations[0].final_disabled);
  let taken = resolve(
    &prepared,
    &BTreeMap::from([("mods/a.jar".to_string(), ConflictChoice::TakeRemote)]),
  );
  assert_eq!(taken.len(), 1);
  assert_eq!(taken[0].write, Some(key("a2")));
  assert!(!taken[0].final_disabled);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_file_in_the_way_keeps_its_variant_and_records_the_remotes_opinion() {
  // a.jar sits on disk but the modpack never recorded it; the new version
  // ships it, disabled. Never recorded means the local variant wins for the
  // file itself, while the baseline records the remote's opinion (§5.2).
  let root = instance(&[("mods/a.jar", "mine"), ("mods/b.jar", "b1")]);
  let installed = baseline(&[("mods/b.jar", "b1")]);
  let mut remote = remote(&[("mods/a.jar", "a2"), ("mods/b.jar", "b1")]);
  remote.files[0].disabled = true;
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();

  assert_eq!(prepared.diff.conflicts.len(), 1);
  let conflict = &prepared.diff.conflicts[0];
  assert_eq!(conflict.path, "mods/a.jar");
  assert_eq!(conflict.kind, ConflictKind::UnmanagedFileInTheWay);
  assert_eq!(conflict.remote_disabled, Some(false));
  assert_eq!(conflict.local_disabled, Some(false));
  let entry = prepared
    .next_baseline
    .iter()
    .find(|entry| entry.path == "mods/a.jar")
    .unwrap();
  assert!(entry.is_managed() && entry.disabled);

  // The local file already sits at the outcome: keeping it is a plain keep.
  let keep = BTreeMap::from([(conflict.path.clone(), ConflictChoice::KeepLocal)]);
  assert!(resolve(&prepared, &keep).is_empty());
  // Taking the remote writes the new file there too.
  let taken = resolve(
    &prepared,
    &BTreeMap::from([("mods/a.jar".to_string(), ConflictChoice::TakeRemote)]),
  );
  assert_eq!(taken.len(), 1);
  assert_eq!(taken[0].write, Some(key("a2")));
  assert!(!taken[0].final_disabled);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn an_enumerated_path_casefold_matching_the_manifest_keeps_its_spelling() {
  // The installed pack recorded `config/foo.toml`; the disk has it as
  // `config/Foo.toml`. The new version does not ship the file anymore but
  // deletes everything under `config`: the enumeration must find the file
  // once, under the manifest's spelling, and never delete it twice.
  let root = instance(&[("config/Foo.toml", "c1"), ("config/other.toml", "o1")]);
  let installed = baseline(&[("config/foo.toml", "c1")]);
  let mut remote = remote(&[]);
  remote.rules = vec![rule("config", RuleKind::Dir, RuleState::Delete)];
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();

  let changes: BTreeMap<_, _> = prepared
    .diff
    .changes
    .iter()
    .map(|change| (change.path.as_str(), change.kind))
    .collect();
  assert_eq!(changes["config/foo.toml"], ChangeKind::Delete);
  assert_eq!(changes["config/other.toml"], ChangeKind::Delete);
  assert!(!changes.contains_key("config/Foo.toml"));
  assert!(prepared.diff.conflicts.is_empty());
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_dormant_file_differing_only_in_line_endings_updates_without_asking() {
  let root = instance(&[("config/a.properties", "a=1\r\n")]);
  let mut installed = baseline(&[]);
  installed.files = vec![BaselineFile::dormant(
    "config/a.properties",
    Some(key("a=1\n")),
    false,
  )];
  store_base(&root, &installed, "a=1\n");
  let remote = remote(&[("config/a.properties", "a=2\n")]);

  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();

  // ≡B after normalization: the file updates to the new content instead of
  // asking to be managed again (§5.1).
  assert!(prepared.diff.conflicts.is_empty());
  assert_eq!(prepared.diff.changes.len(), 1);
  assert_eq!(prepared.diff.changes[0].path, "config/a.properties");
  assert_eq!(prepared.diff.changes[0].kind, ChangeKind::Update);
  let entry = prepared
    .next_baseline
    .iter()
    .find(|entry| entry.path == "config/a.properties")
    .unwrap();
  assert!(entry.is_managed());
  let _ = fs::remove_dir_all(root);
}

const TEN: &str = "a=1\nb=2\nc=3\nd=4\ne=5\nf=6\ng=7\nh=8\ni=9\nj=10\n";

fn ignore_range(root: &Path, installed: &ModpackBaseline, start: usize, end: usize) {
  let sha1 = installed.files[0].sha1.clone();
  ignores::add(
    root,
    installed,
    &installed.files[0].path,
    &sha1,
    Some(ignores::Region { start, end }),
  )
  .unwrap();
}

#[tokio::test]
async fn ignored_changes_leave_the_local_change_list_and_count() {
  let local = TEN.replace("b=2", "b=20").replace("i=9", "i=90");
  let root = instance(&[("config/a.toml", &local)]);
  let installed = baseline(&[("config/a.toml", TEN)]);
  store_base(&root, &installed, TEN);
  assert_eq!(count_local_changes(&root, &installed).await.unwrap(), 1);

  ignore_range(&root, &installed, 1, 2);
  let changes = local_changes(&root, &installed, true).await.unwrap();
  assert_eq!(changes.len(), 1);
  let hunks = changes[0].hunks.as_ref().unwrap();
  assert_eq!(hunks.len(), 1);
  assert_eq!(hunks[0].edits.len(), 1);
  assert_eq!((hunks[0].edits[0].start, hunks[0].edits[0].end), (8, 9));

  ignore_range(&root, &installed, 8, 9);
  assert_eq!(count_local_changes(&root, &installed).await.unwrap(), 0);
  assert!(local_changes(&root, &installed, true)
    .await
    .unwrap()
    .is_empty());

  ignores::undo(
    &root,
    &installed,
    "config/a.toml",
    Some(ignores::Region { start: 8, end: 9 }),
  )
  .unwrap();
  assert_eq!(count_local_changes(&root, &installed).await.unwrap(), 1);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_whole_file_ignore_hides_the_file_and_an_edited_record_is_dropped() {
  let root = instance(&[("config/a.toml", "x=2\n"), ("mods/a.jar", "edited")]);
  let installed = baseline(&[("config/a.toml", "x=1\n"), ("mods/a.jar", "orig")]);
  for file in &installed.files {
    ignores::add(&root, &installed, &file.path, &file.sha1, None).unwrap();
  }
  assert_eq!(count_local_changes(&root, &installed).await.unwrap(), 0);
  // A baseline whose installed content moved no longer matches the record.
  let moved = baseline(&[("config/a.toml", "x=9\n"), ("mods/a.jar", "orig")]);
  assert_eq!(count_local_changes(&root, &moved).await.unwrap(), 1);
  // A range of a file without a kept text cannot be recorded.
  let sha1 = installed.files[1].sha1.clone();
  assert_eq!(
    ignores::add(
      &root,
      &installed,
      "mods/a.jar",
      &sha1,
      Some(ignores::Region { start: 0, end: 1 })
    ),
    Err(ignores::IgnoreError::Mismatch)
  );
  let _ = fs::remove_dir_all(root);
}

fn ignore_whole(root: &Path, installed: &ModpackBaseline) {
  let file = &installed.files[0];
  ignores::add(root, installed, &file.path, &file.sha1, None).unwrap();
}

fn planned_change<'a>(prepared: &'a Prepared, path: &str) -> &'a FileChange {
  prepared
    .diff
    .changes
    .iter()
    .chain(&prepared.diff.auto_merged)
    .find(|change| change.path == path)
    .unwrap()
}

#[tokio::test]
async fn a_whole_file_ignore_restores_changed_and_unchanged_remote_files() {
  for remote_text in ["a=3\n", "a=1\n"] {
    let root = instance(&[("config/a.toml", "a=2\n")]);
    let installed = baseline(&[("config/a.toml", "a=1\n")]);
    ignore_whole(&root, &installed);
    let remote = remote(&[("config/a.toml", remote_text)]);
    let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
      .await
      .unwrap();

    assert!(prepared.diff.conflicts.is_empty());
    let change = planned_change(&prepared, "config/a.toml");
    assert_eq!(change.kind, ChangeKind::Update);
    assert_eq!(change.remote, Some(key(remote_text)));
    assert!(change.restored);
    assert!(!prepared.merged_contents.contains_key("config/a.toml"));
    assert!(ignores::plan_update(&root, &prepared, &remote)
      .unwrap()
      .to
      .files
      .is_empty());
    let _ = fs::remove_dir_all(root);
  }
}

#[tokio::test]
async fn a_whole_file_ignore_reinstalls_a_deleted_file() {
  let root = instance(&[]);
  let installed = baseline(&[("mods/a.jar", "a1")]);
  ignore_whole(&root, &installed);
  let remote = remote(&[("mods/a.jar", "a1")]);
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();

  assert!(prepared.diff.conflicts.is_empty());
  let change = planned_change(&prepared, "mods/a.jar");
  assert_eq!(change.kind, ChangeKind::Update);
  assert!(change.restored);
  assert_eq!(
    resolve(&prepared, &BTreeMap::new())[0].write,
    Some(key("a1"))
  );
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_whole_file_ignore_restores_the_manifest_disabled_state() {
  let root = instance(&[("mods/a.jar.disabled", "a1")]);
  let installed = baseline(&[("mods/a.jar", "a1")]);
  ignore_whole(&root, &installed);
  let remote = remote(&[("mods/a.jar", "a1")]);
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();

  let change = planned_change(&prepared, "mods/a.jar");
  assert_eq!(change.kind, ChangeKind::Enable);
  assert!(change.restored);
  let operations = resolve(&prepared, &BTreeMap::new());
  assert_eq!(operations.len(), 1);
  assert!(operations[0].rename && !operations[0].final_disabled);
  assert!(!prepared.next_baseline[0].disabled);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_whole_file_ignore_still_deletes_or_retires_with_the_manifest() {
  let root = instance(&[("config/a.toml", "a=2\n")]);
  let installed = baseline(&[("config/a.toml", "a=1\n")]);
  ignore_whole(&root, &installed);
  let removed = remote(&[]);
  let prepared = prepare_with_contents(&root, &installed, &removed, &BTreeMap::new())
    .await
    .unwrap();
  assert!(prepared.diff.conflicts.is_empty());
  assert_eq!(prepared.diff.changes[0].kind, ChangeKind::Delete);
  assert!(!prepared.diff.changes[0].restored);
  assert!(ignores::plan_update(&root, &prepared, &removed)
    .unwrap()
    .to
    .is_empty());
  let _ = fs::remove_dir_all(&root);

  for once in [false, true] {
    let root = instance(&[("config/a.toml", "a=2\n")]);
    let installed = baseline(&[("config/a.toml", "a=1\n")]);
    ignore_whole(&root, &installed);
    let remote = if once {
      let mut remote = remote(&[("config/a.toml", "a=3\n")]);
      remote.files[0].once = true;
      remote
    } else {
      remote_with_rules(
        &[],
        vec![rule("config/a.toml", RuleKind::File, RuleState::Ignore)],
      )
    };
    let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
      .await
      .unwrap();
    assert!(prepared.diff.conflicts.is_empty());
    assert_eq!(prepared.diff.changes.len(), 1);
    assert_eq!(prepared.diff.changes[0].kind, ChangeKind::Retire);
    assert!(resolve(&prepared, &BTreeMap::new()).is_empty());
    assert!(ignores::plan_update(&root, &prepared, &remote)
      .unwrap()
      .to
      .files
      .is_empty());
    let _ = fs::remove_dir_all(root);
  }
}

#[tokio::test]
async fn ignored_spots_restore_before_deciding_and_change_the_plan_hash() {
  let local = TEN.replace("b=2", "b=20");
  let remote_text = TEN.replace("b=2", "b=22");
  let root = instance(&[("config/a.toml", &local)]);
  let installed = baseline(&[("config/a.toml", TEN)]);
  store_base(&root, &installed, TEN);
  let remote = remote(&[("config/a.toml", &remote_text)]);
  let contents = BTreeMap::from([(
    "config/a.toml".to_string(),
    remote_text.clone().into_bytes(),
  )]);
  let plain = prepare_with_contents(&root, &installed, &remote, &contents)
    .await
    .unwrap();
  assert_eq!(plain.diff.conflicts.len(), 1);

  ignore_range(&root, &installed, 1, 2);
  let restored = prepare_with_contents(&root, &installed, &remote, &contents)
    .await
    .unwrap();
  assert!(restored.diff.conflicts.is_empty());
  let change = planned_change(&restored, "config/a.toml");
  assert_eq!(change.remote, Some(key(&remote_text)));
  assert!(change.restored);
  assert!(!restored.merged_contents.contains_key("config/a.toml"));
  assert_ne!(plain.plan_hash, restored.plan_hash);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn ignored_spots_restore_only_their_lines_before_an_auto_merge() {
  let local = TEN.replace("b=2", "b=20").replace("d=4", "d=40");
  let remote_text = TEN.replace("i=9", "i=99");
  let root = instance(&[("config/a.toml", &local)]);
  let installed = baseline(&[("config/a.toml", TEN)]);
  store_base(&root, &installed, TEN);
  ignore_range(&root, &installed, 1, 2);
  let remote = remote(&[("config/a.toml", &remote_text)]);
  let contents = BTreeMap::from([(
    "config/a.toml".to_string(),
    remote_text.clone().into_bytes(),
  )]);
  let prepared = prepare_with_contents(&root, &installed, &remote, &contents)
    .await
    .unwrap();

  assert!(prepared.diff.conflicts.is_empty());
  assert_eq!(prepared.diff.auto_merged.len(), 1);
  assert!(prepared.diff.auto_merged[0].restored);
  let merged = String::from_utf8(prepared.merged_contents["config/a.toml"].clone()).unwrap();
  assert!(merged.contains("b=2\n") && !merged.contains("b=20"));
  assert!(merged.contains("d=40") && merged.contains("i=99"));
  assert!(ignores::plan_update(&root, &prepared, &remote)
    .unwrap()
    .to
    .files
    .is_empty());
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn ignored_spots_write_lprime_with_local_line_endings_when_remote_is_unchanged() {
  let local = TEN
    .replace("b=2", "b=20")
    .replace("d=4", "d=40")
    .replace('\n', "\r\n");
  let root = instance(&[("config/a.toml", &local)]);
  let installed = baseline(&[("config/a.toml", TEN)]);
  store_base(&root, &installed, TEN);
  ignore_range(&root, &installed, 1, 2);
  let remote = remote(&[("config/a.toml", TEN)]);
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();

  assert!(prepared.diff.conflicts.is_empty());
  let change = planned_change(&prepared, "config/a.toml");
  assert_eq!(change.kind, ChangeKind::Update);
  assert_eq!(change.remote, Some(key(TEN)));
  assert!(change.restored);
  let expected = TEN
    .replace("d=4", "d=40")
    .replace('\n', "\r\n")
    .into_bytes();
  assert_eq!(prepared.merged_contents["config/a.toml"], expected);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn ignored_spots_leave_unignored_conflicts_and_removed_file_choices() {
  let local = TEN.replace("b=2", "b=20").replace("d=4", "d=40");
  let remote_text = TEN.replace("d=4", "d=44");
  let root = instance(&[("config/a.toml", &local)]);
  let installed = baseline(&[("config/a.toml", TEN)]);
  store_base(&root, &installed, TEN);
  ignore_range(&root, &installed, 1, 2);
  let changed = remote(&[("config/a.toml", &remote_text)]);
  let contents = BTreeMap::from([("config/a.toml".to_string(), remote_text.into_bytes())]);
  let prepared = prepare_with_contents(&root, &installed, &changed, &contents)
    .await
    .unwrap();

  assert_eq!(prepared.diff.conflicts.len(), 1);
  assert!(!prepared.diff.conflicts[0].hunks.is_empty());
  let local_source = &prepared.conflict_sources["config/a.toml"].1;
  let local_source = String::from_utf8(local_source.clone()).unwrap();
  assert!(local_source.contains("b=2\n") && !local_source.contains("b=20"));
  assert!(local_source.contains("d=40"));
  let mut choices = BTreeMap::from([("config/a.toml#0".to_string(), ConflictChoice::KeepLocal)]);
  let merged =
    crate::instance::modpack_update::resolution::selected_hunk_contents(&prepared, &mut choices)
      .unwrap();
  let merged = String::from_utf8(merged["config/a.toml"].clone()).unwrap();
  assert!(merged.contains("b=2\n") && !merged.contains("b=20"));
  assert!(merged.contains("d=40"));
  let _ = fs::remove_dir_all(&root);

  let root = instance(&[("config/a.toml", &local)]);
  store_base(&root, &installed, TEN);
  ignore_range(&root, &installed, 1, 2);
  let removed = remote(&[]);
  let prepared = prepare_with_contents(&root, &installed, &removed, &BTreeMap::new())
    .await
    .unwrap();
  assert_eq!(prepared.diff.conflicts.len(), 1);
  assert_eq!(
    prepared.diff.conflicts[0].kind,
    ConflictKind::ModifiedLocallyRemovedRemotely
  );
  let mut choices = BTreeMap::from([("config/a.toml".to_string(), ConflictChoice::KeepLocal)]);
  let operations = resolve(&prepared, &choices);
  assert_eq!(operations.len(), 1);
  assert_eq!(operations[0].write, None);
  assert!(operations[0].write_local);
  let contents =
    crate::instance::modpack_update::resolution::selected_hunk_contents(&prepared, &mut choices)
      .unwrap();
  let restored = String::from_utf8(contents["config/a.toml"].clone()).unwrap();
  assert!(restored.contains("b=2\n") && !restored.contains("b=20"));
  assert!(restored.contains("d=40"));
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn ignored_spots_equivalent_to_base_are_deleted_when_remote_drops_the_file() {
  let local = TEN.replace("b=2", "b=20");
  let root = instance(&[("config/a.toml", &local)]);
  let installed = baseline(&[("config/a.toml", TEN)]);
  store_base(&root, &installed, TEN);
  ignore_range(&root, &installed, 1, 2);
  let remote = remote(&[]);
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();

  assert!(prepared.diff.conflicts.is_empty());
  assert_eq!(prepared.diff.changes.len(), 1);
  assert_eq!(prepared.diff.changes[0].kind, ChangeKind::Delete);
  assert!(!prepared.diff.changes[0].restored);
  let update = ignores::plan_update(&root, &prepared, &remote).unwrap();
  assert!(update.from.files.contains_key("config/a.toml"));
  assert!(update.to.is_empty());
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn ignored_added_files_are_replaced_only_when_the_new_content_differs() {
  let root = instance(&[
    ("mods/mine.jar", "mine"),
    ("mods/same.jar", "same"),
    ("mods/other.jar", "other"),
  ]);
  let installed = baseline(&[]);
  let current = crate::instance::modpack_update::release::Release::from_baseline(&installed, "1");
  for path in ["mods/mine.jar", "mods/same.jar", "mods/other.jar"] {
    ignores::add_added(&root, &installed, &current, path).unwrap();
  }
  let remote = remote(&[("mods/mine.jar", "new"), ("mods/same.jar", "same")]);
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();

  assert!(prepared.diff.conflicts.is_empty());
  assert_eq!(prepared.diff.changes.len(), 1);
  let change = planned_change(&prepared, "mods/mine.jar");
  assert_eq!(change.kind, ChangeKind::Add);
  assert_eq!(change.remote, Some(key("new")));
  assert!(change.restored);
  let update = ignores::plan_update(&root, &prepared, &remote).unwrap();
  assert_eq!(update.to.files.len(), 0);
  assert_eq!(
    update.to.added.into_iter().collect::<Vec<_>>(),
    vec!["mods/other.jar".to_string()]
  );
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn an_ignored_added_file_follows_a_delete_rule_and_its_record_is_consumed() {
  let root = instance(&[("mods/mine.jar", "mine")]);
  let installed = baseline(&[]);
  let current = crate::instance::modpack_update::release::Release::from_baseline(&installed, "1");
  ignores::add_added(&root, &installed, &current, "mods/mine.jar").unwrap();
  let remote = remote_with_rules(&[], vec![rule("mods", RuleKind::Dir, RuleState::Delete)]);
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();

  assert!(prepared.diff.conflicts.is_empty());
  assert_eq!(prepared.diff.changes.len(), 1);
  assert_eq!(prepared.diff.changes[0].kind, ChangeKind::Delete);
  assert!(!prepared.diff.changes[0].restored);
  assert!(ignores::plan_update(&root, &prepared, &remote)
    .unwrap()
    .to
    .is_empty());
  let _ = fs::remove_dir_all(root);
}

fn assert_one_spelling(prepared: &Prepared, operations: &[Operation], expected: &str) {
  let folded = expected.to_lowercase();
  let spellings: BTreeSet<&str> = prepared
    .diff
    .changes
    .iter()
    .map(|change| change.path.as_str())
    .chain(prepared.diff.conflicts.iter().map(|c| c.path.as_str()))
    .chain(operations.iter().map(|op| op.path.as_str()))
    .filter(|path| path.to_lowercase() == folded)
    .collect();
  assert!(
    spellings.iter().all(|path| *path == expected),
    "{spellings:?}"
  );
  let baselines: Vec<_> = prepared
    .next_baseline
    .iter()
    .filter(|file| file.path.to_lowercase() == folded)
    .collect();
  assert_eq!(baselines.len(), 1);
  assert_eq!(baselines[0].path, expected);
}

#[tokio::test]
async fn a_case_only_rename_with_the_same_content_changes_nothing() {
  let root = instance(&[("config/Quests/FlamingIdiots.json", "q1")]);
  let baseline = baseline(&[("config/Quests/FlamingIdiots.json", "q1")]);
  let remote = remote(&[("config/Quests/Flamingidiots.json", "q1")]);

  let prepared = prepare_with_contents(&root, &baseline, &remote, &BTreeMap::new())
    .await
    .unwrap();

  assert!(prepared.diff.is_empty());
  let operations = resolve(&prepared, &BTreeMap::new());
  assert!(operations.is_empty());
  assert_one_spelling(&prepared, &operations, "config/Quests/Flamingidiots.json");
  assert!(root.join("config/Quests/FlamingIdiots.json").is_file());
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_case_only_rename_with_new_content_is_one_update_at_the_remote_spelling() {
  let root = instance(&[("config/Quests/FlamingIdiots.json", "q1")]);
  let baseline = baseline(&[("config/Quests/FlamingIdiots.json", "q1")]);
  let remote = remote(&[("config/Quests/Flamingidiots.json", "q2")]);

  let prepared = prepare_with_contents(&root, &baseline, &remote, &BTreeMap::new())
    .await
    .unwrap();

  assert!(prepared.diff.conflicts.is_empty());
  assert_eq!(prepared.diff.changes.len(), 1);
  assert_eq!(prepared.diff.changes[0].kind, ChangeKind::Update);
  let operations = resolve(&prepared, &BTreeMap::new());
  assert_eq!(operations.len(), 1);
  assert_eq!(operations[0].path, "config/Quests/Flamingidiots.json");
  assert_eq!(operations[0].write, Some(key("q2")));
  assert_one_spelling(&prepared, &operations, "config/Quests/Flamingidiots.json");
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_locally_edited_case_renamed_file_is_one_conflict_at_the_remote_spelling() {
  let root = instance(&[("config/Quests/FlamingIdiots.json", "q1-edited")]);
  let baseline = baseline(&[("config/Quests/FlamingIdiots.json", "q1")]);
  let remote = remote(&[("config/Quests/Flamingidiots.json", "q2")]);

  let prepared = prepare_with_contents(&root, &baseline, &remote, &BTreeMap::new())
    .await
    .unwrap();

  assert!(prepared.diff.changes.is_empty());
  assert_eq!(prepared.diff.conflicts.len(), 1);
  let conflict = &prepared.diff.conflicts[0];
  assert_eq!(conflict.path, "config/Quests/Flamingidiots.json");
  assert_eq!(conflict.kind, ConflictKind::ModifiedLocallyChangedRemotely);
  assert_eq!(conflict.baseline, Some(key("q1")));
  assert_eq!(conflict.local, Some(key("q1-edited")));

  let take = BTreeMap::from([(conflict.path.clone(), ConflictChoice::TakeRemote)]);
  let operations = resolve(&prepared, &take);
  assert_eq!(operations.len(), 1);
  assert_eq!(operations[0].path, "config/Quests/Flamingidiots.json");
  assert_eq!(operations[0].write, Some(key("q2")));
  assert_one_spelling(&prepared, &operations, "config/Quests/Flamingidiots.json");

  let keep_choice = BTreeMap::from([(conflict.path.clone(), ConflictChoice::KeepLocal)]);
  let keep = resolve(&prepared, &keep_choice);
  assert!(keep.iter().all(|op| op.write.is_none()));
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_directory_case_rename_is_one_update_per_file() {
  let root = instance(&[
    ("config/Quests/Foo-x/a.json", "a1"),
    ("config/Quests/Foo-x/b.json", "b1"),
  ]);
  let baseline = baseline(&[
    ("config/Quests/Foo-x/a.json", "a1"),
    ("config/Quests/Foo-x/b.json", "b1"),
  ]);
  let remote = remote(&[
    ("config/Quests/foo-x/a.json", "a2"),
    ("config/Quests/foo-x/b.json", "b1"),
  ]);

  let prepared = prepare_with_contents(&root, &baseline, &remote, &BTreeMap::new())
    .await
    .unwrap();

  assert!(prepared.diff.conflicts.is_empty());
  assert_eq!(prepared.diff.changes.len(), 1);
  let operations = resolve(&prepared, &BTreeMap::new());
  assert_eq!(operations.len(), 1);
  assert_eq!(operations[0].path, "config/Quests/foo-x/a.json");
  assert_one_spelling(&prepared, &operations, "config/Quests/foo-x/a.json");
  assert_one_spelling(&prepared, &operations, "config/Quests/foo-x/b.json");
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn an_ignored_added_file_is_otherwise_left_alone_with_its_record() {
  let root = instance(&[("mods/mine.jar", "mine")]);
  let installed = baseline(&[]);
  let current = crate::instance::modpack_update::release::Release::from_baseline(&installed, "1");
  ignores::add_added(&root, &installed, &current, "mods/mine.jar").unwrap();
  let remote = remote(&[]);
  let prepared = prepare_with_contents(&root, &installed, &remote, &BTreeMap::new())
    .await
    .unwrap();

  assert!(prepared.diff.is_empty());
  assert!(ignores::plan_update(&root, &prepared, &remote).is_none());
  assert!(root.join("mods/mine.jar").is_file());
  let _ = fs::remove_dir_all(root);
}
