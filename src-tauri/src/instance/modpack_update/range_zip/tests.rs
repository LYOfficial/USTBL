use super::testing::*;
use super::*;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn sample() -> Vec<TestEntry> {
  vec![
    TestEntry::new("manifest.json", b"{\"name\":\"pack\"}"),
    TestEntry::new(
      "overrides/config/a.toml",
      b"key = 1\n".repeat(500).as_slice(),
    ),
    TestEntry::new("overrides/mods/b.jar", &[7u8; 3000]).stored(),
    TestEntry::new("overrides/empty.txt", b""),
    TestEntry::new("overrides/", b"").stored(),
  ]
}

async fn read_all(listing: &ZipListing, source: &dyn RangeSource, name: &str) -> Vec<u8> {
  let entry = listing.find(name).unwrap();
  listing
    .read_entry_bytes(source, entry, u64::MAX)
    .await
    .unwrap()
}

#[tokio::test]
async fn the_listing_matches_what_the_zip_crate_reads() {
  let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
  let deflated = zip::write::SimpleFileOptions::default()
    .system(zip::System::Unix)
    .unix_permissions(0o644);
  let stored = deflated.compression_method(zip::CompressionMethod::Stored);
  writer.start_file("manifest.json", deflated).unwrap();
  writer.write_all(b"{\"name\":\"pack\"}").unwrap();
  writer
    .start_file("overrides/config/a.toml", deflated)
    .unwrap();
  writer.write_all(&b"key = 1\n".repeat(500)).unwrap();
  writer.start_file("overrides/mods/b.jar", stored).unwrap();
  writer.write_all(&[7u8; 3000]).unwrap();
  writer.add_directory("overrides/empty/", stored).unwrap();
  let bytes = writer.finish().unwrap().into_inner();

  let source = BytesSource::new(bytes.clone());
  let listing = read_listing(&source).await.unwrap();
  let mut reference = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
  assert_eq!(listing.entries.len(), reference.len());
  for (index, entry) in listing.entries.iter().enumerate() {
    let known = reference.by_index(index).unwrap();
    assert_eq!(entry.name, known.name().unwrap().as_ref());
    assert_eq!(entry.crc32, known.crc32());
    assert_eq!(entry.size, known.size());
    assert_eq!(entry.compressed_size, known.compressed_size());
    assert_eq!(entry.is_dir(), known.is_dir());
    assert_eq!(entry.unix_mode(), known.unix_mode());
  }
  assert_eq!(
    read_all(&listing, &source, "manifest.json").await,
    b"{\"name\":\"pack\"}"
  );
  assert_eq!(
    read_all(&listing, &source, "overrides/config/a.toml").await,
    b"key = 1\n".repeat(500)
  );
  assert_eq!(
    read_all(&listing, &source, "overrides/mods/b.jar").await,
    vec![7u8; 3000]
  );
}

#[tokio::test]
async fn a_small_archive_is_listed_with_one_request() {
  let source = BytesSource::new(build_zip(&sample(), b"", false));
  let listing = read_listing(&source).await.unwrap();
  assert_eq!(source.requests(), 1);
  assert_eq!(listing.entries.len(), 5);
  assert!(listing.entries[4].is_dir());
}

#[tokio::test]
async fn a_comment_does_not_hide_the_end_record() {
  for comment in [b"hello".to_vec(), vec![b'x'; 60_000], {
    // A signature inside the comment whose length field does not reach the
    // end of the data is not an end record.
    let mut fake = EOCD_SIGNATURE.to_le_bytes().to_vec();
    fake.extend(vec![0u8; 16]);
    fake.extend(5u16.to_le_bytes());
    fake.extend(b"..");
    fake
  }] {
    let source = BytesSource::new(build_zip(&sample(), &comment, false));
    let listing = read_listing(&source).await.unwrap();
    assert_eq!(
      listing.entries.len(),
      5,
      "comment of {} bytes",
      comment.len()
    );
    assert_eq!(
      read_all(&listing, &source, "manifest.json").await,
      b"{\"name\":\"pack\"}"
    );
  }
}

