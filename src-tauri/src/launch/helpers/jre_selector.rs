use crate::error::{USTBLError, USTBLResult};
use crate::instance::helpers::client_json::McClientInfo;
use crate::instance::helpers::game_version::compare_game_versions;
use crate::instance::models::misc::{Instance, ModLoaderType};
use crate::launch::helpers::cleanroom::Runtime;
use crate::launch::models::LaunchError;
use crate::launcher_config::models::{GameJava, JavaInfo};
use std::cmp::Ordering;
use std::path::Path;
use tauri::AppHandle;

/// Game-only hints must never select the JVM for Forge processors or OptiFine.
pub async fn select_game_java(
  app: &AppHandle,
  config: &GameJava,
  java_list: &[JavaInfo],
  instance: &Instance,
  root: &Path,
  client: &McClientInfo,
  runtime: Runtime,
) -> USTBLResult<JavaInfo> {
  if runtime == Runtime::Bootstrap {
    return select_bootstrap_java(config, java_list);
  }
  if let Some(profile) = &client.component_profile {
    profile.validate_platform()?;
    if !profile.compatible_java_majors.is_empty() {
      return select_component_java(
        config,
        java_list,
        &profile.compatible_java_majors,
        client.main_class.as_deref(),
      );
    }
  }
  let required = client.java_version.as_ref().map_or(0, |v| v.major_version);
  if runtime == Runtime::Direct {
    let selected = java_list
      .iter()
      .filter(|j| config.auto || j.exec_path == config.exec_path)
      .filter(|j| j.major_version >= required)
      .min_by_key(|j| j.major_version);
    return selected
      .cloned()
      .ok_or_else(|| USTBLError(format!("{}:{required}+", LaunchError::JavaRuntimeMismatch)));
  }
  // A 1.21-era mod can ship Java 25 classes even when vanilla asks for 21.
  // Optional code may never load, so this is an auto-selection hint only.
  if config.auto
    && required == 21
    && java_list.iter().any(|java| java.major_version < 25)
    && client.component_profile.is_none()
    && matches!(
      instance.mod_loader.loader_type,
      ModLoaderType::NeoForge | ModLoaderType::Forge | ModLoaderType::Fabric | ModLoaderType::Quilt
    )
    && super::mod_java::uses_java_25(root).await
  {
    return java_list
      .iter()
      .filter(|java| java.major_version >= 25)
      .min_by_key(|java| java.major_version)
      .cloned()
      .ok_or_else(|| LaunchError::Java25Required.into());
  }
  select_java_runtime(app, config, java_list, instance, required).await
}

fn select_bootstrap_java(config: &GameJava, javas: &[JavaInfo]) -> USTBLResult<JavaInfo> {
  javas
    .iter()
    .filter(|j| j.major_version == 8 && (config.auto || j.exec_path == config.exec_path))
    .filter_map(|j| {
      let version = j.name.split_whitespace().last()?;
      let update = version
        .strip_prefix("1.8.0_")
        .or_else(|| version.strip_prefix("8u"))?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse::<u32>()
        .ok()?;
      (update >= 331).then_some((update, j))
    })
    .max_by_key(|(update, _)| *update)
    .map(|(_, j)| j.clone())
    .ok_or_else(|| LaunchError::CleanroomBootstrapJava.into())
}

fn incompatible(accepted: &[i32]) -> USTBLError {
  let versions = accepted
    .iter()
    .map(i32::to_string)
    .collect::<Vec<_>>()
    .join(" / ");
  USTBLError(format!("{}:{versions}", LaunchError::JavaRuntimeMismatch))
}

/// Component profiles declare a set, not a minimum. Java 18 is not implicitly
/// compatible with a profile accepting [17, 21], and explicit user choices must
/// be checked too. Keep this pure so selection is deterministic and testable.
fn select_component_java(
  game_java: &GameJava,
  java_list: &[JavaInfo],
  accepted: &[i32],
  main: Option<&str>,
) -> USTBLResult<JavaInfo> {
  if !game_java.auto {
    let selected = java_list
      .iter()
      .find(|j| j.exec_path == game_java.exec_path)
      .ok_or(LaunchError::SelectedJavaUnavailable)?;
    if accepted.contains(&selected.major_version) {
      return Ok(selected.clone());
    }
    return Err(incompatible(accepted));
  }
  // Prefer 25 for RetroFuturaBootstrap only when the component offers it.
  // Keep the declared order for fallback, even for a renamed instance.
  let prefer_25 = main.is_some_and(|m| m.starts_with("com.gtnewhorizons.retrofuturabootstrap."));
  java_list
    .iter()
    .filter(|j| accepted.contains(&j.major_version))
    .min_by_key(|j| {
      (
        prefer_25 && j.major_version != 25,
        accepted.iter().position(|v| *v == j.major_version),
        std::cmp::Reverse(&j.name),
        &j.exec_path,
      )
    })
    .cloned()
    .ok_or_else(|| incompatible(accepted))
}

