use super::*;
use crate::instance::models::misc::InstanceError;
use crate::instance::modpack::sync::resolution::remote_if_equivalent;

#[derive(Clone, Default)]
struct StageSink(Arc<Mutex<Vec<String>>>);

fn platform_origin(loader_type: ModLoaderType) -> InstanceOrigin {
  InstanceOrigin {
    platform: OriginPlatform::Modrinth,
    project_id: "project".into(),
    version_id: String::new(),
    game_version: "1.21.1".into(),
    loader_type,
    follow: true,
    pack_format: None,
  }
}

#[test]
fn install_record_supports_old_json_and_serializes_a_target() {
  let old: CampusInstallRecord = serde_json::from_value(serde_json::json!({
    "instanceId": "games:pack",
    "instanceName": "pack",
    "label": "Pack",
    "phase": "waitingClient",
    "error": null
  }))
  .unwrap();
  assert!(old.target.is_none());

  let target = InstallTarget {
    version_id: "v1".into(),
    label: "1.0".into(),
    url: "https://example.test/pack.mrpack".into(),
    sha1: "abc".into(),
  };
  let record = CampusInstallRecord {
    target: Some(target.clone()),
    ..old
  };
  assert_eq!(
    serde_json::to_value(record).unwrap()["target"]["versionId"],
    "v1"
  );
}

#[test]
fn install_support_predicate_covers_campus_and_fixed_platform_targets() {
  let campus = InstanceOrigin {
    platform: OriginPlatform::Campus,
    ..platform_origin(ModLoaderType::Forge)
  };
  let target = CampusInstallRecord {
    target: Some(InstallTarget {
      version_id: "v1".into(),
      label: "Pack".into(),
      url: "https://example.test/pack".into(),
      sha1: "abc".into(),
    }),
    ..serde_json::from_value(serde_json::json!({
      "instanceId": "i",
      "instanceName": "i",
      "label": "i",
      "phase": "waitingClient",
      "error": null
    }))
    .unwrap()
  };
  let no_target = CampusInstallRecord {
    target: None,
    ..target.clone()
  };
  assert!(is_campus_install(&campus, None));
  assert!(is_campus_install(
    &platform_origin(ModLoaderType::Fabric),
    Some(&target)
  ));
  assert!(!is_campus_install(
    &platform_origin(ModLoaderType::Fabric),
    None
  ));
  assert!(!is_campus_install(
    &platform_origin(ModLoaderType::Fabric),
    Some(&no_target)
  ));
  let local = InstanceOrigin {
    platform: OriginPlatform::Local,
    ..platform_origin(ModLoaderType::Unknown)
  };
  assert!(is_campus_install(&local, Some(&target)));
  assert!(!is_campus_install(&local, None));
  assert!(!is_campus_install(&local, Some(&no_target)));
}

#[test]
fn a_local_import_is_the_engines_only_while_it_installs() {
  let local = |version_id: &str| InstanceOrigin {
    platform: OriginPlatform::Local,
    version_id: version_id.into(),
    ..platform_origin(ModLoaderType::Unknown)
  };
  // Waiting for its install, or failed and kept for a retry.
  assert!(!is_settled_local(&local(""), false));
  assert!(!is_settled_local(&local(""), true));
  // Committed but the install record is still being cleaned up.
  assert!(!is_settled_local(&local("abc"), true));
  // Done: nothing to check, update or roll back.
  assert!(is_settled_local(&local("abc"), false));
  // Other platforms are never settled this way.
  let campus = InstanceOrigin {
    platform: OriginPlatform::Campus,
    version_id: "1".into(),
    ..local("")
  };
  assert!(!is_settled_local(&campus, false));
}

fn picked_root() -> PathBuf {
  let root = std::env::temp_dir().join(format!("ustbl-picked-{}", uuid::Uuid::new_v4()));
  fs::create_dir_all(&root).unwrap();
  root
}

fn stage_picked(root: &Path, sha1: &str) {
  local_update::save_target(
    root,
    &local_update::LocalTarget {
      sha1: sha1.into(),
      label: "2.9.0".into(),
    },
  )
  .unwrap();
  let source = root.join("source.zip");
  fs::write(&source, b"zip").unwrap();
  local_update::stage_archive(&source, root, sha1).unwrap();
}

#[test]
fn a_settled_local_import_is_the_engines_only_with_a_picked_archive() {
  let root = picked_root();
  let local = InstanceOrigin {
    platform: OriginPlatform::Local,
    version_id: "old".into(),
    ..platform_origin(ModLoaderType::Unknown)
  };
  // Without a pick it stays out of every command, update or not.
  assert!(!engine_handles(&local, &root, false, false));
  assert!(!engine_handles(&local, &root, false, true));

  stage_picked(&root, "new");
  // The pick opens it to the update commands only.
  assert!(!engine_handles(&local, &root, false, false));
  assert!(engine_handles(&local, &root, false, true));

  // Other origins do not depend on the pick; an installing import neither.
  let modrinth = platform_origin(ModLoaderType::Unknown);
  assert!(engine_handles(&modrinth, &root, false, false));
  let installing = InstanceOrigin {
    version_id: String::new(),
    ..local.clone()
  };
  assert!(engine_handles(&installing, &root, true, false));

  // Applied or discarded: the instance is out of the engine again.
  local_update::clear_target(&root);
  assert!(!engine_handles(&local, &root, false, true));
  let _ = fs::remove_dir_all(root);
}

#[test]
fn the_check_of_a_settled_local_import_carries_only_the_scan_count() {
  let unscanned = settled_local_check(None);
  assert_eq!(unscanned.status, CheckStatus::NotFollowing);
  assert_eq!(unscanned.local_changes, None);
  assert!(!unscanned.follow);

  // A count of 0 still means the comparison ran.
  let scanned = settled_local_check(Some(0));
  assert_eq!(scanned.status, CheckStatus::NotFollowing);
  assert_eq!(scanned.local_changes, Some(0));
}

#[test]
fn the_check_of_a_picked_archive_offers_it_as_the_update() {
  let root = picked_root();
  stage_picked(&root, "new");
  let origin = InstanceOrigin {
    platform: OriginPlatform::Local,
    version_id: "old".into(),
    follow: false,
    ..platform_origin(ModLoaderType::Unknown)
  };
  let target = Target {
    instance: Instance {
      modpack_version: Some("2.8.4".into()),
      ..Default::default()
    },
    origin,
    root: root.clone(),
  };
  let check = picked_archive_check(&target);
  assert_eq!(check.status, CheckStatus::Available);
  assert!(!check.follow);
  assert!(!check.can_roll_back);
  assert_eq!(check.current_label.as_deref(), Some("2.8.4"));
  assert_eq!(check.latest_version_id.as_deref(), Some("new"));
  assert_eq!(check.latest_label.as_deref(), Some("2.9.0"));
  let _ = fs::remove_dir_all(root);
}

