//! Reading files out of the packs the campus platform stores.
//!
//! A version's files live in immutable packs on the cloud drive, one per
//! publication. The platform only says where a pack is (`locate`); this module
//! reads each file an install or update needs out of those packs with HTTP
//! Range requests. There is no full pack: a fresh install reads every file the
//! same way an update does.

use crate::error::{USTBLError, USTBLResult};
use crate::file_error::AtPath;
use crate::instance::campus_api::{campus_client, CAMPUS_API};
use crate::instance::models::misc::InstanceError;
use async_trait::async_trait;
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tokio::io::AsyncWriteExt;

pub const STORED: u16 = 0;
pub(super) const DEFLATED: u16 = 8;

const CODE_NOT_LATEST: &str = "NOT_LATEST";
/// Transient failures (network, 5xx) are retried this many times in total.
const ATTEMPTS: usize = 3;
/// Re-asking where a pack is, after the signature ran out, happens this often
/// for one file before giving up.
const RELOCATIONS: usize = 2;

fn retry_delay(attempt: usize) -> Duration {
  Duration::from_millis(
    500
      * 2u64
        .saturating_pow(attempt.saturating_sub(1) as u32)
        .min(16),
  )
}

/// Two entries in one pack are read with a single Range request when the gap
/// between them is at most this many bytes. Set to 0 to read every entry on
/// its own, the way the launcher always did, for a before/after comparison.
pub(super) const MERGE_GAP: u64 = 64 * 1024;
/// A merged read never spans more than this many bytes of the pack.
/// Set to 0 to disable merging.
const MERGE_SPAN: u64 = 8 * 1024 * 1024;

/// Where and how to fetch one pack. `headers` must be sent verbatim.
#[derive(Debug, Clone, Deserialize)]
pub struct PackLocation {
  pub id: i64,
  pub url: String,
  pub method: String,
  #[serde(default)]
  pub headers: HashMap<String, String>,
}

/// Where one file sits inside a pack.
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct EntryLocation {
  pub pack: i64,
  pub data_offset: u64,
  pub compress_type: u16,
  pub compressed_size: u64,
  pub size: u64,
  pub crc32: u32,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Located {
  pub packs: Vec<PackLocation>,
  /// File sha1 to its place in one of `packs`.
  #[serde(default)]
  pub entries: HashMap<String, EntryLocation>,
}

#[derive(Debug)]
pub enum TransportError {
  /// The signed request is no longer accepted.
  Expired,
  /// The platform refused with a machine readable code.
  Conflict(String),
  Failed(USTBLError),
}

impl From<USTBLError> for TransportError {
  fn from(error: USTBLError) -> Self {
    TransportError::Failed(error)
  }
}

impl From<TransportError> for USTBLError {
  fn from(error: TransportError) -> Self {
    match error {
      TransportError::Conflict(code) if code == CODE_NOT_LATEST => {
        InstanceError::ModpackUpdateStale.into()
      }
      TransportError::Conflict(_) => InstanceError::ModpackUpdatePackUnavailable.into(),
      TransportError::Expired => InstanceError::ModpackUpdatePackUnavailable.into(),
      TransportError::Failed(error) => error,
    }
  }
}

fn failed(error: impl std::error::Error) -> TransportError {
  TransportError::Failed(USTBLError(error.to_string()))
}

#[async_trait]
pub trait PackTransport: Send + Sync {
  fn received(&self) -> u64 {
    0
  }
  async fn locate(&self, version_id: i64, sha1s: &[String]) -> Result<Located, TransportError>;
  /// Write `length` bytes of the pack, starting at `start`, to `dest`.
  async fn read_range(
    &self,
    pack: &PackLocation,
    start: u64,
    length: u64,
    dest: &Path,
  ) -> Result<(), TransportError>;
}

struct State {
  /// `None` until `prepare` has run.
  located: Option<Arc<Located>>,
  wanted: Vec<String>,
  /// Bumped whenever `located` is replaced, so concurrent fetches that hit an
  /// expired signature locate once between them.
  generation: u64,
}

/// One file a batch fetch is asked to produce.
#[derive(Clone)]
pub struct PackFetch {
  pub sha1: String,
  pub dest: PathBuf,
}

/// One file inside a planned group, with its pack position resolved.
#[derive(Clone)]
pub struct PlannedFetch {
  pub entry: EntryLocation,
  pub sha1: String,
  pub dest: PathBuf,
}

/// One unit of fetch work: the entries a single merged Range request can
/// cover, or one entry on its own. Groups are independent and can be fetched
/// concurrently.
#[derive(Clone)]
pub struct FetchGroup {
  pub entries: Vec<PlannedFetch>,
  /// The signature generation at planning time, so an expired merged read
  /// relocates only when nobody else already did.
  pub generation: u64,
}

impl FetchGroup {
  pub fn file_count(&self) -> usize {
    self.entries.len()
  }
}

/// Counters behind the info line logged at the end of an install or update.
#[derive(Default)]
pub struct PackStats {
  /// Range requests actually sent.
  pub requests: AtomicU64,
  /// Bytes those requests asked for.
  pub bytes: AtomicU64,
  /// Requests that covered more than one entry.
  pub merged: AtomicU64,
}

impl PackStats {
  fn record(&self, entries: usize, bytes: u64) {
    self.requests.fetch_add(1, Ordering::Relaxed);
    self.bytes.fetch_add(bytes, Ordering::Relaxed);
    if entries > 1 {
      self.merged.fetch_add(1, Ordering::Relaxed);
    }
  }
}

/// The files of one campus version that live in packs.
pub struct PackSession {
  transport: Arc<dyn PackTransport>,
  version_id: i64,
  state: tokio::sync::Mutex<State>,
  stats: PackStats,
}

impl fmt::Debug for PackSession {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("PackSession")
      .field("version_id", &self.version_id)
      .finish_non_exhaustive()
  }
}

