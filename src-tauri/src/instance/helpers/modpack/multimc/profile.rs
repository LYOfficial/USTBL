//! MultiMC component metadata -> USTBL's existing client JSON / download pipeline.
//! Format/behaviour references (independent Rust implementation): PrismLauncher
//! a94a081b9c1347d65157ae3162d9adb8fee93c6a for component metadata resolution;
//! HMCL f532df20e6ab82b508da4e0b94448a36c118f949 for MultiMC import and
//! 76d35af5b92201d6db827c5a01d9e7caac5ddcaa for `libraries`/`+libraries` merging.
//! No loader-name or mod-name heuristics belong in the resolver.

use super::snapshot::{
  ComponentSnapshot, LocalLibrary, COMPONENTS_FILE_NAME, SNAPSHOT_FILE_NAME, SNAPSHOT_SCHEMA,
};
#[cfg(test)]
use super::{ModpackManifest, MultiMcManifest};
use crate::error::{USTBLError, USTBLResult};
use crate::file_error::AtPath;
use crate::instance::helpers::client_json::*;
use crate::launch::helpers::file_validator::{convert_library_name_to_path, merge_library_lists};
use crate::utils::web::fetch_json_with_fallbacks;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path};
use tauri_plugin_http::reqwest;
use url::Url;
use zip::ZipArchive;

const META_BASE: &str = "https://meta.prismlauncher.org/v1/";
const MAX_COMPONENTS: usize = 128;

fn invalid(message: impl std::fmt::Display) -> USTBLError {
  USTBLError(format!("MultiMC: {message}"))
}

/// Reject ambiguous Windows paths on every host, not only when running on Windows.
pub fn safe_relative(path: &str) -> USTBLResult<&Path> {
  if path.is_empty()
    || path.contains(['\\', ':', '\0'])
    || path.starts_with('/')
    || path.split('/').any(|s| {
      s.is_empty()
        || s == ".."
        || s == "."
        || s.ends_with([' ', '.'])
        || matches!(
          s.split('.')
            .next()
            .unwrap_or("")
            .to_ascii_uppercase()
            .as_str(),
          "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
        )
    })
    || Path::new(path)
      .components()
      .any(|c| !matches!(c, Component::Normal(_)))
  {
    return Err(invalid(format!("unsafe relative path: {path}")));
  }
  Ok(Path::new(path))
}

fn identifier(value: &str) -> USTBLResult<()> {
  if value.is_empty()
    || !value
      .bytes()
      .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
    || value == "."
    || value == ".."
  {
    return Err(invalid(format!("invalid component identifier: {value}")));
  }
  Ok(())
}

fn read_entry(archive: &mut ZipArchive<&File>, name: &str, limit: u64) -> USTBLResult<Vec<u8>> {
  safe_relative(name)?;
  let mut entry = archive.by_name(name)?;
  if entry.is_dir()
    || entry.size() > limit
    || entry.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000)
  {
    return Err(invalid(format!("invalid archive entry: {name}")));
  }
  let mut bytes = Vec::new();
  (&mut entry).take(limit + 1).read_to_end(&mut bytes)?;
  if bytes.len() as u64 > limit {
    return Err(invalid("archive entry exceeds size limit"));
  }
  Ok(bytes)
}

/// Where a pack's own files come from. Names are relative to the pack root,
/// e.g. `patches/<uid>.json` or `libraries/<file>`.
pub trait PackFiles {
  fn exists(&mut self, name: &str) -> bool;
  fn read(&mut self, name: &str, limit: u64) -> USTBLResult<Vec<u8>>;
}

/// A pack that arrived as a MultiMC archive; `base` is its root folder in the zip.
pub struct ZipFiles<'a> {
  archive: ZipArchive<&'a File>,
  base: String,
}

impl<'a> ZipFiles<'a> {
  pub fn new(file: &'a File, base: &str) -> USTBLResult<Self> {
    Ok(Self {
      archive: ZipArchive::new(file)?,
      base: base.to_string(),
    })
  }
}

