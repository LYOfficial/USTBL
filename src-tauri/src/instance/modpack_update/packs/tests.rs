use super::*;
use std::sync::Mutex;

fn deflate(data: &[u8]) -> Vec<u8> {
  let mut encoder = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
  encoder.write_all(data).unwrap();
  encoder.finish().unwrap()
}

fn crc(data: &[u8]) -> u32 {
  let mut crc = flate2::Crc::new();
  crc.update(data);
  crc.sum()
}

fn temp(name: &str) -> PathBuf {
  std::env::temp_dir().join(format!("ustbl-packs-test-{}-{name}", uuid::Uuid::new_v4()))
}

fn location(id: i64) -> PackLocation {
  PackLocation {
    id,
    url: "https://cloud.example/p".into(),
    method: "GET".into(),
    headers: HashMap::new(),
  }
}

#[test]
fn stored_and_deflated_entries_are_restored_and_checked() {
  let data = b"hello pack ".repeat(50);
  for (method, raw) in [(STORED, data.clone()), (DEFLATED, deflate(&data))] {
    let (source, dest) = (temp("raw"), temp("out"));
    fs::write(&source, &raw).unwrap();
    let entry = EntryLocation {
      pack: 1,
      data_offset: 0,
      compress_type: method,
      compressed_size: raw.len() as u64,
      size: data.len() as u64,
      crc32: crc(&data),
    };
    decode_entry(&source, &entry, &dest).unwrap();
    assert_eq!(fs::read(&dest).unwrap(), data);

    // A wrong checksum or size leaves nothing behind.
    let _ = fs::remove_file(&dest);
    let bad = EntryLocation { crc32: 1, ..entry };
    assert!(decode_entry(&source, &bad, &dest).is_err());
    assert!(!dest.exists());
    let bad = EntryLocation { size: 3, ..entry };
    assert!(decode_entry(&source, &bad, &dest).is_err());
    assert!(!dest.exists());
    let bad = EntryLocation {
      compressed_size: raw.len() as u64 + 1,
      ..entry
    };
    assert!(decode_entry(&source, &bad, &dest).is_err());
    let _ = fs::remove_file(source);
  }
}

#[test]
fn transient_retry_delays_grow_and_are_bounded() {
  assert_eq!(retry_delay(1), Duration::from_millis(500));
  assert_eq!(retry_delay(2), Duration::from_secs(1));
  assert_eq!(retry_delay(3), Duration::from_secs(2));
  assert_eq!(retry_delay(100), Duration::from_secs(8));
  assert!(transient(reqwest::StatusCode::INTERNAL_SERVER_ERROR));
  assert!(transient(reqwest::StatusCode::BAD_GATEWAY));
  assert!(transient(reqwest::StatusCode::SERVICE_UNAVAILABLE));
  assert!(!transient(reqwest::StatusCode::NOT_FOUND));
}

#[tokio::test]
async fn locate_retries_connection_failure_and_5xx_with_backoff() {
  use tokio::io::{AsyncReadExt, AsyncWriteExt};
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
  let url = format!("http://{}/locate", listener.local_addr().unwrap());
  let server = tokio::spawn(async move {
    let mut arrivals = Vec::new();
    for attempt in 0..3 {
      let (mut socket, _) = listener.accept().await.unwrap();
      arrivals.push(tokio::time::Instant::now());
      let mut request = [0u8; 4096];
      socket.read(&mut request).await.unwrap();
      if attempt == 0 {
        // Dropping the connection simulates a transport failure.
        continue;
      }
      let (status, body) = if attempt == 1 {
        ("503 Service Unavailable", "{}")
      } else {
        ("200 OK", "{\"packs\":[],\"entries\":{}}")
      };
      socket.write_all(format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
      ).as_bytes()).await.unwrap();
    }
    arrivals
  });
  let client = reqwest::Client::builder().no_proxy().build().unwrap();
  let located = locate_request(&client, &url, &serde_json::json!({ "sha1s": [] }))
    .await
    .unwrap();
  assert!(located.packs.is_empty());
  let arrivals = server.await.unwrap();
  assert!(arrivals[1].duration_since(arrivals[0]) >= retry_delay(1));
  assert!(arrivals[2].duration_since(arrivals[1]) >= retry_delay(2));
}

