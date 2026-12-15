use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use tauri::AppHandle;
use url::Url;
use zip::ZipArchive;

use crate::error::USTBLResult;
use crate::instance::helpers::client_json::{LaunchArgumentTemplate, LibrariesValue, McClientInfo};
use crate::instance::helpers::loader::common::{
  add_library_entry, installer_task_group, is_valid_installer,
};
use crate::instance::helpers::misc::get_instance_subdir_paths;
use crate::instance::models::misc::{Instance, InstanceError, InstanceSubdirType, ModLoader};
use crate::launch::helpers::file_validator::convert_library_name_to_path;
use crate::resource::helpers::misc::{download_with_source_fallbacks, get_download_api};
use crate::resource::models::{ResourceType, SourceType};
use crate::tasks::commands::schedule_progressive_task_group;
use crate::tasks::download::DownloadParam;
use crate::tasks::PTaskParam;

pub async fn install_forge_loader(
  priority: &[SourceType],
  game_version: &str,
  loader: &ModLoader,
  lib_dir: PathBuf,
  task_params: &mut Vec<PTaskParam>,
) -> USTBLResult<()> {
  // Both hosts expose the Maven path. Let the download task follow redirects
  // so that a missing mirror entry cannot abort planning before fallback.
  let full_ver = [
    game_version,
    &loader.version,
    loader.branch.as_deref().unwrap_or_default(),
  ]
  .into_iter()
  .filter(|s| !s.is_empty())
  .collect::<Vec<_>>()
  .join("-");
  let url = get_download_api(SourceType::Official, ResourceType::ForgeInstall)?
    .join(&format!("{full_ver}/forge-{full_ver}-installer.jar"))?;
  let (installer_url, transfer_options) =
    download_with_source_fallbacks(&url, &[ResourceType::ForgeMavenNew], priority)?;

  task_params.push(PTaskParam::Download(DownloadParam {
    src: installer_url,
    dest: forge_installer_path(&lib_dir, &loader.version)?,
    filename: None,
    sha1: None,
    custom_headers: None,
    transfer_options,
  }));

  Ok(())
}

fn library_sha1(lib: &LibrariesValue) -> Option<String> {
  lib
    .downloads
    .as_ref()
    .and_then(|downloads| downloads.artifact.as_ref())
    .map(|artifact| artifact.sha1.clone())
    .filter(|sha1| !sha1.is_empty())
}

fn forge_installer_path(lib_dir: &Path, loader_version: &str) -> USTBLResult<PathBuf> {
  let coord = format!("net.minecraftforge:forge:{loader_version}-installer");
  Ok(lib_dir.join(convert_library_name_to_path(&coord, None)?))
}

/// Whether `download_forge_libraries` still has to schedule the installer.
pub fn forge_installer_missing(app: &AppHandle, instance: &Instance) -> bool {
  let Some(lib_dir) = get_instance_subdir_paths(app, instance, &[&InstanceSubdirType::Libraries])
    .and_then(|dirs| dirs.into_iter().next())
  else {
    return false;
  };
  installer_missing(&lib_dir, &instance.mod_loader.version)
}

fn installer_missing(lib_dir: &Path, loader_version: &str) -> bool {
  forge_installer_path(lib_dir, loader_version).is_ok_and(|path| !is_valid_installer(&path))
}

