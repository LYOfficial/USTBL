use super::*;
use crate::instance::campus_api::{
  campus_project_queryable, error_detail, is_project_gone_detail, PROJECT_GONE_DETAIL,
};
use crate::instance::models::misc::{ModLoaderType, OriginPlatform};

fn origin_at(version_id: &str) -> InstanceOrigin {
  InstanceOrigin {
    platform: OriginPlatform::Campus,
    project_id: "p".into(),
    version_id: version_id.into(),
    game_version: "1.21.1".into(),
    loader_type: ModLoaderType::Fabric,
    follow: true,
    pack_format: None,
  }
}

fn line(id: i64, version_number: &str, game_version: &str, loader_type: &str) -> CampusLine {
  CampusLine {
    id,
    version_number: version_number.into(),
    game_version: game_version.into(),
    loader_type: loader_type.into(),
  }
}

#[test]
fn line_status_tells_current_newer_and_gone_apart() {
  let lines = vec![
    line(7, "1.2.0", "1.21.1", "fabric"),
    line(9, "3.0.0", "1.20.1", "forge"),
  ];
  // The followed version is the line's newest: up to date.
  assert_eq!(
    campus_line_status(&lines, &origin_at("7")),
    CampusLineStatus::Current
  );
  // Any other version of the line is an update.
  assert_eq!(
    campus_line_status(&lines, &origin_at("5")),
    CampusLineStatus::Newer {
      id: 7,
      version_number: "1.2.0".into(),
    }
  );
  // No line matches this game version / loader pair.
  let mut other = origin_at("7");
  other.game_version = "1.19.4".into();
  assert_eq!(
    campus_line_status(&lines, &other),
    CampusLineStatus::LineGone
  );
  // The loader slug matches case-insensitively (the platform stores lower).
  let lines = vec![line(7, "1.2.0", "1.21.1", "Fabric")];
  assert_eq!(
    campus_line_status(&lines, &origin_at("7")),
    CampusLineStatus::Current
  );
  // A loader without a slug (LiteLoader, Quilt) never has a line.
  let mut quilt = origin_at("7");
  quilt.loader_type = ModLoaderType::Quilt;
  assert_eq!(
    campus_line_status(&lines, &quilt),
    CampusLineStatus::LineGone
  );
}

#[test]
fn only_the_exact_404_detail_confirms_deletion() {
  let gone = Value::String(PROJECT_GONE_DETAIL.into());
  let line_gone = Value::String("该版本线尚未发布".into());
  let not_found = Value::String("Not Found".into());
  assert!(is_project_gone_detail(404, Some(&gone)));
  // Any other 404 (reverse proxy, "该版本线尚未发布") is not a deletion.
  assert!(!is_project_gone_detail(404, Some(&line_gone)));
  assert!(!is_project_gone_detail(404, Some(&not_found)));
  assert!(!is_project_gone_detail(404, None));
  assert!(!is_project_gone_detail(404, Some(&Value::Null)));
  // No other status counts, not even with the exact detail.
  assert!(!is_project_gone_detail(500, Some(&gone)));
  assert!(!is_project_gone_detail(200, Some(&gone)));
}

#[test]
fn any_non_empty_project_ref_is_queried() {
  // Install and publish both store the slug; the platform also accepts ids.
  assert!(campus_project_queryable("gtnh"));
  assert!(campus_project_queryable("24"));
  assert!(!campus_project_queryable(""));
}

#[test]
fn a_404_with_another_detail_is_not_a_deletion() {
  // The exact detail is the deletion proof; anything else keeps the line.
  let body = serde_json::json!({"detail": "Not Found"});
  assert!(!is_project_gone_detail(404, error_detail(Some(&body))));
  let gone = serde_json::json!({"detail": PROJECT_GONE_DETAIL});
  assert!(is_project_gone_detail(404, error_detail(Some(&gone))));
}