#[test]
fn unknown_compression_is_rejected() {
  let (source, dest) = (temp("raw"), temp("out"));
  fs::write(&source, b"x").unwrap();
  let entry = EntryLocation {
    pack: 1,
    data_offset: 0,
    compress_type: 14,
    compressed_size: 1,
    size: 1,
    crc32: crc(b"x"),
  };
  assert!(decode_entry(&source, &entry, &dest).is_err());
  let _ = fs::remove_file(source);
}

/// A platform holding packs of files, with a signature that can be made to
/// run out.
struct Fake {
  packs: HashMap<i64, Vec<u8>>,
  entries: HashMap<String, EntryLocation>,
  calls: Mutex<Vec<String>>,
  /// Number of range reads that answer "expired" before one succeeds.
  expire: Mutex<usize>,
  /// Code the platform refuses `locate` with.
  refuse: Option<&'static str>,
}

impl Fake {
  /// One pack (id 7) holding all `files`.
  fn new(files: &[(&str, &[u8])]) -> Self {
    Self::chain(&[(7, files)])
  }

  /// One pack per `(id, files)`, as a first pack followed by delta packs.
  fn chain(packs: &[(i64, &[(&str, &[u8])])]) -> Self {
    let mut bytes = HashMap::new();
    let mut entries = HashMap::new();
    for (id, files) in packs {
      let mut pack = Vec::new();
      for (name, data) in *files {
        let compressed = deflate(data);
        entries.insert(
          name.to_string(),
          EntryLocation {
            pack: *id,
            data_offset: pack.len() as u64,
            compress_type: DEFLATED,
            compressed_size: compressed.len() as u64,
            size: data.len() as u64,
            crc32: crc(data),
          },
        );
        pack.extend(compressed);
      }
      bytes.insert(*id, pack);
    }
    Self {
      packs: bytes,
      entries,
      calls: Mutex::default(),
      expire: Mutex::new(0),
      refuse: None,
    }
  }

  fn calls(&self) -> Vec<String> {
    self.calls.lock().unwrap().clone()
  }
}

#[async_trait]
impl PackTransport for Fake {
  async fn locate(&self, _version_id: i64, sha1s: &[String]) -> Result<Located, TransportError> {
    self.calls.lock().unwrap().push("locate".into());
    if let Some(code) = self.refuse {
      return Err(TransportError::Conflict(code.into()));
    }
    let entries: HashMap<String, EntryLocation> = sha1s
      .iter()
      .map(|sha1| (sha1.clone(), self.entries[sha1]))
      .collect();
    let mut ids: Vec<i64> = entries.values().map(|entry| entry.pack).collect();
    ids.sort();
    ids.dedup();
    Ok(Located {
      packs: ids.into_iter().map(location).collect(),
      entries,
    })
  }

  async fn read_range(
    &self,
    pack: &PackLocation,
    start: u64,
    length: u64,
    dest: &Path,
  ) -> Result<(), TransportError> {
    self
      .calls
      .lock()
      .unwrap()
      .push(format!("range:{}:{start}+{length}", pack.id));
    {
      let mut expire = self.expire.lock().unwrap();
      if *expire > 0 {
        *expire -= 1;
        return Err(TransportError::Expired);
      }
    }
    let (start, length) = (start as usize, length as usize);
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(dest, &self.packs[&pack.id][start..start + length]).unwrap();
    Ok(())
  }
}

fn session<T: PackTransport + 'static>(transport: T) -> (Arc<PackSession>, Arc<T>, PathBuf) {
  let transport = Arc::new(transport);
  let work = temp("work");
  (PackSession::new(transport.clone(), 3), transport, work)
}

