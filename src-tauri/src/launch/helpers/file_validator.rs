use crate::error::{USTBLError, USTBLResult};
use crate::instance::helpers::asset_index::AssetIndex;
use crate::instance::helpers::asset_index::{asset_index_file, load_asset_index};
use crate::instance::helpers::client_json::{DownloadsArtifact, LibrariesValue, McClientInfo};
use crate::instance::helpers::library_rules;
use crate::instance::models::misc::InstanceError;
use crate::launch::helpers::misc::get_natives_string;
use crate::launch::models::LaunchError;
use crate::resource::helpers::misc::{download_source_candidates, get_download_api};
use crate::resource::models::{ResourceType, SourceType};
use crate::storage::load_json_async;
use crate::tasks::download::{DownloadParam, DownloadTransferOptions};
use crate::tasks::PTaskParam;
use crate::utils::fs::validate_sha1;
use futures::future::join_all;
use futures::stream::{self, StreamExt, TryStreamExt};
use semver::Version;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tauri::AppHandle;
use tokio::fs;
use zip::ZipArchive;

const VANILLA_DOWNLOAD_ATTEMPTS: usize = 10;

fn vanilla_download_param(
  mut sources: Vec<url::Url>,
  dest: PathBuf,
  sha1: String,
) -> USTBLResult<DownloadParam> {
  let src = sources
    .first()
    .cloned()
    .ok_or_else(|| USTBLError("no vanilla download source available".to_string()))?;
  sources.remove(0);

  Ok(DownloadParam {
    src,
    dest,
    filename: None,
    sha1: (!sha1.is_empty()).then_some(sha1),
    custom_headers: None,
    transfer_options: DownloadTransferOptions::resumable(sources, VANILLA_DOWNLOAD_ATTEMPTS),
  })
}

fn classpath_libraries(client: &McClientInfo) -> impl Iterator<Item = LibrariesValue> {
  merge_library_lists(&client.libraries, &[])
    .into_iter()
    .filter(|lib| lib.natives.is_none())
}

pub fn get_nonnative_library_artifacts(client_info: &McClientInfo) -> Vec<DownloadsArtifact> {
  classpath_libraries(client_info)
    .filter_map(|lib| lib.downloads?.artifact)
    .collect()
}

fn native_libraries(client: &McClientInfo) -> impl Iterator<Item = (LibrariesValue, String)> {
  merge_library_lists(&client.libraries, &[])
    .into_iter()
    .filter_map(|lib| {
      let classifier = get_natives_string(lib.natives.as_ref()?)?;
      Some((lib, classifier))
    })
}

pub fn get_native_library_artifacts(client_info: &McClientInfo) -> Vec<DownloadsArtifact> {
  native_libraries(client_info)
    .filter_map(|(lib, native)| lib.downloads?.classifiers?.remove(&native))
    .collect()
}

pub async fn get_invalid_library_files(
  priority: &[SourceType],
  library_path: &Path,
  client_info: &McClientInfo,
  check_hash: bool,
) -> USTBLResult<Vec<PTaskParam>> {
  let mut artifacts = Vec::new();
  artifacts.extend(get_native_library_artifacts(client_info));
  artifacts.extend(get_nonnative_library_artifacts(client_info));
  if let Some(profile) = &client_info.component_profile {
    artifacts.extend(profile.maven_files.clone());
  }

  let mut seen = HashSet::new();
  artifacts.retain(|artifact| seen.insert(artifact.clone()));
  let futs = artifacts.into_iter().map(move |artifact| async move {
    let relative = safe_relative_library_path(&artifact.path)?;
    let file_path = library_path.join(relative);
    let exists = fs::try_exists(&file_path).await?;
    let size_matches = !exists
      || artifact.size <= 0
      || fs::metadata(&file_path).await?.len() == artifact.size as u64;
    if exists
      && size_matches
      && (!check_hash
        || artifact.sha1.is_empty()
        || validate_sha1(file_path.clone(), artifact.sha1.clone()).is_ok())
    {
      Ok(None)
    } else if artifact.url.is_empty() {
      Err(LaunchError::GameFilesIncomplete.into())
    } else {
      let sources = download_source_candidates(
        &url::Url::parse(&artifact.url)?,
        &[
          ResourceType::Libraries,
          ResourceType::FabricMaven,
          ResourceType::ForgeMaven,
          ResourceType::ForgeMavenNew,
          ResourceType::NeoforgeMaven,
        ],
        priority,
      )?;
      Ok(Some(PTaskParam::Download(vanilla_download_param(
        sources,
        file_path,
        artifact.sha1.clone(),
      )?)))
    }
  });

  let results: Vec<USTBLResult<Option<PTaskParam>>> = join_all(futs).await;

  let mut params = Vec::new();
  for r in results {
    if let Some(p) = r? {
      params.push(p);
    }
  }

  Ok(params)
}

