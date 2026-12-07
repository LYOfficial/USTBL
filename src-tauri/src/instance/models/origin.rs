//! Where an instance came from: the modpack platform, pack format and the
//! origin record a modpack update follows.

use crate::mod_loader::ModLoaderType;
use serde::{Deserialize, Serialize};

/// Where an instance's modpack was obtained from.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OriginPlatform {
  Modrinth,
  CurseForge,
  Campus,
  /// Imported from a local archive. There is no remote to follow: the version
  /// id is the archive's SHA-1 and the instance is never checked for updates.
  Local,
}

/// The format of the archive a local import was installed from. A pack in
/// another format cannot update the instance, so this is kept next to the
/// version.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PackFormat {
  MultiMc,
  Modrinth,
  CurseForge,
}

pub(super) fn default_follow() -> bool {
  true
}

/// Optional identity of an instance installed from a platform modpack.
///
/// The (platform, project, version) triple is written by the entry that
/// installed the instance, never inferred. It deliberately carries no instance
/// id, name or path, so renaming or moving an instance does not affect it.
#[derive(Debug, PartialEq, Eq, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceOrigin {
  pub platform: OriginPlatform,
  pub project_id: String,
  /// Modrinth version id / CurseForge file id / campus immutable version id.
  pub version_id: String,
  /// The two fixed attributes of a modpack line.
  pub game_version: String,
  pub loader_type: ModLoaderType,
  /// The user may pause following without losing the identity.
  #[serde(default = "default_follow")]
  pub follow: bool,
  /// Local imports only: the format of the installed archive. Missing on
  /// instances imported before it was recorded.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub pack_format: Option<PackFormat>,
}

/// Origin claimed by a download entry, verified against the modpack file before
/// it is accepted as an [`InstanceOrigin`].
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModpackOriginInput {
  pub platform: OriginPlatform,
  pub project_id: String,
  pub version_id: String,
  /// SHA-1 of the modpack archive published by the platform.
  pub expected_sha1: String,
  #[serde(default)]
  pub url: Option<String>,
  #[serde(default)]
  pub label: Option<String>,
  #[serde(default)]
  pub loader_type: ModLoaderType,
  /// Local only: the archive to install from, copied into the instance.
  #[serde(default)]
  pub local_path: Option<String>,
}
