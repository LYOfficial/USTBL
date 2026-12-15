use crate::error::{USTBLError, USTBLResult};
use crate::IS_PORTABLE;
use regex::Regex;
use sha1::{Digest, Sha1};
use sha2::Sha256;
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::{fs, io};
use tauri::path::BaseDirectory;
use tauri::{AppHandle, Manager};
use zip::write::{ExtendedFileOptions, FileOptions};
use zip::{CompressionMethod, ZipWriter};

/// Reject ambiguous Windows paths on every host, not only when running on Windows.
pub fn safe_relative(path: &str) -> USTBLResult<&Path> {
  if path.is_empty()
    || path.contains(['\\', ':', '\0'])
    || path.starts_with('/')
    || path.split('/').any(|s| {
      s.is_empty()
        || s == ".."
        || s == "."
        || s.ends_with([' ', '.'])
        || matches!(
          s.split('.')
            .next()
            .unwrap_or("")
            .to_ascii_uppercase()
            .as_str(),
          "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
        )
    })
    || Path::new(path)
      .components()
      .any(|c| !matches!(c, std::path::Component::Normal(_)))
  {
    return Err(USTBLError(format!("unsafe relative path: {path}")));
  }
  Ok(Path::new(path))
}

pub fn is_plain_file_name(path: &Path) -> bool {
  if path
    .to_str()
    .is_none_or(|path| path.contains(['\\', ':', '\0']))
  {
    return false;
  }
  let mut components = path.components();
  matches!(components.next(), Some(std::path::Component::Normal(_)))
    && components.next().is_none()
    && path.file_name().is_some()
}

/// A single token that is safe to embed in a file name, such as a loader
/// version: no separators, drive colons, NUL or `..`.
pub fn is_safe_path_token(value: &str) -> bool {
  !value.is_empty()
    && value != "."
    && value != ".."
    && !value.contains("..")
    && !value.contains(['/', '\\', ':', '\0'])
}

/// A single file name of the plain character set component packs use:
/// ASCII letters, digits and `._-+`, and not `.` or `..`.
pub fn is_plain_name(name: &str) -> bool {
  !name.is_empty()
    && name != "."
    && name != ".."
    && name
      .chars()
      .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'))
}

fn same_component(left: &std::path::Component<'_>, right: &std::path::Component<'_>) -> bool {
  #[cfg(windows)]
  {
    left
      .as_os_str()
      .to_string_lossy()
      .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
  }
  #[cfg(not(windows))]
  {
    left == right
  }
}

fn canonical_path_eq(left: &Path, right: &Path) -> bool {
  let left = left.components().collect::<Vec<_>>();
  let right = right.components().collect::<Vec<_>>();
  left.len() == right.len()
    && left
      .iter()
      .zip(right.iter())
      .all(|(left, right)| same_component(left, right))
}

/// Canonicalizes both paths so links and junctions cannot escape the root.
pub fn path_within(root: &Path, path: &Path) -> bool {
  let (Ok(root), Ok(path)) = (fs::canonicalize(root), fs::canonicalize(path)) else {
    return false;
  };
  let root = root.components().collect::<Vec<_>>();
  let path = path.components().collect::<Vec<_>>();
  path.len() >= root.len()
    && root
      .iter()
      .zip(path.iter())
      .all(|(root, path)| same_component(root, path))
}

pub fn direct_child_within(root: &Path, path: &Path) -> bool {
  let (Ok(root), Ok(path)) = (fs::canonicalize(root), fs::canonicalize(path)) else {
    return false;
  };
  path
    .parent()
    .is_some_and(|parent| canonical_path_eq(&root, parent))
}

pub fn same_existing_path(left: &Path, right: &Path) -> bool {
  if left == right {
    return true;
  }
  let (Ok(left), Ok(right)) = (fs::canonicalize(left), fs::canonicalize(right)) else {
    return false;
  };
  canonical_path_eq(&left, &right)
}

/// Whether `path` itself is a symlink or junction. A missing path is not one;
/// any other metadata error is returned so callers fail closed.
pub fn is_reparse_point(path: &Path) -> io::Result<bool> {
  match fs::symlink_metadata(path) {
    Ok(metadata) => Ok(metadata.file_type().is_symlink()),
    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
    Err(error) => Err(error),
  }
}