pub struct LibraryParts {
  pub path: String,
  pub pack_name: String,
  pub pack_version: String,
  pub classifier: Option<String>,
  pub extension: String,
}

fn is_safe_library_segment(segment: &str) -> bool {
  !segment.is_empty()
    && segment != "."
    && segment != ".."
    && !segment.contains(['/', '\\', ':', '\0'])
}

/// Validates a declared Maven/library relative path so it cannot escape the
/// libraries root via `..`, root prefixes, or Windows drive/backslash tricks.
pub fn safe_relative_library_path(raw: &str) -> USTBLResult<PathBuf> {
  if raw.is_empty() || raw.contains(['\\', ':', '\0']) {
    return Err(InstanceError::InvalidSourcePath.into());
  }
  let mut result = PathBuf::new();
  let mut count = 0usize;
  for component in Path::new(raw).components() {
    match component {
      std::path::Component::Normal(part) => {
        let s = part.to_str().ok_or(InstanceError::InvalidSourcePath)?;
        if s.is_empty() || s == "." || s == ".." {
          return Err(InstanceError::InvalidSourcePath.into());
        }
        result.push(part);
        count += 1;
      }
      _ => return Err(InstanceError::InvalidSourcePath.into()),
    }
  }
  if count == 0 {
    return Err(InstanceError::InvalidSourcePath.into());
  }
  Ok(result)
}

pub fn parse_library_name(name: &str, native: Option<String>) -> USTBLResult<LibraryParts> {
  let parts: Vec<&str> = name.split('@').collect();
  if parts.len() > 2 {
    return Err(InstanceError::InvalidSourcePath.into());
  }
  let file_ext = if parts.len() > 1 {
    parts[1].to_string()
  } else {
    "jar".to_string()
  };
  let mut name_split: Vec<String> = parts[0].split(':').map(|s| s.to_string()).collect();
  if name_split.len() < 3 {
    Err(InstanceError::InvalidSourcePath.into())
  } else {
    if let Some(native) = native {
      name_split.push(native);
    }
    let group_segments: Vec<&str> = name_split[0].split('.').collect();
    if group_segments.is_empty()
      || group_segments
        .iter()
        .any(|segment| !is_safe_library_segment(segment))
    {
      return Err(InstanceError::InvalidSourcePath.into());
    }
    let pack_name = name_split[1].clone();
    let pack_version = name_split[2].clone();
    let classifier = if name_split.len() > 3 {
      Some(name_split[3].clone())
    } else {
      None
    };
    if !is_safe_library_segment(&pack_name)
      || !is_safe_library_segment(&pack_version)
      || !is_safe_library_segment(&file_ext)
      || classifier
        .as_deref()
        .is_some_and(|c| !is_safe_library_segment(c))
    {
      return Err(InstanceError::InvalidSourcePath.into());
    }
    let path = name_split[0].replace('.', "/");
    Ok(LibraryParts {
      path,
      pack_name,
      pack_version,
      classifier,
      extension: file_ext,
    })
  }
}

#[derive(Clone, Debug, Hash, Eq, PartialEq)]
struct LibraryKey {
  path: String,
  pack_name: String,
  classifier: Option<String>,
  extension: String,
  native: bool,
}

impl LibraryKey {
  fn of(lib: &LibrariesValue) -> Option<(Self, String)> {
    let parts = parse_library_name(&lib.name, None).ok()?;
    Some((
      Self {
        path: parts.path,
        pack_name: parts.pack_name,
        classifier: parts.classifier,
        extension: parts.extension,
        native: lib.natives.is_some(),
      },
      parts.pack_version,
    ))
  }
}

fn applicable(lib: &LibrariesValue) -> bool {
  library_rules::allowed(&lib.rules).unwrap_or(false)
    && lib
      .natives
      .as_ref()
      .is_none_or(|n| get_natives_string(n).is_some())
}

