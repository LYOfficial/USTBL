use super::*;

use crate::instance::modpack::publish::outcome::tests::instance_dir;
use crate::instance::modpack::sync::remote::{RuleKind, RuleState};

#[test]
fn native_cleanroom_publications_respect_the_installers_supported_by_the_launcher() {
  use ModLoaderType::{Cleanroom, Forge};
  assert_eq!(
    publish_loader_slug("1.12.2", Cleanroom, "0.6.13-alpha").unwrap(),
    "cleanroom"
  );
  assert!(publish_loader_slug("1.12.2", Cleanroom, "0.7.0-alpha").is_err());
  assert!(publish_loader_slug("1.20.1", Cleanroom, "0.6.13-alpha").is_err());
  assert_eq!(
    publish_loader_slug("1.12.2", Forge, "14.23.5.2864").unwrap(),
    "forge"
  );
}

#[test]
fn publish_diff_inputs_are_rejected_before_filesystem_access() {
  let sha1 = "a".repeat(40);
  assert!(!valid_publish_diff_inputs(
    "../config/a.cfg",
    &sha1,
    "1",
    "project"
  ));
  assert!(!valid_publish_diff_inputs(
    "config/a.cfg",
    "../base",
    "1",
    "project"
  ));
  assert!(!valid_publish_diff_inputs(
    "config/a.cfg",
    &sha1,
    "1x",
    "project"
  ));
  assert!(!valid_publish_diff_inputs(
    "config/a.cfg",
    &sha1,
    "1",
    "bad/project"
  ));
  assert!(valid_publish_diff_inputs(
    "config/a.cfg",
    &sha1,
    "1",
    "project_name-2"
  ));
}

fn picked(path: &str) -> PublishFile {
  PublishFile {
    path: path.into(),
    disabled: false,
    once: false,
  }
}