impl PackSession {
  pub fn new(transport: Arc<dyn PackTransport>, version_id: i64) -> Arc<Self> {
    Arc::new(Self {
      transport,
      version_id,
      state: tokio::sync::Mutex::new(State {
        located: None,
        wanted: Vec::new(),
        generation: 0,
      }),
      stats: PackStats::default(),
    })
  }

  /// The version this session reads from.
  pub fn version_id(&self) -> i64 {
    self.version_id
  }

  /// Ask the platform which packs hold `sha1s`. A pack the platform cannot
  /// hand out (gone, or too many of them) is reported as unavailable. Asking
  /// for a subset again is a no-op, so an early locate (started before
  /// the local files were hashed) is reused by the fetch that follows.
  pub async fn prepare(&self, sha1s: &[String]) -> USTBLResult<()> {
    let mut wanted = sha1s.to_vec();
    wanted.sort();
    wanted.dedup();
    let mut state = self.state.lock().await;
    if state.located.is_some()
      && wanted
        .iter()
        .all(|sha1| state.wanted.binary_search(sha1).is_ok())
    {
      return Ok(());
    }
    let started = std::time::Instant::now();
    state.located = Some(self.plan(&wanted).await?);
    log::info!(
      "modpack pack locate request: version={}, sha1s={}, elapsed_ms={}",
      self.version_id,
      wanted.len(),
      started.elapsed().as_millis()
    );
    state.wanted = wanted;
    state.generation += 1;
    Ok(())
  }

  async fn plan(&self, wanted: &[String]) -> USTBLResult<Arc<Located>> {
    if wanted.is_empty() {
      return Ok(Arc::new(Located::default()));
    }
    let located = self.transport.locate(self.version_id, wanted).await?;
    Ok(Arc::new(located))
  }

