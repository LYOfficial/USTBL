mod browser_proxy;
pub mod commands;
pub mod ipv6;
mod service;
mod system_proxy;

pub(crate) use service::ResourceAccelerationService;

pub fn recover_system_proxy(app: &tauri::AppHandle) {
  use tauri::Manager;
  if let Ok(path) = app.path().app_local_data_dir() {
    if let Err(error) = system_proxy::recover_proxy(&path.join("acceleration-proxy.json")) {
      log::error!("Failed to recover USTBL system proxy: {error}");
    }
  }
}

pub fn setup(app: &tauri::App) {
  use tauri::Manager;
  app.manage(tokio::sync::Mutex::new(
    ResourceAccelerationService::default(),
  ));
  recover_system_proxy(app.handle());
  app.manage(tokio::sync::Mutex::new(ipv6::Ipv6Service::default()));
}

/// The commands this domain registers, handed on to the collector `$next`
/// (see `collect_commands!` in `lib.rs`).
macro_rules! accelerator_commands {
  ($next:ident [$($acc:tt)*] $($rest:tt)*) => {
    $next!([$($acc)*
      crate::accelerator::commands::start_resource_acceleration,
      crate::accelerator::commands::stop_resource_acceleration,
      crate::accelerator::commands::retrieve_resource_acceleration_status,
      crate::accelerator::commands::test_resource_acceleration_latency,
      crate::accelerator::ipv6::retrieve_ipv6_status,
      crate::accelerator::ipv6::install_ipv6_core,
      crate::accelerator::ipv6::start_ipv6_acceleration,
      crate::accelerator::ipv6::stop_ipv6_acceleration,
      crate::accelerator::ipv6::retrieve_ipv6_nodes,
      crate::accelerator::ipv6::select_ipv6_node,
    ] $($rest)*)
  };
}
pub(crate) use accelerator_commands;