#[test]
fn a_queued_launch_blocks_updates_only_while_its_game_runs_or_starts() {
  let launch = |id: u64, pid: u32| LaunchingState {
    id,
    pid,
    ..LaunchingState::default()
  };
  let now_ms: u64 = 1_765_000_000_000;
  // Started: the process decides, however old the entry is.
  assert!(launch_is_live(&launch(1, 42), false, now_ms, |pid| pid == 42));
  assert!(!launch_is_live(&launch(now_ms, 42), true, now_ms, |_| {
    false
  }));
  // Still in its steps: only the newest entry, and not forever.
  assert!(launch_is_live(
    &launch(now_ms - 60_000, 0),
    true,
    now_ms,
    |_| true
  ));
  assert!(!launch_is_live(
    &launch(now_ms - 60_000, 0),
    false,
    now_ms,
    |_| true
  ));
  assert!(!launch_is_live(
    &launch(now_ms - LAUNCH_STEPS_WINDOW_MS, 0),
    true,
    now_ms,
    |_| true
  ));
}

#[test]
fn real_millisecond_launching_id_expires_after_steps_window() {
  let id = crate::launch::helpers::session::next_launching_id();
  let stale_launch = LaunchingState {
    id,
    pid: 0,
    ..LaunchingState::default()
  };
  assert!(launch_is_live(&stale_launch, true, id, |_| false));
  assert!(launch_is_live(
    &stale_launch,
    true,
    id + LAUNCH_STEPS_WINDOW_MS - 1,
    |_| false
  ));
  assert!(!launch_is_live(
    &stale_launch,
    true,
    id + LAUNCH_STEPS_WINDOW_MS,
    |_| false
  ));
}

#[test]
fn this_process_is_alive() {
  assert!(process_alive(std::process::id()));
}

#[test]
fn fixed_target_builds_an_archive_latest_without_a_platform_check() {
  let latest = latest_from_install_target(
    InstallTarget {
      version_id: "file-42".into(),
      label: "Release 42".into(),
      url: "https://example.test/pack.mrpack".into(),
      sha1: "abc".into(),
    },
    &platform_origin(ModLoaderType::Fabric),
  )
  .unwrap();
  assert_eq!(latest.version_id, "file-42");
  assert_eq!(latest.label, "Release 42");
  assert_eq!(
    latest.archive_ref(),
    Some(("abc", "https://example.test/pack.mrpack"))
  );
}

#[test]
fn hashless_first_install_ignores_the_listing_url_and_keeps_the_picked_file() {
  let origin = InstanceOrigin {
    platform: OriginPlatform::CurseForge,
    project_id: "925200".into(),
    ..platform_origin(ModLoaderType::NeoForge)
  };
  let latest = latest_from_install_target(
    InstallTarget {
      version_id: "10130060".into(),
      label: "8.7".into(),
      url: "https://example.test/wrong.zip".into(),
      sha1: String::new(),
    },
    &origin,
  )
  .unwrap();
  assert!(matches!(
    latest.payload,
    Some(Payload::CurseForgeFile {
      project: 925200,
      file: 10130060
    })
  ));
}

#[test]
fn registration_rewrite_preserves_the_fixed_target() {
  let old = CampusInstallRecord {
    instance_id: "i".into(),
    instance_name: "old".into(),
    label: "old".into(),
    phase: "failed".into(),
    error: Some("error".into()),
    group: None,
    progress: None,
    client_group: Some("client".into()),
    target: Some(InstallTarget {
      version_id: "v1".into(),
      label: "Pack 1".into(),
      url: "https://example.test/pack".into(),
      sha1: "abc".into(),
    }),
  };
  let rewritten = rewrite_install_record("i".into(), "new".into(), "New".into(), Some(old));
  assert_eq!(rewritten.target.as_ref().unwrap().version_id, "v1");
  assert_eq!(rewritten.client_group.as_deref(), Some("client"));
}

#[test]
fn fresh_identity_accepts_loader_changes_and_rejects_game_version_changes() {
  let origin = platform_origin(ModLoaderType::Unknown);
  assert_eq!(
    fresh_identity_loader(&origin, "1.21.1", ModLoaderType::Fabric).unwrap(),
    Some(ModLoaderType::Fabric)
  );
  assert_eq!(
    fresh_identity_loader(
      &platform_origin(ModLoaderType::Fabric),
      "1.21.1",
      ModLoaderType::Fabric
    )
    .unwrap(),
    None
  );
  assert_eq!(
    fresh_identity_loader(&origin, "1.20.1", ModLoaderType::Fabric)
      .unwrap_err()
      .0,
    "MODPACK_UPDATE_LINE_MISMATCH"
  );
}

#[test]
fn vanilla_placeholder_plan_reports_loader_change() {
  let baseline = BaselineLoader {
    loader_type: ModLoaderType::Unknown,
    version: String::new(),
  };
  let remote = BaselineLoader {
    loader_type: ModLoaderType::Fabric,
    version: "0.16.9".into(),
  };
  let change = compute_loader_change(&baseline, &remote).unwrap();
  assert_eq!(change.from, baseline);
  assert_eq!(change.to, remote);
}

impl Sink for StageSink {
  fn report_progress(
    &self,
    _: u32,
    _: Option<&str>,
    _: i64,
    _: i64,
    _: u32,
    _: Option<f64>,
    _: f64,
  ) {
  }
  fn report_completion(&self, _: u32, _: Option<&str>) {
    self.0.lock().unwrap().push("completed".into());
  }
  fn report_stopped(&self, _: u32, _: Option<&str>) {}
  fn report_cancelled(&self, _: u32, _: Option<&str>) {}
  fn report_started(&self, _: u32, _: Option<&str>, _: i64) {}
  fn report_failed(&self, _: u32, _: Option<&str>, reason: String) {
    self.0.lock().unwrap().push(reason);
  }
}