// The ordinary loader path persists a portable version JSON. Keep conditional
// declarations intact until we know which platform will run this instance.
pub(crate) fn merge_loader_declarations(
  libraries: &[LibrariesValue],
  extra: &[LibrariesValue],
) -> Vec<LibrariesValue> {
  merge_libraries(libraries, extra, true)
}

// Compare only candidates that can actually serve the same role on this host.
pub fn merge_library_lists(
  libraries_a: &[LibrariesValue],
  libraries_b: &[LibrariesValue],
) -> Vec<LibrariesValue> {
  merge_libraries(libraries_a, libraries_b, false)
}

fn merge_libraries(
  libraries_a: &[LibrariesValue],
  libraries_b: &[LibrariesValue],
  preserve_variants: bool,
) -> Vec<LibrariesValue> {
  let mut library_map: HashMap<LibraryKey, (usize, String)> = HashMap::new();
  let mut result: Vec<LibrariesValue> = Vec::new();

  for library in libraries_a.iter().chain(libraries_b) {
    if preserve_variants && (!library.rules.is_empty() || library.natives.is_some()) {
      result.push(library.clone());
      continue;
    }
    if !applicable(library) {
      continue;
    }
    if let Some((key, new_version)) = LibraryKey::of(library) {
      if let Some((index, existing_version)) = library_map.get_mut(&key) {
        let existing_library = &result[*index];
        // A later patch may replace the source/hash without changing the coordinate.
        let keep_download = new_version == *existing_version
          && existing_library.downloads.is_some()
          && library.downloads.is_none();
        if !keep_download && parse_sem_version(&new_version) >= parse_sem_version(existing_version)
        {
          result[*index] = library.clone();
          *existing_version = new_version;
        }
      } else {
        library_map.insert(key, (result.len(), new_version));
        result.push(library.clone());
      }
    }
  }

  result
}

/// Recover only roles lost by old loader merges. Do not replay the whole game
/// patch: loaders can intentionally remove libraries or replace their sources.
pub(crate) fn restore_missing_library_roles(client: &mut McClientInfo) {
  if client.component_profile.is_some()
    || !client
      .patches
      .iter()
      .skip(1)
      .any(|p| matches!(p.id.as_str(), "forge" | "neoforge" | "fabric" | "optifine"))
    || client.patches.iter().any(|p| p.id == "cleanroom")
  {
    return;
  }
  let Some(game) = client.patches.first().filter(|p| p.id == "game") else {
    return;
  };
  let mut present = HashSet::new();
  let mut families = HashSet::new();
  for lib in &client.libraries {
    if let Some((mut key, _)) = LibraryKey::of(lib) {
      if applicable(lib) {
        present.insert(key.clone());
      }
      key.native = false;
      families.insert(key);
    }
  }
  for lib in merge_library_lists(&game.libraries, &[]) {
    let Some((mut key, _)) = LibraryKey::of(&lib) else {
      continue;
    };
    if present.contains(&key) {
      continue;
    }
    key.native = false;
    if families.contains(&key) {
      client.libraries.push(lib);
    }
  }
}

fn parse_sem_version(version: &str) -> Version {
  Version::parse(version).unwrap_or({
    let mut parts = version.split('.').collect::<Vec<_>>();
    while parts.len() < 3 {
      parts.push("0");
    }
    Version::parse(&parts[..3].join(".")).unwrap_or(Version::new(0, 1, 0))
  })
}

pub fn convert_library_name_to_path(name: &str, native: Option<String>) -> USTBLResult<String> {
  let LibraryParts {
    path,
    pack_name,
    pack_version,
    classifier,
    extension: file_ext,
  } = parse_library_name(name, native)?;

  let file_name = [
    pack_name.clone(),
    pack_version.clone(),
    classifier.unwrap_or_default(),
  ]
  .iter()
  .filter(|s| !s.is_empty())
  .map(|s| s.as_str())
  .collect::<Vec<&str>>()
  .join("-")
    + "."
    + &file_ext;
  Ok(format!("{path}/{pack_name}/{pack_version}/{file_name}"))
}

pub fn get_nonnative_library_paths(
  client_info: &McClientInfo,
  library_path: &Path,
) -> USTBLResult<Vec<PathBuf>> {
  let mut result = Vec::new();
  for library in classpath_libraries(client_info) {
    let declared = library
      .downloads
      .as_ref()
      .and_then(|d| d.artifact.as_ref())
      .map(|a| a.path.as_str())
      .filter(|p| !p.is_empty());
    let path = if let Some(path) = declared {
      safe_relative_library_path(path)?
    } else {
      safe_relative_library_path(&convert_library_name_to_path(&library.name, None)?)?
    };
    result.push(library_path.join(path));
  }
  Ok(result)
}