  /// Put the file with this sha1 at `dest`. Callers verify the result.
  pub async fn fetch(&self, sha1: &str, dest: &Path) -> USTBLResult<()> {
    let mut relocations = 0;
    loop {
      let (located, generation) = {
        let state = self.state.lock().await;
        match &state.located {
          None => return Err(InstanceError::ModpackUpdateRemoteInvalid.into()),
          Some(located) => (located.clone(), state.generation),
        }
      };
      let entry = located
        .entries
        .get(sha1)
        .ok_or(InstanceError::ModpackUpdateRemoteInvalid)?;
      let pack = located
        .packs
        .iter()
        .find(|pack| pack.id == entry.pack)
        .ok_or(InstanceError::ModpackUpdateRemoteInvalid)?;
      let raw = raw_path(dest);
      match self
        .transport
        .read_range(pack, entry.data_offset, entry.compressed_size, &raw)
        .await
      {
        Ok(()) => {
          self.stats.record(1, entry.compressed_size);
          let (entry, dest) = (*entry, dest.to_path_buf());
          return tokio::task::spawn_blocking(move || {
            let result = decode_entry(&raw, &entry, &dest);
            let _ = fs::remove_file(&raw);
            result
          })
          .await
          .map_err(|e| USTBLError(e.to_string()))?;
        }
        Err(TransportError::Expired) if relocations < RELOCATIONS => {
          relocations += 1;
          tokio::time::sleep(retry_delay(relocations)).await;
          self.relocate(generation).await?;
        }
        Err(error) => {
          let _ = fs::remove_file(&raw);
          return Err(error.into());
        }
      }
    }
  }

  /// Ask where the packs are again, unless another fetch already did.
  async fn relocate(&self, seen: u64) -> USTBLResult<()> {
    let mut state = self.state.lock().await;
    if state.generation != seen {
      return Ok(());
    }
    let wanted = state.wanted.clone();
    state.located = Some(self.plan(&wanted).await?);
    state.generation += 1;
    Ok(())
  }

  /// Split `batch` into the groups one merged Range request can cover: same
  /// pack, neighbours at most MERGE_GAP apart, span at most MERGE_SPAN. A
  /// single file is a group of its own. Either threshold being 0 disables
  /// merging, so every entry comes back as its own group. Groups are returned
  /// in pack offset order and are independent of each other: they can be
  /// fetched concurrently, each with the signature `generation` captured
  /// here.
  pub fn plan_groups(
    &self,
    located: &Located,
    generation: u64,
    batch: &[PackFetch],
  ) -> USTBLResult<Vec<FetchGroup>> {
    let mut items: Vec<(EntryLocation, PackFetch)> = Vec::with_capacity(batch.len());
    for item in batch {
      let entry = located
        .entries
        .get(&item.sha1)
        .copied()
        .ok_or(InstanceError::ModpackUpdateRemoteInvalid)?;
      items.push((
        entry,
        PackFetch {
          sha1: item.sha1.clone(),
          dest: item.dest.clone(),
        },
      ));
    }
    items.sort_by_key(|(entry, _)| (entry.pack, entry.data_offset));

    let mut groups: Vec<FetchGroup> = Vec::new();
    let mut from = 0;
    while from < items.len() {
      let mut to = from + 1;
      while to < items.len() && MERGE_GAP > 0 && MERGE_SPAN > 0 {
        let (prev, next) = (items[to - 1].0, items[to].0);
        // Offsets are local to each pack and may restart below this group's start.
        if next.pack != prev.pack {
          break;
        }
        let gap = next
          .data_offset
          .saturating_sub(prev.data_offset.saturating_add(prev.compressed_size));
        let span = next
          .data_offset
          .saturating_sub(items[from].0.data_offset)
          .saturating_add(next.compressed_size);
        if gap > MERGE_GAP || span > MERGE_SPAN {
          break;
        }
        to += 1;
      }
      let entries: Vec<PlannedFetch> = items[from..to]
        .iter()
        .map(|(entry, item)| PlannedFetch {
          entry: *entry,
          sha1: item.sha1.clone(),
          dest: item.dest.clone(),
        })
        .collect();
      groups.push(FetchGroup {
        entries,
        generation,
      });
      from = to;
    }
    Ok(groups)
  }