#[tokio::test]
async fn zip64_end_records_and_entry_fields_are_followed() {
  let entries = vec![
    TestEntry::new("manifest.json", b"{}").zip64(),
    TestEntry::new("overrides/a.txt", b"alpha")
      .stored()
      .zip64()
      .local_extra(11),
    TestEntry::new("overrides/b.txt", b"beta"),
  ];
  for records in [false, true] {
    let source = BytesSource::new(build_zip(&entries, b"c", records));
    let listing = read_listing(&source).await.unwrap();
    assert_eq!(listing.entries.len(), 3, "zip64 records: {records}");
    assert_eq!(
      read_all(&listing, &source, "overrides/a.txt").await,
      b"alpha"
    );
    assert_eq!(
      read_all(&listing, &source, "overrides/b.txt").await,
      b"beta"
    );
    assert_eq!(listing.find("overrides/a.txt").unwrap().size, 5);
  }
}

#[tokio::test]
async fn a_directory_beyond_the_tail_costs_a_second_request() {
  let entries: Vec<TestEntry> = (0..3000)
    .map(|index| {
      TestEntry::new(
        &format!("overrides/config/some/long/path/{index:05}.toml"),
        b"x",
      )
    })
    .collect();
  let bytes = build_zip(&entries, b"", true);
  let source = BytesSource::new(bytes);
  let listing = read_listing(&source).await.unwrap();
  assert_eq!(listing.entries.len(), 3000);
  assert!(listing.total_len - listing.directory_offset > TAIL_READ);
  // The tail, then the directory; the zip64 record sits in the tail.
  assert_eq!(source.requests(), 2);
}

#[tokio::test]
async fn entries_are_read_with_their_local_extra_field() {
  let entries = vec![
    TestEntry::new("overrides/a.txt", &b"a".repeat(10_000)).local_extra(40),
    TestEntry::new("overrides/b.txt", b"stored")
      .stored()
      .local_extra(3),
  ];
  let source = BytesSource::new(build_zip(&entries, b"", false));
  let listing = read_listing(&source).await.unwrap();
  assert_eq!(
    read_all(&listing, &source, "overrides/a.txt").await,
    b"a".repeat(10_000)
  );
  assert_eq!(
    read_all(&listing, &source, "overrides/b.txt").await,
    b"stored"
  );
  let key = listing
    .hash_entry(&source, listing.find("overrides/b.txt").unwrap())
    .await
    .unwrap();
  assert_eq!(key.sha1, hex::encode(Sha1::digest(b"stored")));
  assert_eq!(key.size, 6);
}

#[tokio::test]
async fn damaged_entries_are_refused() {
  let bytes = build_zip(&sample(), b"", false);
  let source = BytesSource::new(bytes.clone());
  let listing = read_listing(&source).await.unwrap();

  // A flipped byte in stored data fails the CRC32.
  let entry = listing.find("overrides/mods/b.jar").unwrap().clone();
  let mut damaged = bytes.clone();
  damaged[entry.header_offset as usize + LOCAL_LEN + entry.name.len() + 10] ^= 0xff;
  let damaged = BytesSource::new(damaged);
  let error = listing
    .read_entry_bytes(&damaged, &entry, u64::MAX)
    .await
    .unwrap_err();
  assert!(error.0.contains("CRC32"), "{error}");

  // A size that disagrees with the content.
  let mut lying = entry.clone();
  lying.size += 1;
  lying.compressed_size += 1;
  assert!(listing
    .read_entry_bytes(&source, &lying, u64::MAX)
    .await
    .is_err());
  let mut short = listing.find("overrides/config/a.toml").unwrap().clone();
  short.size -= 1;
  assert!(listing
    .read_entry_bytes(&source, &short, u64::MAX)
    .await
    .is_err());

  // Over the caller's limit, encrypted, an unknown method.
  assert!(listing.read_entry_bytes(&source, &entry, 10).await.is_err());
  let mut encrypted = entry.clone();
  encrypted.flags |= FLAG_ENCRYPTED;
  assert!(listing
    .read_entry_bytes(&source, &encrypted, u64::MAX)
    .await
    .is_err());
  let mut other = entry.clone();
  other.method = 12;
  assert!(listing
    .read_entry_bytes(&source, &other, u64::MAX)
    .await
    .is_err());

  // A local header that names another entry.
  let mut elsewhere = entry.clone();
  elsewhere.header_offset = listing.find("manifest.json").unwrap().header_offset;
  assert!(listing
    .read_entry_bytes(&source, &elsewhere, u64::MAX)
    .await
    .is_err());
}