fn native_archives(
  client_info: &McClientInfo,
  library_path: &Path,
  #[allow(unused_variables)] use_native_glfw: bool,
  #[allow(unused_variables)] use_native_openal: bool,
) -> USTBLResult<Vec<(PathBuf, Vec<String>)>> {
  let mut result = Vec::new();
  for (library, native) in native_libraries(client_info) {
    let declared = library
      .downloads
      .as_ref()
      .and_then(|d| d.classifiers.as_ref())
      .and_then(|c| c.get(&native))
      .map(|a| a.path.as_str())
      .filter(|p| !p.is_empty());
    let path = if let Some(path) = declared {
      safe_relative_library_path(path)?
    } else {
      safe_relative_library_path(&convert_library_name_to_path(&library.name, Some(native))?)?
    };
    #[cfg(target_os = "linux")]
    {
      if use_native_glfw && library.name.to_lowercase().contains("glfw") {
        continue;
      }
      if use_native_openal && library.name.to_lowercase().contains("openal") {
        continue;
      }
    }
    let excludes = library.extract.and_then(|e| e.exclude).unwrap_or_default();
    result.push((library_path.join(path), excludes));
  }
  Ok(result)
}

pub async fn extract_native_libraries(
  client_info: &McClientInfo,
  library_path: &Path,
  natives_dir: &PathBuf,
  use_native_glfw: bool,
  use_native_openal: bool,
) -> USTBLResult<()> {
  #[cfg(target_os = "linux")]
  if (use_native_glfw || use_native_openal) && natives_dir.exists() {
    fs::remove_dir_all(natives_dir).await?;
  }

  fs::create_dir_all(natives_dir).await?;

  let native_libraries = native_archives(
    client_info,
    library_path,
    use_native_glfw,
    use_native_openal,
  )?;
  // Respect library order when archives contain the same native filename.
  // Concurrent extraction used to overwrite files nondeterministically and
  // discard extraction errors. Keep blocking zip I/O off the async executor.
  for (source, excludes) in native_libraries {
    let destination = natives_dir.clone();
    tokio::task::spawn_blocking(move || -> USTBLResult<()> {
      let mut jar = ZipArchive::new(std::fs::File::open(source)?)?;
      for index in 0..jar.len() {
        let mut entry = jar.by_index(index)?;
        if entry.is_dir()
          || entry.name().is_ok_and(|name| name.starts_with("META-INF/"))
          || excludes
            .iter()
            .any(|prefix| entry.name().is_ok_and(|name| name.starts_with(prefix)))
        {
          continue;
        }
        if entry.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000) {
          return Err(USTBLError("Native archive contains a symbolic link".into()));
        }
        let relative = entry
          .enclosed_name()
          .ok_or_else(|| USTBLError("Unsafe native archive path".into()))?;
        let output = destination.join(relative);
        if let Some(parent) = output.parent() {
          std::fs::create_dir_all(parent)?;
        }
        std::io::copy(&mut entry, &mut std::fs::File::create(output)?)?;
      }
      Ok(())
    })
    .await??;
  }

  Ok(())
}

pub async fn get_invalid_assets(
  app: &AppHandle,
  client_info: &McClientInfo,
  priority: &[SourceType],
  asset_path: &Path,
  check_hash: bool,
) -> USTBLResult<Vec<PTaskParam>> {
  let official_assets_download_api = get_download_api(SourceType::Official, ResourceType::Assets)?;

  let asset_index_path = asset_index_file(asset_path, &client_info.asset_index.id)?;
  let asset_index = load_asset_index(
    app,
    &asset_index_path,
    &client_info.asset_index.id,
    &client_info.asset_index.sha1,
    &client_info.asset_index.url,
    priority,
  )
  .await?;

  let futs = asset_index.objects.into_values().map(|item| {
    let official_assets_download_api = official_assets_download_api.clone();
    let base_path = asset_path.to_path_buf();

    async move {
      let path_in_repo = item.object_path()?;
      let dest = base_path.join(format!("objects/{}", path_in_repo));
      let exists = fs::try_exists(&dest).await?;

      if exists && (!check_hash || validate_sha1(dest.clone(), item.hash.clone()).is_ok()) {
        Ok::<Option<PTaskParam>, crate::error::USTBLError>(None)
      } else {
        let official_src = official_assets_download_api
          .join(&path_in_repo)
          .map_err(crate::error::USTBLError::from)?;
        let sources = download_source_candidates(&official_src, &[ResourceType::Assets], priority)?;
        Ok(Some(PTaskParam::Download(vanilla_download_param(
          sources,
          dest,
          item.hash.clone(),
        )?)))
      }
    }
  });

  let results: Vec<USTBLResult<Option<PTaskParam>>> = join_all(futs).await;

  let mut params = Vec::new();
  for r in results {
    if let Some(p) = r? {
      params.push(p);
    }
  }
  Ok(params)
}