impl PackFiles for ZipFiles<'_> {
  fn exists(&mut self, name: &str) -> bool {
    self
      .archive
      .index_for_name(&format!("{}{name}", self.base))
      .is_some()
  }

  fn read(&mut self, name: &str, limit: u64) -> USTBLResult<Vec<u8>> {
    read_entry(&mut self.archive, &format!("{}{name}", self.base), limit)
  }
}

/// A pack whose files were fetched one by one into a folder. Maps pack-relative
/// names to the files that hold them.
#[derive(Default)]
pub struct StagedFiles {
  pub files: HashMap<String, std::path::PathBuf>,
}

impl PackFiles for StagedFiles {
  fn exists(&mut self, name: &str) -> bool {
    self.files.contains_key(name)
  }

  fn read(&mut self, name: &str, limit: u64) -> USTBLResult<Vec<u8>> {
    safe_relative(name)?;
    let path = self
      .files
      .get(name)
      .ok_or_else(|| invalid(format!("missing pack file: {name}")))?;
    if fs::metadata(path).at(path)?.len() > limit {
      return Err(invalid("pack file exceeds size limit"));
    }
    Ok(fs::read(path).at(path)?)
  }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Requirement {
  uid: String,
  equals: Option<String>,
  suggests: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Patch {
  uid: String,
  version: String,
  #[serde(default = "one")]
  format_version: u32,
  order: Option<i32>,
  #[serde(default)]
  requires: Vec<Requirement>,
  #[serde(default)]
  conflicts: Vec<Requirement>,
  main_class: Option<String>,
  #[serde(rename = "type")]
  release_type: Option<String>,
  main_jar: Option<Value>,
  minecraft_arguments: Option<String>,
  arguments: Option<LaunchArgumentTemplate>,
  asset_index: Option<AssetIndexInfo>,
  compatible_java_majors: Option<Vec<i32>>,
  compatible_java_name: Option<String>,
  #[serde(default, rename = "+jvmArgs")]
  jvm_args: Vec<String>,
  #[serde(default, rename = "+tweakers")]
  tweakers: Vec<String>,
  #[serde(default, rename = "+traits")]
  traits: Vec<String>,
  #[serde(default)]
  libraries: Vec<Value>,
  #[serde(default, rename = "+libraries")]
  extra_libraries: Vec<Value>,
  #[serde(default)]
  maven_files: Vec<Value>,
  #[serde(flatten)]
  other: HashMap<String, Value>,
}
fn one() -> u32 {
  1
}

impl Patch {
  fn validate(&self) -> USTBLResult<()> {
    identifier(&self.uid)?;
    identifier(&self.version)?;
    if self.format_version != 1 {
      return Err(invalid("unsupported patch formatVersion"));
    }
    // Fail closed for launch-affecting features we cannot yet represent. Never
    // silently downgrade a custom profile to vanilla/stock Forge.
    for key in [
      "jarMods",
      "+jarMods",
      "mods",
      "agents",
      "appletClass",
      "-libraries",
      "-tweakers",
      "-minecraftArguments",
      "+minecraftArguments",
    ] {
      if self.other.get(key).is_some_and(|v| {
        !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty()) && v.as_str() != Some("")
      }) {
        return Err(invalid(format!(
          "{} uses unsupported patch field {key}",
          self.uid
        )));
      }
    }
    for trait_ in &self.traits {
      if ![
        "FirstThreadOnMacOS",
        "texturepacks",
        "no-texturepacks",
        "XR:Initial",
        "feature:is_quick_play_singleplayer",
        "feature:is_quick_play_multiplayer",
      ]
      .contains(&trait_.as_str())
      {
        return Err(invalid(format!(
          "{} uses unsupported trait {trait_}",
          self.uid
        )));
      }
    }
    if self
      .compatible_java_majors
      .as_ref()
      .is_some_and(|v| v.is_empty() || v.iter().any(|j| *j < 1))
    {
      return Err(invalid("empty or invalid compatibleJavaMajors"));
    }
    Ok(())
  }
}

pub struct ResolvedMultiMc {
  pub client: McClientInfo,
  patches: Vec<Patch>,
  /// Only the test importer (`from_archive`, `materialize`) reads it.
  #[cfg_attr(not(test), allow(dead_code))]
  base: String,
  cfg: HashMap<String, String>,
  /// Patch files the pack shipped, as written, by component uid.
  local_patches: BTreeMap<String, Value>,
  /// `mmc-pack.json` exactly as shipped, so component flags the typed manifest
  /// does not model (`important`, `dependencyOnly`, ...) are not lost.
  mmc_pack: Value,
}

impl ResolvedMultiMc {
  /// Returns None only when the archive is not MultiMC. Malformed MultiMC input
  /// is an error, not permission to drop its custom components. Test-only: the
  /// launcher reads a pack's chain through `restore_component_profile`.
  #[cfg(test)]
  pub async fn from_archive(client: &reqwest::Client, file: &File) -> USTBLResult<Option<Self>> {
    let archive = ZipArchive::new(file)?;
    if !archive
      .file_names()
      .any(|n| n.is_ok_and(|n| n == "mmc-pack.json" || n.ends_with("/mmc-pack.json")))
    {
      return Ok(None);
    }
    // Keep the same format precedence as the shared importer. A file named
    // mmc-pack.json inside another format's overrides is not a new pack root.
    if crate::instance::helpers::modpack::curseforge::CurseForgeManifest::from_archive(file).is_ok()
      || crate::instance::helpers::modpack::modrinth::ModrinthManifest::from_archive(file).is_ok()
    {
      return Ok(None);
    }
    let manifest = MultiMcManifest::from_archive(file)?;
    let mut files = ZipFiles::new(file, &manifest.base_path)?;
    let mmc_pack: Value = serde_json::from_slice(&files.read("mmc-pack.json", 4 * 1024 * 1024)?)?;
    Self::resolve(
      client,
      &manifest.components,
      manifest.format_version,
      manifest.base_path,
      manifest.cfg,
      mmc_pack,
      &mut files,
    )
    .await
    .map(Some)
  }