#[tokio::test]
async fn entries_are_read_with_ranges_and_the_signature_is_renewed_once() {
  let mut fake = Fake::new(&[("aa", b"first file ".repeat(20).leak()), ("bb", b"second")]);
  *fake.expire.get_mut().unwrap() = 1;
  let (session, fake, work) = session(fake);
  session
    .prepare(&["bb".into(), "aa".into(), "bb".into()])
    .await
    .unwrap();

  let dest = work.join("staging/mods/b.jar");
  let started = tokio::time::Instant::now();
  session.fetch("bb", &dest).await.unwrap();
  assert!(started.elapsed() >= retry_delay(1));
  assert_eq!(fs::read(&dest).unwrap(), b"second");
  assert!(!raw_path(&dest).exists());

  let calls = fake.calls();
  // One locate up front, one more after the expired read, and the retry.
  assert_eq!(calls.iter().filter(|c| c.starts_with("locate")).count(), 2);
  assert_eq!(calls.iter().filter(|c| c.starts_with("range")).count(), 2);
  let _ = fs::remove_dir_all(work);
}

#[tokio::test]
async fn baseline_copy_is_recovered_through_locate_and_range() {
  use crate::instance::helpers::modpack::{base_store, baseline::BaselineFile};
  use sha1::{Digest, Sha1};
  let bytes = b"key=installed\n";
  let sha1 = hex::encode(Sha1::digest(bytes));
  let (session, fake, work) = session(Fake::new(&[(&sha1, bytes)]));
  session.prepare(&[sha1.clone()]).await.unwrap();
  let fetched = work.join("recovery/a.properties");
  session.fetch(&sha1, &fetched).await.unwrap();
  let file = BaselineFile::managed(
    "config/a.properties",
    crate::instance::modpack_update::diff::FileKey {
      sha1: sha1.clone(),
      size: bytes.len() as u64,
    },
    false,
  );
  base_store::store(&work, &file, &fs::read(fetched).unwrap()).unwrap();
  assert_eq!(base_store::load(&work, &sha1).unwrap().unwrap(), bytes);
  assert!(fake.calls().iter().any(|call| call.starts_with("range")));
  let _ = fs::remove_dir_all(work);
}

#[tokio::test]
async fn a_signature_that_keeps_expiring_gives_up() {
  let mut fake = Fake::new(&[("aa", b"data")]);
  *fake.expire.get_mut().unwrap() = 10;
  let (session, _fake, work) = session(fake);
  session.prepare(&["aa".into()]).await.unwrap();
  let error = session.fetch("aa", &work.join("a")).await.unwrap_err();
  assert_eq!(
    error,
    USTBLError::from(InstanceError::ModpackUpdatePackUnavailable)
  );
  let _ = fs::remove_dir_all(work);
}

#[tokio::test]
async fn a_fresh_install_reads_every_file_from_the_pack_that_holds_it() {
  // The first pack and two delta packs; nothing else exists to fall back on.
  let fake = Fake::chain(&[
    (1, &[("aa", b"alpha alpha alpha"), ("bb", b"beta")]),
    (4, &[("cc", b"gamma gamma")]),
    (9, &[("dd", b"delta")]),
  ]);
  let (session, fake, work) = session(fake);
  let all: Vec<String> = ["dd", "bb", "aa", "cc"].map(String::from).into();
  session.prepare(&all).await.unwrap();

  let expected: [(&str, &[u8]); 4] = [
    ("aa", b"alpha alpha alpha"),
    ("bb", b"beta"),
    ("cc", b"gamma gamma"),
    ("dd", b"delta"),
  ];
  for (sha1, data) in expected {
    let dest = work.join(format!("out/{sha1}"));
    session.fetch(sha1, &dest).await.unwrap();
    assert_eq!(fs::read(&dest).unwrap(), data);
  }

  let calls = fake.calls();
  assert_eq!(calls.iter().filter(|c| *c == "locate").count(), 1);
  let ranges: Vec<&String> = calls.iter().filter(|c| c.starts_with("range")).collect();
  assert_eq!(ranges.len(), 4);
  for pack in [1, 4, 9] {
    let prefix = format!("range:{pack}:");
    let expected = if pack == 1 { 2 } else { 1 };
    assert_eq!(
      ranges.iter().filter(|c| c.starts_with(&prefix)).count(),
      expected
    );
  }
  let _ = fs::remove_dir_all(work);
}

