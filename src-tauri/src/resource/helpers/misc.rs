use crate::error::USTBLResult;
use crate::launcher_config::models::LauncherConfig;
use crate::resource::helpers::mod_db::ModDataBase;
use crate::resource::helpers::translation::translate_description;
use crate::resource::models::{
  OtherResourceInfo, OtherResourceSource, OtherResourceVersionPack, ResourceError, ResourceType,
  SourceType,
};
use crate::tasks::download::DownloadTransferOptions;
use std::cmp::Ordering;
use std::sync::Mutex;
use strum::IntoEnumIterator;
use tauri::{AppHandle, Manager};
use url::Url;

pub fn get_source_priority_list(launcher_config: &LauncherConfig) -> Vec<SourceType> {
  match launcher_config.download.source.strategy.as_str() {
    "official" => vec![SourceType::Official, SourceType::BMCLAPIMirror],
    "mirror" => vec![SourceType::BMCLAPIMirror, SourceType::Official],
    "auto" => match launcher_config.basic_info.is_china_mainland_ip {
      true => vec![SourceType::BMCLAPIMirror, SourceType::Official],
      false => vec![SourceType::Official, SourceType::BMCLAPIMirror],
    },
    _ => vec![SourceType::BMCLAPIMirror, SourceType::Official],
  }
}

