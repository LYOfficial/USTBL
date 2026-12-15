use crate::error::{USTBLError, USTBLResult};
use crate::instance::helpers::client_json::{
  FeaturesInfo, IsAllowed, LibrariesValue, McClientInfo,
};
use crate::instance::helpers::loader::common::{installer_task_group, is_valid_installer};
use crate::instance::helpers::loader::forge::InstallProfile;
use crate::instance::helpers::misc::get_instance_subdir_paths;
use crate::instance::models::misc::{Instance, InstanceError, InstanceSubdirType, ModLoader};
use crate::launch::helpers::file_validator::{
  convert_library_name_to_path, merge_library_lists, safe_relative_library_path,
};
use crate::resource::helpers::loader_meta::cleanroom::{
  sources as cleanroom_sources, GAME_VERSION,
};
use crate::resource::helpers::misc::download_source_candidates;
use crate::resource::models::{ResourceType, SourceType};
use crate::tasks::commands::schedule_progressive_task_group;
use crate::tasks::download::{DownloadParam, DownloadTransferOptions};
use crate::tasks::monitor::TaskMonitor;
use crate::tasks::PTaskParam;
use crate::utils::fs::safe_relative;
use semver::Version;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use tauri::{AppHandle, Manager};
use url::Url;
use zip::ZipArchive;

pub const FOUNDATION: &str = "top.outlands.foundation.boot.Foundation";
const CLEANROOM_DOWNLOAD_ATTEMPTS: usize = 10;

/// The outer loader of a Relauncher instance is Forge. Inspect the actual
/// runtime rather than using the instance's name, origin or Forge version.
pub fn runtime_version(client: &McClientInfo) -> Option<&str> {
  if client.main_class.as_deref() != Some(FOUNDATION)
    || !client
      .libraries
      .iter()
      .any(|lib| lib.name.starts_with("top.outlands:foundation:"))
  {
    return None;
  }
  client.libraries.iter().find_map(|lib| {
    lib
      .name
      .strip_prefix("com.cleanroommc:cleanroom:")?
      .split(':')
      .next()
      .filter(|v| !v.is_empty())
  })
}

/// Older Cleanroom installers inherit vanilla's Java 8 requirement. Follow
/// SJMCL's 0.5.0-alpha boundary even when the installer omits javaVersion.
pub fn minimum_java(version: &str) -> i32 {
  match Version::parse(version) {
    Ok(v) if v < Version::parse("0.5.0-alpha").unwrap() => 21,
    _ => 25,
  }
}

pub fn remove_legacy_libraries(client: &mut McClientInfo) {
  client.libraries.retain(|lib| {
    !lib.name.starts_with("org.lwjgl.lwjgl:")
      && !matches!(
        lib.name.as_str(),
        "net.java.dev.jna:platform:3.4.0" | "com.ibm.icu:icu4j-core-mojang:51.2"
      )
  });
}

fn installer_path(lib_dir: &Path, version: &str) -> USTBLResult<PathBuf> {
  let coord = format!("com.cleanroommc:cleanroom:{version}-installer");
  let rel = convert_library_name_to_path(&coord, None)?;
  Ok(lib_dir.join(safe_relative_library_path(&rel)?))
}

fn split_sources(mut sources: Vec<Url>) -> USTBLResult<(Url, Vec<Url>)> {
  let primary = sources
    .first()
    .cloned()
    .ok_or_else(|| USTBLError("no Cleanroom download source available".to_string()))?;
  sources.remove(0);
  Ok((primary, sources))
}

pub async fn install_cleanroom_loader(
  priority: &[SourceType],
  game_version: &str,
  loader: &ModLoader,
  lib_dir: PathBuf,
  task_params: &mut Vec<PTaskParam>,
) -> USTBLResult<()> {
  if game_version != GAME_VERSION {
    return Err(InstanceError::UnsupportedModLoader.into());
  }
  let relative = format!("files/cleanroom-{}-installer.jar", loader.version);
  let (src, fallback_sources) = split_sources(cleanroom_sources(priority, &relative)?)?;
  let dest = installer_path(&lib_dir, &loader.version)?;
  task_params.push(PTaskParam::Download(DownloadParam {
    src,
    dest,
    filename: None,
    sha1: None,
    custom_headers: None,
    transfer_options: DownloadTransferOptions::resumable(
      fallback_sources,
      CLEANROOM_DOWNLOAD_ATTEMPTS,
    ),
  }));
  Ok(())
}