/// Walk every component from the trusted `root` down to `path` and refuse any
/// reparse point, so a lexically safe path cannot be redirected outside `root`.
/// Missing trailing components are allowed for paths that are about to be
/// created; the trusted root itself is not revalidated.
pub fn ensure_no_reparse_point(root: &Path, path: &Path) -> io::Result<()> {
  let Ok(relative) = path.strip_prefix(root) else {
    return Err(io::Error::new(
      io::ErrorKind::InvalidData,
      format!("path outside the root: {}", path.display()),
    ));
  };
  let mut current = root.to_path_buf();
  for component in relative.components() {
    current.push(component);
    if is_reparse_point(&current)? {
      log::warn!(
        "Refused a path through a reparse point: {}",
        current.display()
      );
      return Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("reparse point in path: {}", current.display()),
      ));
    }
  }
  Ok(())
}

/// Recursively copies the contents of a source directory to a destination directory.
///
/// # Examples
///
/// ```rust
/// copy_whole_dir(src_path, &dest_path).map_err(|_| InstanceError::FileCopyFailed)?;
/// ```
pub fn copy_whole_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
  if !dst.exists() {
    fs::create_dir_all(dst)?;
  }

  for entry in fs::read_dir(src)? {
    let entry = entry?;
    let entry_path = entry.path();
    let metadata = fs::symlink_metadata(&entry_path)?;
    if metadata.file_type().is_symlink() {
      // Never follow symlinks or Windows junctions during recursive copy to
      // prevent cycle stack overflows and leaking files outside `src`.
      log::warn!("Skipping symlink during directory copy: {:?}", entry_path);
      continue;
    }
    let dest_path = dst.join(entry.file_name());

    if metadata.is_dir() {
      copy_whole_dir(&entry_path, &dest_path)?;
    } else if metadata.is_file() {
      fs::copy(&entry_path, &dest_path)?;
    }
  }
  Ok(())
}

/// Generates a unique filename in the specified directory.
///
/// If a file with the same name already exists, appends `" copy"`, `" copy 2"`, `" copy 3"`
/// and so on until a non-conflicting name is found.
///
/// # Examples
///
/// ```rust
/// let dest_path = generate_unique_filename(&tgt_path, base_name);
/// ```
pub fn generate_unique_filename(base_path: &Path, filename: &OsStr) -> PathBuf {
  let (name, extension) = split_filename(filename);
  let mut dest_path = base_path.join(filename);
  let mut counter = 1;

  while dest_path.exists() {
    let new_filename = format!(
      "{} copy{}",
      name,
      if counter > 1 {
        format!(" {}", counter)
      } else {
        String::new()
      }
    );

    let new_filename = if !extension.is_empty() {
      format!("{}.{}", new_filename, extension)
    } else {
      new_filename
    };

    dest_path = base_path.join(new_filename);
    counter += 1;
  }

  dest_path
}

/// Splits a filename into its base name and extension.
///
/// # Examples
///
/// ```rust
/// let (name, extension) = split_filename(filename);
/// ```
pub fn split_filename(filename: &OsStr) -> (String, String) {
  let filename_str = filename.to_string_lossy();
  if let Some(dot_index) = filename_str.rfind('.') {
    let name = filename_str[..dot_index].to_string();
    let extension = filename_str[dot_index + 1..].to_string();
    (name, extension)
  } else {
    (filename_str.to_string(), String::new())
  }
}

/// Extracts the file name or file stem from a given path string.
///
/// # Arguments
///
/// * `path_str` - A string slice representing the file path.
/// * `with_ext` - If true, returns the file name with extension; otherwise, returns only the file stem.
///
/// # Return
///
/// A `String` containing either the full file name or just the stem (without extension).
pub fn extract_filename(path_str: &str, with_ext: bool) -> String {
  let path = Path::new(path_str);
  if with_ext {
    path
      .file_name()
      .and_then(|name| name.to_str())
      .unwrap_or("")
      .to_string()
  } else {
    path
      .file_stem()
      .and_then(|stem| stem.to_str())
      .unwrap_or("")
      .to_string()
  }
}

