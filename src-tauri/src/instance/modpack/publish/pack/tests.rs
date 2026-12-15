use super::*;
use std::fs;
use std::io::Seek;
use std::path::PathBuf;

fn dir() -> PathBuf {
  let dir = std::env::temp_dir().join(format!("ustbl-pack-test-{}", uuid::Uuid::new_v4()));
  fs::create_dir_all(&dir).unwrap();
  dir
}

fn object(root: &Path, name: &str, content: &[u8], stored: bool) -> PackObject {
  let path = root.join(name);
  fs::write(&path, content).unwrap();
  PackObject {
    sha1: hex::encode(Sha1::digest(content)),
    path,
    stored,
  }
}

#[cfg(any(windows, unix))]
fn dir_link(link: &Path, target: &Path) -> bool {
  #[cfg(windows)]
  {
    std::process::Command::new("cmd")
      .args(["/c", "mklink", "/J"])
      .arg(link)
      .arg(target)
      .status()
      .map(|status| status.success())
      .unwrap_or(false)
  }
  #[cfg(unix)]
  {
    std::os::unix::fs::symlink(target, link).is_ok()
  }
}

#[test]
fn the_pack_holds_each_object_under_its_hash_and_reads_back() {
  let root = dir();
  let text = b"hello pack ".repeat(100);
  let binary: Vec<u8> = (0..=255u8).collect();
  let objects = vec![
    object(&root, "a.txt", &text, false),
    object(&root, "b.bin", &binary, true),
    object(&root, "empty", b"", false),
  ];
  let dest = root.join("pack.zip");

  build_pack(&objects, &dest, &root).unwrap();
  let built = verify_pack(&dest, None).unwrap();

  assert_eq!(built.size, fs::metadata(&dest).unwrap().len());
  assert_eq!(built.sha1, hash_file(&dest).unwrap().0);
  let mut zip = zip::ZipArchive::new(File::open(&dest).unwrap()).unwrap();
  assert_eq!(zip.len(), 3);
  for object in &objects {
    let mut entry = zip.by_name(&format!("objects/{}", object.sha1)).unwrap();
    assert_eq!(
      entry.compression(),
      if object.stored {
        CompressionMethod::Stored
      } else {
        CompressionMethod::Deflated
      }
    );
    let mut content = Vec::new();
    entry.read_to_end(&mut content).unwrap();
    assert_eq!(content, fs::read(&object.path).unwrap());
  }
  let _ = fs::remove_dir_all(root);
}

#[cfg(any(windows, unix))]
#[test]
fn building_a_pack_refuses_an_instance_junction_to_an_external_file() {
  let root = dir();
  let outside = dir();
  let secret = outside.join("secret.txt");
  fs::write(&secret, b"outside").unwrap();
  let link = root.join("link");
  if !dir_link(&link, &outside) {
    println!("cannot create a junction or symlink for this test");
    return;
  }
  let objects = vec![PackObject {
    sha1: hex::encode(Sha1::digest(b"outside")),
    path: link.join("secret.txt"),
    stored: true,
  }];
  let dest = root.join("pack.zip");

  let result = build_pack(&objects, &dest, &root);

  assert!(result.is_err());
  assert_eq!(fs::read(&secret).unwrap(), b"outside");
  assert!(!dest.exists());
  #[cfg(windows)]
  let _ = fs::remove_dir(&link);
  #[cfg(unix)]
  let _ = fs::remove_file(&link);
  let _ = fs::remove_dir_all(root);
  let _ = fs::remove_dir_all(outside);
}

/// §5.2: the local header length must be computable from the entry name
/// and its own starting offset alone, so the server's verify step (and our
/// own self-check) can derive every data offset from the central directory
/// without reading local headers. Record this measured length in the
/// delivery report for cross-check against vUSTB's own constant once it
/// lands. Both entries here start well below the ZIP64 offset threshold;
/// the "entry starts at or past 4 GiB" branch is covered by the pure
/// formula test below, since building a pack that large is impractical.
#[test]
fn the_local_header_length_matches_the_ss2_formula_below_the_offset_threshold() {
  let root = dir();
  let objects = vec![
    object(&root, "a", b"alpha", false),
    object(&root, "b", &b"beta".repeat(10_000), true),
  ];
  let dest = root.join("pack.zip");
  build_pack(&objects, &dest, &root).unwrap();

  let mut zip = zip::ZipArchive::new(File::open(&dest).unwrap()).unwrap();
  for object in &objects {
    let name = format!("objects/{}", object.sha1);
    let entry = zip.by_name(&name).unwrap();
    let measured = entry.data_start().unwrap() - entry.header_start();
    assert_eq!(
      measured,
      local_header_len(&name, entry.header_start()),
      "measured local header length for {name} was {measured} bytes; \
         update LOCAL_HEADER_FIXED_LEN/ZIP64_EXTRA_SHORT_LEN if this changes"
    );
  }
  let _ = fs::remove_dir_all(root);
}