  /// The current located snapshot and its generation, for `plan_groups`.
  pub async fn located(&self) -> USTBLResult<(Arc<Located>, u64)> {
    let state = self.state.lock().await;
    match &state.located {
      None => Err(InstanceError::ModpackUpdateRemoteInvalid.into()),
      Some(located) => Ok((located.clone(), state.generation)),
    }
  }

  /// Put every file of `batch` in place, one planned group after another.
  /// Test helper: callers that want concurrency plan the groups themselves
  /// and fetch them concurrently, so only the tests use this.
  #[cfg(test)]
  async fn fetch_batch(&self, batch: &[PackFetch]) -> USTBLResult<()> {
    let (located, generation) = self.located().await?;
    for group in self.plan_groups(&located, generation, batch)? {
      self.fetch_group(&group).await?;
    }
    Ok(())
  }

  /// Fetch one group planned by `plan_groups`. A group of one goes through
  /// the single-file path; anything larger is one merged Range request.
  pub async fn fetch_group(&self, group: &FetchGroup) -> USTBLResult<()> {
    if group.entries.len() == 1 {
      let item = &group.entries[0];
      return self.fetch(&item.sha1, &item.dest).await;
    }
    let mut relocations = 0;
    let mut generation = group.generation;
    loop {
      let located = {
        let state = self.state.lock().await;
        if relocations > 0 {
          generation = state.generation;
        }
        match &state.located {
          None => return Err(InstanceError::ModpackUpdateRemoteInvalid.into()),
          Some(located) => located.clone(),
        }
      };
      let start = group.entries[0].entry.data_offset;
      let last = group.entries[group.entries.len() - 1].entry;
      let span = last.data_offset + last.compressed_size - start;
      let pack = located
        .packs
        .iter()
        .find(|pack| pack.id == group.entries[0].entry.pack)
        .ok_or(InstanceError::ModpackUpdateRemoteInvalid)?;
      // The merged read lands next to the first entry, under a name the
      // per-entry pieces cannot collide with (`raw_path` of each dest).
      let mut name = group.entries[0]
        .dest
        .file_name()
        .unwrap_or_default()
        .to_os_string();
      name.push(".pack-merged");
      let raw = group.entries[0].dest.with_file_name(name);
      match self.transport.read_range(pack, start, span, &raw).await {
        Ok(()) => {
          self.stats.record(group.entries.len(), span);
          let pieces: Vec<(EntryLocation, PathBuf)> = group
            .entries
            .iter()
            .map(|planned| (planned.entry, planned.dest.clone()))
            .collect();
          let decoded = tokio::task::spawn_blocking(move || {
            let outcome: USTBLResult<()> = pieces
              .iter()
              .try_for_each(|(entry, dest)| split_entry(&raw, start, entry, dest));
            let _ = fs::remove_file(&raw);
            outcome
          })
          .await
          .map_err(|e| USTBLError(e.to_string()))?;
          match decoded {
            Ok(()) => return Ok(()),
            Err(error) => return self.fall_back(&group.entries, error).await,
          }
        }
        Err(TransportError::Expired) if relocations < RELOCATIONS => {
          relocations += 1;
          tokio::time::sleep(retry_delay(relocations)).await;
          self.relocate(generation).await?;
        }
        Err(error) => {
          let _ = fs::remove_file(&raw);
          return self.fall_back(&group.entries, error.into()).await;
        }
      }
    }
  }

  /// A merged read failed; read every file of the group on its own instead.
  async fn fall_back(&self, entries: &[PlannedFetch], error: USTBLError) -> USTBLResult<()> {
    log::warn!(
      "merged read of {} pack entries failed ({error:?}); reading them one by one",
      entries.len()
    );
    for planned in entries {
      self.fetch(&planned.sha1, &planned.dest).await?;
    }
    Ok(())
  }

  /// Counters behind the install/update info line.
  pub fn stats(&self) -> &PackStats {
    &self.stats
  }

  pub(super) fn received(&self) -> u64 {
    self.transport.received()
  }
}

