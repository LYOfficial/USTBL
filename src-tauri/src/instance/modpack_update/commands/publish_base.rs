//! Restoring the installed base of a publishing instance.

use super::*;

pub async fn recover_publish_base(
  app: &AppHandle,
  instance: &Instance,
  project: &str,
  version_id: &str,
  path: &str,
  sha1: &str,
) -> USTBLResult<Option<()>> {
  if !text::is_text_path(path, &[]) || sha1.len() != 40 {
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
  let local_size = [
    instance.version_path.join(path),
    instance
      .version_path
      .join(format!("{path}{}", super::super::diff::DISABLED_SUFFIX)),
  ]
  .iter()
  .find_map(|file| std::fs::metadata(file).ok().map(|meta| meta.len()));
  let candidates: Vec<_> = remote
    .files
    .iter()
    .map(
      |file| super::super::super::modpack_publish::changes::PublishBaseCandidate {
        path: file.path.clone(),
        sha1: file.key.sha1.clone(),
        size: file.key.size,
      },
    )
    .collect();
  let Some(index) = super::super::super::modpack_publish::changes::select_publish_base(
    false,
    path,
    sha1,
    local_size,
    &candidates,
  ) else {
    return Ok(None);
  };
  let file = &remote.files[index];
  let env = AppEnv::preparing(
    app,
    &Target {
      instance: instance.clone(),
      origin,
      root: instance.version_path.clone(),
    },
  );
  prepare_packs(std::slice::from_ref(&file)).await?;
  let preview = instance
    .version_path
    .join(super::super::remote::UPDATE_DIR)
    .join(format!("publish-diff-{}", uuid::Uuid::new_v4()));
  ensure_update_path(&instance.version_path, &preview)?;
  let dest = preview.join(path);
  let result = materialize_remote_file(&env, dest.clone(), file).await;
  if result.is_ok() {
    let bytes = tokio::fs::read(&dest)
      .await
      .at_in(&dest, &instance.version_path)
      .map_err(crate::error::USTBLError::from)?;
    let baseline = crate::instance::helpers::modpack::baseline::BaselineFile::managed(
      path,
      file.key.clone(),
      file.disabled,
    );
    crate::instance::helpers::modpack::base_store::store(&instance.version_path, &baseline, &bytes)
      .map_err(crate::error::USTBLError::from)?;
  }
  if ensure_update_path(&instance.version_path, &preview).is_ok() {
    let _ = tokio::fs::remove_dir_all(preview).await;
  }
  result.map(|_| Some(()))
}