pub async fn prepare_legacy_assets(
  root_dir: &Path,
  assets_dir: &Path,
  assets_index_name: &str,
) -> USTBLResult<()> {
  let target_roots = match assets_index_name {
    "legacy" => vec![assets_dir.join("virtual/legacy")],
    "pre-1.6" => vec![
      assets_dir.join("virtual/legacy"),
      root_dir.join("resources"),
    ],
    _ => return Ok(()),
  };

  let objects_dir = assets_dir.join("objects");
  let asset_index =
    load_json_async::<AssetIndex>(&assets_dir.join(format!("indexes/{}.json", assets_index_name)))
      .await?;

  stream::iter(asset_index.objects.into_iter())
    .map(Ok::<_, USTBLError>)
    .try_for_each_concurrent(None, move |(name, item)| {
      let origin = item.object_path().map(|path| objects_dir.join(path));
      let targets = target_roots
        .iter()
        .map(|target_root| target_root.join(&name))
        .collect::<Vec<_>>();

      async move {
        let origin = origin?;
        if !fs::try_exists(&origin).await? {
          return Ok::<(), USTBLError>(());
        }

        for target in targets {
          if fs::try_exists(&target).await? {
            continue;
          }
          if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).await?;
          }
          fs::copy(&origin, &target).await?;
        }
        Ok(())
      }
    })
    .await?;

  Ok(())
}

#[cfg(test)]
mod tests {
  use super::{vanilla_download_param, VANILLA_DOWNLOAD_ATTEMPTS};
  use crate::tasks::download::DownloadRetryPolicy;
  use std::path::PathBuf;
  use url::Url;

  #[test]
  fn merging_libraries_preserves_classpath_order_and_separate_classifiers() {
    use crate::instance::helpers::client_json::LibrariesValue;
    let library = |name: &str| LibrariesValue {
      name: name.into(),
      ..Default::default()
    };
    let merged = super::merge_library_lists(
      &[
        library("com.google.guava:guava:15.0"),
        library("example:bootstrap:1"),
        library("example:native:1:natives-windows"),
      ],
      &[
        library("com.google.guava:guava:17.0"),
        library("example:native:1:natives-linux"),
      ],
    );
    assert_eq!(
      merged.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(),
      [
        "com.google.guava:guava:17.0",
        "example:bootstrap:1",
        "example:native:1:natives-windows",
        "example:native:1:natives-linux"
      ]
    );
  }

  #[test]
  fn adding_a_loader_keeps_both_roles_and_only_checks_selected_artifacts() {
    use super::*;
    use crate::instance::helpers::loader::common::add_library_entry;
    use serde_json::json;
    let host = library_rules::host_os();
    let mut client: McClientInfo = serde_json::from_value(json!({"libraries":[
      {"name":"test:runtime:1", "downloads":{"artifact":{"path":"old.jar"}}},
      {"name":"test:runtime:2", "downloads":{"artifact":{"path":"current.jar","sha1":"new"}}},
      {"name":"test:runtime:2", "natives":{(host):"native"}, "extract":{"exclude":["other/"]},
        "downloads":{"artifact":{"path":"unused.jar"},"classifiers":{"native":{"path":"native.jar"}}}},
      {"name":"test:runtime:3", "rules":[{"action":"allow","os":{"name":"other"}}]},
      {"name":"test:runtime:4", "natives":{"other":"elsewhere"}}
    ]})).unwrap();
    add_library_entry(&mut client.libraries, "test:loader:1", None).unwrap();
    add_library_entry(&mut client.libraries, "test:runtime:2", None).unwrap();
    let root = Path::new("libs");
    assert_eq!(
      get_nonnative_library_paths(&client, root).unwrap(),
      [
        root.join("current.jar"),
        root.join("test/loader/1/loader-1.jar")
      ]
    );
    let checked = get_nonnative_library_artifacts(&client);
    assert_eq!(checked.len(), 1);
    assert_eq!(checked[0].sha1, "new");
    assert_eq!(get_native_library_artifacts(&client)[0].path, "native.jar");
    assert_eq!(
      native_archives(&client, root, false, false).unwrap(),
      [(root.join("native.jar"), vec!["other/".to_owned()])]
    );
  }

