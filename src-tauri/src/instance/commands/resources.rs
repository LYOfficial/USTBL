//! Copying and moving resource files into instances.

use super::*;

pub(super) const MAX_RESOURCE_ZIP_BYTES: u64 = 4 * 1024 * 1024 * 1024;

pub(super) const MAX_RESOURCE_ZIP_ENTRIES: usize = 50_000;

pub(super) fn extract_zip_bounded(
  archive: &mut ZipArchive<fs::File>,
  dest_path: &Path,
  max_bytes: u64,
  max_entries: usize,
) -> std::io::Result<()> {
  if archive.len() > max_entries {
    return Err(std::io::Error::new(
      std::io::ErrorKind::InvalidData,
      "archive exceeds entry count limit",
    ));
  }
  let mut total_written: u64 = 0;
  for index in 0..archive.len() {
    let entry = archive
      .by_index(index)
      .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    if entry.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000) {
      return Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "archive contains symbolic link",
      ));
    }
    let relative = entry.enclosed_name().ok_or_else(|| {
      std::io::Error::new(std::io::ErrorKind::InvalidData, "unsafe archive entry path")
    })?;
    let output = dest_path.join(relative);
    if entry.is_dir() {
      fs::create_dir_all(&output)?;
      continue;
    }
    if let Some(parent) = output.parent() {
      fs::create_dir_all(parent)?;
    }
    let remaining = max_bytes.saturating_sub(total_written);
    let mut limited = std::io::Read::take(entry, remaining.saturating_add(1));
    let mut out_file = fs::File::create(&output)?;
    let written = std::io::copy(&mut limited, &mut out_file)?;
    total_written = total_written.saturating_add(written);
    if total_written > max_bytes {
      return Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "archive exceeds extracted size limit",
      ));
    }
  }
  Ok(())
}

#[tauri::command]
pub fn copy_resource_to_instances(
  app: AppHandle,
  src_file_path: String,
  tgt_inst_ids: Vec<String>,
  tgt_dir_type: InstanceSubdirType,
  decompress: bool,
) -> USTBLResult<()> {
  let src_path = Path::new(&src_file_path);

  if src_path.is_file() {
    let file_name = src_path
      .file_name()
      .ok_or(InstanceError::InvalidSourcePath)?;

    for tgt_inst_id in tgt_inst_ids {
      let tgt_path = match get_instance_subdir_path_by_id(&app, &tgt_inst_id, &tgt_dir_type) {
        Some(path) => path,
        None => return Err(InstanceError::InstanceNotFoundByID.into()),
      };

      if !tgt_path.exists() {
        fs::create_dir_all(&tgt_path).map_err(|_| InstanceError::FolderCreationFailed)?;
      }

      if decompress {
        let base_name = src_path
          .extension()
          .and_then(|ext| if ext == "zip" { Some(()) } else { None })
          .and_then(|_| Path::new(file_name).file_stem())
          .unwrap_or(file_name);
        let dest_path = generate_unique_filename(&tgt_path, base_name);

        // extract zip
        let file = fs::File::open(src_path).map_err(|_| InstanceError::ZipFileProcessFailed)?;
        let mut archive = ZipArchive::new(file).map_err(|_| InstanceError::ZipFileProcessFailed)?;

        fs::create_dir_all(&dest_path).map_err(|_| InstanceError::FolderCreationFailed)?;

        extract_zip_bounded(
          &mut archive,
          &dest_path,
          MAX_RESOURCE_ZIP_BYTES,
          MAX_RESOURCE_ZIP_ENTRIES,
        )
        .map_err(|_| InstanceError::ZipFileProcessFailed)?;
      } else {
        let dest_path = generate_unique_filename(&tgt_path, file_name);
        fs::copy(&src_file_path, &dest_path).map_err(|_| InstanceError::FileCopyFailed)?;
      }
    }
  } else if src_path.is_dir() {
    for tgt_inst_id in tgt_inst_ids {
      let tgt_path = match get_instance_subdir_path_by_id(&app, &tgt_inst_id, &tgt_dir_type) {
        Some(path) => path,
        None => return Err(InstanceError::InstanceNotFoundByID.into()),
      };

      if !tgt_path.exists() {
        fs::create_dir_all(&tgt_path).map_err(|_| InstanceError::FolderCreationFailed)?;
      }

      let dest_path = generate_unique_filename(&tgt_path, src_path.file_name().unwrap());
      copy_whole_dir(src_path, &dest_path).map_err(|_| InstanceError::FileCopyFailed)?;
    }
  } else {
    return Err(InstanceError::InvalidSourcePath.into());
  }
  Ok(())
}

#[tauri::command]
pub fn move_resource_to_instance(
  app: AppHandle,
  src_file_path: String,
  tgt_inst_id: String,
  tgt_dir_type: InstanceSubdirType,
) -> USTBLResult<()> {
  let tgt_path = match get_instance_subdir_path_by_id(&app, &tgt_inst_id, &tgt_dir_type) {
    Some(path) => path,
    None => return Err(InstanceError::InstanceNotFoundByID.into()),
  };

  let src_path = Path::new(&src_file_path);
  if !src_path.is_dir() && !src_path.is_file() {
    return Err(InstanceError::InvalidSourcePath.into());
  }
  if !is_any_instance_subdir_direct_child(&app, &tgt_dir_type, src_path) {
    return Err(InstanceError::InvalidSourcePath.into());
  }

  let file_name = src_path
    .file_name()
    .ok_or(InstanceError::InvalidSourcePath)?;

  if !tgt_path.exists() {
    fs::create_dir_all(&tgt_path).map_err(|_| InstanceError::FolderCreationFailed)?;
  }

  let dest_path = generate_unique_filename(&tgt_path, file_name);
  fs::rename(&src_file_path, &dest_path).map_err(|_| InstanceError::FileMoveFailed)?;
  Ok(())
}
