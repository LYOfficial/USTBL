pub mod apply;
#[cfg(test)]
mod change_parity;
pub mod changes;
pub mod commands;
pub mod decide;
pub mod diff;
pub mod download_allowlist;
pub mod file_diff;
pub mod ignores;
pub mod local_update;
pub mod memory;
pub mod notice;
pub mod optional;
pub mod optional_list;
pub mod packs;
pub mod plan;
pub mod plan_cache;
pub mod preview;
pub mod preview_fetch;
pub mod range_zip;
pub mod release;
pub mod remote;
pub mod resolution;
pub mod restore;
pub mod sources;

pub use crate::instance::modpack_core::{change_core, local_scan, merge, text_diff};

pub(crate) fn ensure_path(root: &std::path::Path, path: &std::path::Path) -> std::io::Result<()> {
  crate::utils::fs::ensure_no_reparse_point(root, path)
    .map_err(|error| crate::file_error::tag(error, path, Some(root)))
}
