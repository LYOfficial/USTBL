pub mod apply;
#[cfg(test)]
mod change_parity;
pub mod changes;
pub mod commands;
pub mod decide;
pub mod diff;
pub mod download_allowlist;
mod file_diff;
pub mod ignores;
pub(crate) mod local_update;
pub mod memory;
mod notice;
mod optional;
pub mod optional_list;
mod packs;
pub mod plan;
mod plan_cache;
mod preview;
mod preview_fetch;
mod range_manifest;
mod range_zip;
pub mod release;
pub mod remote;
mod resolution;
mod restore;
pub mod sources;

pub use crate::instance::modpack_core::{change_core, local_scan, merge, text_diff};

pub(crate) fn ensure_path(root: &std::path::Path, path: &std::path::Path) -> std::io::Result<()> {
  crate::utils::fs::ensure_no_reparse_point(root, path)
    .map_err(|error| crate::file_error::tag(error, path, Some(root)))
}

/// The commands this domain registers, handed on to the collector `$next`
/// (see `collect_commands!` in `lib.rs`).
macro_rules! modpack_update_commands {
  ($next:ident [$($acc:tt)*] $($rest:tt)*) => {
    $next!([$($acc)*
      crate::instance::modpack_update::commands::check_modpack_update,
      crate::instance::modpack_update::commands::prime_campus_listing,
      crate::instance::modpack_update::commands::clear_campus_listing,
      crate::instance::modpack_update::commands::prepare_modpack_update,
      crate::instance::modpack_update::optional_list::list_modpack_optional_files,
      crate::instance::modpack_update::optional_list::list_local_modpack_optional_files,
      crate::instance::modpack_update::download_allowlist::list_local_modpack_unofficial_downloads,
      crate::instance::modpack_update::commands::cancel_modpack_update_prepare,
      crate::instance::modpack_update::commands::cancel_modpack_update_apply,
      crate::instance::modpack_update::commands::apply_modpack_update,
      crate::instance::modpack_update::commands::recover_modpack_update,
      crate::instance::modpack_update::commands::stage_local_modpack_update,
      crate::instance::modpack_update::commands::discard_local_modpack_update,
      crate::instance::modpack_update::commands::install_campus_modpack,
      crate::instance::modpack_update::commands::list_campus_modpack_install_jobs,
      crate::instance::modpack_update::commands::register_campus_modpack_install,
      crate::instance::modpack_update::commands::resume_campus_modpack_install,
      crate::instance::modpack_update::commands::discard_campus_modpack_install,
      crate::instance::modpack_update::commands::reveal_modpack_conflict_file,
      crate::instance::modpack_update::commands::list_modpack_change_detail,
      crate::instance::modpack_update::commands::modpack_update_file_diff,
      crate::instance::modpack_update::commands::ignore_modpack_local_change,
      crate::instance::modpack_update::commands::ignore_modpack_added_file,
      crate::instance::modpack_update::commands::list_modpack_ignores,
      crate::instance::modpack_update::commands::unignore_modpack_local_change,
      crate::instance::modpack_update::commands::set_modpack_follow,
      crate::instance::modpack_update::commands::unlink_modpack_origin,
      crate::instance::modpack_update::commands::rollback_modpack_update,
      crate::instance::modpack_update::commands::get_modpack_update_notice,
      crate::instance::modpack_update::commands::set_modpack_update_notice,
      crate::instance::modpack_update::memory::list_memory_suggestions,
      crate::instance::modpack_update::memory::answer_memory_suggestion,
    ] $($rest)*)
  };
}
pub(crate) use modpack_update_commands;