/// Populate missing artifact paths in Cleanroom's version.json (e.g. Mojang
/// libraries in 0.6.13-alpha omit `artifact.path`), and validate every path.
fn normalize_cleanroom_library(lib: &mut LibrariesValue) -> USTBLResult<()> {
  let default_path = convert_library_name_to_path(&lib.name, None)?;
  safe_relative_library_path(&default_path)?;
  if let Some(downloads) = lib.downloads.as_mut() {
    if let Some(artifact) = downloads.artifact.as_mut() {
      if artifact.path.is_empty() {
        artifact.path = default_path;
      } else {
        safe_relative_library_path(&artifact.path)?;
      }
    }
    if let Some(classifiers) = downloads.classifiers.as_mut() {
      for (classifier, artifact) in classifiers.iter_mut() {
        if artifact.path.is_empty() {
          artifact.path = convert_library_name_to_path(&lib.name, Some(classifier.clone()))?;
        }
        safe_relative_library_path(&artifact.path)?;
      }
    }
  }
  Ok(())
}

// Cleanroom uses a compound OS name for Apple Silicon, whereas the launcher
// matches OS and Rust architecture separately.
fn normalize_platform(lib: &mut LibrariesValue) {
  for os in lib.rules.iter_mut().filter_map(|rule| rule.os.as_mut()) {
    if os.name == "osx-arm64" {
      os.name = "osx".into();
      os.arch = Some("aarch64".into());
    }
  }
}

// Filter before comparing versions: a newer macOS-only jar must not displace
// the Windows/Linux jar. Native extraction and classpath are separate roles.
fn merge_with_natives(base: &[LibrariesValue], extra: &[LibrariesValue]) -> Vec<LibrariesValue> {
  let features = FeaturesInfo::default();
  let (cp, natives): (Vec<_>, Vec<_>) = base
    .iter()
    .chain(extra)
    .cloned()
    .filter_map(|mut lib| {
      normalize_platform(&mut lib);
      lib.is_allowed(&features).unwrap_or(false).then_some(lib)
    })
    .partition(|lib| lib.natives.is_none());
  let mut merged = merge_library_lists(&cp, &[]);
  merged.extend(merge_library_lists(&natives, &[]));
  merged
}

/// Earlier installs lost conditional variants in the flattened list, but the
/// installer patch still holds them. Restore them in memory before validation.
pub fn restore_platform_libraries(client: &mut McClientInfo) {
  if client.component_profile.is_some() {
    return;
  }
  let Some(patch) = client.patches.iter().rev().find(|p| p.id == "cleanroom") else {
    return;
  };
  let variants: Vec<_> = patch
    .libraries
    .iter()
    .filter(|lib| !lib.rules.is_empty())
    .cloned()
    .collect();
  if !variants.is_empty() {
    client.libraries = merge_with_natives(&client.libraries, &variants);
  }
}

fn push_library_download(
  lib_dir: &Path,
  priority: &[SourceType],
  path: &str,
  url: &str,
  sha1: &str,
  task_params: &mut Vec<PTaskParam>,
) -> USTBLResult<()> {
  if url.is_empty() {
    return Ok(());
  }
  let rel = safe_relative_library_path(path)?;
  let original = Url::parse(url)?;
  let (src, fallback_sources) = split_sources(download_source_candidates(
    &original,
    &[
      ResourceType::ForgeMaven,
      ResourceType::ForgeMavenNew,
      ResourceType::Libraries,
    ],
    priority,
  )?)?;
  task_params.push(PTaskParam::Download(DownloadParam {
    src,
    dest: lib_dir.join(rel),
    filename: None,
    sha1: (!sha1.is_empty()).then(|| sha1.to_string()),
    custom_headers: None,
    transfer_options: DownloadTransferOptions::resumable(
      fallback_sources,
      CLEANROOM_DOWNLOAD_ATTEMPTS,
    ),
  }));
  Ok(())
}

