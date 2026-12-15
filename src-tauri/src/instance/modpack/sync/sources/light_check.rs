//! The light check of campus instances: comparing the followed line with the
//! project listing, primed once for a batch of instances.

use super::*;

/// How the line a followed campus instance sits on compares with the newest
/// publication, as seen from the project listing (no manifest is fetched).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CampusLineStatus {
  /// The line's newest version is the one the instance follows.
  Current,
  /// The line has a newer version: its id and label.
  Newer { id: i64, version_number: String },
  /// The project exists but has no line for this game version and loader.
  LineGone,
}

/// Match the followed line in a project listing, comparing the loader slug in
/// lower case like the platform does.
pub fn campus_line_status(lines: &[CampusLine], origin: &InstanceOrigin) -> CampusLineStatus {
  let Some(loader) = loader_slug(origin.loader_type) else {
    return CampusLineStatus::LineGone;
  };
  let Some(line) = lines.iter().find(|line| {
    line.game_version == origin.game_version && line.loader_type.to_lowercase() == loader
  }) else {
    return CampusLineStatus::LineGone;
  };
  if line.id.to_string() == origin.version_id {
    CampusLineStatus::Current
  } else {
    CampusLineStatus::Newer {
      id: line.id,
      version_number: line.version_number.clone(),
    }
  }
}

/// Fetch the project listing for the light check, from the primed listing of
/// the startup check when it holds the project. A 404 whose detail is the
/// deletion proof returns `None`; any other 404 is the line being gone.
pub async fn campus_project_for_light_check(
  app: &AppHandle,
  project_ref: &str,
) -> USTBLResult<Option<CampusProject>> {
  resolve_light_check_project(campus_listing(), project_ref, || {
    campus_project_single(app, project_ref)
  })
  .await
}

/// How long a primed listing may answer light checks. The startup check of
/// all followed instances finishes well within this; a stale listing never
/// outlives it even if nobody clears it.
pub(super) const LISTING_TTL: Duration = Duration::from_secs(60);

/// The project listing (`GET /projects`) fetched once for a batch of light
/// checks, so each followed campus instance does not ask the platform again.
#[derive(Default)]
pub struct CampusListing {
  pub(super) slot: Mutex<Option<(Instant, Arc<Vec<CampusProject>>)>>,
}

impl CampusListing {
  pub fn store(&self, projects: Vec<CampusProject>) {
    if let Ok(mut slot) = self.slot.lock() {
      *slot = Some((Instant::now(), Arc::new(projects)));
    }
  }

  pub fn clear(&self) {
    if let Ok(mut slot) = self.slot.lock() {
      *slot = None;
    }
  }

  pub(super) fn current(&self) -> Option<Arc<Vec<CampusProject>>> {
    let slot = self.slot.lock().ok()?;
    let (stored, projects) = slot.as_ref()?;
    (stored.elapsed() < LISTING_TTL).then(|| projects.clone())
  }
}

/// The listing shared by the startup check.
pub fn campus_listing() -> &'static CampusListing {
  static LISTING: OnceLock<CampusListing> = OnceLock::new();
  LISTING.get_or_init(CampusListing::default)
}

/// Find a project by the ref an instance stores: the slug, or the numeric id
/// like the platform's own lookup.
pub(super) fn find_listed_project<'a>(
  projects: &'a [CampusProject],
  project_ref: &str,
) -> Option<&'a CampusProject> {
  if project_ref.is_empty() {
    return None;
  }
  let by_id = project_ref
    .bytes()
    .all(|byte| byte.is_ascii_digit())
    .then(|| project_ref.parse::<i64>().ok())
    .flatten();
  projects.iter().find(|project| match by_id {
    Some(id) => project.id == id,
    None => project.slug == project_ref,
  })
}

/// Answer a light check from the primed listing when it holds the project.
/// The listing hides projects without a published line, so a project missing
/// from it is not known to be deleted: it goes to `single`, the per-project
/// request that carries the deletion proof.
pub(super) async fn resolve_light_check_project<F, Fut>(
  listing: &CampusListing,
  project_ref: &str,
  single: F,
) -> USTBLResult<Option<CampusProject>>
where
  F: FnOnce() -> Fut,
  Fut: std::future::Future<Output = USTBLResult<Option<CampusProject>>>,
{
  if let Some(projects) = listing.current() {
    if let Some(project) = find_listed_project(&projects, project_ref) {
      return Ok(Some(project.clone()));
    }
  }
  single().await
}

/// Fetch the listing with `fetch` and keep it for the coming light checks.
/// A failure only costs the saving: the checks fall back to one request per
/// project. Returns whether a listing is now held.
pub(super) async fn prime_campus_listing_with<F, Fut>(listing: &CampusListing, fetch: F) -> bool
where
  F: FnOnce() -> Fut,
  Fut: std::future::Future<Output = USTBLResult<Vec<CampusProject>>>,
{
  let started = Instant::now();
  match fetch().await {
    Ok(projects) => {
      log::info!(
        "campus project listing for the startup check: {} projects in {} ms",
        projects.len(),
        started.elapsed().as_millis()
      );
      listing.store(projects);
      true
    }
    Err(error) => {
      log::warn!("campus project listing failed, checking per project: {error:?}");
      listing.clear();
      false
    }
  }
}

pub(super) async fn fetch_campus_listing(app: &AppHandle) -> USTBLResult<Vec<CampusProject>> {
  let response = campus_client(app)
    .get(format!("{CAMPUS_API}/projects"))
    .send()
    .await?;
  Ok(response.error_for_status()?.json().await?)
}

/// Fetch the listing for the startup check. Never fails.
pub async fn prime_campus_listing(app: &AppHandle) -> bool {
  prime_campus_listing_with(campus_listing(), || fetch_campus_listing(app)).await
}
