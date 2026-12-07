//! Ignore/delete rules of a modpack manifest.

use super::keys::path_key;
use serde::{Deserialize, Serialize};

/// Whether a publish rule covers one file or a whole directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RuleKind {
  Dir,
  File,
}

impl RuleKind {
  pub fn as_str(&self) -> &'static str {
    match self {
      RuleKind::Dir => "dir",
      RuleKind::File => "file",
    }
  }
}

/// What a publish rule asks the instances to do with the covered files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RuleState {
  Ignore,
  Delete,
}

impl RuleState {
  pub fn as_str(&self) -> &'static str {
    match self {
      RuleState::Ignore => "ignore",
      RuleState::Delete => "delete",
    }
  }
}

/// One ignore/delete rule of a `ustbl.modpack/3` manifest. `path` is relative
/// to the instance directory, always with `/`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteRule {
  pub path: String,
  pub kind: RuleKind,
  pub state: RuleState,
}

pub(crate) fn covering_rule<'a>(rules: &'a [RemoteRule], path: &str) -> Option<&'a RemoteRule> {
  let folded = path_key(path);
  rules
    .iter()
    .filter(|rule| rule.kind == RuleKind::Dir)
    .filter(|rule| folded.starts_with(&format!("{}/", path_key(&rule.path))))
    .max_by_key(|rule| path_key(&rule.path).len())
}