#[tokio::test]
async fn an_archive_that_does_not_parse_is_refused() {
  let good = build_zip(&sample(), b"", false);
  for bad in [
    Vec::new(),
    b"not a zip at all".to_vec(),
    good[..good.len() - 10].to_vec(),
    // Prepended data moves every offset.
    [b"prefix".to_vec(), good.clone()].concat(),
  ] {
    let source = BytesSource::new(bad);
    assert!(read_listing(&source).await.is_err());
  }
  // Two entries under one name.
  let twice = vec![TestEntry::new("a.txt", b"1"), TestEntry::new("a.txt", b"2")];
  assert!(
    read_listing(&BytesSource::new(build_zip(&twice, b"", false)))
      .await
      .is_err()
  );
  // A name that is not UTF-8 and has no flag for it.
  let mut raw = build_zip(&[TestEntry::new("abc", b"1")], b"", false);
  let at = raw
    .windows(4)
    .rposition(|w| w == CENTRAL_SIGNATURE.to_le_bytes())
    .unwrap();
  raw[at + 8] = 0;
  raw[at + 9] = 0;
  raw[at + CENTRAL_LEN] = 0xe9;
  assert!(read_listing(&BytesSource::new(raw)).await.is_err());
}

#[tokio::test]
async fn symlink_and_mode_come_from_unix_archives() {
  let entries = vec![
    TestEntry::new("overrides/link", b"target").mode(0o120777),
    TestEntry::new("overrides/file", b"x"),
  ];
  let source = BytesSource::new(build_zip(&entries, b"", false));
  let listing = read_listing(&source).await.unwrap();
  assert!(listing.find("overrides/link").unwrap().is_symlink());
  assert!(!listing.find("overrides/file").unwrap().is_symlink());
}

#[tokio::test]
async fn a_local_file_gives_the_same_listing() {
  let bytes = build_zip(&sample(), b"tail", true);
  let path = std::env::temp_dir().join(format!("ustbl-range-{}.zip", uuid::Uuid::new_v4()));
  std::fs::write(&path, &bytes).unwrap();
  let local = LocalSource::new(&path);
  let listing = read_listing(&local).await.unwrap();
  assert_eq!(
    listing,
    read_listing(&BytesSource::new(bytes)).await.unwrap()
  );
  assert_eq!(
    read_all(&listing, &local, "overrides/mods/b.jar").await,
    vec![7u8; 3000]
  );
  assert!(local.read(listing.total_len, 1).await.is_err());
  let _ = std::fs::remove_file(path);
}

// ---- HTTP ------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Behaviour {
  Honest,
  /// Answers 200 with the whole body.
  IgnoreRange,
  /// Reports a total that is one more on every answer after the first.
  DriftingTotal,
  /// Answers 404.
  Missing,
  /// Refuses suffix ranges with 501, as some CDNs do; explicit ranges work.
  NoSuffix,
}

struct TestServer {
  url: Url,
  requests: Arc<AtomicUsize>,
}