  /// Resolves a component chain from its declaration plus whatever pack files
  /// exist; components without a shipped patch come from the metadata service.
  pub async fn resolve(
    client: &reqwest::Client,
    components: &[super::MultiMcComponent],
    format_version: u64,
    base: String,
    cfg: HashMap<String, String>,
    mmc_pack: Value,
    files: &mut (dyn PackFiles + Send),
  ) -> USTBLResult<Self> {
    Self::resolve_with_source(
      Some(client),
      components,
      format_version,
      base,
      cfg,
      mmc_pack,
      files,
    )
    .await
  }

  /// A second-stage runtime is not an instance import. Only read the embedded
  /// chain; no remote patch resolution, instance commands, writes or snapshots.
  pub async fn embedded_client(file: &File) -> USTBLResult<McClientInfo> {
    let mut files = ZipFiles::new(file, "")?;
    let raw: Value = serde_json::from_slice(&files.read("mmc-pack.json", 1024 * 1024)?)?;
    let manifest: super::MultiMcManifest = serde_json::from_value(raw.clone())?;
    let mut resolved = Self::resolve_with_source(
      None,
      &manifest.components,
      manifest.format_version,
      String::new(),
      HashMap::new(),
      raw,
      &mut files,
    )
    .await?;
    resolved.prepare_artifacts(&mut files, None)?;
    Ok(resolved.client)
  }

