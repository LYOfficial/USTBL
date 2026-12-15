//! The mod loader kinds, shared by instances and the resource lookups.

use serde::{Deserialize, Serialize};
use std::str::FromStr;
use strum_macros::Display;

#[derive(Debug, PartialEq, Eq, Clone, Copy, Deserialize, Serialize, Default, Display)]
pub enum ModLoaderType {
  #[default]
  Unknown,
  Fabric,
  Forge,
  Cleanroom,
  LegacyForge,
  NeoForge,
  LiteLoader,
  Quilt,
}

impl FromStr for ModLoaderType {
  type Err = String;

  fn from_str(input: &str) -> Result<Self, Self::Err> {
    match input.to_lowercase().as_str() {
      "unknown" => Ok(ModLoaderType::Unknown),
      "fabric" => Ok(ModLoaderType::Fabric),
      "forge" => Ok(ModLoaderType::Forge),
      "cleanroom" => Ok(ModLoaderType::Cleanroom),
      "legacyforge" => Ok(ModLoaderType::LegacyForge),
      "neoforge" => Ok(ModLoaderType::NeoForge),
      "liteloader" => Ok(ModLoaderType::LiteLoader),
      "quilt" => Ok(ModLoaderType::Quilt),
      _ => Err(format!("Unsupported ModLoaderType: {}", input)),
    }
  }
}

impl ModLoaderType {
  pub fn to_icon_path(self) -> &'static str {
    match self {
      ModLoaderType::Unknown => "/images/icons/JEIcon_Release.png",
      ModLoaderType::Fabric => "/images/icons/Fabric.png",
      ModLoaderType::Forge | ModLoaderType::LegacyForge => "/images/icons/Anvil.png",
      ModLoaderType::Cleanroom => "/images/icons/Cleanroom.png",
      ModLoaderType::NeoForge => "/images/icons/NeoForge.png",
      ModLoaderType::LiteLoader => "/images/icons/LiteLoader.png",
      ModLoaderType::Quilt => "/images/icons/Quilt.png",
    }
  }
}