async fn serve(data: Vec<u8>, behaviour: Behaviour) -> TestServer {
  use tokio::io::{AsyncReadExt, AsyncWriteExt};
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
  let url = Url::parse(&format!(
    "http://{}/pack.zip",
    listener.local_addr().unwrap()
  ))
  .unwrap();
  let requests = Arc::new(AtomicUsize::new(0));
  let counter = requests.clone();
  tokio::spawn(async move {
    loop {
      let Ok((mut stream, _)) = listener.accept().await else {
        return;
      };
      let (data, counter) = (data.clone(), counter.clone());
      tokio::spawn(async move {
        let mut head = Vec::new();
        let mut buffer = [0u8; 1024];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
          let read = stream.read(&mut buffer).await.unwrap_or(0);
          if read == 0 {
            return;
          }
          head.extend_from_slice(&buffer[..read]);
        }
        let seen = counter.fetch_add(1, Ordering::SeqCst);
        let head = String::from_utf8_lossy(&head).to_lowercase();
        let range = head
          .lines()
          .find_map(|line| line.strip_prefix("range: bytes="))
          .map(str::to_string);
        let total = data.len() as u64;
        let (status, extra, body): (&str, String, &[u8]) = match (behaviour, range) {
          (Behaviour::Missing, _) => ("404 Not Found", String::new(), b""),
          (Behaviour::IgnoreRange, _) | (_, None) => ("200 OK", String::new(), &data),
          (Behaviour::NoSuffix, Some(range)) if range.starts_with('-') => (
            "501 Not Implemented",
            String::new(),
            b"Unsupported client range",
          ),
          (_, Some(range))
            if range.split_once('-').is_some_and(|(first, _)| {
              first
                .trim()
                .parse::<u64>()
                .is_ok_and(|first| first >= total)
            }) =>
          {
            ("416 Range Not Satisfiable", String::new(), b"")
          }
          (_, Some(range)) => {
            let (first, last) = match range.split_once('-').unwrap() {
              ("", suffix) => {
                let suffix: u64 = suffix.trim().parse().unwrap();
                (total - suffix.min(total), total - 1)
              }
              (first, last) => (
                first.trim().parse().unwrap(),
                last.trim().parse::<u64>().unwrap().min(total - 1),
              ),
            };
            let reported = if behaviour == Behaviour::DriftingTotal && seen > 1 {
              total + 1
            } else {
              total
            };
            (
              "206 Partial Content",
              format!("Content-Range: bytes {first}-{last}/{reported}\r\n"),
              &data[first as usize..=last as usize],
            )
          }
        };
        let response = format!(
          "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
          body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.write_all(body).await;
      });
    }
  });
  TestServer { url, requests }
}

fn client() -> reqwest::Client {
  reqwest::Client::builder()
    .no_gzip()
    .no_proxy()
    .build()
    .unwrap()
}

#[tokio::test]
async fn an_http_server_that_honours_ranges_serves_the_listing_and_entries() {
  let bytes = build_zip(&sample(), b"", false);
  let server = serve(bytes.clone(), Behaviour::Honest).await;
  let source = HttpSource::new(client(), vec![server.url.clone()], None);
  let listing = read_listing(&source).await.unwrap();
  assert_eq!(listing.total_len, bytes.len() as u64);
  assert_eq!(source.pinned(), Some(server.url.clone()));
  assert_eq!(
    read_all(&listing, &source, "overrides/mods/b.jar").await,
    vec![7u8; 3000]
  );
  assert_eq!(
    read_all(&listing, &source, "overrides/config/a.toml").await,
    b"key = 1\n".repeat(500)
  );
  // A probe for the length and the tail, then a header and a body request per entry.
  assert_eq!(server.requests.load(Ordering::SeqCst), 2 + 2 * 2);
}

#[tokio::test]
async fn a_server_that_refuses_suffix_ranges_serves_the_listing_and_entries() {
  let bytes = build_zip(&sample(), b"", false);
  let server = serve(bytes.clone(), Behaviour::NoSuffix).await;
  let source = HttpSource::new(client(), vec![server.url.clone()], None);
  let listing = read_listing(&source).await.unwrap();
  assert_eq!(listing.total_len, bytes.len() as u64);
  assert_eq!(source.pinned(), Some(server.url.clone()));
  assert_eq!(
    read_all(&listing, &source, "overrides/mods/b.jar").await,
    vec![7u8; 3000]
  );
  assert_eq!(
    read_all(&listing, &source, "overrides/config/a.toml").await,
    b"key = 1\n".repeat(500)
  );
  // With the length known, the tail is one explicit range.
  let known = HttpSource::new(client(), vec![server.url.clone()], Some(bytes.len() as u64));
  let before = server.requests.load(Ordering::SeqCst);
  assert_eq!(read_listing(&known).await.unwrap(), listing);
  assert_eq!(server.requests.load(Ordering::SeqCst), before + 1);
}

