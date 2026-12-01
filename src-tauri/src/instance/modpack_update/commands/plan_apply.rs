//! Planning an update, applying the confirmed plan and recovering an
//! interrupted one.

use super::*;

pub(in crate::instance::modpack_update) fn compute_loader_change(
  baseline: &BaselineLoader,
  remote: &BaselineLoader,
) -> Option<LoaderChange> {
  let from = baseline.canonical();
  let to = remote.canonical();
  (to != from).then_some(LoaderChange { from, to })
}

/// Cancel the preview of this instance, if any. The preview answers with
/// `ModpackUpdatePrepareCancelled`, which the dialog ignores.
#[tauri::command]
pub async fn cancel_modpack_update_prepare(instance_id: String) -> USTBLResult<()> {
  cancel_prepare(&instance_id);
  Ok(())
}

/// Ask a running update apply to stop before its commit point. This is the
/// backend half of cancellation; TaskMonitor deliberately refuses to abort the
/// transaction itself. A first install owns a different control kind and is
/// cancelled through its discard command.
#[tauri::command]
pub async fn cancel_modpack_update_apply(instance_id: String) -> USTBLResult<()> {
  let Some(control) =
    install_control(&instance_id).filter(|control| control.kind == InstallKind::UpdateApply)
  else {
    return Err(InstanceError::ModpackUpdateBusy.into());
  };
  control.request_cancel()
}

/// Fetch the new version and compare it with the instance. Changes nothing
/// except downloading the modpack archive into the update folder. The work
/// runs as a registered task so the dialog can cancel it; a new preview of
/// the same instance cancels the previous one.
#[tauri::command]
pub async fn prepare_modpack_update(
  app: AppHandle,
  instance_id: String,
  optional_choice: Option<Vec<String>>,
) -> USTBLResult<UpdatePlan> {
  // A new preview supersedes a previous one of this instance.
  cancel_prepare(&instance_id);
  let app_clone = app.clone();
  let id = instance_id.clone();
  let choice = normalized_choice(optional_choice);
  let spawned = tokio::spawn(async move { prepare_inner(&app_clone, &id, &choice).await });
  let abort_id = spawned.abort_handle().id();
  if let Ok(mut handles) = prepare_handles().lock() {
    handles.insert(instance_id.clone(), spawned.abort_handle());
  }
  let result = spawned.await;
  // Only remove the handle if it is still this task's: a newer preview may
  // have replaced it while this one was being cancelled or awaited.
  if let Ok(mut handles) = prepare_handles().lock() {
    if handles
      .get(&instance_id)
      .is_some_and(|held| held.id() == abort_id)
    {
      handles.remove(&instance_id);
    }
  }
  match result {
    Ok(result) => result,
    Err(join_error) => Err(if join_error.is_cancelled() {
      InstanceError::ModpackUpdatePrepareCancelled.into()
    } else {
      crate::error::USTBLError(join_error.to_string())
    }),
  }
}

