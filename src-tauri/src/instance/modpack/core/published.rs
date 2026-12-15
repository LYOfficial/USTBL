//! The line's current release as the platform lists it.

use super::rules::RemoteRule;
use serde::{Deserialize, Serialize};

/// A file of the line's current release, as the publish tree needs it.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviousFile {
  pub path: String,
  #[serde(default)]
  pub sha1: String,
  #[serde(default)]
  pub size: u64,
  #[serde(default)]
  pub disabled: bool,
  #[serde(default)]
  pub once: bool,
}

/// What the line's current release lists: the starting point of the publish
/// tree. Rules come back exactly as published.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviousRelease {
  #[serde(default)]
  pub files: Vec<PreviousFile>,
  #[serde(default)]
  pub rules: Vec<RemoteRule>,
  #[serde(default)]
  pub rules_manifest: bool,
  #[serde(default)]
  pub version_id: Option<String>,
  #[serde(default)]
  pub project_id: Option<String>,
}
