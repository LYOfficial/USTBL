//! The campus modpack platform's client: its endpoint, the HTTP client its
//! JSON is read through, and the project queries the launcher makes.

use crate::error::USTBLResult;
use crate::instance::models::misc::InstanceError;
use serde::Deserialize;
use serde_json::Value;
use tauri::{AppHandle, Manager};

pub const CAMPUS_API: &str = "https://www.ustb.world/api/modpacks";

/// A line of the project listing: its newest version, without the manifest.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CampusLine {
  pub id: i64,
  pub version_number: String,
  pub game_version: String,
  pub loader_type: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CampusProject {
  #[serde(default)]
  pub id: i64,
  #[serde(default)]
  pub slug: String,
  pub lines: Vec<CampusLine>,
}

/// The client campus JSON endpoints are read through. Unlike the shared
/// client it accepts a gzipped response: the version detail is several
/// megabytes of JSON and the platform compresses it. Downloads and pack
/// Range reads keep using the shared client, which never asks for gzip.
pub fn campus_client(app: &AppHandle) -> reqwest::Client {
  app
    .try_state::<crate::utils::web::CampusClient>()
    .map(|client| client.0.clone())
    .unwrap_or_else(|| crate::utils::web::build_campus_client(app))
}

pub(crate) async fn campus_get<T: serde::de::DeserializeOwned>(
  app: &AppHandle,
  path: &str,
) -> USTBLResult<Option<T>> {
  let client = campus_client(app);
  let response = client.get(format!("{CAMPUS_API}{path}")).send().await?;
  if response.status() == reqwest::StatusCode::NOT_FOUND {
    return Ok(None);
  }
  Ok(Some(response.error_for_status()?.json().await?))
}

/// The `detail` of the platform's answer to a project that no longer exists.
/// Only a 404 with exactly this text counts as deleted: the same status from a
/// reverse proxy, or any other 404 the platform itself returns, must not.
pub const PROJECT_GONE_DETAIL: &str = "整合包不存在";

/// Whether the answer to `GET /projects/{ref}` says the project was deleted.
/// The body is only examined on a 404.
pub fn is_project_gone_detail(status: u16, detail: Option<&Value>) -> bool {
  status == 404 && detail == Some(&Value::String(PROJECT_GONE_DETAIL.into()))
}

/// The `detail` field of an error body, used to classify a 404.
pub fn error_detail(body: Option<&Value>) -> Option<&Value> {
  body.and_then(|body| body.get("detail"))
}

/// Whether a project reference is worth asking about. Both the install flow
/// and publish adoption store the slug; the platform's `get_project` accepts a
/// slug or a numeric id alike, so any non-empty ref may be queried. The
/// strictness of the deletion check comes from the exact 404 detail, not from
/// the ref's shape.
pub fn campus_project_queryable(project_ref: &str) -> bool {
  !project_ref.is_empty()
}

/// Ask the platform whether a campus project was deleted. `None` when the
/// answer is anything but a confirmed deletion, including every error.
pub async fn campus_project_gone(app: &AppHandle, project_ref: &str) -> Option<bool> {
  if !campus_project_queryable(project_ref) {
    return None;
  }
  let client = campus_client(app);
  let response = client
    .get(format!("{CAMPUS_API}/projects/{project_ref}"))
    .send()
    .await
    .ok()?;
  let status = response.status().as_u16();
  if status != 404 {
    return if response.status().is_success() {
      Some(false)
    } else {
      None
    };
  }
  let detail = response.json::<Value>().await.ok()?.get("detail").cloned();
  Some(is_project_gone_detail(status, detail.as_ref()))
}

pub(crate) async fn campus_project_single(
  app: &AppHandle,
  project_ref: &str,
) -> USTBLResult<Option<CampusProject>> {
  let client = campus_client(app);
  let response = client
    .get(format!("{CAMPUS_API}/projects/{project_ref}"))
    .send()
    .await?;
  let status = response.status().as_u16();
  if status == 404 {
    let body = response.json::<Value>().await.ok();
    if is_project_gone_detail(status, error_detail(body.as_ref())) {
      return Ok(None);
    }
    return Err(InstanceError::ModpackUpdateLineGone.into());
  }
  Ok(Some(response.error_for_status()?.json().await?))
}