/// Compare the newest version with the instance, hitting the cache when the
/// baseline and the local files are unchanged since the last plan.
pub(super) async fn prepare_inner(
  app: &AppHandle,
  instance_id: &str,
  optional_choice: &[String],
) -> USTBLResult<UpdatePlan> {
  crate::instance::modpack_publish::commands::settle_adoption(app, instance_id).await?;
  let target = update_target(app, instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  // The preview this one replaces was cancelled by the caller and may not have
  // dropped its guard yet.
  let _guard = acquire_over_preview(&target.root, None, true).await?;
  if has_campus_install(&target.root) {
    return Err(InstanceError::ModpackInstallInterrupted.into());
  }
  prepare_target(app, instance_id, &target, optional_choice).await
}

/// The keys the player picked among the new optional files, sorted and
/// without repeats, so equal picks compare equal.
pub(super) fn normalized_choice(choice: Option<Vec<String>>) -> Vec<String> {
  let mut choice = choice.unwrap_or_default();
  choice.sort();
  choice.dedup();
  choice
}

pub(super) async fn prepare_target(
  app: &AppHandle,
  instance_id: &str,
  target: &Target,
  optional_choice: &[String],
) -> USTBLResult<UpdatePlan> {
  ensure_not_running(app, instance_id)?;
  let _reporter = AppEnv::preparing(app, target);
  let baseline = load_baseline(target).await?;
  if recover_checked(&target.root, || ensure_not_running(app, instance_id))? != Recovery::Nothing {
    // Recovery moved the files, so any cached plan describes another state.
    plan_cache::clear_plan_cache(&target.root);
  }
  let latest = match light_check(app, target).await? {
    LightCheck::Available {
      latest_version_id,
      latest_label,
    } => LatestVersion {
      version_id: latest_version_id,
      label: latest_label,
      // Only the id and label are carried over; the manifest is fetched
      // below, and the version the line answers with wins.
      payload: None,
    },
    LightCheck::UpToDate => return Err(InstanceError::ModpackUpdateStale.into()),
    LightCheck::LineGone => return Err(InstanceError::ModpackUpdateLineGone.into()),
    LightCheck::ProjectGone => return Err(InstanceError::ModpackUpdateLineGone.into()),
  };

  // Hit: version, install record and on-disk stat fingerprint all match.
  let from_version_id = target.origin.version_id.clone();
  let baseline_sha1 = plan_cache::baseline_sha1(&baseline);
  if let Some(cache) = plan_cache::load_plan_cache(&target.root) {
    if cache.to_version_id == latest.version_id
      && cache.from_version_id == from_version_id
      && cache.baseline_sha1 == baseline_sha1
      && cache.optional_choice == optional_choice
    {
      let root = target.root.clone();
      let paths = cache.paths.clone();
      let fingerprint =
        tokio::task::spawn_blocking(move || plan_cache::fingerprint_paths(&root, &paths))
          .await
          .map_err(|e| crate::error::USTBLError(e.to_string()))??;
      if fingerprint == cache.fingerprint {
        return Ok(cache.plan);
      }
    }
  }

  // Drop leftovers of an interrupted previous run before hashing anything.
  cleanup_preview_leftovers(&target.root);

  // The line answers the manifest; its version is authoritative for the plan
  // even when it is newer than what the check just saw.
  let latest = resolve_latest_for_plan(app, target).await?;
  let prepared = plan_prepared(app, target, &baseline, &latest, optional_choice).await?;
  // The fingerprint is taken over the same paths the plan covers.
  let paths = plan_cache::plan_paths(&baseline, &prepared.remote);
  let diff_sources = prepared.diff_sources.clone();
  let plan = plan_of(&target.origin, prepared);
  let fingerprint = {
    let root = target.root.clone();
    let paths = paths.clone();
    tokio::task::spawn_blocking(move || plan_cache::fingerprint_paths(&root, &paths))
      .await
      .map_err(|e| crate::error::USTBLError(e.to_string()))??
  };
  let cache = PlanCache::new(
    from_version_id,
    baseline_sha1,
    paths,
    fingerprint,
    optional_choice.to_vec(),
    plan.clone(),
    diff_sources,
  );
  if let Err(error) = plan_cache::write_plan_cache(&target.root, &cache) {
    log::warn!("cannot write modpack plan cache: {error:?}");
  }
  Ok(plan)
}

/// Run one comparison: hash the local files once, then reuse those hashes for
/// the conflict setup and the merge step.
pub(super) async fn plan_prepared(
  app: &AppHandle,
  target: &Target,
  baseline: &ModpackBaseline,
  latest: &LatestVersion,
  optional_choice: &[String],
) -> USTBLResult<PlannedRun> {
  // A platform pack is previewed through byte ranges of its archive when it
  // can be; the archive itself is only downloaded when the update is confirmed.
  let range = super::super::preview_fetch::range_target(
    &target.origin,
    &target.root,
    latest,
    is_fresh(&target.origin),
  )
  .map(|(url, sha1)| super::super::file_diff::RangeArchive {
    platform: target.origin.platform,
    version_id: latest.version_id.clone(),
    url,
    sha1,
  });
  if let Some(run) = super::super::preview_fetch::plan_by_ranges(
    app,
    &target.origin,
    &target.root,
    &target.instance.name,
    baseline,
    latest,
    is_fresh(&target.origin),
    optional_choice,
  )
  .await
  {
    let new_optional = optional::resolve(
      &target.root,
      baseline,
      optional_choice,
      &run.remote.optional,
    )
    .new;
    let diff_sources =
      super::super::file_diff::collect_sources(&run.prepared.diff, &run.remote, range);
    return Ok(PlannedRun {
      diff_sources,
      new_optional,
      version_id: run.remote.version_id.clone(),
      label: run.remote.label.clone(),
      diff: run.prepared.diff,
      plan_hash: run.prepared.plan_hash,
      loader_change: run.loader_change,
      component_changes: component_changes(baseline, &run.remote),
      reinstall_required: false,
      restore_components: run.prepared.restore_components,
      remote: run.remote,
    });
  }
  let mut remote = resolve_remote(
    app,
    &target.origin,
    &target.root,
    &target.instance.name,
    latest,
  )
  .await?;
  let new_optional = optional::select(&mut remote, &target.root, baseline, optional_choice).new;
  if requires_reinstall(baseline, &remote, is_fresh(&target.origin)) {
    return Ok(PlannedRun {
      diff_sources: Default::default(),
      new_optional,
      version_id: remote.version_id.clone(),
      label: remote.label.clone(),
      diff: Default::default(),
      plan_hash: String::new(),
      loader_change: None,
      component_changes: component_changes(baseline, &remote),
      reinstall_required: true,
      restore_components: false,
      remote,
    });
  }
  let loader_change = compute_loader_change(&baseline.loader, &remote.loader);
  let compared = compare(&target.root, baseline, &remote).await?;
  if !compared.both_variants.is_empty() {
    log::info!(
      "modpack update plan refused: instance={} both variants on disk: {}",
      target.instance.id,
      compared.both_variants.join(", "),
    );
    return Err(InstanceError::ModpackUpdateBothVariants.into());
  }
  // Missing text bases are best effort; if any came back, the normalized
  // comparison and the merge blocks change, so compare once more.
  let compared = if recover_base_copies(app, target, baseline, &compared.diff.conflicts).await {
    let again = compare(&target.root, baseline, &remote).await?;
    if !again.both_variants.is_empty() {
      return Err(InstanceError::ModpackUpdateBothVariants.into());
    }
    again
  } else {
    compared
  };
  let remote_contents =
    materialize_text_candidates(app, target, &remote, &compared.diff.conflicts).await?;
  let prepared = finish(compared, &target.root, &remote, &remote_contents)?;
  let diff_sources = super::super::file_diff::collect_sources(&prepared.diff, &remote, None);
  Ok(PlannedRun {
    diff_sources,
    new_optional,
    version_id: remote.version_id.clone(),
    label: remote.label.clone(),
    diff: prepared.diff,
    plan_hash: prepared.plan_hash,
    loader_change,
    component_changes: component_changes(baseline, &remote),
    reinstall_required: false,
    restore_components: prepared.restore_components,
    remote,
  })
}

/// A full comparison run: the diff and everything applying the plan needs.
pub(super) struct PlannedRun {
  pub(super) version_id: String,
  pub(super) label: String,
  pub(super) diff: super::super::diff::Diff,
  pub(super) plan_hash: String,
  pub(super) loader_change: Option<LoaderChange>,
  pub(super) component_changes: Vec<ComponentChange>,
  pub(super) reinstall_required: bool,
  pub(super) restore_components: bool,
  pub(super) remote: super::super::remote::RemoteModpack,
  pub(super) new_optional: Vec<OptionalFile>,
  pub(super) diff_sources: super::super::file_diff::DiffSources,
}

/// Drop files an interrupted preview could have left behind.
pub(super) fn cleanup_preview_leftovers(root: &Path) {
  let update = root.join(super::super::remote::UPDATE_DIR);
  if ensure_update_path(root, &update).is_err() {
    return;
  }
  let preview = update.join("remote-preview");
  if ensure_update_path(root, &preview).is_ok() {
    let _ = fs::remove_dir_all(preview);
  }
  if let Ok(entries) = fs::read_dir(&update) {
    for entry in entries.flatten() {
      if entry
        .file_name()
        .to_string_lossy()
        .starts_with("base-recovery-")
        && ensure_update_path(root, &entry.path()).is_ok()
      {
        let _ = fs::remove_dir_all(entry.path());
      }
    }
  }
}

/// Ask the line for the manifest of the newest version; the plan is computed
/// against whatever the line answers, not against the check's answer.
pub(super) async fn resolve_latest_for_plan(
  app: &AppHandle,
  target: &Target,
) -> USTBLResult<LatestVersion> {
  newest_version(app, target)
    .await?
    .ok_or(InstanceError::ModpackUpdateStale.into())
}

/// The newest version of the instance's line, or the archive picked to update
/// a local import, which has no line.
pub(super) async fn newest_version(
  app: &AppHandle,
  target: &Target,
) -> USTBLResult<Option<LatestVersion>> {
  if let Some(picked) = local_update::pending_target(&target.root, &target.origin) {
    return Ok(Some(picked.latest()));
  }
  latest_version(app, &target.origin).await
}

pub(super) fn fresh_identity_loader(
  origin: &InstanceOrigin,
  game_version: &str,
  loader_type: ModLoaderType,
) -> USTBLResult<Option<ModLoaderType>> {
  if game_version != origin.game_version {
    return Err(InstanceError::ModpackUpdateLineMismatch.into());
  }
  Ok(
    (loader_type != origin.loader_type || origin.loader_type == ModLoaderType::Unknown)
      .then_some(loader_type),
  )
}

/// A plan fast-forwards when nothing but the baseline moves. A `Retire`
/// change only rewrites the entry (the file itself stays), so it does not
/// count; everything else, a conflict or a loader change does.
pub(crate) fn fast_forward<'a>(
  mut changes: impl Iterator<Item = &'a super::super::diff::FileChange>,
  conflicts: usize,
  loader_change: bool,
) -> bool {
  !changes.any(|change| change.restored || change.kind != super::super::diff::ChangeKind::Retire)
    && conflicts == 0
    && !loader_change
}