/// The formula's two branches (§5.2): a 20-byte ZIP64 extra field while
/// the entry's own offset still fits 32 bits, 28 bytes (room for the
/// offset itself) once it does not.
#[test]
fn the_local_header_length_formula_switches_at_the_offset_threshold() {
  let name = "objects/".to_string() + &"a".repeat(40);
  assert_eq!(local_header_len(&name, 0), 30 + name.len() as u64 + 20);
  assert_eq!(
    local_header_len(&name, ZIP64_OFFSET_THRESHOLD - 1),
    30 + name.len() as u64 + 20
  );
  assert_eq!(
    local_header_len(&name, ZIP64_OFFSET_THRESHOLD),
    30 + name.len() as u64 + 28
  );
  assert_eq!(
    local_header_len(&name, ZIP64_OFFSET_THRESHOLD + 1_000_000),
    30 + name.len() as u64 + 28
  );
}

#[test]
fn verify_pack_accepts_a_pack_build_pack_produced() {
  let root = dir();
  let objects = vec![
    object(&root, "a", b"alpha alpha", false),
    object(&root, "b", &b"beta".repeat(1000), true),
  ];
  let dest = root.join("pack.zip");
  build_pack(&objects, &dest, &root).unwrap();
  let built = verify_pack(&dest, None).unwrap();
  assert_eq!(verify_pack(&dest, Some(&built.sha1)).unwrap(), built);
  let _ = fs::remove_dir_all(root);
}

/// §5.2: the EOCD must sit right at the end of the file with no
/// trailing comment, even though the file's whole-sha1 still matches
/// (which only covers the bytes, not that nothing trails the EOCD record
/// logically — a comment is itself part of those bytes, so this exercises
/// `verify_pack`'s dedicated comment check rather than the sha1 one).
#[test]
fn verify_pack_rejects_a_pack_whose_eocd_carries_a_comment() {
  let root = dir();
  let objects = vec![object(&root, "a", b"alpha", false)];
  let dest = root.join("pack.zip");
  {
    let objects: Vec<&PackObject> = objects.iter().collect();
    let mut zip = ZipWriter::new(File::create(&dest).unwrap());
    for object in objects {
      let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .last_modified_time(DateTime::default())
        .unix_permissions(0o644)
        .large_file(true);
      zip
        .start_file(format!("objects/{}", object.sha1), options)
        .unwrap();
      zip.write_all(&fs::read(&object.path).unwrap()).unwrap();
    }
    zip.set_comment("not empty").unwrap();
    zip.finish().unwrap();
  }
  let (sha1, _) = hash_file(&dest).unwrap();
  assert!(verify_pack(&dest, Some(&sha1)).is_err());
  assert!(verify_pack(&dest, None).is_err());
  let _ = fs::remove_dir_all(root);
}

#[test]
fn an_entry_name_must_be_the_objects_prefix_plus_a_sha1() {
  assert!(entry_structurally_valid(
    &format!("objects/{}", "a".repeat(40)),
    None,
    false,
    false,
    CompressionMethod::Stored,
    0,
    30 + 8 + 40 + 20,
    0,
  ));
  assert!(!entry_structurally_valid(
    "not-objects/aaaa",
    None,
    false,
    false,
    CompressionMethod::Stored,
    0,
    0,
    0,
  ));
  assert!(!entry_structurally_valid(
    &format!("objects/{}", "a".repeat(10)),
    None,
    false,
    false,
    CompressionMethod::Stored,
    0,
    0,
    0,
  ));
}

#[test]
fn entries_must_be_strictly_sorted_with_no_repeated_name() {
  let a = format!("objects/{}", "a".repeat(40));
  let b = format!("objects/{}", "b".repeat(40));
  // Strictly greater than the previous entry: fine.
  assert!(entry_structurally_valid(
    &b,
    Some(&a),
    false,
    false,
    CompressionMethod::Stored,
    100,
    100 + local_header_len(&b, 100),
    100,
  ));
  // The same name twice (a duplicate object entry) is rejected...
  assert!(!entry_structurally_valid(
    &a,
    Some(&a),
    false,
    false,
    CompressionMethod::Stored,
    0,
    0,
    0,
  ));
  // ...as is one that is out of order.
  assert!(!entry_structurally_valid(
    &a,
    Some(&b),
    false,
    false,
    CompressionMethod::Stored,
    0,
    0,
    0,
  ));
}

