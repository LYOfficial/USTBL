//! A Forge pack may carry a complete second-stage MultiMC runtime. Resolve it
//! for this launch only, leaving Forge, the update baseline and the user's
//! Relauncher configuration on disk intact.

use crate::error::USTBLResult;
use crate::instance::helpers::client_json::McClientInfo;
use crate::instance::helpers::loader::cleanroom::{
  minimum_java, remove_legacy_libraries, restore_platform_libraries, runtime_version,
};
use crate::instance::models::misc::{Instance, ModLoaderType};
use crate::instance::modpack::components::ResolvedProfile;
use crate::launch::models::LaunchError;
use crate::utils::fs::ensure_no_reparse_point;
use crate::utils::fs::safe_relative;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use zip::ZipArchive;

const CONFIG: &str = "config/cleanroom_relauncher.cfg";

fn relauncher_jar(path: &Path) -> Option<bool> {
  let mut jar = ZipArchive::new(File::open(path).ok()?).ok()?;
  jar.index_for_name("com/cleanroommc/relauncher/Relauncher.class")?;
  let manifest = jar.by_name("META-INF/MANIFEST.MF").ok()?;
  let mut text = String::new();
  manifest.take(64 * 1024).read_to_string(&mut text).ok()?;
  Some(text.lines().any(|line| {
    line.split_once(':').is_some_and(|(key, value)| {
      key.eq_ignore_ascii_case("FMLCorePlugin")
        && value.trim() == "com.cleanroommc.relauncher.Relauncher"
    })
  }))
}

fn has_relauncher(root: &Path, configured: bool) -> bool {
  let mods = root.join("mods");
  let mut candidates = Vec::new();
  for dir in [mods.clone(), mods.join("1.12.2")] {
    if ensure_no_reparse_point(root, &dir).is_err() {
      continue;
    }
    let Ok(entries) = fs::read_dir(dir) else {
      continue;
    };
    for entry in entries.flatten() {
      let path = entry.path();
      if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"))
        || !entry.file_type().is_ok_and(|kind| kind.is_file())
      {
        continue;
      }
      // A filename is only a hint for ordering, never evidence by itself.
      let likely = entry
        .file_name()
        .to_string_lossy()
        .to_ascii_lowercase()
        .contains("relauncher");
      if likely || configured {
        candidates.push((!likely, path));
      }
    }
  }
  candidates.sort_unstable();
  candidates
    .into_iter()
    .any(|(_, path)| relauncher_jar(&path) == Some(true))
}

fn local_pack(text: &str) -> Option<&str> {
  let mut general = false;
  let mut enabled = false;
  let mut path = "";
  for line in text.lines().map(str::trim) {
    if let Some(section) = line.strip_suffix('{') {
      general = section.trim().eq_ignore_ascii_case("general");
    } else if line == "}" {
      general = false;
    } else if general {
      let Some((key, value)) = line.split_once('=') else {
        continue;
      };
      match key.trim() {
        "B:\"Use Local MMC Pack\"" => enabled = value.trim().eq_ignore_ascii_case("true"),
        "S:\"Local MMC Pack Path\"" => path = value.trim(),
        _ => {}
      }
    }
  }
  enabled.then_some(path)
}

enum Detected {
  None,
  Bootstrap,
  Embedded(File),
}