/// The plan the dialog shows and the cache stores. A plan that needs a
/// reinstall is never a fast forward.
pub(super) fn plan_of(origin: &InstanceOrigin, prepared: PlannedRun) -> UpdatePlan {
  UpdatePlan {
    from_version_id: origin.version_id.clone(),
    to_version_id: prepared.version_id.clone(),
    to_label: prepared.label.clone(),
    fast_forward: !prepared.reinstall_required
      && !prepared.restore_components
      && fast_forward(
        prepared
          .diff
          .changes
          .iter()
          .chain(&prepared.diff.auto_merged),
        prepared.diff.conflicts.len(),
        prepared.loader_change.is_some(),
      ),
    changes: prepared.diff.changes,
    conflicts: prepared.diff.conflicts,
    auto_merged: prepared.diff.auto_merged,
    loader_change: prepared.loader_change,
    component_changes: prepared.component_changes,
    reinstall_required: prepared.reinstall_required,
    restore_components: prepared.restore_components,
    plan_hash: prepared.plan_hash,
    new_optional: prepared.new_optional,
  }
}

/// Everything `install_campus_modpack` needs from one fetch of the version
/// detail: the plan it shows in the log, and the plan the apply runs. An
/// install answers every conflict with the remote side, so the plan the
/// dialog would show is never built; both are computed once, from the same
/// remote, and the apply below never asks the platform again.
pub(super) struct InstallPlan {
  pub(super) resolution: optional::Resolution,
  pub(super) plan: UpdatePlan,
  pub(super) prepared: Prepared,
  pub(super) remote: RemoteModpack,
}