/// Retrieves a list of subdirectories within a given path.
///
/// # Examples
///
/// ```rust
/// let sub_dirs = get_subdirectories(&directory).unwrap_or_default();
/// ```
pub fn get_subdirectories<P: AsRef<Path>>(path: P) -> USTBLResult<Vec<PathBuf>> {
  fs::read_dir(path)?
    .filter_map(|entry| match entry {
      Ok(entry) => {
        if let Ok(file_type) = entry.file_type() {
          if file_type.is_dir() {
            return Some(Ok(entry.path()));
          }
        }
        None
      }
      Err(e) => Some(Err(USTBLError(format!("Entry Error: {}", e)))),
    })
    .collect()
}

/// Retrieves a list of files within a given path that match a specified regular expression.
///
/// # Examples
///
/// ```rust
/// let mod_paths = get_files_with_regex(&mods_dir, &valid_extensions).unwrap_or_default();
/// ```
pub fn get_files_with_regex<P: AsRef<Path>>(path: P, pattern: &Regex) -> USTBLResult<Vec<PathBuf>> {
  let dir_entries = fs::read_dir(&path).map_err(|e| {
    let error_message = match e.kind() {
      io::ErrorKind::NotFound => "Path does not exist".to_string(),
      _ => format!("IO Error: {}", e),
    };
    USTBLError(error_message)
  })?;

  let mut matching_files = Vec::new();

  for entry in dir_entries {
    let entry = entry.map_err(|e| USTBLError(format!("Read Entry Error: {}", e)))?;
    let path = entry.path();

    if let Some(file_name) = path.file_name() {
      if let Some(file_name_str) = file_name.to_str() {
        if pattern.is_match(file_name_str) {
          matching_files.push(path);
        }
      }
    }
  }

  Ok(matching_files)
}

/// Retrieves the full filesystem path to an application resource, choosing between
/// the embedded `Resource` directory or the extracted `AppData` directory based on
/// whether the app is running in “portable” mode.
///
/// # Arguments
///
/// * `app`: Tauri AppHandle
/// * `relative_path`: The resource’s relative path
///
/// # Example
///
/// ```rust
/// let texture_path = get_app_resource(&app, "assets/skins/player.png")?;
/// println!("Texture will be loaded from: {:?}", texture_path);
/// ```
pub fn get_app_resource_filepath(
  app: &AppHandle,
  relative_path: &str,
) -> Result<PathBuf, io::Error> {
  let dir = if *IS_PORTABLE {
    BaseDirectory::AppData
  } else {
    BaseDirectory::Resource
  };

  app
    .path()
    .resolve(relative_path, dir)
    .map_err(io::Error::other)
}