// https://bmclapidoc.bangbang93.com/
pub fn get_download_api(source: SourceType, resource_type: ResourceType) -> USTBLResult<Url> {
  match source {
    SourceType::Official => match resource_type {
      ResourceType::VersionManifest => Ok(Url::parse("https://launchermeta.mojang.com/mc/game/version_manifest.json")?),
      ResourceType::VersionManifestV2 => Ok(Url::parse("https://launchermeta.mojang.com/mc/game/version_manifest_v2.json")?),
      ResourceType::LauncherMeta => Ok(Url::parse("https://launchermeta.mojang.com/")?),
      ResourceType::Launcher => Ok(Url::parse("https://launcher.mojang.com/")?),
      ResourceType::Assets => Ok(Url::parse("https://resources.download.minecraft.net/")?),
      ResourceType::Libraries => Ok(Url::parse("https://libraries.minecraft.net/")?),
      ResourceType::MojangJava => Ok(Url::parse("https://launchermeta.mojang.com/v1/products/java-runtime/2ec0cc96c44e5a76b9c8b7c39df7210883d12871/all.json")?),
      ResourceType::ForgeMaven => Ok(Url::parse("https://files.minecraftforge.net/maven/")?),
      ResourceType::ForgeMavenNew => Ok(Url::parse("https://maven.minecraftforge.net")?),
      ResourceType::ForgeInstall => Ok(Url::parse("https://maven.minecraftforge.net/net/minecraftforge/forge/")?),
      ResourceType::Cleanroom => Ok(Url::parse("https://hmcl.glavo.site/metadata/cleanroom/")?),
      ResourceType::ForgeMeta => Ok(Url::parse("https://files.minecraftforge.net/net/minecraftforge/forge/maven-metadata.json")?),
      ResourceType::Liteloader => Ok(Url::parse("https://dl.liteloader.com/versions/versions.json")?),
      ResourceType::OptiFine => Err(ResourceError::NoDownloadApi.into()), // 
      ResourceType::AuthlibInjector => Ok(Url::parse("https://authlib-injector.yushi.moe/")?),
      ResourceType::FabricMeta => Ok(Url::parse("https://meta.fabricmc.net/")?),
      ResourceType::FabricMaven => Ok(Url::parse("https://maven.fabricmc.net/")?),
      // https://github.com/HMCL-dev/HMCL/blob/efd088e014bf1c113f7b3fdf73fb983087ae3f5e/HMCLCore/src/main/java/org/jackhuang/hmcl/download/neoforge/NeoForgeOfficialVersionList.java#L28
      ResourceType::NeoforgeMetaForge => Ok(Url::parse("https://maven.neoforged.net/api/maven/versions/releases/net/neoforged/forge/")?),
      ResourceType::NeoforgeMetaNeoforge => Ok(Url::parse("https://maven.neoforged.net/api/maven/versions/releases/net/neoforged/neoforge/")?),
      ResourceType::NeoforgeMaven | ResourceType::NeoforgeInstall => Ok(Url::parse("https://maven.neoforged.net/releases/")?),
      ResourceType::QuiltMaven => Ok(Url::parse("https://maven.quiltmc.org/repository/release/")?),
      ResourceType::QuiltMeta => Ok(Url::parse("https://meta.quiltmc.org/")?),
    },
    SourceType::BMCLAPIMirror => match resource_type {
      ResourceType::VersionManifest => Ok(Url::parse("https://bmclapi2.bangbang93.com/mc/game/version_manifest.json")?),
      ResourceType::VersionManifestV2 => Ok(Url::parse("https://bmclapi2.bangbang93.com/mc/game/version_manifest_v2.json")?),
      ResourceType::LauncherMeta => Ok(Url::parse("https://bmclapi2.bangbang93.com/")?),
      ResourceType::Launcher => Ok(Url::parse("https://bmclapi2.bangbang93.com/")?),
      ResourceType::Assets => Ok(Url::parse("https://bmclapi2.bangbang93.com/assets/")?),
      ResourceType::Libraries => Ok(Url::parse("https://bmclapi2.bangbang93.com/maven/")?),
      ResourceType::MojangJava => Ok(Url::parse("https://bmclapi2.bangbang93.com/v1/products/java-runtime/2ec0cc96c44e5a76b9c8b7c39df7210883d12871/all.json")?),
      ResourceType::ForgeMaven | ResourceType::ForgeMavenNew | ResourceType::NeoforgeMaven => Ok(Url::parse("https://bmclapi2.bangbang93.com/maven/")?),
      ResourceType::ForgeInstall => Ok(Url::parse("https://bmclapi2.bangbang93.com/forge/download/")?),
      ResourceType::Cleanroom => Ok(Url::parse("https://alist.8mi.tech/d/mirror/HMCL-Metadata/Auto/cleanroom/")?),
      ResourceType::ForgeMeta => Ok(Url::parse("https://bmclapi2.bangbang93.com/forge/")?),
      ResourceType::Liteloader => Ok(Url::parse("https://bmclapi.bangbang93.com/maven/com/mumfrey/liteloader/versions.json")?),
      ResourceType::AuthlibInjector => Ok(Url::parse("https://bmclapi2.bangbang93.com/mirrors/authlib-injector/")?),
      ResourceType::FabricMeta => Ok(Url::parse("https://bmclapi2.bangbang93.com/fabric-meta/")?),
      ResourceType::FabricMaven => Ok(Url::parse("https://bmclapi2.bangbang93.com/maven/")?),
      ResourceType::NeoforgeMetaForge | ResourceType::NeoforgeMetaNeoforge => Ok(Url::parse("https://bmclapi2.bangbang93.com/neoforge/")?),
      ResourceType::NeoforgeInstall => Ok(Url::parse("https://bmclapi2.bangbang93.com/neoforge/version/")?),
      ResourceType::OptiFine => Ok(Url::parse("https://bmclapi2.bangbang93.com/optifine/")?),
      ResourceType::QuiltMaven => Ok(Url::parse("https://bmclapi2.bangbang93.com/maven/")?),
      ResourceType::QuiltMeta => Ok(Url::parse("https://bmclapi2.bangbang93.com/quilt-meta/")?),
    },
  }
}

#[allow(dead_code)]
pub fn convert_url_source_type(
  url: &Url,
  resource_type: &ResourceType,
  src_type: &SourceType,
  dst_type: &SourceType,
) -> USTBLResult<Url> {
  let url_str = url.as_str();
  let src_api = get_download_api(*src_type, *resource_type)?;
  let dst_api = get_download_api(*dst_type, *resource_type)?;
  if url_str.starts_with(src_api.as_str()) {
    Ok(Url::parse(
      url_str
        .replacen(src_api.as_str(), dst_api.as_str(), 1)
        .as_str(),
    )?)
  } else {
    Err(ResourceError::NoDownloadApi.into())
  }
}