/// Compare the newest version against the fresh instance and compute the
/// apply's plan in one pass. The baseline is empty, so every shipped file is
/// an addition and every file in the way is answered with the remote side;
/// the conflict and merge steps of `plan_prepared` can never fire, which is
/// what makes one comparison enough. Locating the shipped files in the packs
/// starts the moment the manifest arrives and runs while the instance is
/// hashed; `apply` reuses what it located.
pub(super) async fn plan_fresh_install(
  app: &AppHandle,
  target: &Target,
  reporter: &AppEnv,
) -> USTBLResult<InstallPlan> {
  debug_assert!(is_fresh(&target.origin));
  let details_started = Instant::now();
  let install_target = load_campus_install_record(&target.root)
    .and_then(|record| record.target)
    .filter(|_| {
      matches!(
        target.origin.platform,
        OriginPlatform::Modrinth | OriginPlatform::CurseForge | OriginPlatform::Local
      )
    });
  let latest = if let Some(install_target) = install_target {
    latest_from_install_target(install_target)
  } else {
    // The listing answers first, so a line that disappeared between the
    // install click and here says so before the version detail is fetched.
    match light_check(app, target).await? {
      LightCheck::Available { .. } => {}
      LightCheck::UpToDate => return Err(InstanceError::ModpackUpdateStale.into()),
      LightCheck::LineGone | LightCheck::ProjectGone => {
        return Err(InstanceError::ModpackUpdateLineGone.into());
      }
    }
    resolve_latest_for_plan(app, target).await?
  };
  log::info!(
    "modpack install version located: instance={} elapsed_ms={}",
    target.instance.id,
    details_started.elapsed().as_millis()
  );
  let baseline = ModpackBaseline::build(
    &target.origin,
    BaselineLoader {
      loader_type: target.instance.mod_loader.loader_type,
      version: target.instance.mod_loader.version.clone(),
    },
    Vec::new(),
  );
  let mut remote = resolve_remote(
    app,
    &target.origin,
    &target.root,
    &target.instance.name,
    &latest,
  )
  .await?;
  // What the player picked in the install dialog was stored with the install.
  let resolution = optional::select(&mut remote, &target.root, &baseline, &[]);
  log::info!(
    "modpack install details: instance={} version={} elapsed_ms={}",
    target.instance.id,
    remote.version_id,
    details_started.elapsed().as_millis()
  );
  if requires_reinstall(&baseline, &remote, true) {
    let plan = UpdatePlan {
      from_version_id: target.origin.version_id.clone(),
      to_version_id: remote.version_id.clone(),
      to_label: remote.label.clone(),
      changes: Vec::new(),
      conflicts: Vec::new(),
      auto_merged: Vec::new(),
      loader_change: None,
      component_changes: component_changes(&baseline, &remote),
      reinstall_required: true,
      restore_components: false,
      fast_forward: false,
      plan_hash: String::new(),
      new_optional: Vec::new(),
    };
    return Ok(InstallPlan {
      resolution,
      plan,
      prepared: Prepared {
        diff: Diff::default(),
        plan_hash: String::new(),
        merged_contents: BTreeMap::new(),
        conflict_sources: BTreeMap::new(),
        restored_locals: BTreeMap::new(),
        next_baseline: Vec::new(),
        variants: BTreeMap::new(),
        prune_dirs: BTreeMap::new(),
        ignores: super::super::ignores::Ignores::default(),
        ignores_on_disk: super::super::ignores::Ignores::default(),
        restore_components: false,
      },
      remote,
    });
  }
  // The manifest names every file the install writes; locating them can run
  // while the instance is hashed and compared. The fetch reuses what the
  // sessions located here. When the comparison wins, the wait for the locate
  // is the locating stage.
  let wanted = {
    let shipped: Vec<&super::super::remote::RemoteFile> = remote
      .files
      .iter()
      .chain(
        remote
          .component_pack
          .as_ref()
          .into_iter()
          .flat_map(|pack| pack.files.iter()),
      )
      .collect();
    pack_wanted(&shipped)
  };
  let locating = async move {
    for (session, wanted) in wanted {
      session.prepare(&wanted).await.map_err(wrap_locate)?;
    }
    Ok::<_, crate::error::USTBLError>(())
  };
  let planning = async {
    let started = Instant::now();
    let compared = compare(&target.root, &baseline, &remote).await?;
    if !compared.both_variants.is_empty() {
      log::info!(
        "modpack install refused: instance={} both variants on disk: {}",
        target.instance.id,
        compared.both_variants.join(", "),
      );
      return Err(InstanceError::ModpackUpdateBothVariants.into());
    }
    let prepared = finish(compared, &target.root, &remote, &BTreeMap::new())?;
    log::info!(
      "modpack install compare: instance={} elapsed_ms={}",
      target.instance.id,
      started.elapsed().as_millis()
    );
    reporter.progress(Stage::Locating);
    Ok::<_, crate::error::USTBLError>(prepared)
  };
  let (prepared, ()) = tokio::try_join!(planning, locating)?;
  let loader_change = compute_loader_change(&baseline.loader, &remote.loader);
  let plan = UpdatePlan {
    from_version_id: target.origin.version_id.clone(),
    to_version_id: remote.version_id.clone(),
    to_label: remote.label.clone(),
    fast_forward: !prepared.restore_components
      && fast_forward(
        prepared
          .diff
          .changes
          .iter()
          .chain(&prepared.diff.auto_merged),
        prepared.diff.conflicts.len(),
        loader_change.is_some(),
      ),
    changes: prepared.diff.changes.clone(),
    conflicts: prepared.diff.conflicts.clone(),
    auto_merged: prepared.diff.auto_merged.clone(),
    loader_change,
    component_changes: component_changes(&baseline, &remote),
    reinstall_required: false,
    restore_components: prepared.restore_components,
    plan_hash: prepared.plan_hash.clone(),
    new_optional: Vec::new(),
  };
  Ok(InstallPlan {
    resolution,
    plan,
    prepared,
    remote,
  })
}