#[tokio::test]
async fn a_tail_shorter_than_the_archive_is_an_explicit_range_too() {
  let mut entries = vec![TestEntry::new("overrides/big.bin", &vec![9u8; 300 * 1024]).stored()];
  entries.extend(sample());
  let bytes = build_zip(&entries, b"", false);
  assert!(bytes.len() as u64 > TAIL_READ);
  let server = serve(bytes.clone(), Behaviour::NoSuffix).await;
  let source = HttpSource::new(client(), vec![server.url.clone()], None);
  let listing = read_listing(&source).await.unwrap();
  assert_eq!(listing.total_len, bytes.len() as u64);
  assert_eq!(
    read_all(&listing, &source, "overrides/big.bin").await,
    vec![9u8; 300 * 1024]
  );
}

#[tokio::test]
async fn a_server_that_ignores_range_is_refused() {
  let server = serve(build_zip(&sample(), b"", false), Behaviour::IgnoreRange).await;
  let source = HttpSource::new(client(), vec![server.url.clone()], None);
  let error = read_listing(&source).await.unwrap_err();
  assert!(error.0.contains("200"), "{error}");
  assert_eq!(source.pinned(), None);
}

#[tokio::test]
async fn a_total_that_changes_or_disagrees_with_the_known_size_is_refused() {
  let bytes = build_zip(&sample(), b"", false);
  let server = serve(bytes.clone(), Behaviour::DriftingTotal).await;
  let source = HttpSource::new(client(), vec![server.url.clone()], None);
  let listing = read_listing(&source).await.unwrap();
  let entry = listing.find("overrides/mods/b.jar").unwrap();
  let error = listing
    .read_entry_bytes(&source, entry, u64::MAX)
    .await
    .unwrap_err();
  assert!(error.0.contains("in total"), "{error}");

  let honest = serve(bytes.clone(), Behaviour::Honest).await;
  let source = HttpSource::new(
    client(),
    vec![honest.url.clone()],
    Some(bytes.len() as u64 + 5),
  );
  assert!(read_listing(&source).await.is_err());
}

#[tokio::test]
async fn the_next_url_is_tried_when_the_first_cannot_serve_ranges() {
  let bytes = build_zip(&sample(), b"", false);
  let missing = serve(bytes.clone(), Behaviour::Missing).await;
  let ignoring = serve(bytes.clone(), Behaviour::IgnoreRange).await;
  let honest = serve(bytes, Behaviour::Honest).await;
  let source = HttpSource::new(
    client(),
    vec![
      missing.url.clone(),
      ignoring.url.clone(),
      honest.url.clone(),
    ],
    None,
  );
  let listing = read_listing(&source).await.unwrap();
  assert_eq!(source.pinned(), Some(honest.url.clone()));
  assert_eq!(listing.entries.len(), 5);
  // Once pinned, the others are left alone.
  let before = (
    missing.requests.load(Ordering::SeqCst),
    ignoring.requests.load(Ordering::SeqCst),
  );
  read_all(&listing, &source, "manifest.json").await;
  assert_eq!(
    before,
    (
      missing.requests.load(Ordering::SeqCst),
      ignoring.requests.load(Ordering::SeqCst)
    )
  );
}

#[test]
fn content_range_headers_are_parsed_strictly() {
  assert_eq!(parse_content_range("bytes 0-99/1000"), Some((0, 99, 1000)));
  assert_eq!(parse_content_range("bytes 5-5/6"), Some((5, 5, 6)));
  for bad in [
    "bytes 0-99/*",
    "items 0-1/2",
    "bytes */10",
    "bytes 0-1",
    "bytes a-b/c",
  ] {
    assert_eq!(parse_content_range(bad), None, "{bad}");
  }
}