#[test]
fn encryption_a_data_descriptor_or_an_unsupported_method_is_rejected() {
  let name = format!("objects/{}", "a".repeat(40));
  let valid = |encrypted, using_data_descriptor, compression| {
    entry_structurally_valid(
      &name,
      None,
      encrypted,
      using_data_descriptor,
      compression,
      0,
      local_header_len(&name, 0),
      0,
    )
  };
  assert!(valid(false, false, CompressionMethod::Stored));
  assert!(valid(false, false, CompressionMethod::Deflated));
  assert!(!valid(true, false, CompressionMethod::Stored));
  assert!(!valid(false, true, CompressionMethod::Stored));
  assert!(!valid(false, false, CompressionMethod::BZIP2));
}

#[test]
fn verify_pack_rejects_a_pack_whose_whole_sha1_does_not_match() {
  let root = dir();
  let objects = vec![object(&root, "a", b"alpha", false)];
  let dest = root.join("pack.zip");
  build_pack(&objects, &dest, &root).unwrap();
  assert!(verify_pack(&dest, Some(&"0".repeat(40))).is_err());
  let _ = fs::remove_dir_all(root);
}

#[test]
fn verify_pack_rejects_an_entry_whose_content_was_tampered_with_but_still_decompresses() {
  let root = dir();
  let objects = vec![
    object(&root, "a", b"alpha alpha alpha alpha", false),
    object(&root, "b", b"beta beta beta beta", false),
  ];
  let dest = root.join("pack.zip");
  build_pack(&objects, &dest, &root).unwrap();
  let built = verify_pack(&dest, None).unwrap();

  // Flip a byte inside the first (stored or deflated) entry's compressed
  // data without touching lengths, so the file still parses as a zip but
  // an entry's content (and so its CRC32/sha1) no longer matches.
  let mut file = fs::OpenOptions::new().write(true).open(&dest).unwrap();
  let mut zip = zip::ZipArchive::new(File::open(&dest).unwrap()).unwrap();
  let entry = zip.by_index(0).unwrap();
  let data_start = entry.data_start().unwrap();
  drop(entry);
  drop(zip);
  file.seek(std::io::SeekFrom::Start(data_start)).unwrap();
  file.write_all(&[0xFF]).unwrap();

  assert!(verify_pack(&dest, Some(&built.sha1)).is_err());
  // A just-built pack is checked without a sha1 to compare against; the
  // entry check alone still catches the change.
  assert!(verify_pack(&dest, None).is_err());
  let _ = fs::remove_dir_all(root);
}

#[test]
fn the_same_objects_give_the_same_bytes_in_any_order_and_any_place() {
  let root = dir();
  let mut objects = vec![
    object(&root, "a", b"alpha alpha alpha", false),
    object(&root, "b", b"beta", true),
    object(&root, "c", &b"gamma".repeat(500), false),
  ];
  let built = |objects: &[PackObject], dest: PathBuf| {
    build_pack(objects, &dest, &root).unwrap();
    hash_file(&dest).unwrap()
  };
  let first = built(&objects, root.join("one.zip"));
  objects.reverse();
  let second = built(&objects, root.join("two.zip"));
  assert_eq!(first, second);

  // Rebuilt later from copies of the files, the pack is still the same.
  let moved = dir();
  let copies: Vec<PackObject> = objects
    .iter()
    .map(|o| {
      let path = moved.join(o.path.file_name().unwrap());
      fs::copy(&o.path, &path).unwrap();
      PackObject { path, ..o.clone() }
    })
    .collect();
  assert_eq!(built(&copies, moved.join("three.zip")), first);
  let _ = fs::remove_dir_all(root);
  let _ = fs::remove_dir_all(moved);
}

/// Deterministic bytes that do not compress (a fixed xorshift stream).
fn noise(len: usize, seed: u64) -> Vec<u8> {
  let mut state = seed;
  (0..len)
    .map(|_| {
      state ^= state << 13;
      state ^= state >> 7;
      state ^= state << 17;
      state as u8
    })
    .collect()
}