/// Fetch the installed version's copy of conflicting text files whose cached
/// base is missing, so the conflict can be resolved block by block. Campus
/// packs only; best effort, a failure leaves whole-file choices. Returns
/// whether anything was actually recovered.
pub(super) async fn recover_base_copies(
  app: &AppHandle,
  target: &Target,
  baseline: &ModpackBaseline,
  conflicts: &[Conflict],
) -> bool {
  use crate::instance::helpers::modpack::base_store;
  use crate::instance::models::misc::OriginPlatform;
  if target.origin.platform != OriginPlatform::Campus || is_fresh(&target.origin) {
    return false;
  }
  let wanted: Vec<_> = baseline
    .files
    .iter()
    .filter(|file| {
      text::is_text_path(&file.path, &[])
        && conflicts.iter().any(|c| c.path == file.path)
        && base_store::load(&target.root, &file.sha1)
          .ok()
          .flatten()
          .is_none()
    })
    .collect();
  if wanted.is_empty() {
    return false;
  }
  let attempt = async {
    let remote = super::super::sources::campus_base_remote(
      app,
      &target.origin,
      &target.root,
      &target.instance.name,
    )
    .await?;
    let env = AppEnv {
      app: app.clone(),
      instance_id: target.instance.id.clone(),
      label: remote.label.clone(),
      loader: remote.loader.clone(),
      loader_install_pending: AtomicBool::new(false),
      started: Instant::now(),
      tasks: None,
    };
    let preview = target
      .root
      .join(super::super::remote::UPDATE_DIR)
      .join(format!("base-recovery-{}", uuid::Uuid::new_v4()));
    let files: Vec<_> = remote
      .files
      .iter()
      .filter(|f| {
        wanted
          .iter()
          .any(|b| b.path == f.path && b.sha1 == f.key.sha1)
      })
      .collect();
    let recovered = async {
      let mut recovered = false;
      ensure_update_path(&target.root, &preview)?;
      env.progress(Stage::Locating);
      prepare_packs(&files).await?;
      let contents = read_remote_files(&env, &preview, &files).await?;
      for (file, bytes) in files.into_iter().zip(contents) {
        if let Some(base) = wanted.iter().find(|b| b.path == file.path) {
          base_store::store(&target.root, base, &bytes)?;
          recovered = true;
        }
      }
      Ok::<_, crate::error::USTBLError>(recovered)
    }
    .await;
    if ensure_update_path(&target.root, &preview).is_ok() {
      let _ = tokio::fs::remove_dir_all(preview).await;
    }
    recovered
  }
  .await;
  match attempt {
    Ok(recovered) => recovered,
    Err(error) => {
      log::warn!("cannot recover modpack text baseline: {error:?}");
      false
    }
  }
}

/// A merge keeps the local line endings. When nothing of the local side is
/// left, write the published bytes instead: the file then matches the new
/// baseline and the local scan does not report it as changed.
pub(super) fn remote_if_equivalent(path: &str, merged: Vec<u8>, remote: &[u8]) -> Vec<u8> {
  match (
    text::normalize_text(path, &merged),
    text::normalize_text(path, remote),
  ) {
    (Some(merged_text), Some(remote_text)) if merged_text == remote_text => remote.to_vec(),
    _ => merged,
  }
}

/// Describe how each conflict was answered, for the apply log: the whole
/// file, single blocks (`path#index`), or the default (take the new version).
pub(in crate::instance::modpack_update) fn describe_conflict_resolutions(
  diff: &super::super::diff::Diff,
  choices: &BTreeMap<String, ConflictChoice>,
) -> Vec<String> {
  let mut described = Vec::new();
  for conflict in &diff.conflicts {
    if conflict.hunks.is_empty() {
      let choice = choices.get(&conflict.path).copied().unwrap_or_default();
      described.push(format!("{}:file={choice:?}", conflict.path));
    } else {
      let selected: Vec<String> = (0..conflict.hunks.len())
        .map(|index| {
          let choice = choices
            .get(&format!("{}#{index}", conflict.path))
            .copied()
            .unwrap_or_default();
          format!("#{index}={choice:?}")
        })
        .collect();
      described.push(format!("{}:hunks[{}]", conflict.path, selected.join(",")));
    }
  }
  described
}