  #[test]
  fn old_loader_recovers_missing_roles_without_undoing_replacements_or_removals() {
    use super::*;
    use serde_json::json;
    let native = json!({"name":"test:voice:1","natives":{(library_rules::host_os()):"native"}});
    let old: McClientInfo = serde_json::from_value(json!({
      "libraries":[native, {"name":"test:graphics:2","rules":[{"action":"allow","os":{"name":"other"}}]},
        {"name":"test:replacement:2"}],
      "patches":[{"id":"game","libraries":[{"name":"test:voice:1"}, native,
        {"name":"test:graphics:1"},{"name":"test:replacement:1"},{"name":"test:removed:1"}]}, {"id":"forge"}]
    })).unwrap();
    for loader in ["forge", "neoforge", "fabric", "optifine"] {
      let mut client = old.clone();
      client.patches[1].id = loader.into();
      restore_missing_library_roles(&mut client);
      restore_missing_library_roles(&mut client);
      assert_eq!(client.libraries.len(), 5);
      assert_eq!(
        classpath_libraries(&client)
          .map(|l| l.name)
          .collect::<Vec<_>>(),
        ["test:replacement:2", "test:voice:1", "test:graphics:1"]
      );
    }
    let mut excluded = old.clone();
    excluded.component_profile = Some(Default::default());
    restore_missing_library_roles(&mut excluded);
    assert_eq!(excluded.libraries.len(), 3);
    excluded.component_profile = None;
    excluded.patches[1].id = "cleanroom".into();
    restore_missing_library_roles(&mut excluded);
    assert_eq!(excluded.libraries.len(), 3);
  }

  #[test]
  fn vanilla_downloads_retry_from_the_fallback_source_ten_times() {
    let mirror = Url::parse("https://bmclapi2.bangbang93.com/assets/aa/file").unwrap();
    let official = Url::parse("https://resources.download.minecraft.net/aa/file").unwrap();

    let param = vanilla_download_param(
      vec![mirror.clone(), official.clone()],
      PathBuf::from("assets/objects/aa/file"),
      "0123456789abcdef0123456789abcdef01234567".to_string(),
    )
    .unwrap();

    assert_eq!(param.src, mirror);
    assert_eq!(param.transfer_options.fallback_sources, vec![official]);
    assert_eq!(
      param.transfer_options.retry_policy,
      DownloadRetryPolicy::Resumable {
        max_attempts: VANILLA_DOWNLOAD_ATTEMPTS
      }
    );
  }

  #[test]
  fn library_paths_reject_traversal_and_absolute_paths() {
    use crate::instance::helpers::client_json::McClientInfo;
    for bad in [
      "../escape.jar",
      "a/../../escape.jar",
      "/etc/passwd",
      r"C:\Windows\evil.jar",
      "a\\b.jar",
      "",
    ] {
      assert!(
        super::safe_relative_library_path(bad).is_err(),
        "expected invalid library path: {bad}"
      );
    }
    for bad_coord in [
      "net.minecraftforge:forge:../../evil",
      "net..evil:pkg:1.0",
      "com.example:../evil:1.0",
      "com.example:pkg:1.0@jar/../../x",
    ] {
      assert!(
        super::parse_library_name(bad_coord, None).is_err(),
        "expected invalid maven coordinate: {bad_coord}"
      );
    }
    let info: McClientInfo = serde_json::from_value(serde_json::json!({
      "libraries": [
        {
          "name": "com.example:safe:1.0",
          "downloads": {
            "artifact": {
              "path": "../../escape.jar",
              "sha1": "",
              "size": 0,
              "url": ""
            }
          }
        }
      ]
    }))
    .unwrap();
    assert!(super::get_nonnative_library_paths(&info, std::path::Path::new("libraries")).is_err());
  }
}