  async fn resolve_with_source(
    client: Option<&reqwest::Client>,
    components: &[super::MultiMcComponent],
    format_version: u64,
    base: String,
    cfg: HashMap<String, String>,
    mmc_pack: Value,
    files: &mut (dyn PackFiles + Send),
  ) -> USTBLResult<Self> {
    if format_version != 1 || components.is_empty() {
      return Err(invalid("unsupported or empty manifest"));
    }
    let mut pending = Vec::new();
    let mut patches: Vec<Patch> = Vec::new();
    let mut local_patches = BTreeMap::new();
    let mut seen = HashSet::new();
    for c in components {
      if !seen.insert(c.uid.clone()) {
        return Err(invalid(format!("duplicate component {}", c.uid)));
      }
      pending.push((
        c.uid.clone(),
        c.version.clone().or(c.cached_version.clone()),
      ));
    }
    let mut index = 0;
    while index < pending.len() {
      if pending.len() > MAX_COMPONENTS {
        return Err(invalid("too many components"));
      }
      let (uid, requested) = &pending[index];
      identifier(uid)?;
      let local = format!("patches/{uid}.json");
      let mut shipped = None;
      let patch: Patch = if files.exists(&local) {
        let raw: Value = serde_json::from_slice(&files.read(&local, 4 * 1024 * 1024)?)?;
        shipped = Some(raw.clone());
        serde_json::from_value(raw)?
      } else {
        let client = client.ok_or_else(|| invalid(format!("missing embedded patch {uid}")))?;
        let version = requested
          .as_ref()
          .ok_or_else(|| invalid(format!("{uid} has no local patch or pinned version")))?;
        identifier(version)?;
        let url = Url::parse(&format!("{META_BASE}{uid}/{version}.json"))?;
        fetch_json_with_fallbacks(client, &[url], 3).await?
      };
      patch.validate()?;
      if patch.uid != *uid || requested.as_ref().is_some_and(|v| *v != patch.version) {
        return Err(invalid(format!(
          "component identity/version mismatch for {uid}"
        )));
      }
      for dep in &patch.requires {
        identifier(&dep.uid)?;
        if seen.insert(dep.uid.clone()) {
          // Fabric/Quilt mapping components use the Minecraft version as their
          // version namespace. This is format-provider policy, not a pack fix.
          let version = dep.equals.clone().or(dep.suggests.clone()).or_else(|| {
            if matches!(
              dep.uid.as_str(),
              "net.fabricmc.intermediary" | "org.quiltmc.hashed"
            ) {
              pending
                .iter()
                .find(|(uid, _)| uid == "net.minecraft")
                .and_then(|(_, version)| version.clone())
            } else {
              None
            }
          });
          pending.push((dep.uid.clone(), version));
        }
      }
      if let Some(raw) = shipped {
        local_patches.insert(patch.uid.clone(), raw);
      }
      patches.push(patch);
      index += 1;
    }
    let patches = order_patches(patches)?;
    let mut result = Self {
      client: McClientInfo::default(),
      patches,
      base,
      cfg,
      local_patches,
      mmc_pack,
    };
    result.client = result.compose()?;
    Ok(result)
  }