pub(in crate::instance::modpack_update) fn selected_hunk_contents(
  prepared: &super::super::plan::Prepared,
  choices: &mut BTreeMap<String, ConflictChoice>,
) -> USTBLResult<BTreeMap<String, Vec<u8>>> {
  let mut result = prepared.merged_contents.clone();
  for conflict in &prepared.diff.conflicts {
    if conflict.hunks.is_empty() && choices.get(&conflict.path) == Some(&ConflictChoice::KeepLocal)
    {
      if let Some(bytes) = prepared.restored_locals.get(&conflict.path) {
        result.insert(conflict.path.clone(), bytes.clone());
      }
    }
  }
  for (path, (base, local, remote)) in &prepared.conflict_sources {
    let hunk_count = prepared
      .diff
      .conflicts
      .iter()
      .find(|conflict| conflict.path == *path)
      .map(|conflict| conflict.hunks.len())
      .unwrap_or(0);
    let selected: Vec<usize> = (0..)
      .take(hunk_count)
      .filter(|index| choices.get(&format!("{path}#{index}")) != Some(&ConflictChoice::KeepLocal))
      .collect();
    if hunk_count == 0 {
      continue;
    }
    choices.insert(path.clone(), ConflictChoice::TakeRemote);
    let merged = merge_with_choices(path, base, local, remote, &selected)
      .map_err(|_| InstanceError::ModpackUpdateMergeInvalid)?;
    result.insert(path.clone(), remote_if_equivalent(path, merged, remote));
  }
  Ok(result)
}

pub(super) async fn materialize_text_candidates(
  app: &AppHandle,
  target: &Target,
  remote: &super::super::remote::RemoteModpack,
  conflicts: &[Conflict],
) -> USTBLResult<BTreeMap<String, Vec<u8>>> {
  let wanted: BTreeMap<_, _> = conflicts
    .iter()
    .filter(|conflict| {
      conflict.kind == super::super::diff::ConflictKind::ModifiedLocallyChangedRemotely
        && text::is_text_path(&conflict.path, &[])
    })
    .map(|conflict| (conflict.path.as_str(), conflict))
    .collect();
  if wanted.is_empty() {
    return Ok(BTreeMap::new());
  }
  let env = AppEnv {
    app: app.clone(),
    instance_id: target.instance.id.clone(),
    label: remote.label.clone(),
    loader: remote.loader.clone(),
    loader_install_pending: AtomicBool::new(false),
    started: Instant::now(),
    tasks: None,
  };
  let preview = target
    .root
    .join(super::super::remote::UPDATE_DIR)
    .join("remote-preview");
  ensure_update_path(&target.root, &preview)?;
  let _ = tokio::fs::remove_dir_all(&preview).await;
  let mut result = BTreeMap::new();
  let candidates: Vec<_> = remote
    .files
    .iter()
    .filter(|file| wanted.contains_key(file.path.as_str()))
    .collect();
  env.progress(Stage::Locating);
  prepare_packs(&candidates).await?;
  // A file over the text limit never qualifies, so it is not fetched at all.
  let fetchable: Vec<_> = candidates
    .into_iter()
    .filter(|file| file.key.size <= text::MAX_TEXT_SIZE as u64)
    .collect();
  ensure_update_path(&target.root, &preview)?;
  let contents = read_remote_files(&env, &preview, &fetchable).await;
  if ensure_update_path(&target.root, &preview).is_ok() {
    let _ = tokio::fs::remove_dir_all(&preview).await;
  }
  for (file, bytes) in fetchable.into_iter().zip(contents?) {
    if text::is_text_path(&file.path, &bytes) {
      result.insert(file.path.clone(), bytes);
    }
  }
  Ok(result)
}

/// Apply the plan the player confirmed. `choices` answers conflicts by path;
/// anything unanswered takes the new version.
#[tauri::command]
pub async fn apply_modpack_update(
  app: AppHandle,
  instance_id: String,
  plan_hash: String,
  choices: BTreeMap<String, ConflictChoice>,
  optional_choice: Option<Vec<String>>,
) -> USTBLResult<UpdateStarted> {
  let optional_choice = normalized_choice(optional_choice);
  let target = update_target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  let guard = PlanGuard::acquire(&target.root)?;
  let control = InstallControlGuard::register_update(&instance_id);
  if has_campus_install(&target.root) {
    return Err(InstanceError::ModpackInstallInterrupted.into());
  }
  ensure_not_running(&app, &instance_id)?;
  let tasks =
    CampusInstallTasks::register_kind(&app, &instance_id, target.instance.shown_name(), true);
  let monitor = app.state::<Pin<Box<TaskMonitor>>>();
  monitor.register_modpack_update_group(
    &instance_id,
    &tasks.group,
    &tasks.all().into_iter().cloned().collect::<Vec<_>>(),
  );
  let group = tasks.group.clone();
  let anchor = tasks.applying.read().unwrap().desc.task_id;
  let app_for_job = app.clone();
  let group_for_job = group.clone();
  let (start, ready) = tokio::sync::oneshot::channel::<()>();
  let job = tauri::async_runtime::spawn(async move {
    let _guard = guard;
    if ready.await.is_err() {
      return;
    }
    let mut result = map_operation_timeout(
      &control.control,
      InstanceError::ModpackUpdateTaskFailed,
      run_modpack_update_task(apply_modpack_update_inner(
        app_for_job.clone(),
        instance_id.clone(),
        plan_hash.clone(),
        choices,
        optional_choice,
        tasks.clone(),
      ))
      .await,
    );
    if result.is_err() {
      log::warn!("modpack update failed: {:?}", result.as_ref().err());
      // An unwound worker may have left a journal. Recover it before releasing
      // the plan claim, just as the next opening of the dialog would do.
      if let Err(error) = recover_checked(&target.root, || {
        ensure_not_running(&app_for_job, &instance_id)
      }) {
        log::warn!("modpack update recovery failed: {error:?}");
        result = Err(error);
      }
      refresh_and_update_instances(&app_for_job, false).await;
    }
    plan_cache::clear_plan_cache(&target.root);
    tasks.finish(result.as_ref().err().map(|error| error.0.as_str()));
    app_for_job
      .state::<Pin<Box<TaskMonitor>>>()
      .finish_job_group(&group_for_job, anchor, result.is_ok());
    drop(_guard);
    let (outcome, error) = match result {
      Ok(outcome) => (Some(outcome), None),
      Err(error) => (None, Some(error.0)),
    };
    let _ = app_for_job.emit_to(
      "main",
      "modpack-update:finished",
      ModpackUpdateFinished {
        instance_id,
        instance_name: target.instance.shown_name().to_string(),
        group: group_for_job,
        plan_hash,
        outcome,
        error,
      },
    );
  });
  monitor.bind_job(anchor, job);
  let _ = start.send(());
  Ok(UpdateStarted { group })
}

