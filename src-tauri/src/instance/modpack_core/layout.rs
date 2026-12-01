//! Fixed places inside an instance directory.

use std::path::{Path, PathBuf};

/// Directory inside an instance that holds the staging area and the journal of
/// an update in progress. Nothing in it is ever managed by a modpack.
pub const UPDATE_DIR: &str = ".ustbl-update";

/// Directories whose new files count as local changes of a modpack instance.
pub const CONTENT_DIRS: [&str; 3] = ["mods", "resourcepacks", "shaderpacks"];

pub(crate) fn campus_install_record(root: &Path) -> PathBuf {
  root.join(UPDATE_DIR).join("campus-install.json")
}

pub fn has_campus_install(root: &Path) -> bool {
  // Presence, not parseability, decides whether a half-written install blocks launch.
  campus_install_record(root).exists()
}
