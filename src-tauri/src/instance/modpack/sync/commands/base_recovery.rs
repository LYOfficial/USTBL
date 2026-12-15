//! Recovering missing campus text bases for update and publish comparisons.

use super::*;
use crate::instance::modpack::core::{base_store, baseline::BaselineFile};
use crate::instance::modpack::sync::remote::{RemoteFile, UPDATE_DIR};

pub async fn recover_publish_base(
  app: &AppHandle,
  instance: &Instance,
  project: &str,
  version_id: &str,
  path: &str,
  sha1: &str,
) -> USTBLResult<Option<()>> {
  if !text::is_text_path(path, &[]) || !crate::instance::modpack::core::keys::is_sha1(sha1) {
    return Ok(None);
  }
  let mut origin = instance.origin.clone().unwrap_or(InstanceOrigin {
    platform: OriginPlatform::Campus,
    project_id: project.to_string(),
    version_id: version_id.to_string(),
    game_version: instance.version.clone(),
    loader_type: instance.mod_loader.loader_type,
    follow: false,
    pack_format: None,
  });
  origin.project_id = project.to_string();
  origin.version_id = version_id.to_string();
  let remote =
    super::super::sources::campus_base_remote(app, &origin, &instance.version_path, &instance.name)
      .await?;
  let local_size =
    crate::instance::modpack::core::keys::resolve_disk_variant(&instance.version_path, path)
      .and_then(|file| std::fs::metadata(file).ok().map(|meta| meta.len()));
  let Some(file) = select_publish_base(path, sha1, local_size, &remote.files) else {
    return Ok(None);
  };
  let env = AppEnv::preparing(
    app,
    &Target {
      instance: instance.clone(),
      origin,
      root: instance.version_path.clone(),
    },
  );
  let base = BaselineFile::managed(path, file.key.clone(), file.disabled);
  materialize_base_copies(
    &env,
    &instance.version_path,
    BaseCopies::Publish { file, base: &base },
  )
  .await?;
  Ok(Some(()))
}

/// The publish caller only asks for recovery after checking the local store.
fn select_publish_base<'a>(
  path: &str,
  sha1: &str,
  local_size: Option<u64>,
  remote: &'a [RemoteFile],
) -> Option<&'a RemoteFile> {
  let limit = text::MAX_TEXT_SIZE as u64;
  if !text::is_text_path(path, &[]) || local_size.is_none_or(|size| size > limit) {
    return None;
  }
  remote.iter().find(|file| {
    file.path.eq_ignore_ascii_case(path)
      && file.key.sha1.eq_ignore_ascii_case(sha1)
      && file.key.size <= limit
  })
}

pub(super) enum BaseCopies<'a> {
  Update {
    files: &'a [&'a RemoteFile],
    wanted: &'a [&'a BaselineFile],
  },
  // Publish stages a single file under the requested spelling of its path.
  Publish {
    file: &'a RemoteFile,
    base: &'a BaselineFile,
  },
}

pub(super) async fn materialize_base_copies(
  env: &AppEnv,
  root: &Path,
  copies: BaseCopies<'_>,
) -> USTBLResult<bool> {
  let (prefix, files, wanted) = match &copies {
    BaseCopies::Update { files, wanted } => ("base-recovery", *files, *wanted),
    BaseCopies::Publish { file, base } => (
      "publish-diff",
      std::slice::from_ref(file),
      std::slice::from_ref(base),
    ),
  };
  let scratch = root
    .join(UPDATE_DIR)
    .join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
  // Update always cleans up. Publish cleans up after staging fails or all
  // bytes are stored, but propagates read/store errors before cleanup.
  let update = matches!(copies, BaseCopies::Update { .. });
  let mut cleanup = update;
  let result = async {
    if update {
      ensure_update_path(root, &scratch)?;
      env.progress(Stage::Locating);
    }
    prepare_packs(files).await?;
    let contents = if let BaseCopies::Publish { file, base } = copies {
      ensure_update_path(root, &scratch)?;
      let dest = scratch.join(&base.path);
      if let Err(error) = materialize_remote_file(env, dest.clone(), file).await {
        cleanup = true;
        return Err(error);
      }
      vec![tokio::fs::read(&dest).await.at_in(&dest, root)?]
    } else {
      read_remote_files(env, &scratch, files).await?
    };
    let mut recovered = false;
    for (file, bytes) in files.iter().zip(contents) {
      let base = match copies {
        BaseCopies::Publish { base, .. } => Some(base),
        BaseCopies::Update { .. } => wanted.iter().copied().find(|base| base.path == file.path),
      };
      if let Some(base) = base {
        base_store::store(root, base, &bytes)?;
        recovered = true;
      }
    }
    cleanup = true;
    Ok(recovered)
  }
  .await;
  if cleanup && ensure_update_path(root, &scratch).is_ok() {
    let _ = tokio::fs::remove_dir_all(scratch).await;
  }
  result
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::instance::modpack::core::keys::FileKey;
  use crate::instance::modpack::sync::remote::FileSource;

  fn candidate(path: &str, sha1: &str, size: u64) -> RemoteFile {
    RemoteFile {
      path: path.into(),
      key: FileKey {
        sha1: sha1.into(),
        size,
      },
      source: FileSource::Listed {
        entry: path.into(),
        exact: true,
      },
      disabled: false,
      once: false,
    }
  }

  #[test]
  fn publish_base_selection_skips_invalid_and_unsupported_local_inputs() {
    let sha1 = "a".repeat(40);
    let remote = [candidate("config/a.cfg", &sha1, 3)];
    assert!(select_publish_base("../a.cfg", &sha1, Some(3), &remote).is_none());
    assert!(select_publish_base("mods/a.jar", &sha1, Some(3), &remote).is_none());
    assert!(select_publish_base("config/a.cfg", &sha1, None, &remote).is_none());
    assert!(select_publish_base(
      "config/a.cfg",
      &sha1,
      Some(text::MAX_TEXT_SIZE as u64 + 1),
      &remote
    )
    .is_none());
  }

  #[test]
  fn publish_base_selection_skips_oversized_remote_files() {
    let sha1 = "a".repeat(40);
    let oversized = [candidate(
      "config/a.cfg",
      &sha1,
      text::MAX_TEXT_SIZE as u64 + 1,
    )];
    assert!(select_publish_base("config/a.cfg", &sha1, Some(3), &oversized).is_none());
  }

  #[test]
  fn publish_base_selection_requires_case_insensitive_path_and_matching_sha1() {
    let sha1 = "a".repeat(40);
    let remote = [candidate("Config/A.CFG", &sha1.to_uppercase(), 3)];
    let file = select_publish_base("config/a.cfg", &sha1, Some(3), &remote).unwrap();
    assert_eq!(file.path, "Config/A.CFG");
    assert!(select_publish_base("config/a.cfg", &"b".repeat(40), Some(3), &remote).is_none());
  }
}