/// Creates a cross-platform desktop shortcut that points to a URL (include deeplink).
///
/// Supports:
/// - Windows (`.url`) with `.ico` icon
/// - Linux (`.desktop`) with `.png` icon
/// - macOS (`.webloc`), icon not supported
///
/// If `icon_path` is `None`, a default icon is copied from the app's resources to `AppData`,
/// and used in the shortcut (except on macOS).
///
/// # Arguments
///
/// - `app`: Tauri AppHandle
/// - `name`: File name (without extension)
/// - `url`: Target deeplink or custom URL (e.g. `ustbl://...`)
/// - `icon_path`: Optional icon override
///
/// # Examples
///
/// ```rust
/// create_url_shortcut(
///     app,
///     "Add Auth Server".to_string(),
///     "ustbl://add-auth-server?url=https%3A%2F%2Fexample.com".to_string(),
///     None,
/// )?;
///
/// create_url_shortcut(
///     app,
///     "Launch".to_string(),
///     "ustbl://launch?id=OFFICIAL_DIR:1.20.1".to_string(),
///     Some(PathBuf::from("/path/to/custom/icon.png")),
/// )?;
/// ```
pub fn create_url_shortcut(
  app: &AppHandle,
  name: String,
  url: String,
  icon_path: Option<PathBuf>,
) -> USTBLResult<()> {
  let desktop = app
    .path()
    .desktop_dir()
    .map_err(|e| USTBLError(format!("Failed to get desktop path: {}", e)))?;

  #[cfg(target_os = "windows")]
  let shortcut_ext = "url";
  #[cfg(target_os = "macos")]
  let shortcut_ext = "command";
  // let shortcut_ext = "webloc";
  #[cfg(target_os = "linux")]
  let shortcut_ext = "desktop";

  let path = desktop.join(format!("{}.{}", name, shortcut_ext));

  // process icon, use USTBL icon as default (macOS webloc does not support icon)
  #[cfg(target_os = "macos")]
  {
    let _ = icon_path; // suppress unused warning of params
  }
  #[cfg(any(target_os = "windows", target_os = "linux"))]
  let final_icon_path: PathBuf = match icon_path {
    Some(path) => path,
    None => {
      // Use default icon from resources
      #[cfg(target_os = "windows")]
      let icon_name = "icon.ico";
      #[cfg(target_os = "linux")]
      let icon_name = "icon.png";

      let resource_icon = get_app_resource_filepath(app, &format!("assets/icons/{}", icon_name))
        .map_err(|e| USTBLError(format!("Failed to resolve resource icon: {}", e)))?;

      let appdata_icon = app
        .path()
        .resolve(icon_name, BaseDirectory::AppData)
        .map_err(|e| USTBLError(format!("Failed to resolve appdata icon path: {}", e)))?;

      fs::copy(&resource_icon, &appdata_icon)
        .map_err(|e| USTBLError(format!("Failed to copy default icon: {}", e)))?;

      appdata_icon
    }
  };

  // Platform-specific shortcut creation
  #[cfg(target_os = "windows")]
  {
    let icon_line = format!("IconFile={}", final_icon_path.to_string_lossy());
    let content = format!(
      "[InternetShortcut]\nURL={}\n{}\nIconIndex=0\n",
      url, icon_line
    );

    fs::write(&path, content).map_err(|e| USTBLError(e.to_string()))?;
  }

  // #[cfg(target_os = "macos")]
  // {
  //   use plist::{Dictionary, Value};

  //   let mut dict = Dictionary::new();
  //   dict.insert("URL".to_string(), Value::String(url.to_string()));
  //   let plist_value = Value::Dictionary(dict);

  //   let file = fs::File::create(&path).map_err(|e| USTBLError(e.to_string()))?;
  //   plist_value.to_writer_xml(file).map_err(|e| USTBLError(e.to_string()))?;
  // }

  #[cfg(target_os = "macos")]
  {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let content = format!("#!/bin/bash\nopen \"{}\"\n", url);

    let mut file = fs::File::create(&path).map_err(|e| USTBLError(e.to_string()))?;
    file
      .write_all(content.as_bytes())
      .map_err(|e| USTBLError(e.to_string()))?;

    let mut perms = file
      .metadata()
      .map_err(|e| USTBLError(e.to_string()))?
      .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).map_err(|e| USTBLError(e.to_string()))?;
  }

  #[cfg(target_os = "linux")]
  {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let icon_line = format!("Icon={}", final_icon_path.to_string_lossy());

    let content = format!(
      "[Desktop Entry]
Type=Application
Name={}
Exec=xdg-open {}
{}
Terminal=false
",
      name, url, icon_line
    );

    let mut file = fs::File::create(&path).map_err(|e| USTBLError(e.to_string()))?;
    file
      .write_all(content.as_bytes())
      .map_err(|e| USTBLError(e.to_string()))?;

    let mut perms = file
      .metadata()
      .map_err(|e| USTBLError(e.to_string()))?
      .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).map_err(|e| USTBLError(e.to_string()))?;
  }

  Ok(())
}

pub fn validate_sha1(dest_path: PathBuf, truth: String) -> USTBLResult<()> {
  let mut f = std::fs::File::options()
    .read(true)
    .create(false)
    .write(false)
    .open(&dest_path)
    .map_err(|e| {
      USTBLError(format!(
        "Failed to open file {}: {}",
        dest_path.display(),
        e
      ))
    })?;
  let mut hasher = Sha1::new();
  std::io::copy(&mut f, &mut hasher)
    .map_err(|e| USTBLError(format!("Failed to copy data for SHA1 validation: {}", e)))?;

  let sha1 = hex::encode(hasher.finalize());
  if sha1 != truth {
    Err(USTBLError(format!(
      "SHA1 mismatch for {}: expected {}, got {}",
      dest_path.display(),
      truth,
      sha1
    )))
  } else {
    Ok(())
  }
}

