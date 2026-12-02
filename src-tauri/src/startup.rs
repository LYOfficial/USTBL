//! What startup records for the frontend, and the gate that holds application
//! commands until all managed state exists.

use std::path::PathBuf;
use std::sync::{LazyLock, Mutex, OnceLock};

static STARTUP_CORRUPT_FILES: LazyLock<Mutex<Vec<PathBuf>>> =
  LazyLock::new(|| Mutex::new(Vec::new()));

pub(crate) fn record_corrupt_backup(backup: Option<PathBuf>) {
  if let Some(backup) = backup {
    STARTUP_CORRUPT_FILES
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .push(backup);
  }
}

#[tauri::command]
pub fn take_startup_corrupt_files() -> Vec<PathBuf> {
  let mut issues = STARTUP_CORRUPT_FILES
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner());
  std::mem::take(&mut *issues)
}

static STARTUP_WRITE_PROTECTED_FILES: LazyLock<Mutex<Vec<PathBuf>>> =
  LazyLock::new(|| Mutex::new(Vec::new()));

pub(crate) fn record_write_protection(path: PathBuf, protected: bool) {
  if protected {
    STARTUP_WRITE_PROTECTED_FILES
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .push(path);
  }
}

#[tauri::command]
pub fn take_startup_write_protected_files() -> Vec<PathBuf> {
  let mut files = STARTUP_WRITE_PROTECTED_FILES
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner());
  std::mem::take(&mut *files)
}

struct StartupInvokeGate<T> {
  ready: bool,
  pending: Vec<T>,
}

impl<T> StartupInvokeGate<T> {
  fn submit(&mut self, item: T) -> Option<T> {
    if self.ready {
      Some(item)
    } else {
      self.pending.push(item);
      None
    }
  }

  fn release(&mut self) -> Vec<T> {
    self.ready = true;
    std::mem::take(&mut self.pending)
  }
}

static STARTUP_COMMAND_HANDLER: OnceLock<std::sync::Arc<tauri::ipc::InvokeHandler<tauri::Wry>>> =
  OnceLock::new();

static STARTUP_INVOKE_GATE: Mutex<StartupInvokeGate<tauri::ipc::Invoke<tauri::Wry>>> =
  Mutex::new(StartupInvokeGate {
    ready: false,
    pending: Vec::new(),
  });

/// Let the real frontend load during setup, but keep application commands in
/// arrival order until all managed state exists. Plugin/core window commands
/// do not pass through this application handler and retain their old behavior.
fn startup_invoke_handler(
  invoke: tauri::ipc::Invoke<tauri::Wry>,
  handler: &tauri::ipc::InvokeHandler<tauri::Wry>,
) -> bool {
  let immediate = STARTUP_INVOKE_GATE
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
    .submit(invoke);
  match immediate {
    Some(invoke) => handler(invoke),
    None => true,
  }
}

pub(crate) fn gate_startup_handler<F>(
  handler: F,
) -> impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync + 'static
where
  F: Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync + 'static,
{
  let handler: std::sync::Arc<tauri::ipc::InvokeHandler<tauri::Wry>> = std::sync::Arc::new(handler);
  let _ = STARTUP_COMMAND_HANDLER.set(handler.clone());
  move |invoke| startup_invoke_handler(invoke, handler.as_ref())
}

pub(crate) fn release_startup_invokes() {
  let pending = STARTUP_INVOKE_GATE
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
    .release();
  let Some(handler) = STARTUP_COMMAND_HANDLER.get() else {
    debug_assert!(pending.is_empty());
    return;
  };
  for invoke in pending {
    handler(invoke);
  }
}

#[cfg(test)]
mod tests {
  use super::StartupInvokeGate;

  #[test]
  fn commands_wait_and_release_in_arrival_order() {
    let mut gate = StartupInvokeGate {
      ready: false,
      pending: Vec::new(),
    };
    assert_eq!(gate.submit("first"), None);
    assert_eq!(gate.submit("second"), None);
    assert_eq!(gate.release(), vec!["first", "second"]);
    assert_eq!(gate.submit("third"), Some("third"));
  }

  #[test]
  fn release_is_idempotent_and_does_not_replay_old_commands() {
    let mut gate = StartupInvokeGate {
      ready: false,
      pending: vec!["command"],
    };
    assert_eq!(gate.release(), vec!["command"]);
    assert!(gate.release().is_empty());
  }
}
