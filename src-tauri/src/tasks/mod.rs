pub mod background;
pub mod commands;
pub mod download;
pub mod events;
pub mod monitor;
pub mod streams;
pub mod upload;

use crate::error::USTBLResult;
use download::DownloadParam;
use events::TauriEventSink;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use streams::{GDesc, PDesc, PHandle};
use tokio::time::Duration;
use upload::UploadParam;

pub type USTBLBoxedFuture = Pin<Box<dyn Future<Output = USTBLResult<()>> + Send>>;

pub struct USTBLFuture {
  pub task_id: u32,
  pub task_group: Option<String>,
  pub f: USTBLBoxedFuture,
}

pub struct USTBLFutureDesc {
  pub task_id: u32,
  pub f: USTBLBoxedFuture,
  pub h: Arc<RwLock<PTaskHandle>>,
}

pub type PTaskHandle = PHandle<TauriEventSink, PTaskParam>;
type PTaskDesc = PDesc<PTaskParam>;
type PTaskGroupDesc = GDesc<PTaskParam>;

#[derive(Serialize, Deserialize, Clone)]
pub struct THandle {
  #[serde(default)]
  pub task_id: u32,
  pub task_group: Option<String>,
  pub task_type: String,
  pub state: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "taskType", rename_all = "camelCase")]
pub enum PTaskParam {
  Download(DownloadParam),
  Upload(UploadParam),
}

pub fn setup(app: &tauri::App) {
  use crate::launcher_config::models::LauncherConfig;
  use tauri::Manager;
  let task_monitor = Box::pin(monitor::TaskMonitor::new(app.handle().clone()));
  let cache_dir = {
    let binding = app.state::<std::sync::Mutex<LauncherConfig>>();
    let state = binding.lock().unwrap();
    state.download.cache.directory.clone()
  };
  if let Some(maximum) = monitor::max_saved_task_id(&cache_dir) {
    task_monitor.advance_id_counter(maximum);
  }
  app.manage(task_monitor);
}

pub fn spawn_background(app: &tauri::App) {
  let app_handle = app.handle().clone();
  tauri::async_runtime::spawn(async move {
    background::monitor_background_process(app_handle).await;
  });
}

/// The commands this domain registers, handed on to the collector `$next`
/// (see `collect_commands!` in `lib.rs`).
macro_rules! tasks_commands {
  ($next:ident [$($acc:tt)*] $($rest:tt)*) => {
    $next!([$($acc)*
      crate::tasks::commands::schedule_resource_download,
      crate::tasks::commands::cancel_progressive_task,
      crate::tasks::commands::resume_progressive_task,
      crate::tasks::commands::stop_progressive_task,
      crate::tasks::commands::retrieve_progressive_task_list,
      crate::tasks::commands::create_transient_task,
      crate::tasks::commands::get_transient_task,
      crate::tasks::commands::set_transient_task_state,
      crate::tasks::commands::cancel_transient_task,
      crate::tasks::commands::cancel_progressive_task_group,
      crate::tasks::commands::stop_progressive_task_group,
      crate::tasks::commands::resume_progressive_task_group,
      crate::tasks::commands::delete_progressive_task_group,
    ] $($rest)*)
  };
}
pub(crate) use tasks_commands;
