pub mod commands;
pub mod helpers;
pub mod models;

/// The commands this domain registers, handed on to the collector `$next`
/// (see `collect_commands!` in `lib.rs`).
macro_rules! discover_commands {
  ($next:ident [$($acc:tt)*] $($rest:tt)*) => {
    $next!([$($acc)*
      crate::discover::commands::fetch_news_sources_info,
      crate::discover::commands::fetch_news_post_summaries,
      crate::discover::commands::fetch_vustb_server_statuses,
    ] $($rest)*)
  };
}
pub(crate) use discover_commands;