  fn compose(&self) -> USTBLResult<McClientInfo> {
    let mut info = McClientInfo::default();
    let mut profile = ComponentLaunchProfile {
      platform: ComponentLaunchProfile::current_platform(),
      ..Default::default()
    };
    let mut args = LaunchArgumentTemplate::default();
    let mut tweakers = Vec::new();
    let mut traits = HashSet::new();
    for patch in &self.patches {
      if patch.uid == "net.minecraft" {
        info.client_version = Some(patch.version.clone());
        if let Some(index) = &patch.asset_index {
          info.asset_index = index.clone();
          info.assets = index.id.clone();
        }
      }
      if let Some(main) = &patch.main_class {
        info.main_class = Some(main.clone());
      }
      if let Some(type_) = &patch.release_type {
        info.type_ = type_.clone();
      }
      traits.extend(patch.traits.iter().map(String::as_str));
      if let Some(game) = &patch.minecraft_arguments {
        args.game = split_args(game)?.into_iter().map(arg).collect();
      }
      if let Some(arguments) = &patch.arguments {
        args.game.extend(arguments.game.clone());
        args.jvm.extend(arguments.jvm.clone());
      }
      args.jvm.extend(patch.jvm_args.iter().cloned().map(arg));
      if cfg!(target_os = "macos") && patch.traits.iter().any(|t| t == "FirstThreadOnMacOS") {
        args.jvm.push(arg("-XstartOnFirstThread".into()));
      }
      if let Some(majors) = &patch.compatible_java_majors {
        profile.compatible_java_majors = majors.clone();
      }
      if let Some(name) = &patch.compatible_java_name {
        profile.compatible_java_name = Some(name.clone());
      }
      for tweak in &patch.tweakers {
        tweakers.retain(|t| t != tweak);
        tweakers.push(tweak.clone());
      }
    }
    if info.client_version.is_none() || info.main_class.is_none() || info.asset_index.url.is_empty()
    {
      return Err(invalid(
        "missing Minecraft component, mainClass or assetIndex",
      ));
    }
    for tweak in tweakers {
      args.game.extend([arg("--tweakClass".into()), arg(tweak)]);
    }
    // Prism metadata represents these Mojang feature arguments as traits.
    for (trait_, option, placeholder, features) in [
      (
        "feature:is_quick_play_singleplayer",
        "--quickPlaySingleplayer",
        "${quickPlaySingleplayer}",
        FeaturesInfo {
          is_quick_play_singleplayer: Some(true),
          ..Default::default()
        },
      ),
      (
        "feature:is_quick_play_multiplayer",
        "--quickPlayMultiplayer",
        "${quickPlayMultiplayer}",
        FeaturesInfo {
          is_quick_play_multiplayer: Some(true),
          ..Default::default()
        },
      ),
    ] {
      if traits.contains(trait_)
        && !args
          .game
          .iter()
          .any(|a| a.value.iter().any(|v| v == option))
      {
        args.game.push(ArgumentsItem {
          value: vec![option.into(), placeholder.into()],
          rules: vec![InstructionRule {
            action: "allow".into(),
            features: Some(features),
            ..Default::default()
          }],
        });
      }
    }
    // Required defaults even for legacy Minecraft using modern component JVM args.
    args.jvm.extend([
      arg("-Djava.library.path=${natives_directory}".into()),
      arg("-Dminecraft.launcher.brand=${launcher_name}".into()),
      arg("-Dminecraft.launcher.version=${launcher_version}".into()),
    ]);
    if self
      .cfg
      .get("OverrideJavaArgs")
      .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
      if let Some(value) = self.cfg.get("JvmArgs") {
        args.jvm.extend(split_args(value)?.into_iter().map(arg));
      }
    }
    // Do not execute arbitrary commands shipped in an imported archive.
    if self
      .cfg
      .get("OverrideCommands")
      .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
      for field in ["PreLaunchCommand", "PostExitCommand", "WrapperCommand"] {
        if self.cfg.get(field).is_some_and(|v| !v.trim().is_empty()) {
          return Err(invalid(format!(
            "imported {field} requires manual configuration"
          )));
        }
      }
    }
    info.arguments = Some(args);
    info.component_profile = Some(profile);
    Ok(info)
  }

  /// Materialize local artifacts once, then reuse USTBL's normal validator and
  /// resumable downloader. Never add Maven-only files to the classpath.
  #[cfg(test)]
  pub fn materialize(&mut self, file: &File, libraries: &Path, instance: &Path) -> USTBLResult<()> {
    let mut files = ZipFiles::new(file, &self.base)?;
    self.materialize_from(&mut files, libraries, instance)
  }

  /// Same as `materialize`, for a pack whose files are not in one archive.
  pub fn materialize_from(
    &mut self,
    files: &mut (dyn PackFiles + Send),
    libraries: &Path,
    instance: &Path,
  ) -> USTBLResult<()> {
    let local_libraries = self.prepare_artifacts(files, Some((libraries, instance)))?;
    fs::create_dir_all(instance).at(instance)?;
    fs::write(
      instance.join(COMPONENTS_FILE_NAME),
      serde_json::to_vec_pretty(&self.patches)?,
    )
    .at_in(&instance.join(COMPONENTS_FILE_NAME), instance)?;
    // Keep the original declarations for lossless export, not for launch.
    let snapshot = ComponentSnapshot {
      schema: SNAPSHOT_SCHEMA,
      mmc_pack: self.mmc_pack.clone(),
      instance_cfg: self
        .cfg
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect(),
      local_patches: self.local_patches.clone(),
      local_libraries,
    };
    fs::write(
      instance.join(SNAPSHOT_FILE_NAME),
      serde_json::to_vec_pretty(&snapshot)?,
    )
    .at_in(&instance.join(SNAPSHOT_FILE_NAME), instance)?;
    Ok(())
  }

  fn prepare_artifacts(
    &mut self,
    files: &mut dyn PackFiles,
    output: Option<(&Path, &Path)>,
  ) -> USTBLResult<Vec<LocalLibrary>> {
    let mut normal = Vec::new();
    let mut maven = Vec::new();
    let mut main = None;
    let mut local_libraries = Vec::new();
    let mut library =
      |raw: &Value| normalize_library(raw, files, output.map(|(dir, _)| dir), &mut local_libraries);
    for patch in &self.patches {
      for raw in patch.libraries.iter().chain(&patch.extra_libraries) {
        if let Some(lib) = library(raw)? {
          normal.push(lib);
        }
      }
      for raw in &patch.maven_files {
        if let Some(lib) = library(raw)? {
          if let Some(artifact) = lib.downloads.and_then(|d| d.artifact) {
            maven.push(artifact);
          }
        }
      }
      if let Some(raw) = &patch.main_jar {
        main = Some(raw.clone());
      }
    }
    // A component can declare a classpath jar and its extract-only natives as
    // two entries with the same coordinate (e.g. 1.12.2 text2speech).
    let (classpath, natives): (Vec<_>, Vec<_>) =
      normal.into_iter().partition(|lib| lib.natives.is_none());
    self.client.libraries = merge_library_lists(&classpath, &[]);
    self
      .client
      .libraries
      .extend(merge_library_lists(&natives, &[]));
    let raw = main.ok_or_else(|| invalid("missing mainJar"))?;
    let main = library(&raw)?
      .and_then(|l| l.downloads)
      .and_then(|d| d.artifact)
      .ok_or_else(|| invalid("missing mainJar artifact"))?;
    if main.url.is_empty() {
      let (libraries, instance) = output.ok_or_else(|| invalid("embedded local main jar"))?;
      // `normalize_library` checked the declared path; this is the copy source.
      safe_relative(&main.path)?;
      let main_jar = instance.join(format!("{}.jar", self.client.id));
      fs::create_dir_all(instance).at(instance)?;
      fs::copy(libraries.join(&main.path), &main_jar).at_in(&main_jar, instance)?;
    }
    self.client.downloads.insert(
      "client".into(),
      DownloadsValue {
        url: main.url,
        sha1: main.sha1,
        size: main.size,
      },
    );
    self.client.component_profile.as_mut().unwrap().maven_files = maven;
    add_wrapper_arguments(&mut self.client)?;
    Ok(local_libraries)
  }
}