pub async fn download_forge_libraries(
  app: &AppHandle,
  priority: &[SourceType],
  instance: &Instance,
  client_info: &mut McClientInfo,
) -> USTBLResult<()> {
  // A retry rebuilds download tasks and the processor profile, not launch args.
  let existing_client = client_info
    .patches
    .iter()
    .any(|patch| patch.id == "forge")
    .then(|| client_info.clone());
  let subdirs = get_instance_subdir_paths(
    app,
    instance,
    &[&InstanceSubdirType::Root, &InstanceSubdirType::Libraries],
  )
  .ok_or(InstanceError::InvalidSourcePath)?;
  let [root_dir, lib_dir] = subdirs.as_slice() else {
    return Err(InstanceError::InvalidSourcePath.into());
  };
  let mut task_params = vec![];

  let installer_path = forge_installer_path(lib_dir, &instance.mod_loader.version)?;
  let bin_patch = lib_dir.join(convert_library_name_to_path(
    &format!(
      "net.minecraftforge:forge:{}:clientdata@lzma",
      instance.mod_loader.version
    ),
    None,
  )?);
  if !is_valid_installer(&installer_path) {
    let _ = fs::remove_file(&installer_path);
    let mut installer_tasks = Vec::new();
    install_forge_loader(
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
  let file = File::open(&installer_path)?;
  let mut archive = ZipArchive::new(file)?;

  // Extract maven folder contents to lib_dir
  for i in 0..archive.len() {
    let mut file = archive.by_index(i)?;
    let Ok(path) = file.mangled_name() else {
      continue;
    };
    let outpath = if path.starts_with("maven/") {
      // Remove "maven/" prefix and join with lib_dir
      let relative_path = path.strip_prefix("maven/").unwrap();
      lib_dir.join(relative_path)
    } else if path == *"data/client.lzma" {
      bin_patch.clone()
    } else {
      continue;
    };

    if file.is_file() {
      // Create parent directories if they don't exist
      if let Some(p) = outpath.parent() {
        if !p.exists() {
          fs::create_dir_all(p)?;
        }
      }

      // Extract file
      let mut outfile = File::create(&outpath)?;
      std::io::copy(&mut file, &mut outfile)?;
    }
  }

  let (install_profile, version) = {
    let mut s = String::new();
    if let Ok(mut install_profile) = archive.by_name("install_profile.json") {
      install_profile.read_to_string(&mut s)?;
    }

    let mut t = String::new();
    if let Ok(mut version_file) = archive.by_name("version.json") {
      version_file.read_to_string(&mut t)?;
    }

    (s, t)
  };

  if install_profile.is_empty() {
    return Err(InstanceError::InstallProfileParseError.into());
  }

  if !version.is_empty() {
    // It's modern version Forge installer

    let mut profile: InstallProfile = serde_json::from_str(&install_profile)
      .map_err(|_| InstanceError::InstallProfileParseError)?;

    let mut args_map = HashMap::<String, String>::new();
    args_map.insert(
      "{MINECRAFT_JAR}".into(),
      instance
        .version_path
        .join(format!("{}.jar", instance.name))
        .to_string_lossy()
        .to_string(),
    );
    args_map.insert("{BINPATCH}".into(), bin_patch.to_string_lossy().to_string());
    args_map.insert(
      "{INSTALLER}".into(),
      installer_path.to_string_lossy().to_string(),
    );
    args_map.insert("{SIDE}".into(), "client".to_string());
    args_map.insert("{ROOT}".into(), root_dir.to_string_lossy().to_string());
    for (key, value) in profile.data.iter() {
      if args_map.contains_key(&format!("{{{key}}}")) {
        continue;
      }
      let mut value_client = value.client.clone();
      if value_client.starts_with('[') && value_client.ends_with(']') {
        value_client = value_client
          .trim_start_matches('[')
          .trim_end_matches(']')
          .to_string();
        value_client = lib_dir
          .join(convert_library_name_to_path(&value_client, None)?)
          .to_string_lossy()
          .to_string();
      }
      args_map.insert(format!("{{{key}}}"), value_client);
    }

    for processor in profile.processors.iter_mut() {
      if processor.args.contains(&"DOWNLOAD_MOJMAPS".to_string()) {
        if let Some(mojmaps) = args_map.get("{MOJMAPS}") {
          if let Some(client_mappings) = client_info.downloads.get("client_mappings") {
            task_params.push(PTaskParam::Download(DownloadParam {
              src: client_mappings.url.parse()?,
              dest: lib_dir.join(mojmaps),
              filename: None,
              sha1: Some(client_mappings.sha1.clone()),
              custom_headers: None,
              transfer_options: Default::default(),
            }));
          }
        }
        processor.args.clear();
        continue;
      }

      processor.jar = lib_dir
        .join(convert_library_name_to_path(&processor.jar, None)?)
        .to_string_lossy()
        .to_string();

      for class in processor.classpath.iter_mut() {
        *class = lib_dir
          .join(convert_library_name_to_path(class, None)?)
          .to_string_lossy()
          .to_string();
      }

      for arg in processor.args.iter_mut() {
        if arg.starts_with('[') && arg.ends_with(']') {
          *arg = arg
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
          *arg = lib_dir
            .join(convert_library_name_to_path(arg, None)?)
            .to_string_lossy()
            .to_string();
        }
        for (key, value) in &args_map {
          *arg = arg.replace(key, value);
        }
      }
    }

    profile.processors.retain(|processor| {
      if let Some(sides) = &processor.sides {
        sides.contains(&"client".to_string())
      } else {
        !processor.args.is_empty()
      }
    });

    fs::write(
      instance.version_path.join("install_profile.json"),
      &serde_json::to_vec_pretty(&profile)?,
    )?;

    let forge_info: McClientInfo = serde_json::from_str(&version)?;
    client_info.main_class = forge_info.main_class.clone();

    for lib in forge_info.libraries.iter() {
      let name = &lib.name;
      add_library_entry(&mut client_info.libraries, name, Some(lib.clone()))?;

      let url = lib
        .downloads
        .as_ref()
        .and_then(|d| d.artifact.as_ref())
        .map(|a| a.url.as_str())
        .unwrap_or_default();
      if url.is_empty() {
        continue;
      }

      let (src, transfer_options) = download_with_source_fallbacks(
        &Url::parse(url)?,
        &[
          ResourceType::ForgeMaven,
          ResourceType::ForgeMavenNew,
          ResourceType::Libraries,
        ],
        priority,
      )?;
      task_params.push(PTaskParam::Download(DownloadParam {
        src,
        dest: lib_dir.join(&convert_library_name_to_path(name, None)?),
        filename: None,
        sha1: library_sha1(lib),
        custom_headers: None,
        transfer_options,
      }));
    }

    let (arguments, minecraft_arguments) = if let Some(v_args) = &client_info.arguments {
      let nf_args = forge_info
        .arguments
        .ok_or(InstanceError::ModLoaderVersionParseError)?;

      let new_args = LaunchArgumentTemplate {
        game: [v_args.game.clone(), nf_args.game.clone()].concat(),
        jvm: [v_args.jvm.clone(), nf_args.jvm.clone()].concat(),
      };
      (Some(new_args), None)
    } else {
      (None, forge_info.minecraft_arguments)
    };
    client_info.arguments = arguments.clone();
    client_info.minecraft_arguments = minecraft_arguments.clone();
    client_info.patches.push(McClientInfo {
      id: "forge".to_string(),
      version: Some(forge_info.id.clone()),
      priority: Some(30000),
      inherits_from: forge_info.inherits_from.clone(),
      main_class: forge_info.main_class.clone(),
      arguments,
      minecraft_arguments,
      ..Default::default()
    });

    for lib in profile.libraries.iter() {
      let name = &lib.name;
      let url = lib
        .downloads
        .as_ref()
        .and_then(|d| d.artifact.as_ref())
        .map(|a| a.url.as_str())
        .unwrap_or_default();

      if url.is_empty() {
        continue;
      }

      let rel = convert_library_name_to_path(&name.to_string(), None)?;
      let (src, transfer_options) = download_with_source_fallbacks(
        &Url::parse(url)?,
        &[
          ResourceType::ForgeMaven,
          ResourceType::ForgeMavenNew,
          ResourceType::Libraries,
        ],
        priority,
      )?;
      task_params.push(PTaskParam::Download(DownloadParam {
        src,
        dest: lib_dir.join(&rel),
        filename: None,
        sha1: library_sha1(lib),
        custom_headers: None,
        transfer_options,
      }));
    }
  } else {
    // It's legacy version Forge installer

    let profile: LegacyInstallProfile = serde_json::from_str(&install_profile)
      .map_err(|_| InstanceError::InstallProfileParseError)?;

    let main_class = profile.version_info.main_class;
    let libraries = profile.version_info.libraries;

    client_info.main_class = Some(main_class.clone());

    let mut new_patch = McClientInfo {
      id: "forge".to_string(),
      version: Some(instance.mod_loader.version.clone()),
      priority: Some(30000),
      main_class: Some(main_class.to_string()),
      inherits_from: Some(profile.version_info.inherits_from),
      arguments: None,
      minecraft_arguments: Some(profile.version_info.minecraft_arguments.clone()),
      release_time: profile.version_info.release_time,
      time: profile.version_info.time,
      type_: profile.version_info.type_,
      assets: profile.version_info.assets,

      ..Default::default()
    };

    client_info.minecraft_arguments = Some(profile.version_info.minecraft_arguments.clone());

    let mut file = archive.by_name(&profile.install.file_path)?;
    let dest_path = lib_dir.join(convert_library_name_to_path(&profile.install.path, None)?);
    if let Some(parent) = dest_path.parent() {
      if !parent.exists() {
        fs::create_dir_all(parent)?;
      }
    }
    let mut output = File::create(&dest_path)?;
    std::io::copy(&mut file, &mut output)?;

    for lib in libraries.iter() {
      let name = lib.name.clone();

      add_library_entry(&mut client_info.libraries, &name, None)?;
      add_library_entry(&mut new_patch.libraries, &name, None)?;

      if name == profile.install.path {
        continue;
      }

      let url = if lib.url.is_none() {
        get_download_api(priority[0], ResourceType::Libraries)?
      } else {
        Url::parse(&lib.url.clone().unwrap())?
      };

      let rel = convert_library_name_to_path(&name, None)?;
      let (src, transfer_options) = download_with_source_fallbacks(
        &url.join(&rel)?,
        &[
          ResourceType::ForgeMaven,
          ResourceType::ForgeMavenNew,
          ResourceType::Libraries,
        ],
        priority,
      )?;
      task_params.push(PTaskParam::Download(DownloadParam {
        src,
        dest: lib_dir.join(&rel),
        filename: None,
        sha1: None,
        custom_headers: None,
        transfer_options,
      }));
    }
    client_info.patches.push(new_patch);
  }

  let mut seen = std::collections::HashSet::new();
  task_params.retain(|param| match param {
    PTaskParam::Download(dp) => seen.insert(dp.dest.clone()),
    PTaskParam::Upload(_) => true,
  });

  // Completion can arrive as soon as the group is queued.
  if let Some(existing) = existing_client {
    *client_info = existing;
  }
  fs::write(
    instance
      .version_path
      .join(format!("{}.json", instance.name)),
    serde_json::to_vec_pretty(client_info)?,
  )?;
  schedule_progressive_task_group(
    app.clone(),
    format!("forge-libraries?{}", instance.id),
    task_params,
    true,
  )
  .await?;

  Ok(())
}

#[derive(Serialize, Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct InstallProfileData {
  pub client: String,
  pub server: String,
}

#[derive(Serialize, Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProcessorsValue {
  pub sides: Option<Vec<String>>,
  pub jar: String,
  pub classpath: Vec<String>,
  pub args: Vec<String>,
  pub outputs: Option<HashMap<String, String>>,
}