/// Calculates the SHA256 hash of a file.
///
/// # Parameters
/// - `path`: The file path to hash
///
/// # Returns
/// - `USTBLResult<String>`: The SHA256 hash as a hexadecimal string, or an error
pub fn calculate_sha256(path: &Path) -> USTBLResult<String> {
  match std::fs::File::open(path) {
    Ok(mut file) => {
      let mut hasher = Sha256::new();
      // Use an 8 KiB buffer as a common compromise between memory usage and I/O throughput.
      let mut buffer = [0; 8192];

      loop {
        match file.read(&mut buffer) {
          Ok(0) => break,
          Ok(n) => hasher.update(&buffer[..n]),
          Err(e) => {
            return Err(USTBLError(format!(
              "Error reading file {} for hashing: {}",
              path.display(),
              e
            )));
          }
        }
      }

      Ok(format!("{:x}", hasher.finalize()))
    }
    Err(e) => Err(USTBLError(format!(
      "Failed to open file {} for hashing: {}",
      path.display(),
      e
    ))),
  }
}

pub fn create_zip_from_dirs(paths: Vec<PathBuf>, zip_file_path: PathBuf) -> USTBLResult<String> {
  let zip_file = std::fs::File::create(&zip_file_path)
    .map_err(|e| USTBLError(format!("Failed to create zip file: {}", e)))?;
  let mut zip = ZipWriter::new(zip_file);
  let options = FileOptions::<ExtendedFileOptions>::default()
    .compression_method(CompressionMethod::Deflated)
    .unix_permissions(0o755);

  for path in paths {
    if path.is_file() {
      let file_name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
      zip.start_file(file_name, options.clone())?;
      let mut file = std::fs::File::open(&path)
        .map_err(|e| USTBLError(format!("Failed to open file {}: {}", path.display(), e)))?;
      std::io::copy(&mut file, &mut zip)
        .map_err(|e| USTBLError(format!("Failed to copy data to zip: {}", e)))?;
    }
  }

  zip
    .finish()
    .map_err(|e| USTBLError(format!("Failed to finalize zip file: {}", e)))?;

  Ok(zip_file_path.to_string_lossy().to_string())
}

/// Enum to define the permission operation
#[derive(Debug)]
pub enum PermissionOperation {
  Upgrade,
  #[cfg(any(target_os = "linux", target_os = "macos"))]
  Downgrade,
  #[cfg(any(target_os = "linux", target_os = "macos"))]
  Exact,
}