/// A fixed sample's pack, pinned to the bytes `build_pack` produced before
/// the whole-file hash moved into `verify_pack` (7fa2320). Objects span
/// several copy buffers, both methods, text and incompressible data, and an
/// empty file. A change here means the platform-side pack hash of an
/// unchanged instance changed too.
#[test]
fn a_fixed_sample_still_packs_to_the_same_bytes() {
  let root = dir();
  let text = b"[general]\nkey = value\n".repeat(40_000);
  let objects = vec![
    object(&root, "text", &text, false),
    object(&root, "noise-deflated", &noise(700_000, 1), false),
    object(&root, "noise-stored", &noise(300_000, 2), true),
    object(&root, "small", b"small", true),
    object(&root, "empty", b"", false),
  ];
  let dest = root.join("pack.zip");
  build_pack(&objects, &dest, &root).unwrap();
  let expected = VerifiedPack {
    sha1: "9f3f8b0b84b9c4e8096f7ec8fb035b1bb3311146".into(),
    size: 1_003_380,
  };
  assert_eq!(verify_pack(&dest, None).unwrap(), expected);
  let (sha1, size) = hash_file(&dest).unwrap();
  assert_eq!(VerifiedPack { sha1, size }, expected);
  let _ = fs::remove_dir_all(root);
}

/// Resume after the pack went missing: the same objects come out as the
/// recorded pack and pass the self-check.
#[test]
fn a_rebuilt_pack_that_matches_the_record_is_kept() {
  let root = dir();
  let objects = vec![
    object(&root, "a", b"alpha alpha", false),
    object(&root, "b", &noise(5_000, 3), true),
  ];
  let first = root.join("first.zip");
  build_pack(&objects, &first, &root).unwrap();
  let recorded = verify_pack(&first, None).unwrap();

  let dest = root.join("pack.zip");
  rebuild_pack(&objects, &dest, &recorded.sha1, recorded.size, &root).unwrap();
  assert_eq!(hash_file(&dest).unwrap(), (recorded.sha1, recorded.size));
  let _ = fs::remove_dir_all(root);
}

/// A rebuild that does not reproduce the recorded sha1 (or size) fails and
/// leaves no pack behind for the upload to pick up.
#[test]
fn a_rebuilt_pack_that_differs_from_the_record_fails_and_is_removed() {
  let root = dir();
  let objects = vec![object(&root, "a", b"alpha alpha", false)];
  let first = root.join("first.zip");
  build_pack(&objects, &first, &root).unwrap();
  let recorded = verify_pack(&first, None).unwrap();

  let dest = root.join("pack.zip");
  let error = rebuild_pack(&objects, &dest, &"0".repeat(40), recorded.size, &root).unwrap_err();
  assert!(error.0.contains("发生了变化"), "{}", error.0);
  assert!(!dest.exists());

  let error = rebuild_pack(&objects, &dest, &recorded.sha1, recorded.size + 1, &root).unwrap_err();
  assert!(error.0.contains("发生了变化"), "{}", error.0);
  assert!(!dest.exists());
  let _ = fs::remove_dir_all(root);
}

#[test]
fn a_file_that_changed_after_scanning_fails_the_build() {
  let root = dir();
  let objects = vec![object(&root, "a", b"before", false)];
  fs::write(&objects[0].path, b"after").unwrap();
  assert!(build_pack(&objects, &root.join("p.zip"), &root).is_err());
  let _ = fs::remove_dir_all(root);
}

/// Fresh publish: the pack was just built and verified in this process, so
/// `ensure_pack` may skip the second read-back.
#[test]
fn a_pack_marked_verified_stays_verified_while_its_stat_holds() {
  let root = dir();
  let dest = root.join("pack.zip");
  fs::write(&dest, b"pack-bytes").unwrap();
  let meta = fs::metadata(&dest).unwrap();
  mark_verified(&dest, meta.len(), meta.modified().unwrap());
  assert!(is_verified(&dest));
  let _ = fs::remove_dir_all(root);
}

/// Resume: a pack from an earlier run is not in this process's registry and
/// gets the full self-check, as does one whose bytes moved since the mark.
#[test]
fn an_unmarked_or_moved_pack_is_verified_again() {
  let root = dir();
  // Never marked: a pack resumed from disk after a restart.
  assert!(!is_verified(&root.join("resumed.zip")));

  let dest = root.join("pack.zip");
  fs::write(&dest, b"pack-bytes").unwrap();
  let meta = fs::metadata(&dest).unwrap();
  mark_verified(&dest, meta.len(), meta.modified().unwrap());
  assert!(is_verified(&dest));

  // Same length, new write: the modification time drops the mark.
  std::thread::sleep(std::time::Duration::from_millis(20));
  fs::write(&dest, b"PACK-BYTES").unwrap();
  assert!(!is_verified(&dest));

  // A different size drops it too.
  fs::write(&dest, b"longer pack-bytes").unwrap();
  assert!(!is_verified(&dest));
  let _ = fs::remove_dir_all(root);
}