fn arg(value: String) -> ArgumentsItem {
  ArgumentsItem {
    value: vec![value],
    rules: Vec::new(),
  }
}
fn split_args(value: &str) -> USTBLResult<Vec<String>> {
  shlex::split(value).ok_or_else(|| invalid("malformed quoted arguments"))
}

fn order_patches(mut patches: Vec<Patch>) -> USTBLResult<Vec<Patch>> {
  for p in &patches {
    for dep in &p.requires {
      let found = patches
        .iter()
        .find(|p| p.uid == dep.uid)
        .ok_or_else(|| invalid(format!("missing dependency {}", dep.uid)))?;
      if dep.equals.as_ref().is_some_and(|v| *v != found.version) {
        return Err(invalid(format!(
          "{} requires {} = {:?}",
          p.uid, dep.uid, dep.equals
        )));
      }
    }
    for conflict in &p.conflicts {
      if patches
        .iter()
        .any(|p| p.uid == conflict.uid && conflict.equals.as_ref().is_none_or(|v| *v == p.version))
      {
        return Err(invalid(format!(
          "{} conflicts with {}",
          p.uid, conflict.uid
        )));
      }
    }
  }
  // Explicit order is a legacy hint. Dependencies must always precede consumers;
  // stable sorting keeps manifest order for patches without the hint.
  patches.sort_by_key(|p| p.order.unwrap_or(0));
  let mut result = Vec::new();
  let mut done = HashSet::new();
  while !patches.is_empty() {
    let index = patches
      .iter()
      .position(|p| p.requires.iter().all(|r| done.contains(&r.uid)))
      .ok_or_else(|| invalid("cyclic component dependencies"))?;
    let p = patches.remove(index);
    done.insert(p.uid.clone());
    result.push(p);
  }
  Ok(result)
}

