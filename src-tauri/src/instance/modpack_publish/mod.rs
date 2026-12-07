mod api;
mod cancel;
pub mod changes;
pub mod commands;
mod components;
pub use crate::instance::modpack_core::defaults;
pub mod job;
mod manifest;
mod outcome;
mod pack;
mod record;

/// The commands this domain registers, handed on to the collector `$next`
/// (see `collect_commands!` in `lib.rs`).
macro_rules! modpack_publish_commands {
  ($next:ident [$($acc:tt)*] $($rest:tt)*) => {
    $next!([$($acc)*
      crate::instance::modpack_publish::commands::list_campus_modpack_projects,
      crate::instance::modpack_publish::commands::fetch_campus_modpack_recommendation,
      crate::instance::modpack_publish::commands::list_campus_modpack_publish_jobs,
      crate::instance::modpack_publish::commands::resume_campus_modpack_publish,
      crate::instance::modpack_publish::commands::discard_campus_modpack_publish,
      crate::instance::modpack_publish::commands::delete_campus_modpack_project,
      crate::instance::modpack_publish::commands::publish_campus_modpack,
      crate::instance::modpack_publish::commands::prepare_campus_modpack_publish_tree,
      crate::instance::modpack_publish::commands::diff_campus_modpack_publish_file,
      crate::instance::modpack_publish::commands::check_campus_modpack_publishable,
    ] $($rest)*)
  };
}
pub(crate) use modpack_publish_commands;