/// Modify file permissions for UNIX-like systems (Linux/macOS).
///
/// # Parameters:
/// - `path`: The path to the file whose permissions are being modified.
/// - `perm_mask`: The permission mask (e.g., `0o111` for execute permissions).
/// - `operation`: The operation to perform:
///     - `PermissionOperation::Upgrade` adds permissions if missing,
///     - `PermissionOperation::Downgrade` removes permissions if present,
///     - `PermissionOperation::Exact` sets the permissions exactly to the specified mask.
///
/// # Examples
/// ```rust
/// manage_permissions_unix("/path/to/your/file", 0o111, PermissionOperation::Upgrade)?;
/// manage_permissions_unix("/path/to/your/file", 0o111, PermissionOperation::Downgrade)?;
/// manage_permissions_unix("/path/to/your/file", 0o755, PermissionOperation::Exact)?;
/// ```
#[cfg(target_os = "windows")]
pub fn manage_permissions_unix<P>(
  path: P,
  perm_mask: u32,
  operation: PermissionOperation,
) -> USTBLResult<()>
where
  P: AsRef<Path>,
{
  // On Windows, simply return Ok(()) since no changes are made
  let _ = path;
  let _ = perm_mask;
  let _ = operation;
  Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn manage_permissions_unix<P>(
  path: P,
  perm_mask: u32,
  operation: PermissionOperation,
) -> USTBLResult<()>
where
  P: AsRef<Path>,
{
  use std::os::unix::fs::PermissionsExt;

  let metadata = fs::metadata(&path)?;
  let mut permissions = metadata.permissions();
  let current_mode = permissions.mode();

  match operation {
    PermissionOperation::Upgrade => {
      // "upgrade" operation: only add the permissions if they are missing
      if current_mode & perm_mask != perm_mask {
        let new_mode = current_mode | perm_mask;
        permissions.set_mode(new_mode);
        fs::set_permissions(&path, permissions)?;
        log::info!("Upgraded permissions for {}", path.as_ref().display());
      } else {
        log::info!("No upgrade needed for {}", path.as_ref().display());
      }
    }
    PermissionOperation::Downgrade => {
      // "downgrade" operation: only remove the permissions if they are present
      if current_mode & perm_mask != 0 {
        let new_mode = current_mode & !perm_mask; // Clear the respective permission
        permissions.set_mode(new_mode);
        fs::set_permissions(&path, permissions)?;
        log::info!("Downgraded permissions for {}", path.as_ref().display());
      } else {
        log::info!("No downgrade needed for {}", path.as_ref().display());
      }
    }
    PermissionOperation::Exact => {
      // "exact" operation: set the permissions exactly to the specified mask
      permissions.set_mode(perm_mask);
      fs::set_permissions(&path, permissions)?;
      log::info!("Set exact permissions for {}", path.as_ref().display());
    }
  }

  Ok(())
}

/// RAII guard that removes a directory on drop unless [`commit`](RemoveDirGuard::commit) is called.
///
/// Useful for transactional directory creation: create the guard after verifying the path is
/// free, do fallible work, and call `commit()` only on success. Any early `?` return
/// automatically triggers cleanup.
pub struct RemoveDirGuard {
  path: Option<PathBuf>,
}

impl RemoveDirGuard {
  pub fn new(path: PathBuf) -> Self {
    Self { path: Some(path) }
  }

  /// Disarms the guard so the directory is kept on drop.
  pub fn commit(mut self) {
    self.path = None;
  }
}

impl Drop for RemoveDirGuard {
  fn drop(&mut self) {
    if let Some(path) = &self.path {
      if path.exists() {
        let _ = fs::remove_dir_all(path);
      }
    }
  }
}

#[cfg(test)]
mod path_bounds_tests {
  use super::*;
  use crate::storage::test_support::TempDir;

  #[test]
  fn a_plain_name_is_one_component_of_the_plain_character_set() {
    for name in ["net.minecraft", "lwjgl-3.3.1+natives.jar", "a_b"] {
      assert!(is_plain_name(name), "{name}");
    }
    for name in ["", ".", "..", "a/b", "a\\b", "c:", "a b", "名字"] {
      assert!(!is_plain_name(name), "{name}");
    }
  }

  #[test]
  fn only_a_single_normal_component_is_a_plain_file_name() {
    assert!(is_plain_file_name(Path::new("mod.jar")));
    for path in ["", ".", "..", "mods/mod.jar", "../mod.jar", r"C:\mod.jar"] {
      assert!(!is_plain_file_name(Path::new(path)), "{path}");
    }
  }

  #[test]
  fn canonical_bounds_distinguish_children_descendants_and_outside_paths() {
    let root = TempDir::new("path-bounds-root");
    let outside = TempDir::new("path-bounds-outside");
    let child = root.0.join("child.jar");
    let nested = root.0.join("nested").join("file.jar");
    let other = outside.0.join("other.jar");
    fs::create_dir(nested.parent().unwrap()).unwrap();
    fs::write(&child, b"child").unwrap();
    fs::write(&nested, b"nested").unwrap();
    fs::write(&other, b"outside").unwrap();

    assert!(direct_child_within(&root.0, &child));
    assert!(path_within(&root.0, &nested));
    assert!(!direct_child_within(&root.0, &nested));
    assert!(!path_within(&root.0, &other));
    assert!(same_existing_path(&child, &child));
  }

  #[cfg(windows)]
  #[test]
  fn a_junction_cannot_make_an_outside_file_a_direct_child() {
    let root = TempDir::new("path-bounds-link-root");
    let outside = TempDir::new("path-bounds-link-outside");
    let link = root.0.join("linked");
    let status = std::process::Command::new("cmd")
      .args(["/c", "mklink", "/J"])
      .arg(&link)
      .arg(&outside.0)
      .status()
      .unwrap();
    if !status.success() {
      println!("cannot create a junction for this test");
      return;
    }
    let file = link.join("outside.jar");
    fs::write(&file, b"outside").unwrap();

    assert!(!direct_child_within(&root.0, &file));
    assert!(!path_within(&root.0, &file));

    let dst = TempDir::new("copy-skip-link-dst");
    fs::write(root.0.join("normal.txt"), b"ok").unwrap();
    copy_whole_dir(&root.0, &dst.0).unwrap();
    assert!(dst.0.join("normal.txt").exists());
    assert!(!dst.0.join("linked").exists());
  }
}