fn extract_installer(
  installer: &Path,
  lib_dir: &Path,
) -> USTBLResult<(InstallProfile, McClientInfo)> {
  let file = File::open(installer)?;
  let mut archive = ZipArchive::new(file)?;
  for i in 0..archive.len() {
    let mut entry = archive.by_index(i)?;
    if entry.is_dir() || entry.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000) {
      continue;
    }
    let name = entry.name()?.to_string();
    let Some(relative) = name.strip_prefix("maven/") else {
      continue;
    };
    let safe = safe_relative(relative)?;
    let outpath = lib_dir.join(safe);
    if let Some(parent) = outpath.parent() {
      fs::create_dir_all(parent)?;
    }
    let mut outfile = File::create(&outpath)?;
    std::io::copy(&mut entry, &mut outfile)?;
  }

  let mut profile_json = String::new();
  archive
    .by_name("install_profile.json")
    .map_err(|_| InstanceError::InstallProfileParseError)?
    .read_to_string(&mut profile_json)?;
  let profile: InstallProfile =
    serde_json::from_str(&profile_json).map_err(|_| InstanceError::InstallProfileParseError)?;

  let mut version_json = String::new();
  archive
    .by_name("version.json")
    .map_err(|_| InstanceError::ClientJsonParseError)?
    .read_to_string(&mut version_json)?;
  let cleanroom_info: McClientInfo = serde_json::from_str(&version_json)?;

  Ok((profile, cleanroom_info))
}

fn apply_cleanroom_profile(
  loader_version: &str,
  lib_dir: &Path,
  priority: &[SourceType],
  mut cleanroom_info: McClientInfo,
  client_info: &mut McClientInfo,
) -> USTBLResult<Vec<PTaskParam>> {
  let mut task_params = Vec::new();
  for lib in &mut cleanroom_info.libraries {
    normalize_cleanroom_library(lib)?;
    if let Some(downloads) = &lib.downloads {
      if let Some(artifact) = &downloads.artifact {
        push_library_download(
          lib_dir,
          priority,
          &artifact.path,
          &artifact.url,
          &artifact.sha1,
          &mut task_params,
        )?;
      }
      if let Some(classifiers) = &downloads.classifiers {
        for artifact in classifiers.values() {
          push_library_download(
            lib_dir,
            priority,
            &artifact.path,
            &artifact.url,
            &artifact.sha1,
            &mut task_params,
          )?;
        }
      }
    }
  }

  client_info.main_class = cleanroom_info.main_class.clone();
  if let Some(java) = cleanroom_info.java_version.clone() {
    client_info.java_version = Some(java);
  }
  client_info.libraries = merge_with_natives(&client_info.libraries, &cleanroom_info.libraries);
  remove_legacy_libraries(client_info);

  let (arguments, minecraft_arguments) = if cleanroom_info.arguments.is_some() {
    (cleanroom_info.arguments.clone(), None)
  } else {
    (None, cleanroom_info.minecraft_arguments.clone())
  };
  client_info.arguments = arguments.clone();
  client_info.minecraft_arguments = minecraft_arguments.clone();

  client_info.patches.push(McClientInfo {
    id: "cleanroom".to_string(),
    version: Some(loader_version.to_string()),
    priority: Some(30000),
    inherits_from: cleanroom_info.inherits_from.clone(),
    main_class: cleanroom_info.main_class.clone(),
    arguments,
    minecraft_arguments,
    libraries: cleanroom_info.libraries,
    ..Default::default()
  });

  let mut seen = HashSet::new();
  task_params.retain(|param| match param {
    PTaskParam::Download(dp) => seen.insert(dp.dest.clone()),
    PTaskParam::Upload(_) => true,
  });
  Ok(task_params)
}