fn host_os() -> &'static str {
  if cfg!(windows) {
    "windows"
  } else if cfg!(target_os = "macos") {
    "osx"
  } else {
    "linux"
  }
}

/// MultiMC has platform names such as linux-arm64 in addition to Mojang's os.arch.
fn rule_matches(rule: &InstructionRule) -> USTBLResult<bool> {
  if rule.features.is_some() {
    return Err(invalid(
      "feature rules on component libraries are unsupported",
    ));
  }
  let Some(os) = &rule.os else {
    return Ok(true);
  };
  let suffix = match std::env::consts::ARCH {
    "aarch64" => "arm64",
    "arm" => "arm32",
    "x86" => "x86",
    _ => "",
  };
  let platform = format!("{}-{suffix}", host_os());
  if !os.name.is_empty()
    && os.name != host_os()
    && os.name != platform
    && !(os.name == "macos" && host_os() == "osx")
  {
    return Ok(false);
  }
  if let Some(arch) = &os.arch {
    let matches = match arch.as_str() {
      "amd64" | "x86_64" => cfg!(target_arch = "x86_64"),
      "x86" => cfg!(target_arch = "x86"),
      "aarch64" | "arm64" => cfg!(target_arch = "aarch64"),
      _ => arch == std::env::consts::ARCH,
    };
    if !matches {
      return Ok(false);
    }
  }
  if let Some(version) = &os.version {
    return Ok(regex::Regex::new(version)?.is_match(&tauri_plugin_os::version().to_string()));
  }
  Ok(true)
}

fn normalize_library(
  raw: &Value,
  files: &mut dyn PackFiles,
  libraries: Option<&Path>,
  local_libraries: &mut Vec<LocalLibrary>,
) -> USTBLResult<Option<LibrariesValue>> {
  let mut lib: LibrariesValue = serde_json::from_value(raw.clone())?;
  if lib.name.is_empty() {
    return Err(invalid("missing library coordinate"));
  }
  let mut allowed = lib.rules.is_empty();
  for rule in &lib.rules {
    if !["allow", "disallow"].contains(&rule.action.as_str()) {
      return Err(invalid("unknown library rule action"));
    }
    if rule_matches(rule)? {
      allowed = rule.action == "allow";
    }
  }
  if !allowed {
    return Ok(None);
  }
  // This imported instance is resolved for the current platform. Keep originals
  // in the component snapshot, and never re-evaluate with Mojang-only rules.
  lib.rules.clear();
  let rel = convert_library_name_to_path(&lib.name, None)?;
  safe_relative(&rel)?;
  if raw.get("MMC-hint").and_then(Value::as_str) == Some("local") {
    let libraries =
      libraries.ok_or_else(|| invalid("embedded runtime requires a local library"))?;
    if lib.natives.is_some() {
      return Err(invalid("local native classifiers are unsupported"));
    }
    let filename = raw
      .get("MMC-filename")
      .and_then(Value::as_str)
      .unwrap_or(rel.rsplit('/').next().unwrap());
    safe_relative(filename)?;
    let bytes = files.read(&format!("libraries/{filename}"), 256 * 1024 * 1024)?;
    let sha1 = hex::encode(Sha1::digest(&bytes));
    let path = format!("ustbl-local/{sha1}/{}", rel.rsplit('/').next().unwrap());
    let target = libraries.join(&path);
    fs::create_dir_all(target.parent().unwrap()).at(target.parent().unwrap())?;
    fs::write(&target, &bytes).at(&target)?;
    let entry = LocalLibrary {
      filename: filename.to_string(),
      path: path.clone(),
    };
    if !local_libraries.contains(&entry) {
      local_libraries.push(entry);
    }
    lib.downloads = Some(LibrariesDownloads {
      artifact: Some(DownloadsArtifact {
        path,
        url: String::new(),
        sha1,
        size: bytes.len() as i64,
      }),
      classifiers: None,
    });
    return Ok(Some(lib));
  }
  let repository = raw
    .get("url")
    .and_then(Value::as_str)
    .unwrap_or("https://libraries.minecraft.net/");
  let downloads = lib.downloads.get_or_insert_with(Default::default);
  if lib.natives.is_none() {
    let artifact = downloads.artifact.get_or_insert_with(Default::default);
    if let Some(url) = raw
      .get("MMC-absoluteUrl")
      .or_else(|| raw.get("MMC-absulute_url"))
      .and_then(Value::as_str)
    {
      artifact.url = url.into();
    }
    normalize_artifact(artifact, &rel, repository)?;
  } else if let Some(natives) = &mut lib.natives {
    if raw
      .get("MMC-absoluteUrl")
      .or_else(|| raw.get("MMC-absulute_url"))
      .is_some()
    {
      return Err(invalid(
        "absolute URL overrides on native classifiers are unsupported",
      ));
    }
    let suffix = match std::env::consts::ARCH {
      "aarch64" => "arm64",
      "arm" => "arm32",
      _ => "",
    };
    let platform = format!("{}-{suffix}", host_os());
    if let Some(classifier) = natives.get(&platform).cloned() {
      natives.insert(host_os().into(), classifier);
    }
    let Some(native) = crate::launch::helpers::misc::get_natives_string(natives) else {
      return Ok(None);
    };
    // The pack's own `downloads.artifact` of a native library is read later as a
    // download-only or main jar (`mavenFiles`, `mainJar`), so it gets the same
    // path and URL checks as the selected classifier.
    if let Some(artifact) = downloads.artifact.as_mut() {
      normalize_artifact(artifact, &rel, repository)?;
    }
    // Only the classifier of this platform is ever read; keeping the others
    // would carry unchecked paths into the client JSON.
    let classifiers = downloads.classifiers.get_or_insert_with(Default::default);
    classifiers.retain(|name, _| *name == native);
    let artifact = classifiers.entry(native.clone()).or_default();
    normalize_artifact(
      artifact,
      &convert_library_name_to_path(&lib.name, Some(native))?,
      repository,
    )?;
  }
  Ok(Some(lib))
}

