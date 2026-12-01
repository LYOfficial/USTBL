use super::commands::{PreviousFile, PreviousRelease};
use crate::instance::modpack_update::remote::{RemoteRule, RuleKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};

const DISABLED_SUFFIX: &str = ".disabled";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskFile {
  pub path: String,
  pub disabled: bool,
  pub conflict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GhostEntry {
  pub path: String,
  pub kind: RuleKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishDefaults {
  pub files: Vec<DiskFile>,
  pub ghosts: Vec<GhostEntry>,
  pub rules: Vec<RemoteRule>,
  pub included: Vec<String>,
  pub once: Vec<String>,
}

impl PublishDefaults {
  /// Whether a file on disk is published in this starting state: ticked
  /// explicitly, or not covered by an ignore/delete rule. This is what the
  /// publish tree shows for the file before the author touches it.
  pub fn publishes(&self, path: &str) -> bool {
    let folded = key(path);
    if self.included.binary_search(&folded).is_ok() {
      return true;
    }
    let own_rule = self
      .rules
      .iter()
      .any(|rule| rule.kind == RuleKind::File && key(&rule.path) == folded);
    !own_rule && covering_rule(&self.rules, path).is_none()
  }
}

fn key(path: &str) -> String {
  path.to_lowercase()
}

pub fn normalize_disk_files(all: &[String]) -> Vec<DiskFile> {
  let mut files: HashMap<String, DiskFile> = HashMap::new();
  let mut order = Vec::new();
  for path in all {
    let folded = key(path);
    let disabled = folded.ends_with(DISABLED_SUFFIX);
    if disabled {
      let base = &path[..path.len() - DISABLED_SUFFIX.len()];
      if base.is_empty() || !key(base).starts_with("mods/") {
        continue;
      }
      let folded = key(base);
      if let Some(existing) = files.get_mut(&folded) {
        existing.conflict = true;
      } else {
        files.insert(
          folded.clone(),
          DiskFile {
            path: base.to_string(),
            disabled: true,
            conflict: false,
          },
        );
        order.push(folded);
      }
      continue;
    }
    if let Some(existing) = files.get_mut(&folded) {
      existing.conflict = true;
      existing.path = path.clone();
      existing.disabled = false;
    } else {
      files.insert(
        folded.clone(),
        DiskFile {
          path: path.clone(),
          disabled: false,
          conflict: false,
        },
      );
      order.push(folded);
    }
  }
  order
    .into_iter()
    .filter_map(|folded| files.remove(&folded))
    .collect()
}

fn dir_keys(keys: &HashSet<String>) -> HashSet<String> {
  let mut dirs = HashSet::new();
  for path in keys {
    let mut cut = path.rfind('/');
    while let Some(index) = cut {
      if index == 0 || !dirs.insert(path[..index].to_string()) {
        break;
      }
      cut = path[..index].rfind('/');
    }
  }
  dirs
}

pub(crate) fn covering_rule<'a>(rules: &'a [RemoteRule], path: &str) -> Option<&'a RemoteRule> {
  let folded = key(path);
  rules
    .iter()
    .filter(|rule| rule.kind == RuleKind::Dir)
    .filter(|rule| folded.starts_with(&format!("{}/", key(&rule.path))))
    .max_by_key(|rule| key(&rule.path).len())
}

fn strip_ghosts(
  ghosts: Vec<GhostEntry>,
  disk_keys: &HashSet<String>,
  disk_dirs: &HashSet<String>,
) -> Vec<GhostEntry> {
  let mut taken = HashSet::new();
  let file_ghosts: HashSet<String> = ghosts
    .iter()
    .filter(|ghost| ghost.kind == RuleKind::File)
    .map(|ghost| key(&ghost.path))
    .collect();
  ghosts
    .into_iter()
    .filter(|ghost| {
      let folded = key(&ghost.path);
      if !taken.insert(folded.clone()) || disk_keys.contains(&folded) {
        return false;
      }
      if ghost.kind == RuleKind::File && disk_dirs.contains(&folded) {
        return false;
      }
      let mut current = folded.as_str();
      while let Some(index) = current.rfind('/') {
        let parent = &current[..index];
        if disk_keys.contains(parent) || file_ghosts.contains(parent) {
          return false;
        }
        current = parent;
      }
      true
    })
    .collect()
}

fn mentioned(entry: &SuggestedEntry, previous: &[PreviousFile], rules: &[RemoteRule]) -> bool {
  let wanted = key(&entry.path);
  let inside = |other: &str| other == wanted || other.starts_with(&format!("{wanted}/"));
  previous.iter().any(|file| inside(&key(&file.path)))
    || rules.iter().any(|rule| {
      let rule_key = key(&rule.path);
      inside(&rule_key)
        || (rule.kind == RuleKind::Dir && wanted.starts_with(&format!("{rule_key}/")))
    })
}

#[derive(Debug, Clone)]
pub struct SuggestedEntry {
  pub path: String,
  pub kind: RuleKind,
}

pub fn create_initial_model(
  all: &[String],
  previous: Option<&PreviousRelease>,
  suggested: &[SuggestedEntry],
) -> PublishDefaults {
  let files = normalize_disk_files(all);
  let disk_keys: HashSet<String> = files.iter().map(|file| key(&file.path)).collect();
  let disk_dirs = dir_keys(&disk_keys);
  let previous_files = previous
    .map(|release| release.files.as_slice())
    .unwrap_or(&[]);
  let mut rules = previous
    .map(|release| release.rules.clone())
    .unwrap_or_default();
  let mut ghosts = Vec::new();
  for file in previous_files {
    if !disk_keys.contains(&key(&file.path)) {
      ghosts.push(GhostEntry {
        path: file.path.clone(),
        kind: RuleKind::File,
      });
    }
  }
  for rule in &rules {
    let present = match rule.kind {
      RuleKind::File => disk_keys.contains(&key(&rule.path)),
      RuleKind::Dir => disk_dirs.contains(&key(&rule.path)),
    };
    if !present {
      ghosts.push(GhostEntry {
        path: rule.path.clone(),
        kind: rule.kind,
      });
    }
  }
  ghosts = strip_ghosts(ghosts, &disk_keys, &disk_dirs);
  for entry in suggested {
    if !mentioned(entry, previous_files, &rules) {
      rules.push(RemoteRule {
        path: entry.path.clone(),
        kind: entry.kind,
        state: crate::instance::modpack_update::remote::RuleState::Ignore,
      });
    }
  }
  let previous_by_key: HashMap<String, &PreviousFile> = previous_files
    .iter()
    .map(|file| (key(&file.path), file))
    .collect();
  let mut included = BTreeSet::new();
  let mut once = BTreeSet::new();
  for file in &files {
    let folded = key(&file.path);
    let Some(previous) = previous_by_key.get(&folded) else {
      continue;
    };
    if previous.once {
      once.insert(folded.clone());
    }
    if !rules
      .iter()
      .any(|rule| rule.kind == RuleKind::File && key(&rule.path) == folded)
      && covering_rule(&rules, &file.path).is_some()
    {
      included.insert(folded);
    }
  }
  PublishDefaults {
    files,
    ghosts,
    rules,
    included: included.into_iter().collect(),
    once: once.into_iter().collect(),
  }
}

#[cfg(test)]
mod tests;