#[tokio::test]
async fn unavailable_packs_are_reported_without_another_attempt() {
  for code in ["MODPACK_UPDATE_PACK_UNAVAILABLE", "TOO_MANY_PACKS"] {
    let mut fake = Fake::new(&[("aa", b"alpha")]);
    fake.refuse = Some(code);
    let (session, fake, _work) = session(fake);
    let error = session.prepare(&["aa".into()]).await.unwrap_err();
    assert_eq!(
      error,
      USTBLError::from(InstanceError::ModpackUpdatePackUnavailable)
    );
    // Exactly one locate: nothing else is asked for in its place.
    assert_eq!(fake.calls(), vec!["locate".to_string()]);
    // And the session stays unusable rather than half prepared.
    assert!(session.fetch("aa", Path::new("unused")).await.is_err());
  }
}

#[tokio::test]
async fn a_version_that_is_no_longer_the_latest_is_stale() {
  let mut fake = Fake::new(&[("aa", b"alpha")]);
  fake.refuse = Some("NOT_LATEST");
  let (session, _fake, _work) = session(fake);
  let error = session.prepare(&["aa".into()]).await.unwrap_err();
  assert_eq!(error, USTBLError::from(InstanceError::ModpackUpdateStale));
}

#[tokio::test]
async fn nothing_is_located_when_no_file_is_wanted() {
  let (session, fake, _work) = session(Fake::new(&[("aa", b"x")]));
  session.prepare(&[]).await.unwrap();
  assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn preparing_the_same_files_again_reuses_the_first_locate() {
  let (session, fake, _work) = session(Fake::new(&[("aa", b"x"), ("bb", b"y")]));
  session.prepare(&["aa".into(), "bb".into()]).await.unwrap();
  // The fetch often needs only a subset: identical local files and rules
  // can remove entries from the manifest's early locate.
  session.prepare(&["bb".into(), "aa".into()]).await.unwrap();
  session.prepare(&["aa".into()]).await.unwrap();
  session.prepare(&["aa".into()]).await.unwrap();
  let calls = fake.calls();
  assert_eq!(calls.iter().filter(|c| *c == "locate").count(), 1);
  session.fetch("bb", &_work.join("b")).await.unwrap();
}

#[tokio::test]
async fn fetching_before_preparing_or_an_unknown_file_is_invalid() {
  let (session, _fake, work) = session(Fake::new(&[("aa", b"x")]));
  assert!(session.fetch("aa", &work.join("a")).await.is_err());
  session.prepare(&["aa".into()]).await.unwrap();
  assert!(session.fetch("zz", &work.join("z")).await.is_err());
  let _ = fs::remove_dir_all(work);
}

/// Range requests the fake got, as (pack, start, length).
fn ranges(calls: &[String]) -> Vec<(i64, u64, u64)> {
  calls
    .iter()
    .filter(|call| call.starts_with("range"))
    .map(|call| {
      let mut parts = call.split([':', '+']);
      parts.next();
      let pack = parts.next().unwrap().parse().unwrap();
      let start = parts.next().unwrap().parse().unwrap();
      let length = parts.next().unwrap().parse().unwrap();
      (pack, start, length)
    })
    .collect()
}

#[tokio::test]
async fn neighbouring_entries_share_one_range_request() {
  let fake = Fake::new(&[
    ("aa", b"alpha alpha alpha"),
    ("bb", b"beta beta"),
    ("cc", b"gamma"),
  ]);
  let (session, fake, work) = session(fake);
  let all: Vec<String> = ["aa", "bb", "cc"].map(String::from).into();
  session.prepare(&all).await.unwrap();

  let batch: Vec<PackFetch> = ["aa", "bb", "cc"]
    .iter()
    .map(|sha1| PackFetch {
      sha1: sha1.to_string(),
      dest: work.join(format!("out/{sha1}")),
    })
    .collect();
  session.fetch_batch(&batch).await.unwrap();

  // All three entries sit back to back in pack 7, so one request covers
  // the whole span from the first to the last byte.
  let ranges = ranges(&fake.calls());
  assert_eq!(ranges.len(), 1);
  assert_eq!(ranges[0].0, 7);
  assert_eq!(ranges[0].1, 0);
  let span = ranges[0].2;
  let entries: Vec<u64> = ["aa", "bb", "cc"]
    .iter()
    .map(|sha1| fake.entries[*sha1].compressed_size)
    .collect();
  assert_eq!(span, entries.iter().sum::<u64>());
  for sha1 in ["aa", "bb", "cc"] {
    let data = match sha1 {
      "aa" => b"alpha alpha alpha".as_slice(),
      "bb" => b"beta beta".as_slice(),
      _ => b"gamma".as_slice(),
    };
    assert_eq!(fs::read(work.join(format!("out/{sha1}"))).unwrap(), data);
  }
  let stats = session.stats();
  assert_eq!(stats.requests.load(Ordering::Relaxed), 1);
  assert_eq!(stats.bytes.load(Ordering::Relaxed), span);
  assert_eq!(stats.merged.load(Ordering::Relaxed), 1);
  let _ = fs::remove_dir_all(work);
}

#[tokio::test]
async fn a_lower_offset_in_the_next_pack_starts_a_new_group_without_underflow() {
  let (session, _, _) = session(Fake::new(&[]));
  let entry = |pack, data_offset| EntryLocation {
    pack,
    data_offset,
    compressed_size: 10,
    size: 10,
    compress_type: STORED,
    crc32: 0,
  };
  let located = Located {
    packs: vec![location(1), location(2)],
    entries: HashMap::from([
      ("aa".into(), entry(1, 1000)),
      ("bb".into(), entry(1, 1010)),
      ("cc".into(), entry(2, 0)),
      ("dd".into(), entry(2, 10)),
    ]),
  };
  let batch: Vec<_> = ["dd", "bb", "cc", "aa"]
    .into_iter()
    .map(|sha1| PackFetch {
      sha1: sha1.into(),
      dest: PathBuf::from(sha1),
    })
    .collect();
  let groups = session.plan_groups(&located, 1, &batch).unwrap();
  let grouped: Vec<Vec<_>> = groups
    .iter()
    .map(|group| {
      group
        .entries
        .iter()
        .map(|entry| entry.sha1.as_str())
        .collect()
    })
    .collect();
  assert_eq!(grouped, vec![vec!["aa", "bb"], vec!["cc", "dd"]]);
  assert!(groups.iter().all(|group| group
    .entries
    .iter()
    .all(|entry| entry.entry.pack == group.entries[0].entry.pack)));
}

#[tokio::test]
async fn entries_from_different_packs_are_not_merged() {
  let fake = Fake::chain(&[
    (1, &[("aa", b"alpha alpha alpha"), ("bb", b"beta")]),
    (4, &[("cc", b"gamma gamma")]),
    (9, &[("dd", b"delta")]),
  ]);
  let (session, fake, work) = session(fake);
  let all: Vec<String> = ["dd", "bb", "aa", "cc"].map(String::from).into();
  session.prepare(&all).await.unwrap();
  let batch: Vec<PackFetch> = ["aa", "bb", "cc", "dd"]
    .iter()
    .map(|sha1| PackFetch {
      sha1: sha1.to_string(),
      dest: work.join(format!("out/{sha1}")),
    })
    .collect();
  session.fetch_batch(&batch).await.unwrap();

  // aa and bb sit together in pack 1 and share one request; the other two
  // packs are read on their own.
  let ranges = ranges(&fake.calls());
  assert_eq!(ranges.len(), 3);
  assert_eq!(ranges.iter().filter(|(pack, _, _)| *pack == 1).count(), 1);
  assert_eq!(ranges.iter().filter(|(pack, _, _)| *pack == 4).count(), 1);
  assert_eq!(ranges.iter().filter(|(pack, _, _)| *pack == 9).count(), 1);
  for (sha1, data) in [
    ("aa", b"alpha alpha alpha".as_slice()),
    ("bb", b"beta".as_slice()),
    ("cc", b"gamma gamma".as_slice()),
    ("dd", b"delta".as_slice()),
  ] {
    assert_eq!(fs::read(work.join(format!("out/{sha1}"))).unwrap(), data);
  }
  let _ = fs::remove_dir_all(work);
}

/// A pack with `paddings[i]` extra bytes inserted between entry i and
/// entry i+1, so the gaps can be steered around MERGE_GAP.
struct Spaced {
  packs: HashMap<i64, Vec<u8>>,
  entries: HashMap<String, EntryLocation>,
  calls: Mutex<Vec<String>>,
  corrupt: Mutex<Option<String>>,
}

impl Spaced {
  fn new(files: &[(&str, &[u8])], paddings: &[usize]) -> Self {
    let mut pack = Vec::new();
    let mut entries = HashMap::new();
    for (index, (name, data)) in files.iter().enumerate() {
      let compressed = deflate(data);
      entries.insert(
        name.to_string(),
        EntryLocation {
          pack: 7,
          data_offset: pack.len() as u64,
          compress_type: DEFLATED,
          compressed_size: compressed.len() as u64,
          size: data.len() as u64,
          crc32: crc(data),
        },
      );
      pack.extend(compressed);
      if let Some(padding) = paddings.get(index) {
        pack.extend(vec![0u8; *padding]);
      }
    }
    Self {
      packs: HashMap::from([(7, pack)]),
      entries,
      calls: Mutex::default(),
      corrupt: Mutex::new(None),
    }
  }

  fn calls(&self) -> Vec<String> {
    self.calls.lock().unwrap().clone()
  }
}

#[async_trait]
impl PackTransport for Spaced {
  async fn locate(&self, _version_id: i64, sha1s: &[String]) -> Result<Located, TransportError> {
    self.calls.lock().unwrap().push("locate".into());
    let entries: HashMap<String, EntryLocation> = sha1s
      .iter()
      .map(|sha1| (sha1.clone(), self.entries[sha1]))
      .collect();
    Ok(Located {
      packs: vec![location(7)],
      entries,
    })
  }

  async fn read_range(
    &self,
    pack: &PackLocation,
    start: u64,
    length: u64,
    dest: &Path,
  ) -> Result<(), TransportError> {
    self
      .calls
      .lock()
      .unwrap()
      .push(format!("range:{}:{start}+{length}", pack.id));
    let mut bytes = self.packs[&pack.id][start as usize..(start + length) as usize].to_vec();
    if let Some(name) = self.corrupt.lock().unwrap().clone() {
      // Ruin the named entry's slice of this read.
      let entry = self.entries[&name];
      if start <= entry.data_offset && entry.data_offset < start + length {
        let at = (entry.data_offset - start) as usize;
        bytes[at] = bytes[at].wrapping_add(1);
      }
    }
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(dest, &bytes).unwrap();
    Ok(())
  }
}

#[tokio::test]
async fn a_gap_over_the_threshold_splits_the_read() {
  let spaced = Spaced::new(
    &[("aa", b"alpha"), ("bb", b"beta"), ("cc", b"gamma")],
    &[(MERGE_GAP as usize) + 1, 0],
  );
  let (session, fake, work) = session(spaced);
  let all: Vec<String> = ["aa", "bb", "cc"].map(String::from).into();
  session.prepare(&all).await.unwrap();
  let batch: Vec<PackFetch> = ["aa", "bb", "cc"]
    .iter()
    .map(|sha1| PackFetch {
      sha1: sha1.to_string(),
      dest: work.join(format!("out/{sha1}")),
    })
    .collect();
  session.fetch_batch(&batch).await.unwrap();

  // The gap after aa is too wide: aa is read alone, bb and cc share one.
  let ranges = ranges(&fake.calls());
  assert_eq!(ranges.len(), 2);
  assert_eq!(ranges[0].1, 0);
  let second = fake.entries["bb"].data_offset;
  assert_eq!(ranges[1].1, second);
  for (sha1, data) in [
    ("aa", b"alpha".as_slice()),
    ("bb", b"beta".as_slice()),
    ("cc", b"gamma".as_slice()),
  ] {
    assert_eq!(fs::read(work.join(format!("out/{sha1}"))).unwrap(), data);
  }
  let _ = fs::remove_dir_all(work);
}

#[tokio::test]
async fn a_bad_entry_in_a_merged_read_sends_the_group_back_to_single_reads() {
  let spaced = Spaced::new(&[("aa", b"alpha"), ("bb", b"beta")], &[0]);
  *spaced.corrupt.lock().unwrap() = Some("bb".into());
  let (session, fake, work) = session(spaced);
  session.prepare(&["aa".into(), "bb".into()]).await.unwrap();
  let batch = [
    PackFetch {
      sha1: "aa".into(),
      dest: work.join("out/aa"),
    },
    PackFetch {
      sha1: "bb".into(),
      dest: work.join("out/bb"),
    },
  ];

  let error = session.fetch_batch(&batch).await.unwrap_err();

  // The merged read decodes fine into aa, but bb is corrupt, so the group
  // falls back to single reads; the corrupt entry then fails on its own.
  assert_eq!(
    error,
    USTBLError::from(InstanceError::ModpackUpdateVerifyFailed)
  );
  let ranges = ranges(&fake.calls());
  // One merged read, then one single read per entry.
  assert_eq!(ranges.len(), 3);
  assert_eq!(ranges[0].0, 7);
  assert!(ranges[0].2 > fake.entries["aa"].compressed_size);
  assert_eq!(ranges[1].2, fake.entries["aa"].compressed_size);
  assert_eq!(ranges[2].2, fake.entries["bb"].compressed_size);
  let _ = fs::remove_dir_all(work);
}

#[tokio::test]
async fn an_expired_signature_relocates_before_the_merged_read_succeeds() {
  let mut fake = Fake::new(&[("aa", b"alpha alpha"), ("bb", b"beta beta")]);
  *fake.expire.get_mut().unwrap() = 1;
  let (session, fake, work) = session(fake);
  session.prepare(&["aa".into(), "bb".into()]).await.unwrap();
  let batch = [
    PackFetch {
      sha1: "aa".into(),
      dest: work.join("out/aa"),
    },
    PackFetch {
      sha1: "bb".into(),
      dest: work.join("out/bb"),
    },
  ];
  session.fetch_batch(&batch).await.unwrap();

  // One locate up front, one more after the expired merged read; the
  // retried merged read covers both entries in one request.
  let calls = fake.calls();
  assert_eq!(calls.iter().filter(|c| *c == "locate").count(), 2);
  let ranges = ranges(&calls);
  assert_eq!(ranges.len(), 2);
  assert_eq!(ranges[0], ranges[1]);
  assert!(ranges[0].2 > fake.entries["aa"].compressed_size);
  assert_eq!(fs::read(work.join("out/aa")).unwrap(), b"alpha alpha");
  assert_eq!(fs::read(work.join("out/bb")).unwrap(), b"beta beta");
  let _ = fs::remove_dir_all(work);
}