/// Cut one entry out of a merged read: copy its slice of `raw` (which starts
/// at pack offset `start`) into a temporary file, then decode it like a
/// single read would.
fn split_entry(raw: &Path, start: u64, entry: &EntryLocation, dest: &Path) -> USTBLResult<()> {
  let piece = raw_path(dest);
  let result = (|| -> USTBLResult<()> {
    let mut input = File::open(raw).at(raw)?;
    input
      .seek(SeekFrom::Start(entry.data_offset - start))
      .at(raw)?;
    let mut taken = input.take(entry.compressed_size);
    if let Some(parent) = piece.parent() {
      fs::create_dir_all(parent).at(parent)?;
    }
    let mut out = File::create(&piece).at(&piece)?;
    let copied = std::io::copy(&mut taken, &mut out).at(&piece)?;
    if copied != entry.compressed_size {
      return Err(InstanceError::ModpackUpdateVerifyFailed.into());
    }
    drop(out);
    decode_entry(&piece, entry, dest)
  })();
  let _ = fs::remove_file(&piece);
  result
}

fn raw_path(dest: &Path) -> PathBuf {
  let mut name = dest.file_name().unwrap_or_default().to_os_string();
  name.push(".pack");
  dest.with_file_name(name)
}

/// Write the entry's bytes, still compressed as stored in the pack, out as the
/// original file, checking size and CRC.
fn decode_entry(raw: &Path, entry: &EntryLocation, dest: &Path) -> USTBLResult<()> {
  if fs::metadata(raw).at(raw)?.len() != entry.compressed_size {
    return Err(InstanceError::ModpackUpdateVerifyFailed.into());
  }
  if let Some(parent) = dest.parent() {
    fs::create_dir_all(parent).at(parent)?;
  }
  let input = File::open(raw).at(raw)?;
  let mut reader: Box<dyn Read> = match entry.compress_type {
    STORED => Box::new(input),
    DEFLATED => Box::new(flate2::read::DeflateDecoder::new(input)),
    _ => return Err(InstanceError::ModpackUpdateRemoteInvalid.into()),
  };
  let mut out = File::create(dest).at(dest)?;
  let mut crc = flate2::Crc::new();
  let mut size = 0u64;
  let mut buffer = vec![0u8; 64 * 1024];
  let outcome = loop {
    let read = match reader.read(&mut buffer) {
      Ok(0) => break Ok(()),
      Ok(read) => read,
      Err(error) => break Err(USTBLError::from(crate::file_error::tag(error, raw, None))),
    };
    size += read as u64;
    // A corrupt stream must not fill the disk.
    if size > entry.size {
      break Err(InstanceError::ModpackUpdateVerifyFailed.into());
    }
    crc.update(&buffer[..read]);
    if let Err(error) = out.write_all(&buffer[..read]) {
      break Err(USTBLError::from(crate::file_error::tag(error, dest, None)));
    }
  };
  let verified = outcome.and_then(|()| {
    if size == entry.size && crc.sum() == entry.crc32 {
      Ok(())
    } else {
      Err(InstanceError::ModpackUpdateVerifyFailed.into())
    }
  });
  if verified.is_err() {
    drop(out);
    let _ = fs::remove_file(dest);
  }
  verified
}

// ---- the real transport -------------------------------------------------------

pub(super) struct AppTransport {
  app: AppHandle,
  received: AtomicU64,
}

impl AppTransport {
  pub fn new(app: AppHandle) -> Arc<Self> {
    Arc::new(Self {
      app,
      received: AtomicU64::new(0),
    })
  }
}