pub(super) async fn run_modpack_update_task(
  task: impl std::future::Future<Output = USTBLResult<UpdateOutcome>> + Send + 'static,
) -> USTBLResult<UpdateOutcome> {
  tokio::spawn(task).await.map_err(|error| {
    log::warn!("modpack update task terminated: {error:?}");
    crate::error::USTBLError::from(InstanceError::ModpackUpdateTaskFailed)
  })?
}

pub(super) async fn apply_modpack_update_inner(
  app: AppHandle,
  instance_id: String,
  plan_hash: String,
  choices: BTreeMap<String, ConflictChoice>,
  optional_choice: Vec<String>,
  tasks: CampusInstallTasks,
) -> USTBLResult<UpdateOutcome> {
  // What the player answered, before anything is checked: a Stale answer
  // below must not take the record of the choices with it. Paths, hunk
  // indexes and sides only; never file contents.
  {
    let received: Vec<String> = choices
      .iter()
      .map(|(key, choice)| format!("{key}={choice:?}"))
      .collect();
    log::info!(
      "modpack update apply: instance={instance_id} plan_hash={plan_hash} choices=[{}]",
      received.join(","),
    );
  }
  crate::instance::modpack_publish::commands::settle_adoption(&app, &instance_id).await?;
  let target = update_target(&app, &instance_id)?.ok_or(InstanceError::ModpackUpdateUnsupported)?;
  ensure_not_running(&app, &instance_id)?;
  let mut reporter = AppEnv::preparing(&app, &target);
  reporter.tasks = Some(tasks);
  reporter.progress(Stage::Preparing);
  let baseline = load_baseline(&target).await?;
  recover_checked(&target.root, || ensure_not_running(&app, &instance_id))?;
  let latest = until_install_cancelled(&instance_id, newest_version(&app, &target))
    .await?
    .ok_or(InstanceError::ModpackUpdateStale)?;
  let mut remote = until_install_cancelled(
    &instance_id,
    resolve_remote(
      &app,
      &target.origin,
      &target.root,
      &target.instance.name,
      &latest,
    ),
  )
  .await?;
  let resolution = optional::select(&mut remote, &target.root, &baseline, &optional_choice);
  let fresh = is_fresh(&target.origin);
  let action = component_action(&baseline, &remote, fresh);
  if action == ComponentAction::Reinstall {
    return Err(InstanceError::ModpackUpdateReinstallRequired.into());
  }
  // A fresh instance has no chain yet, and a version whose component pack
  // differs from the recorded one changes it: the engine rebuilds the profile
  // from the version's own pack instead of switching the loader.
  let restore_components = action == ComponentAction::Restore;
  let component_fingerprint = next_component_fingerprint(&baseline, &remote, action);
  let components = if restore_components {
    remote.components.clone()
  } else {
    baseline.component_refs()
  };
  let compared =
    until_install_cancelled(&instance_id, compare(&target.root, &baseline, &remote)).await?;
  if !compared.both_variants.is_empty() {
    log::info!(
      "modpack update apply refused: instance={instance_id} both variants on disk: {}",
      compared.both_variants.join(", "),
    );
    return Err(InstanceError::ModpackUpdateBothVariants.into());
  }
  let recovered_bases = until_install_cancelled(&instance_id, async {
    Ok::<_, crate::error::USTBLError>(
      recover_base_copies(&app, &target, &baseline, &compared.diff.conflicts).await,
    )
  })
  .await?;
  let compared = if recovered_bases {
    let again =
      until_install_cancelled(&instance_id, compare(&target.root, &baseline, &remote)).await?;
    if !again.both_variants.is_empty() {
      return Err(InstanceError::ModpackUpdateBothVariants.into());
    }
    again
  } else {
    compared
  };
  let remote_contents = until_install_cancelled(
    &instance_id,
    materialize_text_candidates(&app, &target, &remote, &compared.diff.conflicts),
  )
  .await?;
  // The new text bytes fetched for the merge; `apply` caches them so a file
  // that ends up differing from the new version (merged, or kept local) still
  // has a base to diff against. Text files only; `store` re-validates.
  let base_texts = remote_contents.clone();
  let prepared = finish(compared, &target.root, &remote, &remote_contents)?;
  if prepared.plan_hash != plan_hash {
    let confirmed = until_install_cancelled(&instance_id, async {
      Ok::<_, crate::error::USTBLError>(
        preview_was_confirmed(
          &app,
          &target,
          &baseline,
          &latest,
          &prepared,
          &plan_hash,
          fresh,
          &optional_choice,
        )
        .await,
      )
    })
    .await?;
    if !confirmed {
      // The cached plan the player looked at describes another state; drop it
      // so a retry re-plans instead of serving it again.
      plan_cache::clear_plan_cache(&target.root);
      log::info!(
        "modpack update apply stale: instance={instance_id} confirmed plan_hash={plan_hash} current plan_hash={}",
        prepared.plan_hash,
      );
      return Err(InstanceError::ModpackUpdateStale.into());
    }
  }

  let env = AppEnv {
    app: app.clone(),
    instance_id: instance_id.clone(),
    label: remote.label.clone(),
    loader: remote.loader.clone(),
    loader_install_pending: AtomicBool::new(false),
    started: reporter.started,
    tasks: reporter.tasks,
  };
  let version_id = remote.version_id.clone();
  let mut apply_choices = choices.clone();
  let merged_contents = selected_hunk_contents(&prepared, &mut apply_choices)?;
  // How every conflict was settled. Paths, hunk indexes and sides only.
  log::info!(
    "modpack update apply resolutions: instance={instance_id} plan_hash={plan_hash} resolutions=[{}]",
    describe_conflict_resolutions(&prepared.diff, &apply_choices).join(","),
  );
  let ignores = super::super::ignores::plan_update(&target.root, &prepared, &remote);
  let recommendation = super::super::memory::Recommendation::of(&remote);
  let remote_optional = remote.optional.clone();
  let result = apply(
    &env,
    UpdateRequest {
      root: target.root.clone(),
      instance_name: target.instance.name.clone(),
      operations: resolve(&prepared, &apply_choices),
      remote,
      origin: target.origin.clone(),
      previous_loader: baseline.loader.clone(),
      components,
      component_fingerprint,
      restore_components,
      merged_contents,
      base_texts,
      next_baseline: prepared.next_baseline.clone(),
      ignores,
      optional: Some(resolution.record(&remote_optional)),
      // The staging record carries the hash of the plan that is applied; for a
      // confirmed preview that is the full plan's, not the previewed one.
      plan_hash: prepared.plan_hash.clone(),
    },
  )
  .await;
  // The supervisor refreshes memory on every error, including preparation and
  // panic failures, and consumes the preview while it still holds PlanGuard.
  result?;
  local_update::clear_target(&target.root);
  recommendation.record(&target.root, &target.instance.name);
  Ok(UpdateOutcome {
    version_id,
    loader_install_pending: env.loader_install_pending.load(Ordering::SeqCst),
  })
}