#[tokio::test]
async fn selection_is_hashed_and_cannot_escape_the_instance() {
  let root = instance_dir(&[("config/a.toml", "hello")]);

  let hashed = hash_selection(&root, &[picked("config/a.toml")], |_| {})
    .await
    .unwrap();
  assert_eq!(hashed[0].key.size, 5);
  assert_eq!(
    hashed[0].key.sha1,
    "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d"
  );

  assert!(hash_selection(&root, &[picked("../outside")], |_| {})
    .await
    .is_err());
  assert!(hash_selection(&root, &[picked("missing.txt")], |_| {})
    .await
    .is_err());
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn hashing_reports_progress_and_preserves_selection_order() {
  let root = instance_dir(&[("config/a.toml", "a"), ("config/b.toml", "bb")]);
  let selected = vec![picked("config/b.toml"), picked("config/a.toml")];
  let mut progress = Vec::new();

  let hashed = hash_selection(&root, &selected, |done| progress.push(done))
    .await
    .unwrap();

  assert_eq!(progress, [1, 2]);
  let paths: Vec<_> = hashed.into_iter().map(|file| file.path).collect();
  assert_eq!(paths, ["config/b.toml", "config/a.toml"]);
  let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_disabled_mod_is_hashed_from_its_disabled_file_and_both_variants_are_refused() {
  let root = instance_dir(&[("mods/a.jar.disabled", "off"), ("mods/b.jar", "on")]);
  let off = PublishFile {
    path: "mods/a.jar".into(),
    disabled: true,
    once: true,
  };
  let hashed = hash_selection(&root, &[off], |_| {}).await.unwrap();
  assert_eq!(hashed[0].path, "mods/a.jar");
  assert_eq!(hashed[0].key.size, 3);
  assert!(hashed[0].disabled && hashed[0].once);

  // Both variants on disk: neither is picked silently.
  fs::write(root.join("mods/b.jar.disabled"), "x").unwrap();
  assert!(hash_selection(&root, &[picked("mods/b.jar")], |_| {})
    .await
    .is_err());
  // Only mods can ship disabled.
  let config = PublishFile {
    path: "config/a.toml".into(),
    disabled: true,
    once: false,
  };
  assert!(hash_selection(&root, &[config], |_| {}).await.is_err());
  let _ = fs::remove_dir_all(root);
}

#[test]
fn duplicate_entries_are_refused_case_folded() {
  assert!(reject_duplicates(&[picked("mods/a.jar"), picked("mods/b.jar")]).is_ok());
  assert!(reject_duplicates(&[picked("mods/a.jar"), picked("Mods/A.jar")]).is_err());
}

#[test]
fn the_previous_release_keeps_flags_and_rules_as_published() {
  let manifest = serde_json::json!({
    "format": "ustbl.modpack/3",
    "files": [
      { "path": "mods/a.jar", "sha1": "a", "size": 1, "disabled": true },
      { "path": "config/x.toml", "sha1": "b", "size": 1, "once": true },
      { "path": "options.txt", "sha1": "c", "size": 1 }
    ],
    "rules": [
      { "path": "config/cache", "kind": "dir", "state": "ignore" },
      { "path": "mods/gone.jar", "kind": "file", "state": "delete" }
    ]
  });
  let release = previous_release_of(&manifest).unwrap();
  let flags: Vec<_> = release.files.iter().map(|f| (f.disabled, f.once)).collect();
  assert_eq!(flags, [(true, false), (false, true), (false, false)]);
  assert_eq!(release.rules.len(), 2);
  assert_eq!(release.rules[0].path, "config/cache");
  assert_eq!(release.rules[1].kind, RuleKind::File);
  assert_eq!(release.rules[1].state, RuleState::Delete);
  let out = serde_json::to_value(&release).unwrap();
  assert_eq!(out["files"][0]["disabled"], true);
  assert_eq!(out["rules"][0]["state"], "ignore");
}

#[test]
fn a_recommendation_keeps_the_project_and_the_recommended_line() {
  let body = serde_json::json!({
    "slot": "recommended",
    "project": {
      "id": 1, "slug": "gtnh", "name": "GTNH", "summary": "",
      "lines": [{ "id": 7, "game_version": "1.7.10", "loader_type": "forge",
                  "loader_version": "10.13.4.1614", "version_number": "2.8.0" }]
    },
    "version": { "id": 7, "project_id": 1, "game_version": "1.7.10", "loader_type": "forge",
                 "loader_version": "10.13.4.1614", "version_number": "2.8.0",
                 "changelog": "", "manifest": {} }
  });
  let parsed: CampusRecommendation = serde_json::from_value(body).unwrap();
  let out = serde_json::to_value(&parsed).unwrap();
  assert_eq!(out["slot"], "recommended");
  assert_eq!(out["platform"], "campus");
  assert_eq!(out["project"]["slug"], "gtnh");
  assert_eq!(out["line"]["gameVersion"], "1.7.10");
  assert_eq!(out["line"]["versionNumber"], "2.8.0");
}

#[test]
fn a_listed_line_carries_its_changelog_when_the_platform_sends_one() {
  let body = serde_json::json!([{
    "id": 1, "slug": "gtnh", "name": "GTNH", "summary": "",
    "lines": [
      { "id": 7, "game_version": "1.7.10", "loader_type": "forge",
        "loader_version": "10.13.4.1614", "version_number": "2.8.0",
        "changelog": "修复崩溃\n更新模组" },
      // An older platform has no changelog on the listing.
      { "id": 8, "game_version": "1.12.2", "loader_type": "forge",
        "loader_version": "14.23.5.2860", "version_number": "1.0.0" }
    ]
  }]);
  let parsed: Vec<CampusProject> = serde_json::from_value(body).unwrap();
  let out = serde_json::to_value(&parsed).unwrap();
  assert_eq!(out[0]["lines"][0]["changelog"], "修复崩溃\n更新模组");
  assert!(out[0]["lines"][1]["changelog"].is_null());
}

#[test]
fn a_recommendation_can_point_at_another_platform() {
  let body = serde_json::json!({
    "slot": "recommended", "platform": "modrinth", "project_ref": "UCpApD3P",
    "game_version": "1.21.11", "loader_type": "fabric",
    "project": null, "version": null
  });
  let parsed: CampusRecommendation = serde_json::from_value(body).unwrap();
  let out = serde_json::to_value(&parsed).unwrap();
  assert_eq!(out["platform"], "modrinth");
  assert_eq!(out["projectRef"], "UCpApD3P");
  assert_eq!(out["gameVersion"], "1.21.11");
  assert_eq!(out["loaderType"], "fabric");
  assert!(out["project"].is_null());
  assert!(out["line"].is_null());
}
