//! Library selection shared by Mojang manifests, installer patches and components.
use super::client_json::{InstructionRule, OsInfo};
use crate::error::{USTBLError, USTBLResult};

pub(crate) fn host_os() -> &'static str {
  match std::env::consts::OS {
    "macos" => "osx",
    os => os,
  }
}

fn architecture(arch: &str) -> &str {
  match arch {
    "amd64" | "x64" => "x86_64",
    "arm64" => "aarch64",
    "arm32" => "arm",
    other => other,
  }
}

/// Prefer a component's explicit platform classifier over the generic OS one.
pub(crate) fn native_platform_keys() -> impl Iterator<Item = String> {
  let aliases: &[&str] = match std::env::consts::ARCH {
    "x86_64" => &["x64", "x86_64", "amd64"],
    "aarch64" => &["arm64", "aarch64"],
    "arm" => &["arm32", "arm"],
    _ => &[std::env::consts::ARCH],
  };
  aliases.iter().map(|arch| format!("{}-{arch}", host_os()))
}

fn matches_os(
  os: &OsInfo,
  host: &str,
  arch: &str,
  version: impl FnOnce() -> String,
) -> USTBLResult<bool> {
  // MultiMC and Cleanroom also put the architecture in the platform name.
  let (name, suffix) = os
    .name
    .split_once('-')
    .map_or((os.name.as_str(), None), |(n, a)| (n, Some(a)));
  if !matches!(name, "" | "unknown") && name != host && !(name == "macos" && host == "osx") {
    return Ok(false);
  }
  for required in suffix.into_iter().chain(os.arch.as_deref()) {
    if required != "unknown" && architecture(required) != arch {
      return Ok(false);
    }
  }
  match &os.version {
    Some(pattern) => Ok(regex::Regex::new(pattern)?.is_match(&version())),
    None => Ok(true),
  }
}

pub(crate) fn allowed(rules: &[InstructionRule]) -> USTBLResult<bool> {
  // No rules means unrestricted. Otherwise only the last matching action counts.
  let mut allowed = rules.is_empty();
  for rule in rules {
    let allow = match rule.action.as_str() {
      "allow" => true,
      "disallow" => false,
      _ => return Err(USTBLError("unknown library rule action".into())),
    };
    if rule.features.is_some() {
      return Err(USTBLError(
        "feature rules on libraries are unsupported".into(),
      ));
    }
    if let Some(os) = &rule.os {
      if !matches_os(os, host_os(), std::env::consts::ARCH, || {
        tauri_plugin_os::version().to_string()
      })? {
        continue;
      }
    }
    allowed = allow;
  }
  Ok(allowed)
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn only_matching_rules_override_previous_actions() {
    let rules = |value| serde_json::from_value::<Vec<InstructionRule>>(value).unwrap();
    let elsewhere = json!({"name":"other"});
    let here = json!({"name":host_os()});
    assert!(allowed(&[]).unwrap());
    assert!(!allowed(&rules(json!([{"action":"disallow","os":elsewhere}]))).unwrap());
    assert!(allowed(&rules(json!([
      {"action":"allow","os":elsewhere}, {"action":"allow","os":here}
    ])))
    .unwrap());
    assert!(!allowed(&rules(json!([
      {"action":"allow","os":here}, {"action":"disallow","os":here}, {"action":"allow","os":elsewhere}
    ]))).unwrap());
  }

  #[test]
  fn platform_suffix_architecture_and_version_all_have_to_match() {
    let check = |value, host, arch, version: &str| {
      matches_os(&serde_json::from_value(value).unwrap(), host, arch, || {
        version.to_owned()
      })
      .unwrap()
    };
    let leopard = json!({"name":"osx", "version":r"^10\.5\.\d$"});
    assert!(check(leopard.clone(), "osx", "x86_64", "10.5.8"));
    assert!(!check(leopard, "osx", "x86_64", "14.5.0"));
    assert!(check(json!({"name":"osx-arm64"}), "osx", "aarch64", ""));
    assert!(!check(json!({"name":"osx-arm64"}), "osx", "x86_64", ""));
    for arch in ["x64", "amd64", "x86_64"] {
      assert!(check(json!({"arch":arch}), "windows", "x86_64", ""));
      assert!(!check(json!({"arch":arch}), "windows", "x86", ""));
    }
    assert!(check(json!({"arch":"arm32"}), "linux", "arm", ""));
    assert!(check(json!({"arch":"arm64"}), "linux", "aarch64", ""));
  }
}
