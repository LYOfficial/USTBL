//! Tauri commands for following a modpack: check, plan, apply, recover.

use super::apply::{
  apply, can_roll_back_last, ensure_unlink_safe, materialize_remote_file, pack_wanted,
  prepare_packs, read_remote_files, recover_checked, roll_back_last_checked, wrap_locate,
  Preparation, Progress, Recovery, Stage, UpdateEnv, UpdateGuard, UpdateRequest,
};
use super::diff::{Conflict, ConflictChoice, Diff};
use super::file_diff::{self, FileDiffUnavailable, ModpackFileDiff};
use super::local_update;
use super::notice::{read_update_notice, write_update_notice, UpdateNotice};
use super::optional::{self, OptionalFile};
pub use super::plan::LoaderChange;
pub use super::plan::UpdatePlan;
use super::plan::{
  compare, component_action, component_changes, compute_loader_change, count_local_changes, finish,
  invalidate_scan_cache, next_component_fingerprint, requires_reinstall, resolve, ComponentAction,
  ComponentChange, Prepared,
};
use super::plan_cache::{self, PlanCache};
use super::release;
use super::remote::{ComponentPack, RemoteModpack};
use super::resolution::{describe_conflict_resolutions, selected_hunk_contents};
use super::restore::restore_component_profile;
use super::sources::{download_tracked, latest_version, resolve_remote, LatestVersion, Payload};
use crate::error::USTBLResult;
use crate::file_error::AtPath;
use crate::instance::commands::{remove_instance_blocking, switch_mod_loader};
use crate::instance::helpers::client_json::McClientInfo;
use crate::instance::helpers::identity::{dedup_instance_ids, read_or_assign_id, reassign_id};
use crate::instance::helpers::loader::common::installer_task_group;
use crate::instance::helpers::misc::{
  get_instance_game_config, get_instance_subdir_paths, refresh_and_update_instances,
};
use crate::instance::models::misc::{
  Instance, InstanceError, InstanceOrigin, ModLoader, ModLoaderStatus, ModLoaderType,
  OriginPlatform, PackFormat,
};
use crate::instance::modpack::core::baseline::{
  hash_file, BaselineLoader, ModpackBaseline, BASELINE_FILE_NAME,
};
use crate::instance::modpack::core::layout::campus_install_record;
pub use crate::instance::modpack::core::layout::has_campus_install;
use crate::instance::modpack::core::text;
use crate::launch::helpers::file_validator::{get_invalid_assets, get_invalid_library_files};
use crate::launch::models::LaunchingState;
use crate::launcher_config::commands::retrieve_launcher_config;
use crate::resource::helpers::misc::{download_source_candidates, get_source_priority_list};
use crate::resource::models::{ModLoaderResourceInfo, ResourceType};
use crate::storage::{read_json, write_atomic, Durability, JsonRead};
use crate::tasks::download::DownloadParam;
use crate::tasks::download::DownloadTransferOptions;
use crate::tasks::events::TauriEventSink;
use crate::tasks::monitor::TaskMonitor;
use crate::tasks::streams::desc::PDesc;
use crate::tasks::streams::reporter::Sink;
use crate::tasks::streams::{DownloadCounters, PHandle};
use crate::tasks::upload::upload_handle;
use crate::tasks::PTaskParam;
use crate::utils::fs::{ensure_no_reparse_point, validate_sha1};
use async_trait::async_trait;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_opener::reveal_item_in_dir;

mod base_recovery;
mod campus_record;
mod change_detail;
mod check;
mod env;
mod file_compare;
mod first_install;
mod guards;
mod local_import;
mod plan_apply;
mod targets;

pub use base_recovery::recover_publish_base;
pub use campus_record::*;
pub use change_detail::*;
pub use check::*;
pub use env::*;
pub use file_compare::*;
pub use first_install::*;
pub(crate) use guards::*;
pub use local_import::*;
pub use plan_apply::*;
pub use targets::*;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod campus_install_record_tests {
  use super::*;

  fn instance_with(root: &Path) -> Instance {
    Instance {
      id: "cloud".into(),
      name: "Pack".into(),
      version_path: root.to_path_buf(),
      ..Default::default()
    }
  }

  #[test]
  fn a_corrupt_install_record_blocks_launch_but_offers_a_recovery_card() {
    let dir = crate::storage::test_support::TempDir::new("campus-record-corrupt");
    let path = campus_install_record(&dir.0);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"corrupt marker").unwrap();

    assert!(has_campus_install(&dir.0));
    let entry = unfinished_campus_install(&instance_with(&dir.0)).unwrap();
    assert_eq!(entry.phase, "failed");
    assert!(entry.resumable);
    assert_eq!(entry.label, "Pack");
    assert_eq!(entry.instance_name, "Pack");
  }

  #[test]
  fn a_missing_install_record_does_not_block_or_create_a_card() {
    let dir = crate::storage::test_support::TempDir::new("campus-record-missing");
    assert!(!has_campus_install(&dir.0));
    assert!(unfinished_campus_install(&instance_with(&dir.0)).is_none());
  }
}