pub async fn download_cleanroom_libraries(
  app: &AppHandle,
  priority: &[SourceType],
  instance: &Instance,
  client_info: &mut McClientInfo,
) -> USTBLResult<()> {
  let existing_client = client_info
    .patches
    .iter()
    .any(|patch| patch.id == "cleanroom")
    .then(|| client_info.clone());
  let subdirs = get_instance_subdir_paths(app, instance, &[&InstanceSubdirType::Libraries])
    .ok_or(InstanceError::InvalidSourcePath)?;
  let [lib_dir] = subdirs.as_slice() else {
    return Err(InstanceError::InvalidSourcePath.into());
  };

  let installer = installer_path(lib_dir, &instance.mod_loader.version)?;
  if !is_valid_installer(&installer) {
    let _ = fs::remove_file(&installer);
    let mut installer_tasks = Vec::new();
    install_cleanroom_loader(
      priority,
      &instance.version,
      &instance.mod_loader,
      lib_dir.clone(),
      &mut installer_tasks,
    )
    .await?;
    schedule_progressive_task_group(
      app.clone(),
      installer_task_group(&instance.id, false),
      installer_tasks,
      true,
    )
    .await?;
    return Ok(());
  }

  let (_profile, cleanroom_info) = extract_installer(&installer, lib_dir)?;
  let task_params = apply_cleanroom_profile(
    &instance.mod_loader.version,
    lib_dir,
    priority,
    cleanroom_info,
    client_info,
  )?;

  if let Some(existing) = existing_client {
    *client_info = existing;
  }
  fs::write(
    instance
      .version_path
      .join(format!("{}.json", instance.name)),
    serde_json::to_vec_pretty(client_info)?,
  )?;

  let empty = task_params.is_empty();
  let group = schedule_progressive_task_group(
    app.clone(),
    format!("cleanroom-libraries?{}", instance.id),
    task_params,
    true,
  )
  .await?;
  if empty {
    app
      .state::<Pin<Box<TaskMonitor>>>()
      .finish_empty_group(&group.task_group);
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::launch::helpers::file_validator::{
    get_native_library_artifacts, get_nonnative_library_artifacts,
  };
  use crate::storage::test_support::TempDir;
  use serde_json::json;
  use std::io::Write;
  use zip::write::SimpleFileOptions;

  #[test]
  fn extract_and_apply_cleanroom_installer_fills_paths_keeps_natives_and_drops_legacy() {
    let temp = TempDir::new("cleanroom-installer");
    let lib_dir = temp.0.join("libraries");
    let installer = temp.0.join("cleanroom-0.6.13-alpha-installer.jar");

    let version = json!({
      "id": "1.12.2-Cleanroom-0.6.13-alpha",
      "mainClass": FOUNDATION,
      "javaVersion": { "component": "java-runtime-epsilon", "majorVersion": 25 },
      "minecraftArguments": "--username ${auth_player_name} --tweakClass net.minecraftforge.fml.common.launcher.FMLTweaker",
      "libraries": [
        {
          "name": "com.cleanroommc:cleanroom:0.6.13-alpha",
          "downloads": { "artifact": { "path": "com/cleanroommc/cleanroom/0.6.13-alpha/cleanroom-0.6.13-alpha.jar", "url": "", "sha1": "aa", "size": 4 } }
        },
        {
          "name": "top.outlands:foundation:0.19.11",
          "downloads": { "artifact": { "path": "top/outlands/foundation/0.19.11/foundation-0.19.11.jar", "url": "https://repo.cleanroommc.com/releases/top/outlands/foundation/0.19.11/foundation-0.19.11.jar", "sha1": "bb", "size": 10 } }
        },
        {
          "name": "org.lwjgl:lwjgl:3.4.1-unsafe",
          "downloads": { "artifact": { "path": "org/lwjgl/lwjgl/3.4.1/lwjgl-3.4.1-unsafe.jar", "url": "https://repo.cleanroommc.com/releases/org/lwjgl/lwjgl/3.4.1/lwjgl-3.4.1-unsafe.jar", "sha1": "cc", "size": 10 } }
        },
        {
          "name": "com.mojang:text2speech:1.10.3",
          "rules": [{"action":"allow"}, {"action":"disallow", "os":{"name":"osx-arm64"}}],
          "downloads": { "artifact": { "url": "https://libraries.minecraft.net/com/mojang/text2speech/1.10.3/text2speech-1.10.3.jar", "sha1": "dd", "size": 10 } }
        },
        {
          "name": "com.mojang:text2speech:1.11.3",
          "rules": [{"action":"allow", "os":{"name":"osx-arm64"}}],
          "downloads": { "artifact": { "url": "https://libraries.minecraft.net/com/mojang/text2speech/1.11.3/text2speech-1.11.3.jar", "sha1": "ab", "size": 10 } }
        },
        {
          "name": "com.mojang:text2speech:1.10.3",
          "natives": { "windows": "natives-windows", "linux": "natives-linux", "osx": "natives-osx" },
          "downloads": {
            "classifiers": {
              "natives-windows": { "url": "https://libraries.minecraft.net/com/mojang/text2speech/1.10.3/text2speech-1.10.3-natives-windows.jar", "sha1": "ee", "size": 10 },
              "natives-linux": { "url": "https://libraries.minecraft.net/com/mojang/text2speech/1.10.3/text2speech-1.10.3-natives-linux.jar", "sha1": "ff", "size": 10 },
              "natives-osx": { "url": "https://libraries.minecraft.net/com/mojang/text2speech/1.10.3/text2speech-1.10.3-natives-osx.jar", "sha1": "00", "size": 10 }
            }
          }
        }
      ]
    });
    let profile = json!({
      "spec": 1, "profile": "Cleanroom", "version": "1.12.2-Cleanroom-0.6.13-alpha",
      "minecraft": "1.12.2", "data": {}, "processors": [], "libraries": [], "json": "/version.json"
    });
    {
      let mut zip = zip::ZipWriter::new(File::create(&installer).unwrap());
      for (name, data) in [
        (
          "maven/com/cleanroommc/cleanroom/0.6.13-alpha/cleanroom-0.6.13-alpha.jar",
          b"main".as_slice(),
        ),
        ("install_profile.json", profile.to_string().as_bytes()),
        ("version.json", version.to_string().as_bytes()),
      ] {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(data).unwrap();
      }
      zip.finish().unwrap();
    }

    let mut client: McClientInfo = serde_json::from_value(json!({
      "id": "TestCleanroom",
      "libraries": [
        { "name": "org.lwjgl.lwjgl:lwjgl:2.9.4-nightly-20150209" },
        { "name": "net.java.dev.jna:platform:3.4.0" },
        { "name": "com.ibm.icu:icu4j-core-mojang:51.2" }
      ]
    }))
    .unwrap();

    let (_prof, info) = extract_installer(&installer, &lib_dir).unwrap();
    assert_eq!(
      fs::read(lib_dir.join("com/cleanroommc/cleanroom/0.6.13-alpha/cleanroom-0.6.13-alpha.jar"))
        .unwrap(),
      b"main"
    );

    let tasks = apply_cleanroom_profile(
      "0.6.13-alpha",
      &lib_dir,
      &[SourceType::Official, SourceType::BMCLAPIMirror],
      info,
      &mut client,
    )
    .unwrap();

    assert_eq!(runtime_version(&client), Some("0.6.13-alpha"));
    assert_eq!(client.java_version.as_ref().unwrap().major_version, 25);
    assert!(client.patches.iter().any(|p| p.id == "cleanroom"));
    assert!(!client
      .libraries
      .iter()
      .any(|l| l.name.starts_with("org.lwjgl.lwjgl:")
        || l.name == "net.java.dev.jna:platform:3.4.0"
        || l.name == "com.ibm.icu:icu4j-core-mojang:51.2"));

    // Both classpath and native text2speech survive, and missing artifact.path is filled.
    let nonnative = get_nonnative_library_artifacts(&client);
    let speech = nonnative
      .iter()
      .filter(|a| a.path.starts_with("com/mojang/text2speech/"))
      .collect::<Vec<_>>();
    assert_eq!(speech.len(), 1);
    let expected = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
      "1.11.3"
    } else {
      "1.10.3"
    };
    assert_eq!(
      speech[0].path,
      format!("com/mojang/text2speech/{expected}/text2speech-{expected}.jar")
    );
    assert!(nonnative
      .iter()
      .any(|a| a.path == "org/lwjgl/lwjgl/3.4.1/lwjgl-3.4.1-unsafe.jar"));
    assert_eq!(get_native_library_artifacts(&client).len(), 1);
    assert!(tasks.iter().any(|t| matches!(
      t,
      PTaskParam::Download(d) if d.dest == lib_dir.join("org/lwjgl/lwjgl/3.4.1/lwjgl-3.4.1-unsafe.jar")
    )));
  }
}