fn normalize_artifact(
  artifact: &mut DownloadsArtifact,
  default_path: &str,
  repository: &str,
) -> USTBLResult<()> {
  if artifact.path.is_empty() {
    artifact.path = default_path.into();
  }
  safe_relative(&artifact.path)?;
  if artifact.url.is_empty() {
    artifact.url = format!("{}/{}", repository.trim_end_matches('/'), default_path);
  }
  let url = Url::parse(&artifact.url)?;
  if !["http", "https"].contains(&url.scheme())
    || !url.username().is_empty()
    || url.password().is_some()
  {
    return Err(invalid("invalid artifact URL"));
  }
  Ok(())
}

fn add_wrapper_arguments(info: &mut McClientInfo) -> USTBLResult<()> {
  if info
    .libraries
    .iter()
    .any(|l| l.name.starts_with("io.github.zekerzhayard:ForgeWrapper:"))
  {
    let profile = info.component_profile.as_ref().unwrap();
    let installer = profile
      .maven_files
      .iter()
      .chain(
        info
          .libraries
          .iter()
          .filter_map(|l| l.downloads.as_ref()?.artifact.as_ref()),
      )
      .find(|a| {
        a.path.ends_with("-installer.jar")
          && (a.path.starts_with("net/minecraftforge/") || a.path.starts_with("net/neoforged/"))
      })
      .ok_or_else(|| invalid("ForgeWrapper installer is missing"))?;
    info.arguments.as_mut().unwrap().jvm.extend([
      arg("-Dforgewrapper.librariesDir=${library_directory}".into()),
      arg("-Dforgewrapper.minecraft=${primary_jar}".into()),
      arg(format!(
        "-Dforgewrapper.installer=${{library_directory}}/{}",
        installer.path
      )),
    ]);
  }
  Ok(())
}

#[cfg(test)]
mod tests;