fn transient(status: reqwest::StatusCode) -> bool {
  status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

fn invalid() -> TransportError {
  TransportError::Failed(InstanceError::ModpackUpdateRemoteInvalid.into())
}

fn signed_request(
  client: &reqwest::Client,
  pack: &PackLocation,
) -> Result<reqwest::RequestBuilder, TransportError> {
  if !pack.url.starts_with("https://") || !pack.method.eq_ignore_ascii_case("GET") {
    return Err(invalid());
  }
  let mut request = client.get(&pack.url);
  for (name, value) in &pack.headers {
    request = request.header(name, value);
  }
  Ok(request)
}

async fn locate_request(
  client: &reqwest::Client,
  url: &str,
  body: &serde_json::Value,
) -> Result<Located, TransportError> {
  let mut attempt = 0;
  loop {
    attempt += 1;
    let response = match client.post(url).json(body).send().await {
      Ok(response) => response,
      Err(_) if attempt < ATTEMPTS => {
        tokio::time::sleep(retry_delay(attempt)).await;
        continue;
      }
      Err(error) => return Err(failed(error)),
    };
    let status = response.status();
    if status.is_success() {
      match response.json().await {
        Ok(located) => return Ok(located),
        Err(error) if (error.is_body() || error.is_decode()) && attempt < ATTEMPTS => {
          tokio::time::sleep(retry_delay(attempt)).await;
          continue;
        }
        Err(error) => return Err(failed(error)),
      }
    }
    if status == reqwest::StatusCode::CONFLICT {
      let detail: serde_json::Value = response.json().await.unwrap_or_default();
      let code = detail["detail"]["code"].as_str().unwrap_or_default();
      return Err(TransportError::Conflict(code.to_string()));
    }
    if transient(status) && attempt < ATTEMPTS {
      tokio::time::sleep(retry_delay(attempt)).await;
      continue;
    }
    return Err(failed(response.error_for_status().unwrap_err()));
  }
}

#[async_trait]
impl PackTransport for AppTransport {
  fn received(&self) -> u64 {
    self.received.load(Ordering::Relaxed)
  }
  async fn locate(&self, version_id: i64, sha1s: &[String]) -> Result<Located, TransportError> {
    // Only the campus JSON client accepts gzip; Range reads keep the shared
    // no-gzip client so their Content-Length remains meaningful.
    let client = campus_client(&self.app);
    let url = format!("{CAMPUS_API}/versions/{version_id}/locate");
    // Older servers require `mode`; newer servers ignore it.
    let body = serde_json::json!({ "mode": "update", "sha1s": sha1s });
    locate_request(&client, &url, &body).await
  }

  async fn read_range(
    &self,
    pack: &PackLocation,
    start: u64,
    length: u64,
    dest: &Path,
  ) -> Result<(), TransportError> {
    if length == 0 {
      return tokio::fs::write(dest, b"").await.at(dest).map_err(failed);
    }
    if let Some(parent) = dest.parent() {
      tokio::fs::create_dir_all(parent)
        .await
        .at(parent)
        .map_err(failed)?;
    }
    let client = self.app.state::<reqwest::Client>();
    let range = format!("bytes={start}-{}", start + length - 1);
    let mut attempt = 0;
    loop {
      attempt += 1;
      let outcome = async {
        let response = signed_request(&client, pack)?
          .header(reqwest::header::RANGE, &range)
          .send()
          .await
          .map_err(failed)?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
          return Err(TransportError::Expired);
        }
        // Anything but 206 means the range was not honoured; do not take the
        // whole pack for one file.
        if status != reqwest::StatusCode::PARTIAL_CONTENT {
          return Err(TransportError::Failed(USTBLError(format!(
            "unexpected status {status} reading a pack"
          ))));
        }
        let mut response = response;
        let mut file = tokio::fs::File::create(dest)
          .await
          .at(dest)
          .map_err(failed)?;
        let mut written = 0u64;
        while let Some(chunk) = response.chunk().await.map_err(failed)? {
          self
            .received
            .fetch_add(chunk.len() as u64, Ordering::Relaxed);
          written += chunk.len() as u64;
          if written > length {
            break;
          }
          file.write_all(&chunk).await.at(dest).map_err(failed)?;
        }
        file.flush().await.at(dest).map_err(failed)?;
        if written != length {
          return Err(TransportError::Failed(USTBLError(
            "pack range ended early".into(),
          )));
        }
        Ok(())
      }
      .await;
      match outcome {
        Err(TransportError::Failed(_)) if attempt < ATTEMPTS => {
          tokio::time::sleep(retry_delay(attempt)).await;
        }
        other => return other,
      }
    }
  }
}

#[cfg(test)]
mod tests;