pub async fn select_java_runtime(
  app: &AppHandle,
  game_java: &GameJava,
  java_list: &[JavaInfo],
  instance: &Instance,
  client_json_req: i32,
  // TODO: pass client and mod loader info to calculate version with more rules, instead of passing require version
  // ref: https://github.com/Hex-Dragon/PCL2/blob/16e09c792ce8c13435fc6827e6da54170aaa3bc0/Plain%20Craft%20Launcher%202/Modules/Minecraft/ModLaunch.vb#L1130
) -> USTBLResult<JavaInfo> {
  if !game_java.auto {
    return java_list
      .iter()
      .find(|j| j.exec_path == game_java.exec_path)
      .cloned()
      .ok_or_else(|| LaunchError::SelectedJavaUnavailable.into());
  }

  let min_version_req = get_minimum_java_version_by_game(app, instance)
    .await
    .max(client_json_req);

  let mut suitable_candidates = Vec::new();
  for java in java_list {
    match java.major_version.cmp(&min_version_req) {
      Ordering::Equal => return Ok(java.clone()),
      Ordering::Greater => suitable_candidates.push(java.clone()),
      _ => {}
    }
  }

  if suitable_candidates.is_empty() {
    Err(LaunchError::NoSuitableJava.into())
  } else {
    suitable_candidates.sort_by_key(|j| j.major_version);
    Ok(suitable_candidates[0].clone())
  }
}

/// Get minimum java version requirement by game client version
/// ref: https://zh.minecraft.wiki/w/Java%E7%89%88?variant=zh-cn#%E8%BD%AF%E4%BB%B6%E9%9C%80%E6%B1%82
async fn get_minimum_java_version_by_game(app: &AppHandle, instance: &Instance) -> i32 {
  // only allow fallback remote fetch here in the launch process, as Java selection and command generation are used sequentially.
  // ref: https://github.com/USTB-SkyCode/USTBL/pull/799
  // 26.1(26.1-snapshot-1)+
  if compare_game_versions(app, &instance.version, "26.1-snapshot-1", true).await >= Ordering::Equal
  {
    return 25;
  }
  // 1.20.5(24w14a)+
  if compare_game_versions(app, &instance.version, "24w14a", false).await >= Ordering::Equal {
    return 21;
  }
  // 1.18(1.18-pre2)+
  if compare_game_versions(app, &instance.version, "1.18-pre2", false).await >= Ordering::Equal {
    return 17;
  }
  // 1.17(21w19a)+
  if compare_game_versions(app, &instance.version, "21w19a", false).await >= Ordering::Equal {
    return 16;
  }
  // 1.12(17w13a)+
  if compare_game_versions(app, &instance.version, "17w13a", false).await >= Ordering::Equal {
    return 8;
  }
  0
}

#[cfg(test)]
mod tests {
  use super::*;

  fn runtime(major: i32) -> JavaInfo {
    JavaInfo {
      major_version: major,
      exec_path: format!("java{major}"),
      ..Default::default()
    }
  }
  #[test]
  fn component_java_is_an_explicit_set_not_a_minimum() {
    let config = GameJava {
      auto: true,
      ..Default::default()
    };
    let list = [runtime(8), runtime(18), runtime(21), runtime(26)];
    assert_eq!(
      select_component_java(&config, &list, &[17, 21, 25], None)
        .unwrap()
        .major_version,
      21
    );
    assert!(select_component_java(&config, &list[..2], &[17, 21], None).is_err());
    assert_eq!(
      select_component_java(&config, &[runtime(21), runtime(17)], &[17, 21], None)
        .unwrap()
        .major_version,
      17
    );
  }
  #[test]
  fn explicit_incompatible_java_is_reported_before_spawning() {
    let config = GameJava {
      auto: false,
      exec_path: "java8".into(),
    };
    assert!(
      select_component_java(&config, &[runtime(8), runtime(21)], &[17, 21], None)
        .unwrap_err()
        .0
        .contains("JAVA_RUNTIME_MISMATCH:17 / 21")
    );
  }

  #[test]
  fn component_preferences_do_not_override_explicit_choices_or_the_declared_set() {
    let runtime_list = [runtime(21), runtime(26), runtime(25)];
    let automatic = GameJava::default();
    let manual = GameJava {
      auto: false,
      exec_path: "java21".into(),
    };
    let main = Some("com.gtnewhorizons.retrofuturabootstrap.MainStartOnFirstThread");
    let all = &[17, 21, 25, 26];
    assert_eq!(
      select_component_java(&automatic, &runtime_list, all, main)
        .unwrap()
        .major_version,
      25
    );
    assert_eq!(
      select_component_java(&manual, &runtime_list, all, main)
        .unwrap()
        .major_version,
      21
    );
    assert_eq!(
      select_component_java(&automatic, &runtime_list, &[17, 21], main)
        .unwrap()
        .major_version,
      21
    );
    assert_eq!(
      select_component_java(&automatic, &runtime_list[..2], all, main)
        .unwrap()
        .major_version,
      21
    );
    assert_eq!(
      select_component_java(&automatic, &runtime_list, &[25, 26], None)
        .unwrap()
        .major_version,
      25
    );
    assert_eq!(
      select_component_java(&automatic, &runtime_list[..2], &[25, 26], None)
        .unwrap()
        .major_version,
      26
    );
    assert!(select_component_java(&manual, &runtime_list, &[25, 26], None).is_err());
  }

  #[test]
  fn relauncher_uses_only_a_recent_java_eight() {
    let java = |update| JavaInfo {
      name: format!("JRE 1.8.0_{update}-b01"),
      exec_path: format!("8u{update}"),
      ..runtime(8)
    };
    let list = [runtime(25), java(312), java(331), java(504)];
    assert!(select_bootstrap_java(&GameJava::default(), &list[..2]).is_err());
    assert_eq!(
      select_bootstrap_java(&GameJava::default(), &list)
        .unwrap()
        .exec_path,
      "8u504"
    );
    let manual = GameJava {
      auto: false,
      exec_path: "8u331".into(),
    };
    assert_eq!(
      select_bootstrap_java(&manual, &list).unwrap().exec_path,
      "8u331"
    );
    assert_eq!(LaunchError::Java25Required.to_string(), "JAVA25_REQUIRED");
  }
}