pub fn convert_url_to_target_source(
  url: &Url,
  resource_types: &[ResourceType],
  dst_type: &SourceType,
) -> USTBLResult<Url> {
  let url_str = url.as_str();
  let resource_candidates = if resource_types.is_empty() {
    ResourceType::iter().collect::<Vec<_>>()
  } else {
    resource_types.to_vec()
  };

  for resource_type in resource_candidates {
    let dst_api = match get_download_api(*dst_type, resource_type) {
      Ok(api) => api,
      Err(_) => return Ok(url.clone()), // If destination API is not available, return the original URL
    };

    for src_type in SourceType::iter() {
      if &src_type == dst_type {
        continue;
      }

      if let Ok(src_api) = get_download_api(src_type, resource_type) {
        if url_str.starts_with(src_api.as_str()) {
          let new_url_str = url_str.replacen(src_api.as_str(), dst_api.as_str(), 1);
          return Ok(Url::parse(&new_url_str)?);
        }
      }
    }
  }

  // If no replacement occurred, return the original URL
  Ok(url.clone())
}

/// Build the ordered set of equivalent download URLs for the configured
/// sources. URLs that cannot be mapped to a mirror are kept as-is, so callers
/// can still retry the original host instead of dropping the download.
pub fn download_source_candidates(
  url: &Url,
  resource_types: &[ResourceType],
  priority: &[SourceType],
) -> USTBLResult<Vec<Url>> {
  let mut sources = Vec::new();

  for source in priority {
    let candidate = convert_url_to_target_source(url, resource_types, source)?;
    if !sources.contains(&candidate) {
      sources.push(candidate);
    }
  }

  if sources.is_empty() {
    sources.push(url.clone());
  }

  Ok(sources)
}

/// The preferred URL for `url` plus its equivalents on the other sources, ready
/// to be used as the `src` and transfer options of a download.
pub fn download_with_source_fallbacks(
  url: &Url,
  resource_types: &[ResourceType],
  priority: &[SourceType],
) -> USTBLResult<(Url, DownloadTransferOptions)> {
  let mut candidates = download_source_candidates(url, resource_types, priority)?.into_iter();
  let src = candidates.next().unwrap_or_else(|| url.clone());
  Ok((
    src,
    DownloadTransferOptions::with_fallbacks(candidates.collect()),
  ))
}

pub fn version_pack_sort(a: &OtherResourceVersionPack, b: &OtherResourceVersionPack) -> Ordering {
  fn parse_version(version: &str) -> (Vec<u32>, String) {
    let mut version_numbers = Vec::new();
    let mut suffix = String::new();

    for part in version.split('.') {
      if let Some(dash_pos) = part.find('-') {
        let (num_part, suffix_part) = part.split_at(dash_pos);
        if let Ok(num) = num_part.parse::<u32>() {
          version_numbers.push(num);
          suffix = suffix_part.to_string();
        }
        break;
      } else if let Ok(num) = part.parse::<u32>() {
        version_numbers.push(num);
      }
    }

    (version_numbers, suffix)
  }

  fn compare_versions_with_suffix(
    v1: &[u32],
    suffix1: &str,
    v2: &[u32],
    suffix2: &str,
  ) -> Ordering {
    for (a, b) in v1.iter().zip(v2.iter()) {
      match a.cmp(b) {
        Ordering::Equal => continue,
        other => return other,
      }
    }

    match v1.len().cmp(&v2.len()) {
      Ordering::Equal => match (suffix1.is_empty(), suffix2.is_empty()) {
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        _ => suffix1.cmp(suffix2),
      },
      other => other,
    }
  }

  let (version_a, suffix_a) = parse_version(&a.name);
  let (version_b, suffix_b) = parse_version(&b.name);

  compare_versions_with_suffix(&version_a, &suffix_a, &version_b, &suffix_b).reverse()
}

