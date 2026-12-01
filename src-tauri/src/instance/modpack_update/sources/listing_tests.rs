use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn project(id: i64, slug: &str, version: i64) -> CampusProject {
  CampusProject {
    id,
    slug: slug.into(),
    lines: vec![CampusLine {
      id: version,
      version_number: format!("v{version}"),
      game_version: "1.21.1".into(),
      loader_type: "fabric".into(),
    }],
  }
}

fn primed(projects: Vec<CampusProject>) -> CampusListing {
  let listing = CampusListing::default();
  listing.store(projects);
  listing
}

/// A `single` request that counts its calls and answers `answer`.
fn counted(
  calls: &AtomicUsize,
  answer: Option<CampusProject>,
) -> impl FnOnce() -> std::future::Ready<USTBLResult<Option<CampusProject>>> + '_ {
  move || {
    calls.fetch_add(1, Ordering::SeqCst);
    std::future::ready(Ok(answer))
  }
}

#[test]
fn listed_project_is_found_by_slug_or_numeric_id() {
  let projects = vec![project(3, "gtnh", 30), project(24, "pixel", 40)];
  assert_eq!(find_listed_project(&projects, "gtnh").unwrap().id, 3);
  assert_eq!(find_listed_project(&projects, "24").unwrap().slug, "pixel");
  assert!(find_listed_project(&projects, "missing").is_none());
  assert!(find_listed_project(&projects, "25").is_none());
  assert!(find_listed_project(&projects, "").is_none());
  // Like the platform's `isdigit` + `int(ref)`, leading zeros are the same id.
  assert_eq!(find_listed_project(&projects, "03").map(|p| p.id), Some(3));
}

#[tokio::test]
async fn every_listed_project_is_answered_without_a_request() {
  let listing = primed(vec![project(3, "gtnh", 30), project(24, "pixel", 40)]);
  let calls = AtomicUsize::new(0);
  for project_ref in ["gtnh", "pixel", "3", "24"] {
    let found = resolve_light_check_project(&listing, project_ref, counted(&calls, None))
      .await
      .unwrap();
    assert!(found.is_some(), "{project_ref}");
  }
  assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_project_missing_from_the_listing_asks_on_its_own() {
  let listing = primed(vec![project(3, "gtnh", 30)]);
  let calls = AtomicUsize::new(0);
  // Hidden from the listing (no published line yet) but still there.
  let hidden = resolve_light_check_project(
    &listing,
    "draft",
    counted(&calls, Some(project(9, "draft", 90))),
  )
  .await
  .unwrap();
  assert_eq!(hidden.unwrap().id, 9);
  assert_eq!(calls.load(Ordering::SeqCst), 1);
  // The listed one still costs nothing.
  resolve_light_check_project(&listing, "gtnh", counted(&calls, None))
    .await
    .unwrap();
  assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_single_404_still_means_deleted() {
  let listing = primed(vec![project(3, "gtnh", 30)]);
  let calls = AtomicUsize::new(0);
  // `None` is what the per-project request returns for the deletion proof.
  let gone = resolve_light_check_project(&listing, "removed", counted(&calls, None))
    .await
    .unwrap();
  assert!(gone.is_none());
  assert_eq!(calls.load(Ordering::SeqCst), 1);
  // The single request's errors pass through unchanged.
  let failed = resolve_light_check_project(&listing, "removed", || {
    std::future::ready(Err(USTBLError("boom".into())))
  })
  .await;
  assert_eq!(failed.unwrap_err().0, "boom");
}

#[tokio::test]
async fn a_failed_listing_request_falls_back_to_each_project() {
  let listing = CampusListing::default();
  let primed_ok = prime_campus_listing_with(&listing, || {
    std::future::ready(Err(USTBLError("network".into())))
  })
  .await;
  assert!(!primed_ok);
  let calls = AtomicUsize::new(0);
  for project_ref in ["gtnh", "pixel"] {
    resolve_light_check_project(
      &listing,
      project_ref,
      counted(&calls, Some(project(1, project_ref, 1))),
    )
    .await
    .unwrap();
  }
  assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_failed_refresh_drops_the_older_listing() {
  let listing = primed(vec![project(3, "gtnh", 30)]);
  let refreshed = prime_campus_listing_with(&listing, || {
    std::future::ready(Err(USTBLError("network".into())))
  })
  .await;
  assert!(!refreshed);
  let calls = AtomicUsize::new(0);
  resolve_light_check_project(
    &listing,
    "gtnh",
    counted(&calls, Some(project(3, "gtnh", 31))),
  )
  .await
  .unwrap();
  assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn priming_stores_the_listing_and_clearing_removes_it() {
  let listing = CampusListing::default();
  let ok = prime_campus_listing_with(&listing, || {
    std::future::ready(Ok(vec![project(3, "gtnh", 30)]))
  })
  .await;
  assert!(ok);
  let calls = AtomicUsize::new(0);
  resolve_light_check_project(&listing, "gtnh", counted(&calls, None))
    .await
    .unwrap();
  assert_eq!(calls.load(Ordering::SeqCst), 0);
  listing.clear();
  resolve_light_check_project(&listing, "gtnh", counted(&calls, None))
    .await
    .unwrap();
  assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_expired_listing_is_not_used() {
  let listing = CampusListing::default();
  *listing.slot.lock().unwrap() = Some((
    Instant::now() - LISTING_TTL - Duration::from_secs(1),
    Arc::new(vec![project(3, "gtnh", 30)]),
  ));
  let calls = AtomicUsize::new(0);
  resolve_light_check_project(&listing, "gtnh", counted(&calls, None))
    .await
    .unwrap();
  assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn listing_json_parses_with_extra_fields() {
  let body = serde_json::json!([{
    "id": 3, "slug": "gtnh", "name": "GTNH", "summary": "s",
    "lines": [{
      "id": 30, "project_id": 3, "game_version": "1.7.10", "loader_type": "forge",
      "loader_version": "10.13", "version_number": "2.7.0", "published_at": null
    }]
  }]);
  let parsed: Vec<CampusProject> = serde_json::from_value(body).unwrap();
  assert_eq!(parsed[0].slug, "gtnh");
  assert_eq!(parsed[0].lines[0].id, 30);
}