#[derive(Serialize, Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct InstallProfile {
  pub spec: u64,
  pub profile: String,
  pub version: String,
  pub path: Option<String>,
  pub minecraft: String,
  pub data: HashMap<String, InstallProfileData>,
  pub processors: Vec<ProcessorsValue>,
  pub libraries: Vec<LibrariesValue>,
  pub json: String,
}

structstruck::strike! {
#[strikethrough[derive(Debug, Serialize, Deserialize, Default)]]
#[strikethrough[serde(rename_all = "camelCase", default)]]
pub struct LegacyInstallProfile {
  pub install: struct {
    pub path: String,
    pub version: String,
    pub file_path: String,
  },
  pub version_info: struct {
    pub id: String,
    pub time: String,
    pub release_time: String,
    #[serde(rename = "type")]
    pub type_: String,
    pub minecraft_arguments: String,
    pub main_class: String,
    pub minimum_launcher_version: i32,
    pub assets: String,
    pub inherits_from: String,
    pub jar: String,
    pub libraries: Vec<LegacyLibrariesValue>
  }
}
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct LegacyLibrariesValue {
  pub name: String,
  pub url: Option<String>,
}

#[cfg(test)]
mod tests {
  use super::*;

  fn library(sha1: &str) -> LibrariesValue {
    serde_json::from_value(serde_json::json!({
      "name": "example:library:1.0",
      "downloads": {
        "artifact": {
          "path": "example/library/1.0/library-1.0.jar",
          "url": "https://example.com/library-1.0.jar",
          "sha1": sha1,
          "size": 3
        }
      }
    }))
    .unwrap()
  }

  #[test]
  fn a_forge_library_download_uses_the_manifest_sha1() {
    assert_eq!(
      library_sha1(&library("0123456789abcdef")),
      Some("0123456789abcdef".into())
    );
  }

  #[tokio::test]
  async fn installer_has_both_sources_without_network_during_planning() {
    use SourceType::{BMCLAPIMirror, Official};
    let loader = ModLoader {
      version: "10.13.4.1614".into(),
      branch: Some("1.7.10".into()),
      ..Default::default()
    };
    for order in [[Official, BMCLAPIMirror], [BMCLAPIMirror, Official]] {
      let mut tasks = vec![];
      install_forge_loader(&order, "1.7.10", &loader, PathBuf::new(), &mut tasks)
        .await
        .unwrap();
      let PTaskParam::Download(task) = &tasks[0] else {
        panic!()
      };
      assert_eq!(task.transfer_options.fallback_sources.len(), 1);
      for (url, source) in [
        (&task.src, order[0]),
        (&task.transfer_options.fallback_sources[0], order[1]),
      ] {
        assert_eq!(
          url.host_str(),
          get_download_api(source, ResourceType::ForgeMavenNew)
            .unwrap()
            .host_str()
        );
        assert!(url
          .path()
          .ends_with("/1.7.10-10.13.4.1614-1.7.10/forge-1.7.10-10.13.4.1614-1.7.10-installer.jar"));
      }
    }
  }

  #[test]
  fn a_forge_library_without_a_sha1_keeps_the_optional_download_behavior() {
    assert_eq!(library_sha1(&library("")), None);
    assert_eq!(library_sha1(&LibrariesValue::default()), None);
  }

  #[test]
  fn the_installer_is_missing_until_a_readable_archive_is_in_place() {
    let lib_dir = std::env::temp_dir().join(format!("ustbl-forge-{}", uuid::Uuid::new_v4()));
    let version = "1.20.1-47.2.0";
    assert!(installer_missing(&lib_dir, version));

    let path = forge_installer_path(&lib_dir, version).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"PK\x03\x04truncated").unwrap();
    assert!(installer_missing(&lib_dir, version));

    // An empty zip is just its end-of-central-directory record.
    let mut empty_zip = b"PK\x05\x06".to_vec();
    empty_zip.extend([0u8; 18]);
    std::fs::write(&path, empty_zip).unwrap();
    assert!(!installer_missing(&lib_dir, version));
    std::fs::remove_dir_all(lib_dir).unwrap();
  }
}