/// Fill the fields that come from local data only (the mod name database), so it
/// is safe to call for every search result without any network access.
pub fn apply_local_resource_enhancements(app: &AppHandle, resource_info: &mut OtherResourceInfo) {
  // Extract data from cache in a limited scope to avoid holding lock across await
  let mcmod_id = {
    if let Ok(cache) = app.state::<Mutex<ModDataBase>>().lock() {
      cache.get_mcmod_id(&resource_info.slug, &resource_info.source)
    } else {
      None
    }
  };

  if let Some(name) = local_translated_name(
    app,
    &resource_info.slug,
    &resource_info._type,
    &resource_info.source,
  ) {
    resource_info.translated_name = Some(name);
  }
  if let Some(id) = mcmod_id {
    resource_info.mcmod_id = id;
  }
}

/// Chinese name of a mod from the local mod name database, if it has one.
/// Only projects of type `mod` are translated.
pub fn local_translated_name(
  app: &AppHandle,
  slug: &str,
  resource_type: &str,
  source: &OtherResourceSource,
) -> Option<String> {
  if resource_type != "mod" {
    return None;
  }
  let name = app
    .state::<Mutex<ModDataBase>>()
    .lock()
    .ok()?
    .get_translated_name(slug, source)?;
  name
    .chars()
    .any(|c| matches!(c, '\u{4e00}'..='\u{9fbb}'))
    .then_some(name)
}

pub async fn apply_other_resource_enhancements(
  app: &AppHandle,
  resource_info: &mut OtherResourceInfo,
) -> USTBLResult<()> {
  apply_local_resource_enhancements(app, resource_info);

  // Get translated description
  let translated_desc = match resource_info.source {
    OtherResourceSource::Modrinth | OtherResourceSource::CurseForge => {
      translate_description(app, &resource_info.source, &resource_info.id).await
    }
    _ => None,
  };

  if let Some(desc) = translated_desc {
    resource_info.translated_description = Some(desc);
  }

  Ok(())
}

#[cfg(test)]
mod tests {
  use super::{download_source_candidates, download_with_source_fallbacks};
  use crate::resource::models::{ResourceType, SourceType};
  use url::Url;

  #[test]
  fn download_source_candidates_follow_priority_and_keep_official_fallback() {
    let official =
      Url::parse("https://libraries.minecraft.net/com/example/test/1.0/test-1.0.jar").unwrap();

    let sources = download_source_candidates(
      &official,
      &[ResourceType::Libraries],
      &[SourceType::BMCLAPIMirror, SourceType::Official],
    )
    .unwrap();

    assert_eq!(
      sources,
      vec![
        Url::parse("https://bmclapi2.bangbang93.com/maven/com/example/test/1.0/test-1.0.jar")
          .unwrap(),
        official,
      ]
    );
  }

  #[test]
  fn fabric_libraries_keep_the_official_maven_as_a_fallback_to_the_mirror() {
    let official = Url::parse(
      "https://maven.fabricmc.net/org/ow2/asm/asm-analysis/9.10.1/asm-analysis-9.10.1.jar",
    )
    .unwrap();

    let (src, options) = download_with_source_fallbacks(
      &official,
      &[ResourceType::FabricMaven, ResourceType::Libraries],
      &[SourceType::BMCLAPIMirror, SourceType::Official],
    )
    .unwrap();

    assert_eq!(src.host_str(), Some("bmclapi2.bangbang93.com"));
    assert_eq!(options.fallback_sources, vec![official.clone()]);

    let (src, options) = download_with_source_fallbacks(
      &official,
      &[ResourceType::FabricMaven, ResourceType::Libraries],
      &[SourceType::Official, SourceType::BMCLAPIMirror],
    )
    .unwrap();

    assert_eq!(src, official);
    assert_eq!(options.fallback_sources.len(), 1);
    assert_eq!(
      options.fallback_sources[0].host_str(),
      Some("bmclapi2.bangbang93.com")
    );
  }

  #[test]
  fn download_source_candidates_do_not_duplicate_unmappable_urls() {
    let source = Url::parse("https://cdn.modrinth.com/data/example.jar").unwrap();

    let candidates = download_source_candidates(
      &source,
      &[ResourceType::Libraries],
      &[SourceType::BMCLAPIMirror, SourceType::Official],
    )
    .unwrap();

    assert_eq!(candidates, vec![source]);
  }
}
