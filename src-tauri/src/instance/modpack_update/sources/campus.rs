//! The campus platform's version manifest and the remote modpack built from it.

use super::*;

#[derive(Debug, Clone, Deserialize)]
pub struct CampusVersion {
  pub id: i64,
  pub version_number: String,
  pub game_version: String,
  pub loader_type: String,
  pub loader_version: String,
  pub manifest: CampusManifest,
}

/// A line of the project listing: its newest version, without the manifest.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CampusLine {
  pub id: i64,
  pub version_number: String,
  pub game_version: String,
  pub loader_type: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CampusProject {
  #[serde(default)]
  pub id: i64,
  #[serde(default)]
  pub slug: String,
  pub lines: Vec<CampusLine>,
}

/// The only manifest format the client reads.
pub const MANIFEST_FORMAT: &str = "ustbl.modpack/3";

#[derive(Debug, Clone, Deserialize)]
pub struct CampusManifest {
  pub format: String,
  pub files: Vec<CampusFile>,
  /// Publish rules: the grey (ignore) and red (delete) entries of the tree.
  #[serde(default)]
  pub rules: Vec<CampusRule>,
  /// Everything a component-profile pack needs to be rebuilt.
  #[serde(default)]
  pub components: Option<CampusComponents>,
}

/// One publish rule. `kind` is `dir` or `file`, `state` `ignore` or `delete`.
#[derive(Debug, Clone, Deserialize)]
pub struct CampusRule {
  pub path: String,
  pub kind: String,
  pub state: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CampusComponents {
  /// `mmc-pack.json` as published, component flags included.
  #[serde(rename = "mmcPack")]
  pub mmc_pack: serde_json::Value,
  #[serde(rename = "instanceCfg", default)]
  pub instance_cfg: BTreeMap<String, String>,
  #[serde(default)]
  pub patches: Vec<CampusComponentPatch>,
  #[serde(default)]
  pub libraries: Vec<CampusComponentLibrary>,
}

/// A patch file the pack ships itself, stored in the packs (`blob` is its sha1).
#[derive(Debug, Clone, Deserialize)]
pub struct CampusComponentPatch {
  pub uid: String,
  pub blob: String,
  pub size: u64,
}

/// A library the pack ships itself (`libraries/<name>`), stored in the packs.
#[derive(Debug, Clone, Deserialize)]
pub struct CampusComponentLibrary {
  pub path: String,
  pub blob: String,
  pub size: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CampusFile {
  pub path: String,
  pub size: u64,
  pub sha1: String,
  #[serde(default)]
  pub env: CampusEnv,
  pub source: CampusSource,
  #[serde(default)]
  pub disabled: bool,
  #[serde(default)]
  pub once: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CampusEnv {
  #[serde(default = "required")]
  pub client: String,
}

impl Default for CampusEnv {
  fn default() -> Self {
    Self { client: required() }
  }
}

pub(super) fn required() -> String {
  "required".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct CampusSource {
  pub kind: String,
  pub url: Option<String>,
}

pub(in crate::instance::modpack_update) fn plain_download(
  url: &str,
) -> USTBLResult<Box<DownloadParam>> {
  Ok(Box::new(DownloadParam {
    src: Url::parse(url).map_err(|_| InstanceError::ModpackUpdateRemoteInvalid)?,
    dest: PathBuf::new(),
    filename: None,
    sha1: None,
    custom_headers: None,
    transfer_options: DownloadTransferOptions::resumable(Vec::new(), 5),
  }))
}

pub(super) fn is_sha1(value: &str) -> bool {
  value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A patch or library of a component profile. Like every other file it is an
/// object in the platform's packs.
pub(super) fn pack_file(
  name: String,
  blob: &str,
  size: u64,
  packs: &Arc<PackSession>,
) -> USTBLResult<RemoteFile> {
  if !is_sha1(blob) {
    return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
  }
  Ok(RemoteFile {
    path: name,
    source: FileSource::Pack(packs.clone()),
    key: FileKey {
      sha1: blob.to_lowercase(),
      size,
    },
    disabled: false,
    once: false,
  })
}

pub(super) fn component_pack(
  components: &CampusComponents,
  packs: &Arc<PackSession>,
) -> USTBLResult<ComponentPack> {
  let mut files = Vec::new();
  for patch in &components.patches {
    files.push(pack_file(
      format!("patches/{}.json", patch.uid),
      &patch.blob,
      patch.size,
      packs,
    )?);
  }
  for library in &components.libraries {
    files.push(pack_file(
      library.path.clone(),
      &library.blob,
      library.size,
      packs,
    )?);
  }
  Ok(ComponentPack {
    mmc_pack: components.mmc_pack.clone(),
    instance_cfg: components.instance_cfg.clone(),
    files,
  })
}

/// Turn a campus version into the platform independent description. Files the
/// client does not use are left out; files in packs are read through `packs`.
/// Only `ustbl.modpack/3` manifests are read at all: anything older has no
/// rules and no file attributes the client could trust.
pub fn campus_remote(
  version: &CampusVersion,
  packs: &Arc<PackSession>,
) -> USTBLResult<RemoteModpack> {
  if version.manifest.format != MANIFEST_FORMAT {
    return Err(InstanceError::ModpackUpdateRemoteInvalid.into());
  }
  let loader_type =
    loader_from_slug(&version.loader_type).ok_or(InstanceError::ModpackUpdateRemoteInvalid)?;
  let mut files = Vec::new();
  for file in &version.manifest.files {
    if file.env.client == "unsupported" {
      continue;
    }
    let source = match (file.source.kind.as_str(), &file.source.url) {
      ("remote", Some(url)) => FileSource::Download(plain_download(url)?),
      ("pack", _) if is_sha1(&file.sha1) => FileSource::Pack(packs.clone()),
      _ => return Err(InstanceError::ModpackUpdateRemoteInvalid.into()),
    };
    files.push(RemoteFile {
      path: normalize_relative_path(&file.path),
      key: FileKey {
        sha1: file.sha1.to_lowercase(),
        size: file.size,
      },
      source,
      disabled: file.disabled,
      once: file.once,
    });
  }
  let mut rules = Vec::new();
  for rule in &version.manifest.rules {
    let kind = match rule.kind.as_str() {
      "dir" => super::super::remote::RuleKind::Dir,
      "file" => super::super::remote::RuleKind::File,
      _ => return Err(InstanceError::ModpackUpdateRemoteInvalid.into()),
    };
    let state = match rule.state.as_str() {
      "ignore" => super::super::remote::RuleState::Ignore,
      "delete" => super::super::remote::RuleState::Delete,
      _ => return Err(InstanceError::ModpackUpdateRemoteInvalid.into()),
    };
    rules.push(super::super::remote::RemoteRule {
      path: normalize_relative_path(&rule.path),
      kind,
      state,
    });
  }
  Ok(RemoteModpack {
    version_id: version.id.to_string(),
    label: version.version_number.clone(),
    game_version: version.game_version.clone(),
    loader: BaselineLoader {
      loader_type,
      version: canonical_loader_version(loader_type, &version.loader_version),
    },
    components: version
      .manifest
      .components
      .as_ref()
      .map(|components| components_of_mmc_pack(&components.mmc_pack)),
    component_pack: version
      .manifest
      .components
      .as_ref()
      .map(|components| component_pack(components, packs))
      .transpose()?,
    recommended_memory_mb: None,
    files,
    rules,
    rules_manifest: true,
    disabled_authoritative: true,
    optional: Vec::new(),
    path_index: Arc::new(std::sync::OnceLock::new()),
  })
}
