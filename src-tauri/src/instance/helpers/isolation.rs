//! Whether an instance runs version-isolated, and where that setting comes from.

use crate::instance::models::misc::{Instance, ModLoaderType};
use crate::launcher_config::models::GameConfig;
use serde::Serialize;

#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum IsolationSource {
  Locked,
  Instance,
  Global,
}

impl IsolationSource {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Locked => "locked",
      Self::Instance => "instance",
      Self::Global => "global",
    }
  }
}

/// Whether an instance has pack or loader files that only work in its own directory.
pub fn owns_files(instance: &Instance) -> bool {
  instance.origin.is_some()
    || instance.modpack_version.is_some()
    || instance.mod_loader.loader_type != ModLoaderType::Unknown
    || instance.optifine.is_some()
}

pub fn resolve_isolation(instance: &Instance, global: &GameConfig) -> (bool, IsolationSource) {
  if instance.isolation_locked {
    return (true, IsolationSource::Locked);
  }
  if instance.use_spec_game_config {
    if let Some(spec) = &instance.spec_game_config {
      return (spec.version_isolation, IsolationSource::Instance);
    }
  }
  (global.version_isolation, IsolationSource::Global)
}

pub fn should_lock_on_refresh(instance: &Instance, version_isolated: bool) -> bool {
  !instance.isolation_locked && owns_files(instance) && version_isolated
}
