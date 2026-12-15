//! Shared planning and application for local imports, first installs and updates.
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

pub(crate) fn ensure_path(root: &std::path::Path, path: &std::path::Path) -> std::io::Result<()> {
  crate::utils::fs::ensure_no_reparse_point(root, path)
    .map_err(|error| crate::file_error::tag(error, path, Some(root)))
}

/// The commands this domain registers, handed on to the collector `$next`
/// (see `collect_commands!` in `lib.rs`).
macro_rules! modpack_update_commands {
  ($next:ident [$($acc:tt)*] $($rest:tt)*) => {
    $next!([$($acc)*
      crate::instance::modpack::sync::commands::check_modpack_update,
      crate::instance::modpack::sync::commands::prime_campus_listing,
      crate::instance::modpack::sync::commands::clear_campus_listing,
      crate::instance::modpack::sync::commands::prepare_modpack_update,
      crate::instance::modpack::sync::optional_list::list_modpack_optional_files,
      crate::instance::modpack::sync::optional_list::list_local_modpack_optional_files,
      crate::instance::modpack::sync::download_allowlist::list_local_modpack_unofficial_downloads,
      crate::instance::modpack::sync::commands::cancel_modpack_update_prepare,
      crate::instance::modpack::sync::commands::cancel_modpack_update_apply,
      crate::instance::modpack::sync::commands::apply_modpack_update,
      crate::instance::modpack::sync::commands::recover_modpack_update,
      crate::instance::modpack::sync::commands::stage_local_modpack_update,
      crate::instance::modpack::sync::commands::discard_local_modpack_update,
      crate::instance::modpack::sync::commands::install_campus_modpack,
      crate::instance::modpack::sync::commands::list_campus_modpack_install_jobs,
      crate::instance::modpack::sync::commands::register_campus_modpack_install,
      crate::instance::modpack::sync::commands::resume_campus_modpack_install,
      crate::instance::modpack::sync::commands::discard_campus_modpack_install,
      crate::instance::modpack::sync::commands::reveal_modpack_conflict_file,
      crate::instance::modpack::sync::commands::list_modpack_change_detail,
      crate::instance::modpack::sync::commands::modpack_update_file_diff,
      crate::instance::modpack::sync::commands::ignore_modpack_local_change,
      crate::instance::modpack::sync::commands::ignore_modpack_added_file,
      crate::instance::modpack::sync::commands::list_modpack_ignores,
      crate::instance::modpack::sync::commands::unignore_modpack_local_change,
      crate::instance::modpack::sync::commands::set_modpack_follow,
      crate::instance::modpack::sync::commands::unlink_modpack_origin,
      crate::instance::modpack::sync::commands::rollback_modpack_update,
      crate::instance::modpack::sync::commands::get_modpack_update_notice,
      crate::instance::modpack::sync::commands::set_modpack_update_notice,
      crate::instance::modpack::sync::memory::list_memory_suggestions,
      crate::instance::modpack::sync::memory::answer_memory_suggestion,
    ] $($rest)*)
  };
}
pub(crate) use modpack_update_commands;