#[tokio::test]
async fn update_groups_register_four_stages_and_finish_success_or_readable_failure() {
  use crate::tasks::streams::desc::PStatus;
  use crate::tasks::streams::reporter::Reporter;
  use crate::tasks::upload::UploadParam;
  let root = std::env::temp_dir().join(format!("ustbl-update-card-{}", uuid::Uuid::new_v4()));
  fs::create_dir_all(&root).unwrap();
  for failure in [None, Some("MODPACK_UPDATE_VERIFY_FAILED")] {
    let sink = StageSink::default();
    let mut id = 0;
    let mut created = Vec::new();
    let tasks =
      CampusInstallTasks::with_handles("modpack-update?test@1".into(), true, |name, total| {
        created.push(name.to_owned());
        id += 1;
        Arc::new(RwLock::new(PHandle::new(
          PDesc::new(
            id,
            Some("modpack-update?test@1".into()),
            total,
            PTaskParam::Upload(UploadParam {
              filename: name.into(),
            }),
            PStatus::Waiting,
          ),
          std::time::Duration::from_secs(1),
          root.join(format!("{id}.json")),
          Reporter::new(total, std::time::Duration::from_secs(1), sink.clone()),
        )))
      });
    assert_eq!(created, ["Preparing", "Locating", "Fetching", "Applying"]);
    assert_eq!(tasks.all().len(), 4);
    CampusInstallTasks::complete(&tasks.preparing);
    CampusInstallTasks::complete(&tasks.locating);
    CampusInstallTasks::start(&tasks.fetching);
    tasks.finish(failure);
    if let Some(reason) = failure {
      assert!(matches!(
        tasks.fetching.read().unwrap().status(),
        PStatus::Failed
      ));
      assert!(sink.0.lock().unwrap().contains(&reason.to_string()));
      assert!(tasks.applying.read().unwrap().status().is_waiting());
    } else {
      assert!(tasks
        .all()
        .iter()
        .all(|task| task.read().unwrap().status().is_completed()));
    }
  }
  fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn install_groups_wait_for_the_client_after_fetching_and_before_applying() {
  use crate::tasks::streams::desc::PStatus;
  use crate::tasks::streams::reporter::Reporter;
  use crate::tasks::upload::UploadParam;
  let root = std::env::temp_dir().join(format!("ustbl-install-card-{}", uuid::Uuid::new_v4()));
  fs::create_dir_all(&root).unwrap();
  let sink = StageSink::default();
  let mut id = 0;
  let mut created = Vec::new();
  let tasks =
    CampusInstallTasks::with_handles("modpack-install?test@1".into(), false, |name, total| {
      created.push(name.to_owned());
      id += 1;
      Arc::new(RwLock::new(PHandle::new(
        PDesc::new(
          id,
          Some("modpack-install?test@1".into()),
          total,
          PTaskParam::Upload(UploadParam {
            filename: name.into(),
          }),
          PStatus::Waiting,
        ),
        std::time::Duration::from_secs(1),
        root.join(format!("{id}.json")),
        Reporter::new(total, std::time::Duration::from_secs(1), sink.clone()),
      )))
    });
  assert_eq!(
    created,
    [
      "Preparing",
      "Locating",
      "Fetching",
      "WaitingClient",
      "Applying"
    ]
  );
  let order: Vec<_> = tasks
    .all()
    .iter()
    .map(|task| task.read().unwrap().desc.task_id)
    .collect();
  assert_eq!(order, [1, 2, 3, 4, 5]);
  fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn client_gate_settles_on_ready_or_failure_and_reports_failure_early() {
  let gate = ClientGate::new();
  assert_eq!(gate.state(), ClientState::Pending);
  assert!(gate.failure().is_none());
  assert!(
    tokio::time::timeout(std::time::Duration::from_millis(50), gate.settled())
      .await
      .is_err()
  );

  let waiter = {
    let gate = gate.clone();
    tokio::spawn(async move { gate.settled().await })
  };
  let failure_watcher = {
    let gate = gate.clone();
    tokio::spawn(async move { gate.failed().await })
  };
  tokio::task::yield_now().await;
  gate.set(ClientState::Failed("MODPACK_INSTALL_CLIENT_FAILED".into()));
  assert_eq!(
    waiter.await.unwrap(),
    ClientState::Failed("MODPACK_INSTALL_CLIENT_FAILED".into())
  );
  failure_watcher.await.unwrap();
  assert_eq!(gate.failure().unwrap().0, "MODPACK_INSTALL_CLIENT_FAILED");

  let ready = ClientGate::new();
  ready.set(ClientState::Ready);
  assert_eq!(ready.settled().await, ClientState::Ready);
  assert!(ready.failure().is_none());
  assert!(
    tokio::time::timeout(std::time::Duration::from_millis(50), ready.failed())
      .await
      .is_err()
  );
}

#[tokio::test]
async fn update_supervisor_catches_panic_and_holds_instance_claim_through_final_result() {
  let root = std::env::temp_dir().join(format!("ustbl-update-panic-{}", uuid::Uuid::new_v4()));
  let guard = PlanGuard::acquire(&root).unwrap();
  let error = run_modpack_update_task(async { panic!("simulated update panic") })
    .await
    .unwrap_err();
  assert_eq!(error.0, "MODPACK_UPDATE_TASK_FAILED");
  assert!(PlanGuard::acquire(&root).is_err());
  let event = ModpackUpdateFinished {
    instance_id: "test".into(),
    instance_name: "test".into(),
    group: "modpack-update?test@1".into(),
    plan_hash: "hash".into(),
    outcome: None,
    error: Some(error.0),
  };
  assert_eq!(
    serde_json::to_value(event).unwrap()["error"],
    "MODPACK_UPDATE_TASK_FAILED"
  );
  drop(guard);
  assert!(PlanGuard::acquire(&root).is_ok());
}

#[tokio::test]
async fn update_supervisor_preserves_outcome_and_normal_failure() {
  let outcome = run_modpack_update_task(async {
    Ok(UpdateOutcome {
      version_id: "next".into(),
      loader_install_pending: true,
    })
  })
  .await
  .unwrap();
  assert!(outcome.loader_install_pending);
  assert_eq!(outcome.version_id, "next");
  let error = run_modpack_update_task(async { Err(InstanceError::ModpackUpdateStale.into()) })
    .await
    .unwrap_err();
  assert_eq!(error.0, "MODPACK_UPDATE_STALE");
}

#[tokio::test]
async fn persisted_installs_skip_the_entire_update_check_including_the_platform() {
  let root = std::env::temp_dir().join(format!("ustbl-check-install-{}", uuid::Uuid::new_v4()));
  let target = Target {
    instance: Instance {
      version_path: root.clone(),
      ..Default::default()
    },
    origin: InstanceOrigin {
      platform: OriginPlatform::Campus,
      project_id: "test".into(),
      version_id: String::new(),
      game_version: "1.21".into(),
      loader_type: ModLoaderType::Unknown,
      follow: true,
      pack_format: None,
    },
    root: root.clone(),
  };
  for phase in ["pending", "waitingClient", "installing", "failed"] {
    save_campus_install_record(
      &root,
      &CampusInstallRecord {
        instance_id: "test:pending".into(),
        instance_name: "pending".into(),
        label: "test".into(),
        phase: phase.into(),
        error: None,
        group: None,
        progress: None,
        client_group: None,
        target: None,
      },
    )
    .unwrap();
    let called = std::cell::Cell::new(false);
    let check = check_unless_installing(&target, async {
      called.set(true);
      panic!("baseline, platform and comparison must not be called");
    })
    .await
    .unwrap();
    assert_eq!(check.status, CheckStatus::Installing);
    assert_eq!(serde_json::to_value(check).unwrap()["status"], "installing");
    assert!(!called.get());
  }
  remove_campus_install_record(&root);
  let called = std::cell::Cell::new(false);
  let check = check_unless_installing(&target, async {
    called.set(true);
    Ok(check_of(CheckStatus::WaitingLoader, &target))
  })
  .await
  .unwrap();
  assert!(called.get());
  assert_eq!(check.status, CheckStatus::WaitingLoader);
  fs::remove_dir_all(root).unwrap();
}

#[test]
fn install_group_cleanup_matches_the_instance_not_the_human_label() {
  assert!(campus_install_group_belongs_to(
    "modpack-install?航空学 [APP_DATA_SUBDIR:a]@1",
    "APP_DATA_SUBDIR:a"
  ));
  assert!(campus_install_group_belongs_to(
    "modpack-install?旧标题 [APP_DATA_SUBDIR:a]@2",
    "APP_DATA_SUBDIR:a"
  ));
  assert!(!campus_install_group_belongs_to(
    "modpack-install?航空学 [APP_DATA_SUBDIR:ab]@1",
    "APP_DATA_SUBDIR:a"
  ));
  assert!(!campus_install_group_belongs_to(
    "modpack-publish?航空学 [APP_DATA_SUBDIR:a]@1",
    "APP_DATA_SUBDIR:a"
  ));
}

#[tokio::test]
async fn an_install_panic_is_a_localized_failure_and_persists_as_failed() {
  let root = std::env::temp_dir().join(format!("ustbl-panic-{}", uuid::Uuid::new_v4()));
  let instance = Instance {
    id: "games:panic".into(),
    name: "panic".into(),
    version_path: root.clone(),
    ..Default::default()
  };
  let progress = Progress {
    stage: Stage::Locating,
    done: 0,
    total: 1,
    bytes_done: 0,
    bytes_total: 0,
  };
  save_campus_install_record(
    &root,
    &CampusInstallRecord {
      instance_id: instance.id.clone(),
      instance_name: instance.name.clone(),
      label: "测试安装".into(),
      phase: "installing".into(),
      error: None,
      group: Some("modpack-install?panic@1".into()),
      progress: Some(progress),
      client_group: None,
      target: None,
    },
  )
  .unwrap();
  let guard = PlanGuard::acquire(&root).unwrap();
  let result = run_campus_install_task(async {
    panic!("simulated plan_groups panic");
  })
  .await;
  let error = result.unwrap_err();
  assert_eq!(error.0, "MODPACK_INSTALL_TASK_FAILED");
  fail_campus_install_record(&root, &error.0).unwrap();
  let record = load_campus_install_record(&root).unwrap();
  assert_eq!(record.phase, "failed");
  assert_eq!(record.error.as_deref(), Some("MODPACK_INSTALL_TASK_FAILED"));
  assert_eq!(record.progress, Some(progress));
  // The supervisor keeps the claim until failure handling has finished.
  assert!(unfinished_campus_install(&instance).is_none());
  drop(guard);
  let listed = unfinished_campus_install(&instance).unwrap();
  assert!(listed.resumable);
  assert_eq!(listed.error, record.error);
  assert!(PlanGuard::acquire(&root).is_ok());
  fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_supervised_install_preserves_success_and_normal_errors() {
  let outcome = run_campus_install_task(async {
    Ok(UpdateOutcome {
      version_id: "35".into(),
      loader_install_pending: false,
    })
  })
  .await
  .unwrap();
  assert_eq!(outcome.version_id, "35");
  let error =
    run_campus_install_task(async { Err(InstanceError::ModpackUpdateVerifyFailed.into()) })
      .await
      .unwrap_err();
  assert_eq!(error.0, "MODPACK_UPDATE_VERIFY_FAILED");
}

#[test]
fn an_installing_record_without_a_live_task_is_listed_as_resumable_after_restart() {
  let root = std::env::temp_dir().join(format!("ustbl-restart-{}", uuid::Uuid::new_v4()));
  let instance = Instance {
    id: "games:interrupted".into(),
    name: "interrupted".into(),
    version_path: root.clone(),
    ..Default::default()
  };
  save_campus_install_record(
    &root,
    &CampusInstallRecord {
      instance_id: instance.id.clone(),
      instance_name: instance.name.clone(),
      label: "测试安装".into(),
      phase: "installing".into(),
      error: None,
      group: Some("modpack-install?interrupted@1".into()),
      progress: None,
      client_group: None,
      target: None,
    },
  )
  .unwrap();
  let listed = unfinished_campus_install(&instance).unwrap();
  assert_eq!(listed.phase, "failed");
  assert_eq!(listed.error.as_deref(), Some("MODPACK_INSTALL_INTERRUPTED"));
  assert!(listed.resumable);
  assert!(PlanGuard::acquire(&root).is_ok());
  fs::remove_dir_all(root).unwrap();
}

#[test]
fn client_wait_uses_retained_descriptors_and_never_links_another_game_directory() {
  use crate::tasks::streams::desc::PStatus;
  let instance = Instance {
    name: "same-name".into(),
    version_path: PathBuf::from("games-a/versions/same-name"),
    ..Default::default()
  };
  let task = |group: &str, path: PathBuf, status| {
    PDesc::new(
      0,
      Some(group.into()),
      10,
      PTaskParam::Download(DownloadParam {
        src: "https://example.com/client".parse().unwrap(),
        dest: path,
        filename: None,
        sha1: None,
        custom_headers: None,
        transfer_options: Default::default(),
      }),
      status,
    )
  };
  let original = "game-client?same-name@1";
  let retry = "retry-game-client?same-name@2";
  let other = "game-client?same-name@3";
  let jar = instance.version_path.join("same-name.jar");
  let descriptors = vec![
    task(original, jar.clone(), PStatus::Completed),
    task(
      original,
      instance.version_path.join("library.jar"),
      PStatus::Failed,
    ),
    task(retry, jar, PStatus::Completed),
    task(
      retry,
      instance.version_path.join("library.jar"),
      PStatus::Cancelled,
    ),
    task(
      other,
      PathBuf::from("games-b/versions/same-name/same-name.jar"),
      PStatus::Waiting,
    ),
  ];
  let selected = campus_client_tasks(descriptors, &instance, Some(original));
  assert_eq!(selected.len(), 2);
  assert!(selected
    .iter()
    .all(|task| task.task_group.as_deref() == Some(retry)));
  assert!(selected.iter().any(|task| task.status.is_cancelled()));
  // After restart a completed jar's descriptor may be gone; the persisted
  // association still finds the remaining library download.
  let selected = campus_client_tasks(
    vec![task(
      retry,
      instance.version_path.join("library.jar"),
      PStatus::Waiting,
    )],
    &instance,
    Some(retry),
  );
  assert_eq!(selected.len(), 1);
}

fn download_task(
  group: &str,
  path: impl Into<PathBuf>,
  status: crate::tasks::streams::desc::PStatus,
) -> PDesc<PTaskParam> {
  PDesc::new(
    0,
    Some(group.into()),
    10,
    PTaskParam::Download(DownloadParam {
      src: "https://example.com/file".parse().unwrap(),
      dest: path.into(),
      filename: None,
      sha1: None,
      custom_headers: None,
      transfer_options: Default::default(),
    }),
    status,
  )
}

#[test]
fn discarding_selects_only_downloads_that_write_for_this_instance() {
  use crate::tasks::streams::desc::PStatus::{Failed, InProgress, Stopped, Waiting};
  let instance = Instance {
    id: "games:a".into(),
    name: "pack".into(),
    version_path: PathBuf::from("games/versions/pack"),
    ..Default::default()
  };
  let root = instance.version_path.clone();
  let client = "game-client?pack@1";
  let retry = "retry-game-client?pack@2";
  let installer = "loader-installer?games:a@3";
  let descriptors = vec![
    download_task(client, "games/libraries/lib.jar", Failed),
    download_task(retry, "games/libraries/lib2.jar", InProgress),
    download_task(retry, root.join("pack.jar"), Waiting),
    download_task(installer, "games/libraries/forge.jar", Stopped),
    download_task("mod-update", root.join("mods/x.jar"), InProgress),
    download_task("mod-update", "games/versions/other/mods/y.jar", InProgress),
    download_task("game-client?other@4", "other/o.jar", InProgress),
    download_task("loader-installer?games:ab@5", "z.jar", InProgress),
  ];
  let groups = pending_install_groups(descriptors.clone(), &instance, Some(client));
  assert_eq!(groups, [client, installer, retry]);
  let mine: Vec<_> = descriptors
    .iter()
    .enumerate()
    .filter(|(_, desc)| belongs_to_pending_install(desc, &root, &groups))
    .collect();
  // Other instances' tasks and the same-prefix installer group are left
  // alone; the failed library belongs but is not unfinished.
  let indexes: Vec<_> = mine.iter().map(|(index, _)| *index).collect();
  assert_eq!(indexes, [0, 1, 2, 3, 4]);
  let unfinished = mine.iter().filter(|(_, d)| unfinished_download(d));
  assert_eq!(unfinished.count(), 4);
}

#[test]
fn only_an_origin_without_a_version_is_a_first_install() {
  let mut origin = InstanceOrigin {
    platform: OriginPlatform::Modrinth,
    project_id: "p".into(),
    version_id: String::new(),
    game_version: "1.21.1".into(),
    loader_type: ModLoaderType::Fabric,
    follow: true,
    pack_format: None,
  };
  assert!(is_fresh(&origin));
  origin.version_id = "v1".into();
  assert!(!is_fresh(&origin));
}

#[test]
fn pending_campus_configs_are_found_without_a_client_jar_after_restart() {
  use crate::launcher_config::models::GameDirectory;
  let root = std::env::temp_dir().join(format!("ustbl-pending-{}", uuid::Uuid::new_v4()));
  let version = root.join("versions/pending");
  fs::create_dir_all(&version).unwrap();
  let instance = Instance {
    name: "stale-name".into(),
    id: "stale-id".into(),
    version_path: "stale-path".into(),
    origin: Some(InstanceOrigin {
      platform: OriginPlatform::Campus,
      project_id: "p".into(),
      version_id: String::new(),
      game_version: "1.21.1".into(),
      loader_type: ModLoaderType::Fabric,
      follow: true,
      pack_format: None,
    }),
    ..Default::default()
  };
  fs::write(
    version.join(crate::instance::constants::INSTANCE_CFG_FILE_NAME),
    serde_json::to_vec(&instance).unwrap(),
  )
  .unwrap();
  register_created_campus_instance(
    &Instance {
      version_path: version.clone(),
      ..instance
    },
    "game-client?pending@1".into(),
    None,
  )
  .unwrap();
  assert_eq!(
    load_campus_install_record(&version)
      .unwrap()
      .client_group
      .as_deref(),
    Some("game-client?pending@1")
  );
  let record = CampusInstallRecord {
    instance_id: "stale-id".into(),
    instance_name: "stale-name".into(),
    label: "测试整合包".into(),
    phase: "waitingClient".into(),
    error: None,
    group: None,
    progress: None,
    client_group: None,
    target: None,
  };
  save_campus_install_record(&version, &record).unwrap();
  save_campus_install_record(&version, &record).unwrap();
  let directories = [GameDirectory {
    name: "games".into(),
    dir: root.clone(),
  }];
  let scanned = scan_campus_instances(&directories, &HashMap::new());
  let (id, found) = scanned.iter().next().unwrap();
  assert!(crate::instance::helpers::identity::is_instance_id(id));
  assert_eq!(found.id, *id);
  assert_eq!(found.name, "pending");
  assert_eq!(found.game_dir, "games");
  assert_eq!(found.version_path, version);
  // The id is written back, so the next scan and the main refresh agree on it.
  assert_eq!(
    crate::instance::helpers::identity::read_or_assign_id(&version, "games:pending"),
    *id
  );
  assert!(scan_campus_instances(&directories, &HashMap::new()).contains_key(id));
  // The same folder in the main table keeps its id.
  let same = HashMap::from([(id.clone(), version.clone())]);
  assert!(scan_campus_instances(&directories, &same).contains_key(id));
  // Another folder in the main table already holds this id: the pending one gets a new id.
  let other = HashMap::from([(id.clone(), root.join("versions").join("elsewhere"))]);
  let rescanned = scan_campus_instances(&directories, &other);
  assert!(!rescanned.contains_key(id) && rescanned.len() == 1);
  assert_eq!(
    load_campus_install_record(&found.version_path)
      .unwrap()
      .phase,
    "waitingClient"
  );
  fs::remove_dir_all(root).unwrap();
}

#[test]
fn scan_finds_platform_instances_only_when_the_install_record_has_a_target() {
  use crate::launcher_config::models::GameDirectory;
  let root = std::env::temp_dir().join(format!("ustbl-platform-scan-{}", uuid::Uuid::new_v4()));
  let versions = root.join("versions");
  let with_target = versions.join("with-target");
  let without_record = versions.join("without-record");
  fs::create_dir_all(&with_target).unwrap();
  fs::create_dir_all(&without_record).unwrap();
  let write_instance = |path: &Path| {
    fs::write(
      path.join(crate::instance::constants::INSTANCE_CFG_FILE_NAME),
      serde_json::to_vec(&Instance {
        origin: Some(platform_origin(ModLoaderType::Fabric)),
        ..Default::default()
      })
      .unwrap(),
    )
    .unwrap();
  };
  write_instance(&with_target);
  write_instance(&without_record);
  let record = CampusInstallRecord {
    instance_id: "games:with-target".into(),
    instance_name: "with-target".into(),
    label: "Pack".into(),
    phase: "waitingClient".into(),
    error: None,
    group: None,
    progress: None,
    client_group: None,
    target: Some(InstallTarget {
      version_id: "v1".into(),
      label: "Pack".into(),
      url: "https://example.test/pack".into(),
      sha1: "abc".into(),
    }),
  };
  save_campus_install_record(&with_target, &record).unwrap();
  let scanned = scan_campus_instances(
    &[GameDirectory {
      name: "games".into(),
      dir: root.clone(),
    }],
    &HashMap::new(),
  );
  let names: Vec<_> = scanned
    .values()
    .map(|instance| instance.name.as_str())
    .collect();
  assert_eq!(names, ["with-target"]);
  fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_plan_guard_rejects_duplicates_and_moves_to_the_apply_without_relocking() {
  let root = PathBuf::from(format!("campus-plan-{}", uuid::Uuid::new_v4()));
  let held = PlanGuard::acquire(&root).unwrap();
  assert_eq!(
    PlanGuard::acquire(&root).err().unwrap().0,
    "MODPACK_UPDATE_BUSY"
  );
  let apply = |guard: PlanGuard| {
    assert!(PlanGuard::acquire(&root).is_err());
    drop(guard);
  };
  apply(held);
  assert!(PlanGuard::acquire(&root).is_ok());
}

#[test]
fn a_cancelled_preview_answers_with_the_cancelled_error() {
  let join_error = tokio::runtime::Runtime::new().unwrap().block_on(async {
    let spawned = tokio::spawn(async {
      std::future::pending::<()>().await;
    });
    spawned.abort();
    spawned.await.unwrap_err()
  });
  assert!(join_error.is_cancelled());
  let mapped: crate::error::USTBLError = InstanceError::ModpackUpdatePrepareCancelled.into();
  assert_eq!(mapped.0, "MODPACK_UPDATE_PREPARE_CANCELLED");
}

fn spawn_preview_holding(root: &Path, instance_id: &str, release_after_ms: Option<u64>) {
  let guard = PlanGuard::claim(root, true).unwrap();
  let task = tokio::spawn(async move {
    let _guard = guard;
    match release_after_ms {
      Some(ms) => tokio::time::sleep(std::time::Duration::from_millis(ms)).await,
      None => std::future::pending::<()>().await,
    }
  });
  prepare_handles()
    .lock()
    .unwrap()
    .insert(instance_id.to_string(), task.abort_handle());
}

#[tokio::test]
async fn a_command_cancels_the_running_preview_instead_of_reporting_busy() {
  let root = PathBuf::from(format!("preview-over-{}", uuid::Uuid::new_v4()));
  let id = format!("games:{}", uuid::Uuid::new_v4());
  spawn_preview_holding(&root, &id, None);
  assert!(held_by_preview(&root));
  let guard = acquire_over_preview(&root, Some(&id), false).await.unwrap();
  // The guard of the command is not a preview's: a second command is busy.
  assert!(!held_by_preview(&root));
  assert_eq!(
    acquire_over_preview(&root, Some(&id), false)
      .await
      .err()
      .unwrap()
      .0,
    "MODPACK_UPDATE_BUSY"
  );
  drop(guard);
  assert!(PlanGuard::acquire(&root).is_ok());
}

#[test]
fn a_failed_claim_reports_its_holder_in_the_same_step() {
  let root = PathBuf::from(format!("claim-holder-{}", uuid::Uuid::new_v4()));
  let preview = PlanGuard::try_claim(&root, true).unwrap().ok().unwrap();
  assert_eq!(
    PlanGuard::try_claim(&root, false).unwrap().err(),
    Some(true)
  );
  drop(preview);
  // Released: the claim succeeds instead of reporting a holder, so a
  // preview that lets go between two polls is never taken for an apply.
  let apply = PlanGuard::try_claim(&root, false).unwrap().ok().unwrap();
  assert_eq!(
    PlanGuard::try_claim(&root, true).unwrap().err(),
    Some(false)
  );
  drop(apply);
  assert!(PlanGuard::try_claim(&root, true).unwrap().is_ok());
}

#[tokio::test]
async fn an_apply_or_install_is_never_cancelled_for_a_command() {
  let root = PathBuf::from(format!("apply-over-{}", uuid::Uuid::new_v4()));
  let id = format!("games:{}", uuid::Uuid::new_v4());
  let apply = PlanGuard::acquire(&root).unwrap();
  let preview = tokio::spawn(std::future::pending::<()>());
  prepare_handles()
    .lock()
    .unwrap()
    .insert(id.clone(), preview.abort_handle());
  let error = acquire_over_preview(&root, Some(&id), false)
    .await
    .err()
    .unwrap();
  assert_eq!(error.0, "MODPACK_UPDATE_BUSY");
  // A busy answer leaves the registered preview alone.
  assert!(prepare_handles().lock().unwrap().contains_key(&id));
  cancel_prepare(&id);
  drop(apply);
}

#[tokio::test]
async fn a_new_preview_waits_for_the_one_it_replaced_to_let_go() {
  let root = PathBuf::from(format!("preview-next-{}", uuid::Uuid::new_v4()));
  let id = format!("games:{}", uuid::Uuid::new_v4());
  spawn_preview_holding(&root, &id, Some(60));
  // Without waiting, the replacement would have answered busy here.
  assert!(PlanGuard::claim(&root, true).is_err());
  let guard = acquire_over_preview(&root, None, true).await.unwrap();
  assert!(held_by_preview(&root));
  drop(guard);
  cancel_prepare(&id);
}

#[test]
fn a_merge_that_kept_nothing_local_writes_the_published_bytes() {
  let remote = b"x = 3\ny = 1\n";
  // Only the line endings are local: the published file is written.
  let merged = b"x = 3\r\ny = 1\r\n".to_vec();
  assert_eq!(
    remote_if_equivalent("config/c.toml", merged, remote),
    remote
  );
  // A kept local line stays, with the local line endings.
  let merged = b"x = 2\r\ny = 1\r\n".to_vec();
  assert_eq!(
    remote_if_equivalent("config/c.toml", merged.clone(), remote),
    merged
  );
}

#[test]
fn only_a_plan_with_nothing_to_do_fast_forwards() {
  use super::super::diff::{ChangeKind, FileChange};
  let change = |kind| FileChange {
    path: "mods/a.jar".into(),
    kind,
    remote: None,
    local_size: None,
    restored: false,
  };
  let none: &[FileChange] = &[];
  assert!(fast_forward(none.iter(), 0, false));
  assert!(!fast_forward([change(ChangeKind::Update)].iter(), 0, false));
  assert!(!fast_forward(none.iter(), 1, false));
  assert!(!fast_forward(none.iter(), 0, true));
  // A plan that only retires entries has no file action: it fast-forwards,
  // and the retirements still write the baseline when applied.
  assert!(fast_forward([change(ChangeKind::Retire)].iter(), 0, false));
  let mut restored = change(ChangeKind::Retire);
  restored.restored = true;
  assert!(!fast_forward([restored].iter(), 0, false));
}

/// The JSON the update dialog sends for "use the new version on the first
/// conflict block of config/fadeless.json" must land in the choices map
/// exactly as `path#index -> TakeRemote`.
#[test]
fn the_dialogs_block_choice_deserializes_as_a_hunk_key() {
  let choices: BTreeMap<String, ConflictChoice> = serde_json::from_str(
    r#"{"config/fadeless.json#0":"takeRemote","config/other.json":"keepLocal"}"#,
  )
  .unwrap();
  assert_eq!(
    choices.get("config/fadeless.json#0"),
    Some(&ConflictChoice::TakeRemote)
  );
  assert_eq!(
    choices.get("config/other.json"),
    Some(&ConflictChoice::KeepLocal)
  );
  // A whole-file key never matches a hunk key and vice versa.
  assert!(!choices.contains_key("config/fadeless.json"));
  assert!(!choices.contains_key("config/other.json#0"));
  // Round trip: the keys come back exactly as the dialog built them.
  let bytes = serde_json::to_vec(&choices).unwrap();
  let back: BTreeMap<String, ConflictChoice> = serde_json::from_slice(&bytes).unwrap();
  assert_eq!(back, choices);
}

#[test]
fn conflict_resolutions_describe_every_conflict_without_contents() {
  use crate::instance::modpack::sync::diff::{ConflictKind, FileKey};
  let key = |tag: &str| FileKey {
    sha1: tag.into(),
    size: tag.len() as u64,
  };
  let hunk = |start: usize| crate::instance::modpack::core::merge::MergeConflict {
    base_start: start,
    base_end: start + 1,
    base: vec!["b".into()],
    local: vec!["l".into()],
    remote: vec!["r".into()],
  };
  let diff = super::super::diff::Diff {
    conflicts: vec![
      super::super::diff::Conflict {
        path: "config/a.json".into(),
        kind: ConflictKind::ModifiedLocallyChangedRemotely,
        baseline: Some(key("a1")),
        local: Some(key("al")),
        remote: Some(key("a2")),
        remote_disabled: None,
        local_disabled: Some(false),
        hunks: vec![hunk(0), hunk(4)],
      },
      super::super::diff::Conflict {
        path: "mods/b.jar".into(),
        kind: ConflictKind::ModifiedLocallyChangedRemotely,
        baseline: Some(key("b1")),
        local: Some(key("bl")),
        remote: Some(key("b2")),
        remote_disabled: None,
        local_disabled: Some(false),
        hunks: Vec::new(),
      },
    ],
    ..Default::default()
  };
  let mut choices = BTreeMap::new();
  choices.insert("config/a.json#0".to_string(), ConflictChoice::TakeRemote);
  choices.insert("mods/b.jar".to_string(), ConflictChoice::TakeRemote);

  assert_eq!(
    describe_conflict_resolutions(&diff, &choices),
    vec![
      "config/a.json:hunks[#0=TakeRemote,#1=TakeRemote]".to_string(),
      "mods/b.jar:file=TakeRemote".to_string(),
    ]
  );
  // Unanswered conflicts are reported as the take-remote default.
  assert_eq!(
    describe_conflict_resolutions(&diff, &BTreeMap::new()),
    vec![
      "config/a.json:hunks[#0=TakeRemote,#1=TakeRemote]".to_string(),
      "mods/b.jar:file=TakeRemote".to_string(),
    ]
  );
}

#[test]
fn a_reinstall_plan_never_fast_forwards() {
  let origin = InstanceOrigin {
    platform: OriginPlatform::Campus,
    project_id: "p".into(),
    version_id: "1".into(),
    game_version: "1.21.1".into(),
    loader_type: ModLoaderType::Fabric,
    follow: true,
    pack_format: None,
  };
  let run = PlannedRun {
    version_id: "2".into(),
    label: "2.0".into(),
    diff: Default::default(),
    plan_hash: "hh".into(),
    loader_change: None,
    component_changes: Vec::new(),
    reinstall_required: true,
    restore_components: false,
    new_optional: Vec::new(),
    diff_sources: Default::default(),
    remote: crate::instance::modpack::sync::remote::RemoteModpack {
      version_id: "2".into(),
      label: "2.0".into(),
      game_version: "1.21.1".into(),
      loader: BaselineLoader {
        loader_type: ModLoaderType::Fabric,
        version: "0.16.0".into(),
      },
      components: None,
      component_pack: None,
      recommended_memory_mb: None,
      files: Vec::new(),
      rules: Vec::new(),
      rules_manifest: false,
      disabled_authoritative: false,
      optional: Vec::new(),
      path_index: std::sync::Arc::new(std::sync::OnceLock::new()),
    },
  };
  let plan = plan_of(&origin, run);
  assert!(plan.reinstall_required);
  assert!(!plan.fast_forward);
  assert!(plan.changes.is_empty());
  assert_eq!(plan.plan_hash, "hh");
}

#[test]
fn a_plan_that_rebuilds_the_components_is_not_a_fast_forward() {
  let origin = InstanceOrigin {
    platform: OriginPlatform::Campus,
    project_id: "p".into(),
    version_id: "1".into(),
    game_version: "1.7.10".into(),
    loader_type: ModLoaderType::Forge,
    follow: true,
    pack_format: None,
  };
  let run = |restore_components| PlannedRun {
    version_id: "2".into(),
    label: "2.0".into(),
    diff: Default::default(),
    plan_hash: "hh".into(),
    loader_change: None,
    component_changes: Vec::new(),
    reinstall_required: false,
    restore_components,
    new_optional: Vec::new(),
    diff_sources: Default::default(),
    remote: crate::instance::modpack::sync::remote::RemoteModpack {
      version_id: "2".into(),
      label: "2.0".into(),
      game_version: "1.7.10".into(),
      loader: BaselineLoader {
        loader_type: ModLoaderType::Forge,
        version: "10.13.4.1614".into(),
      },
      components: None,
      component_pack: None,
      recommended_memory_mb: None,
      files: Vec::new(),
      rules: Vec::new(),
      rules_manifest: true,
      disabled_authoritative: true,
      optional: Vec::new(),
      path_index: std::sync::Arc::new(std::sync::OnceLock::new()),
    },
  };
  // No file differs. Without a rebuild that is a fast forward.
  let idle = plan_of(&origin, run(false));
  assert!(idle.fast_forward && !idle.restore_components);
  let rebuilding = plan_of(&origin, run(true));
  assert!(!rebuilding.fast_forward);
  assert!(rebuilding.restore_components);
  assert!(!rebuilding.reinstall_required);
}
#[test]
fn a_cancelled_install_cannot_enter_the_commit() {
  let control = InstallControl::new(InstallKind::CampusInstall);
  control.request_cancel().unwrap();
  assert!(control.cancel_requested());
  assert_eq!(
    control.begin_commit().unwrap_err().0,
    InstanceError::ModpackInstallInterrupted.to_string()
  );
}

#[test]
fn an_install_past_the_commit_point_refuses_to_be_cancelled() {
  let control = InstallControl::new(InstallKind::CampusInstall);
  control.begin_commit().unwrap();
  assert_eq!(
    control.request_cancel().unwrap_err().0,
    InstanceError::ModpackUpdateBusy.to_string()
  );
  assert!(!control.cancel_requested());
  assert!(control.begin_commit().is_ok());
}

#[test]
fn a_cancel_and_the_commit_race_has_exactly_one_winner() {
  for _ in 0..200 {
    let control = InstallControl::new(InstallKind::CampusInstall);
    let (a, b) = (control.clone(), control.clone());
    let cancel = std::thread::spawn(move || a.request_cancel().is_ok());
    let commit = std::thread::spawn(move || b.begin_commit().is_ok());
    let (cancelled, committed) = (cancel.join().unwrap(), commit.join().unwrap());
    assert_ne!(cancelled, committed);
    assert_eq!(control.cancel_requested(), cancelled);
  }
}

#[tokio::test]
async fn waiting_for_a_cancel_wakes_up_when_it_is_requested() {
  let control = InstallControl::new(InstallKind::CampusInstall);
  let waiting = {
    let control = control.clone();
    tokio::spawn(async move { control.cancelled().await })
  };
  tokio::time::sleep(std::time::Duration::from_millis(20)).await;
  assert!(!waiting.is_finished());
  control.request_cancel().unwrap();
  tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
    .await
    .unwrap()
    .unwrap();
  // A request made before anyone waits is seen at once.
  control.cancelled().await;
}

#[tokio::test]
async fn work_is_dropped_when_the_install_is_cancelled() {
  let id = format!("games:cancel-{}", uuid::Uuid::new_v4());
  let registered = InstallControlGuard::register(&id);
  let control = registered.control.clone();
  let canceller = tokio::spawn(async move {
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    control.request_cancel().unwrap();
  });
  let result: USTBLResult<()> = until_install_cancelled(&id, async {
    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    Ok(())
  })
  .await;
  canceller.await.unwrap();
  assert_eq!(
    result.unwrap_err().0,
    InstanceError::ModpackInstallInterrupted.to_string()
  );
  assert!(ensure_install_not_cancelled(&id).is_err());
  drop(registered);
  assert!(ensure_install_not_cancelled(&id).is_ok());
}

#[tokio::test]
async fn the_overall_watchdog_stops_precommit_work_and_reports_a_task_failure() {
  let id = format!("games:timeout-{}", uuid::Uuid::new_v4());
  let registered = InstallControlGuard::register_with_timeout(
    &id,
    InstallKind::CampusInstall,
    std::time::Duration::from_millis(20),
  );
  let result: USTBLResult<()> = until_install_cancelled(&id, async {
    std::future::pending::<USTBLResult<()>>().await
  })
  .await;
  let result = map_operation_timeout(
    &registered.control,
    InstanceError::ModpackInstallTaskFailed,
    result,
  );

  assert_eq!(
    result.unwrap_err().0,
    InstanceError::ModpackInstallTaskFailed.to_string()
  );
  assert!(registered.control.timed_out());
  assert!(!registered.control.user_cancel_requested());
  drop(registered);
  assert!(install_control(&id).is_none());
}

#[test]
fn a_timeout_after_the_commit_point_does_not_cancel_the_transaction() {
  let control = InstallControl::new(InstallKind::UpdateApply);
  control.begin_commit().unwrap();

  control.request_timeout();

  assert!(!control.timed_out());
  assert!(!control.cancel_requested());
  assert!(control.begin_commit().is_ok());
}

#[tokio::test]
async fn the_update_cancel_command_only_cancels_an_update_apply() {
  let id = format!("games:update-cancel-{}", uuid::Uuid::new_v4());
  let registered = InstallControlGuard::register_update(&id);

  cancel_modpack_update_apply(id.clone()).await.unwrap();

  assert!(registered.control.user_cancel_requested());
  assert_eq!(
    registered.control.begin_commit().unwrap_err().0,
    InstanceError::ModpackInstallInterrupted.to_string()
  );
  drop(registered);

  let registered = InstallControlGuard::register(&id);
  assert_eq!(
    cancel_modpack_update_apply(id.clone()).await.unwrap_err().0,
    InstanceError::ModpackUpdateBusy.to_string()
  );
  assert!(!registered.control.cancel_requested());
}

#[test]
fn a_resumed_install_keeps_its_control_when_the_old_one_is_dropped() {
  let id = format!("games:resume-{}", uuid::Uuid::new_v4());
  let old = InstallControlGuard::register(&id);
  let new = InstallControlGuard::register(&id);
  drop(old);
  assert!(Arc::ptr_eq(&install_control(&id).unwrap(), &new.control));
  drop(new);
  assert!(install_control(&id).is_none());
}

#[tokio::test]
async fn a_discard_waits_until_the_install_job_releases_the_guard() {
  let root = std::env::temp_dir().join(format!("ustbl-wait-guard-{}", uuid::Uuid::new_v4()));
  let guard = PlanGuard::acquire(&root).unwrap();
  let release = tokio::spawn(async move {
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    drop(guard);
  });
  let taken = wait_for_plan_guard(&root).await.unwrap();
  release.await.unwrap();
  assert!(PlanGuard::acquire(&root).is_err());
  drop(taken);
  assert!(PlanGuard::acquire(&root).is_ok());
}

#[test]
fn ignore_refusals_read_as_stale_or_keep_their_message() {
  let stale = crate::error::USTBLError::from(InstanceError::ModpackUpdateStale);
  assert_eq!(
    ignore_error(super::super::ignores::IgnoreError::Mismatch).0,
    stale.0
  );
  let io = super::super::ignores::IgnoreError::Io("disk full".into());
  assert_eq!(ignore_error(io).0, "disk full");
}

#[tokio::test]
async fn the_local_side_of_a_file_diff_is_read_under_either_name() {
  let root = picked_root();
  fs::create_dir_all(root.join("config")).unwrap();
  assert_eq!(read_local_text(&root, "config/a.toml").await, None);
  fs::write(root.join("config/a.toml.disabled"), b"off").unwrap();
  assert_eq!(
    read_local_text(&root, "config/a.toml").await,
    Some(b"off".to_vec())
  );
  fs::write(root.join("config/a.toml"), b"on").unwrap();
  assert_eq!(
    read_local_text(&root, "config/a.toml").await,
    Some(b"on".to_vec())
  );
  let _ = fs::remove_dir_all(root);
}

#[test]
fn update_paths_must_sit_under_the_instance() {
  let root = picked_root();
  assert!(ensure_update_path(
    &root,
    &root
      .join(crate::instance::modpack::core::layout::UPDATE_DIR)
      .join("file-diff")
  )
  .is_ok());
  let outside = root.parent().unwrap().join("elsewhere");
  assert!(ensure_update_path(&root, &outside).is_err());
  let _ = fs::remove_dir_all(root);
}
