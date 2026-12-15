//! A mod can contain a single hotfixed class compiled for a newer JVM. The
//! filename, build JDK and first class are not sufficient to detect this.
use crate::instance::helpers::mods::translation::file_stamp;
use crate::storage::{write_atomic, Durability};
use crate::utils::fs::ensure_no_reparse_point;
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use zip::ZipArchive;

// Only base classes count. A multi-release jar has a lower-version fallback,
// and nested libraries may be entirely optional (e.g. native optimizations).
fn jar_uses_java_25(path: &Path) -> Option<bool> {
  let mut archive = ZipArchive::new(File::open(path).ok()?).ok()?;
  let classes: Vec<_> = archive
    .file_names()
    .enumerate()
    .filter_map(|(index, name)| {
      let name = name.ok()?;
      (name.ends_with(".class")
        && !name.starts_with("META-INF/")
        && !name.ends_with("module-info.class"))
      .then_some(index)
    })
    .collect();
  for index in classes {
    let mut header = [0; 8];
    let Ok(mut entry) = archive.by_index(index) else {
      continue;
    };
    if entry.read_exact(&mut header).is_ok()
      && header[..4] == [0xca, 0xfe, 0xba, 0xbe]
      && u16::from_be_bytes([header[6], header[7]]) == 69
    {
      return Some(true);
    }
  }
  Some(false)
}

// Each directory has its own disposable cache. Never write to the instance or
// keep removed/disabled jars in the decision for the next launch.
type Entries = HashMap<String, ((u64, u64), bool)>;

fn scan(root: &Path, cache: Option<&Path>) -> bool {
  let mods = root.join("mods");
  if ensure_no_reparse_point(root, &mods).is_err() {
    return false;
  }
  let Ok(entries) = fs::read_dir(&mods) else {
    return false;
  };
  let previous: Entries = cache
    .and_then(|path| fs::read(path).ok())
    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    .unwrap_or_default();
  let mut current = Entries::new();
  let mut changed = Vec::new();
  for entry in entries.flatten() {
    let path = entry.path();
    if !path
      .extension()
      .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"))
      || !entry.file_type().is_ok_and(|ty| ty.is_file())
    {
      continue;
    }
    let Some(stamp) = file_stamp(&path) else {
      continue;
    };
    let name = entry.file_name().to_string_lossy().into_owned();
    match previous.get(&name) {
      Some(&(saved, result)) if saved == stamp => {
        current.insert(name, (stamp, result));
      }
      _ => changed.push((name, stamp)),
    }
  }
  if !changed.is_empty() {
    std::thread::scope(|scope| {
      let workers: Vec<_> = changed
        .chunks(changed.len().div_ceil(4))
        .map(|batch| {
          let mods = &mods;
          scope.spawn(move || {
            batch
              .iter()
              .filter_map(|(name, stamp)| {
                let found = jar_uses_java_25(&mods.join(name))?;
                Some((name.clone(), (*stamp, found)))
              })
              .collect::<Vec<_>>()
          })
        })
        .collect();
      for worker in workers {
        current.extend(worker.join().unwrap_or_default());
      }
    });
  }
  if current != previous {
    if let (Some(path), Ok(bytes)) = (cache, serde_json::to_vec(&current)) {
      let _ = write_atomic(path, &bytes, Durability::NoSync);
    }
  }
  if let Some((name, _)) = current.iter().find(|(_, (_, found))| *found) {
    log::info!("Java 25 bytecode detected in {name}");
    return true;
  }
  false
}

pub async fn uses_java_25(root: &Path) -> bool {
  let root = root.to_path_buf();
  tokio::task::spawn_blocking(move || {
    let cache = crate::APP_DATA_DIR.get().map(|data| {
      let key = hex::encode(Sha1::digest(root.as_os_str().as_encoded_bytes()));
      let dir = data.join("mod-java-v1");
      let _ = fs::create_dir_all(&dir);
      dir.join(format!("{key}.json"))
    });
    scan(&root, cache.as_deref())
  })
  .await
  .unwrap_or(false)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::storage::test_support::TempDir;
  use std::io::Write;
  use zip::write::SimpleFileOptions;

  fn jar(path: &Path, hotfix: bool) {
    let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
    for (name, major) in [
      ("base/Main.class", 65),
      ("META-INF/versions/25/New.class", 69),
      ("module-info.class", 69),
      ("META-INF/jarjar/optional.jar", 69),
      ("base/Last.class", if hotfix { 69 } else { 65 }),
    ] {
      zip.start_file(name, SimpleFileOptions::default()).unwrap();
      zip
        .write_all(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, major])
        .unwrap();
    }
    if hotfix {
      zip.write_all(b"extra bytes").unwrap();
    }
    zip.finish().unwrap();
  }

  #[test]
  fn only_enabled_base_classes_count_and_changes_invalidate_the_cached_hint() {
    let temp = TempDir::new("mod-java");
    let root = &temp.0;
    let cache = root.join("cache.json");
    let path = root.join("mods/random.jar");
    fs::create_dir_all(root.join("mods")).unwrap();
    jar(&path, false);
    assert!(!scan(root, Some(&cache)));
    jar(&path, true);
    assert!(scan(root, Some(&cache)));
    assert!(scan(root, Some(&cache)));
    fs::rename(&path, path.with_extension("jar.disabled")).unwrap();
    assert!(!scan(root, Some(&cache)));
    fs::write(&cache, b"broken").unwrap();
    fs::write(&path, b"unreadable").unwrap();
    jar(&root.join("mods/other.JAR"), true);
    assert!(scan(root, Some(&cache)));
  }
}