/// Whether a plan hash that differs from the full plan's is the hash of a
/// preview of this very state: a preview names the files it did not read with
/// stand-in keys, so its hash can never equal the full plan's. Only a platform
/// archive already on disk can settle it.
pub(super) async fn preview_was_confirmed(
  app: &AppHandle,
  target: &Target,
  baseline: &ModpackBaseline,
  latest: &LatestVersion,
  full: &super::super::plan::Prepared,
  confirmed: &str,
  fresh: bool,
  optional_choice: &[String],
) -> bool {
  if fresh {
    return false;
  }
  let Some(archive) = super::super::sources::downloaded_archive(&target.root, latest) else {
    return false;
  };
  let facts = async {
    let file = std::fs::File::open(&archive)?;
    let manifest = crate::instance::helpers::modpack::misc::parse_platform_manifest(&file)?;
    super::super::sources::archive_facts(app, &manifest, &target.root, &target.origin).await
  };
  let facts = match facts.await {
    Ok(facts) => facts,
    Err(error) => {
      log::info!("modpack update: archive facts unavailable for the preview check: {error:?}");
      return false;
    }
  };
  let full_loader_change = compute_loader_change(&baseline.loader, &facts.loader);
  super::super::preview::accepts(
    facts,
    latest,
    &archive,
    &target.root,
    &target.instance.name,
    baseline,
    fresh,
    optional_choice,
    confirmed,
    full,
    &full_loader_change,
  )
  .await
}

/// Undo or finish an update that was interrupted. Returns whether anything
/// had to be done.
#[tauri::command]
pub async fn recover_modpack_update(app: AppHandle, instance_id: String) -> USTBLResult<bool> {
  let instance = current_instance(&app, &instance_id)?;
  let root = instance.version_path.clone();
  // A preview left running by a closed dialog is cancelled, not reported as
  // busy: the dialog is about to start a new one.
  let guard = acquire_over_preview(&root, Some(&instance_id), false).await?;
  let check_app = app.clone();
  let outcome = tokio::task::spawn_blocking({
    let root = root.clone();
    move || {
      let _guard = guard;
      recover_checked(&root, || ensure_not_running(&check_app, &instance_id))
    }
  })
  .await
  .map_err(|e| crate::error::USTBLError(e.to_string()))??;
  if outcome == Recovery::RolledBack {
    refresh_and_update_instances(&app, false).await;
  }
  if outcome != Recovery::Nothing {
    plan_cache::clear_plan_cache(&root);
  }
  Ok(outcome != Recovery::Nothing)
}