fn detect(root: &Path, forced_bootstrap: bool) -> USTBLResult<Detected> {
  let config = root.join(CONFIG);
  let configured = config.is_file();
  if !has_relauncher(root, configured) {
    return Ok(Detected::None);
  }
  if forced_bootstrap || !configured {
    return Ok(Detected::Bootstrap);
  }
  ensure_no_reparse_point(root, &config)?;
  let mut text = String::new();
  File::open(config)?
    .take(256 * 1024 + 1)
    .read_to_string(&mut text)?;
  if text.len() > 256 * 1024 {
    return Err(LaunchError::InvalidCleanroomPack.into());
  }
  let Some(relative) = local_pack(&text) else {
    return Ok(Detected::Bootstrap);
  };
  let path = root.join(safe_relative(&relative.replace('\\', "/"))?);
  ensure_no_reparse_point(root, &path)?;
  let metadata = fs::metadata(&path)?;
  if !metadata.is_file() || metadata.len() > 16 * 1024 * 1024 {
    return Err(LaunchError::InvalidCleanroomPack.into());
  }
  Ok(Detected::Embedded(File::open(path)?))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Runtime {
  Standard,
  Bootstrap,
  Direct,
}

fn prepare_direct(client: &mut McClientInfo) -> USTBLResult<Runtime> {
  let version = runtime_version(client).ok_or(LaunchError::InvalidCleanroomPack)?;
  let minimum =
    minimum_java(version).max(client.java_version.as_ref().map_or(0, |v| v.major_version));
  if let Some(profile) = &mut client.component_profile {
    if !profile.compatible_java_majors.is_empty() {
      profile
        .compatible_java_majors
        .retain(|&major| major >= minimum);
      if profile.compatible_java_majors.is_empty() {
        return Err(LaunchError::InvalidCleanroomPack.into());
      }
    }
  }
  client
    .java_version
    .get_or_insert_with(Default::default)
    .major_version = minimum;
  restore_platform_libraries(client);
  remove_legacy_libraries(client);
  Ok(Runtime::Direct)
}

pub async fn prepare(
  instance: &Instance,
  root: &Path,
  client: &mut McClientInfo,
  forced_bootstrap: bool,
) -> USTBLResult<Runtime> {
  if runtime_version(client).is_some() {
    if instance.version != "1.12.2" {
      return Err(LaunchError::InvalidCleanroomPack.into());
    }
    return prepare_direct(client);
  }
  if instance.version != "1.12.2"
    || !matches!(
      instance.mod_loader.loader_type,
      ModLoaderType::Forge | ModLoaderType::LegacyForge
    )
    || client.component_profile.is_some()
    || client.main_class.as_deref() != Some("net.minecraft.launchwrapper.Launch")
  {
    return Ok(Runtime::Standard);
  }
  let root = root.to_path_buf();
  let detected = tokio::task::spawn_blocking(move || detect(&root, forced_bootstrap))
    .await?
    .map_err(|err| {
      log::warn!("Cannot read Cleanroom Relauncher configuration: {err:?}");
      LaunchError::InvalidCleanroomPack
    })?;
  let file = match detected {
    Detected::None => return Ok(Runtime::Standard),
    Detected::Bootstrap => return Ok(Runtime::Bootstrap),
    Detected::Embedded(file) => file,
  };
  let mut embedded = ResolvedProfile::embedded_client(&file)
    .await
    .map_err(|err| {
      log::warn!("Cannot resolve embedded Cleanroom runtime: {err:?}");
      LaunchError::InvalidCleanroomPack
    })?;
  let same_client = client
    .downloads
    .get("client")
    .zip(embedded.downloads.get("client"))
    .is_some_and(|(outer, inner)| {
      !outer.sha1.is_empty() && inner.sha1.eq_ignore_ascii_case(&outer.sha1)
    });
  if !same_client || embedded.client_version.as_deref() != Some(instance.version.as_str()) {
    return Err(LaunchError::InvalidCleanroomPack.into());
  }
  prepare_direct(&mut embedded)?;
  // Reuse the installed client and assets, not another profile's game identity.
  embedded.id = client.id.clone();
  embedded.jar = client.jar.clone();
  embedded.downloads = std::mem::take(&mut client.downloads);
  embedded.assets = std::mem::take(&mut client.assets);
  embedded.asset_index = std::mem::take(&mut client.asset_index);
  *client = embedded;
  Ok(Runtime::Direct)
}

#[cfg(test)]
mod tests;
