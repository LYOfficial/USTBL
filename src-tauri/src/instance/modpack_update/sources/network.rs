//! Downloads of archives and files, and the campus platform requests the
//! update engine makes.

use super::*;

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

pub(in crate::instance::modpack_update) fn remote_dir(root: &Path) -> PathBuf {
  root.join(UPDATE_DIR).join("remote")
}

#[derive(Deserialize)]
pub(super) struct CampusLocation {
  pub(super) url: String,
  pub(super) method: String,
  #[serde(default)]
  pub(super) headers: HashMap<String, String>,
}

/// Blobs and bundles are not served by the platform itself. It answers with the
/// cloud address plus signed request headers that stop working after a few
/// minutes. Returns the endpoint that hands those out for such a URL.
pub(super) fn campus_location_url(src: &str) -> Option<String> {
  let rest = src.strip_prefix(CAMPUS_API)?.strip_prefix('/')?;
  let is_object =
    rest.starts_with("blobs/") || (rest.starts_with("versions/") && rest.ends_with("/bundle"));
  is_object.then(|| format!("{src}/location"))
}

/// Swap a campus object URL for the cloud address just before downloading, so
/// the signature is fresh however long the queue ahead of it took.
pub(super) async fn resolve_campus_location(
  app: &AppHandle,
  param: &mut DownloadParam,
) -> USTBLResult<()> {
  let Some(endpoint) = campus_location_url(param.src.as_str()) else {
    return Ok(());
  };
  let client = campus_client(app);
  let location: CampusLocation = client
    .get(endpoint)
    .send()
    .await?
    .error_for_status()?
    .json()
    .await?;
  if !location.method.eq_ignore_ascii_case("GET") || !location.url.starts_with("https://") {
    return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
  }
  param.src = Url::parse(&location.url).map_err(|_| InstanceError::ModpackUpdateRemoteInvalid)?;
  param.custom_headers = Some(location.headers);
  Ok(())
}

/// Run one download to completion. Used for archives and staged files, which
/// are needed right away rather than queued as a background group.
pub async fn download_param(app: &AppHandle, mut param: DownloadParam) -> USTBLResult<()> {
  use crate::tasks::{download::DownloadTask, monitor::TaskMonitor};
  use std::{pin::Pin, time::Duration};

  resolve_campus_location(app, &mut param).await?;
  if param.filename.is_none() {
    param.filename = param
      .dest
      .file_name()
      .map(|name| name.to_string_lossy().into_owned());
  }
  if let Some(parent) = param.dest.parent() {
    fs::create_dir_all(parent).at(parent)?;
  }
  let dest = param.dest.clone();
  let monitor = app.state::<Pin<Box<TaskMonitor>>>();
  let task = DownloadTask::new(
    app.clone(),
    monitor.get_new_id(),
    None,
    param,
    Duration::from_secs(1),
  );
  let (future, _handle) = task
    .future(app.clone(), monitor.download_rate_limiter.clone())
    .await?;
  // The task reports a failed write as text; name the file for the known
  // file problems (a scanner removing it, no space) instead of the bare code.
  future
    .await
    .map_err(|error| USTBLError(crate::file_error::from_os_text(&error.0, &dest, None)))
}

pub(super) async fn download_url(
  app: &AppHandle,
  url: &str,
  dest: &Path,
  sha1: Option<&str>,
) -> USTBLResult<()> {
  let mut param = *plain_download(url)?;
  param.dest = dest.to_path_buf();
  param.sha1 = sha1.map(str::to_lowercase);
  download_param(app, param).await
}

/// Marks a download in progress next to the archive it will become.
pub(super) const PART_SUFFIX: &str = ".part";

/// The name a download of the archive at `path` is written under: one of its
/// own, so a cancelled earlier download whose writer is still winding down
/// cannot write into it.
pub(super) fn part_path(path: &Path) -> PathBuf {
  let mut name = path.as_os_str().to_os_string();
  name.push(format!(".{}{PART_SUFFIX}", uuid::Uuid::new_v4().simple()));
  PathBuf::from(name)
}

/// Remove what earlier downloads of the archive at `path` left behind.
pub(super) fn remove_parts_of(root: &Path, path: &Path) {
  let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
    return;
  };
  if super::super::ensure_path(root, dir).is_err() {
    return;
  }
  let prefix = format!("{}.", name.to_string_lossy());
  let Ok(entries) = fs::read_dir(dir) else {
    return;
  };
  for entry in entries.flatten() {
    let entry_name = entry.file_name().to_string_lossy().into_owned();
    if entry_name.starts_with(&prefix)
      && entry_name.ends_with(PART_SUFFIX)
      && super::super::ensure_path(root, &entry.path()).is_ok()
    {
      let _ = fs::remove_file(entry.path());
    }
  }
}

/// Download a modpack archive to `path`. It is written under another name and
/// moved into place once its SHA-1 has been verified, so `path` is either
/// missing or a whole archive: a cancelled download leaves nothing there for
/// the next preview to mistake for the archive.
pub(in crate::instance::modpack_update) async fn download_archive(
  app: &AppHandle,
  url: &str,
  path: &Path,
  sha1: &str,
  root: &Path,
) -> USTBLResult<()> {
  super::super::ensure_path(root, path)?;
  let part = part_path(path);
  super::super::ensure_path(root, &part)?;
  remove_parts_of(root, path);
  if let Err(error) = download_url(app, url, &part, Some(sha1)).await {
    let _ = fs::remove_file(&part);
    return Err(error);
  }
  super::super::ensure_path(root, &part)?;
  super::super::ensure_path(root, path)?;
  fs::rename(&part, path).at_in(&part, root)?;
  Ok(())
}

pub(super) async fn campus_get<T: serde::de::DeserializeOwned>(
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

pub(super) async fn campus_project_single(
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
