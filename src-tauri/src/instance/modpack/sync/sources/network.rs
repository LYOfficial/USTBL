//! Downloads of archives and files, and the campus platform requests the
//! update engine makes.

use super::*;
use crate::tasks::streams::{DownloadCounters, Transfer};
use std::sync::atomic::Ordering;

pub(in crate::instance::modpack::sync) fn remote_dir(root: &Path) -> PathBuf {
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
pub async fn download_param(app: &AppHandle, param: DownloadParam) -> USTBLResult<()> {
  download_tracked(app, param, None, None).await
}

pub(in crate::instance::modpack::sync) async fn download_tracked(
  app: &AppHandle,
  mut param: DownloadParam,
  counters: Option<Arc<DownloadCounters>>,
  archive: Option<&dyn UpdateEnv>,
) -> USTBLResult<()> {
  use crate::tasks::streams::reporter::TransferRate;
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
  let (future, handle) = task
    .future(app.clone(), monitor.download_rate_limiter.clone())
    .await?;
  let counters = counters.or_else(|| archive.map(|_| Arc::new(DownloadCounters::default())));
  handle.write().unwrap().transfer = counters.clone().map(Transfer::new);
  tokio::pin!(future);
  let result = if let (Some(reporter), Some(counters)) = (archive, counters) {
    let mut progress = Progress::preparing(Preparation::Archive);
    reporter.report(progress);
    let mut rate = TransferRate::new(0);
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.reset();
    loop {
      let result = tokio::select! {
        result = &mut future => Some(result),
        _ = tick.tick() => None,
      };
      let (current, total) = {
        let task = handle.read().unwrap();
        (
          task.desc.current.max(0) as u64,
          task.desc.total.max(0) as u64,
        )
      };
      progress.bytes_done = current;
      progress.bytes_total = total;
      progress.speed = rate.sample(Instant::now(), counters.received.load(Ordering::Relaxed));
      reporter.report(progress);
      if let Some(result) = result {
        if result.is_ok() {
          reporter.report(Progress::preparing(Preparation::Manifest));
        }
        break result;
      }
    }
  } else {
    future.await
  };
  // The task reports a failed write as text; name the file for the known
  // file problems (a scanner removing it, no space) instead of the bare code.
  result.map_err(|error| USTBLError(crate::file_error::from_os_text(&error.0, &dest, None)))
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
pub(in crate::instance::modpack::sync) async fn download_archive(
  app: &AppHandle,
  url: &str,
  path: &Path,
  sha1: &str,
  root: &Path,
  reporter: Option<&dyn UpdateEnv>,
) -> USTBLResult<()> {
  super::super::ensure_path(root, path)?;
  let part = part_path(path);
  super::super::ensure_path(root, &part)?;
  remove_parts_of(root, path);
  let mut param = *plain_download(url)?;
  param.dest = part.clone();
  param.sha1 = Some(sha1.to_lowercase());
  if let Err(error) = download_tracked(app, param, None, reporter).await {
    let _ = fs::remove_file(&part);
    return Err(error);
  }
  super::super::ensure_path(root, &part)?;
  super::super::ensure_path(root, path)?;
  fs::rename(&part, path).at_in(&part, root)?;
  Ok(())
}
