use crate::error::USTBLResult;
use crate::instance::helpers::loader_lifecycle::{LoaderLifecycle, LOADER_LIFECYCLE};
use crate::instance::models::misc::{Instance, InstanceError};
use crate::launch::constants::*;
use crate::launch::helpers::playtime_sync;
use crate::launch::models::{LaunchError, LaunchingState};
use crate::launcher_config::models::{LauncherVisiablity, ProcessPriority};
use crate::utils::shell::execute_command_line;
use crate::utils::window::create_webview_window;
use serde::Serialize;
use std::collections::HashMap;
use std::fs::File;
use std::io::prelude::*;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use std::{fs, thread};
use tauri::path::BaseDirectory;
use tauri::{AppHandle, Emitter, Manager};
use tokio;
use tokio::sync::Notify;

const POLLING_OPERATION_INTERVAL_MS: u64 = 2000;
const PLAY_TIME_SAVE_INTERVAL_SECONDS: u64 = 600;
const INSTANCE_PLAY_TIME_UPDATED_EVENT: &str = "instance:play-time-updated";

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct InstancePlayTimeUpdated {
  instance_id: String,
  play_time: u128,
}

struct OutputPipe<T: Read + Send + 'static> {
  app: AppHandle,
  out: T,
  label: String,
  start_time: Arc<Mutex<Option<Instant>>>,
  log_file: Arc<Mutex<File>>,
  display_log_window: bool,
  ready_tx: Sender<()>,
  game_ready_flag: Arc<AtomicBool>,
}

impl<T: Read + Send + 'static> OutputPipe<T> {
  fn listen_from_output(self) -> thread::JoinHandle<()> {
    thread::spawn(move || {
      let reader = BufReader::new(self.out);
      let mut log_write_failed = false;
      for line in reader.lines().map_while(Result::ok) {
        if self.display_log_window {
          let _ = self
            .app
            .emit_to(&self.label, GAME_PROCESS_OUTPUT_EVENT, &line);
        }
        if !log_write_failed {
          let write_result = self
            .log_file
            .lock()
            .map_err(|_| std::io::Error::other("log file lock poisoned"))
            .and_then(|mut file| writeln!(file, "{line}"));
          if let Err(error) = write_result {
            log_write_failed = true;
            // Keep draining the child's stdout/stderr so a full pipe never stalls the game.
            log::warn!("Failed to write game log line: {error}");
          }
        }
        // the first time when log contains 'render thread', 'lwjgl version', or 'lwjgl openal', send signal to launch command, close frontend modal.
        if !self.game_ready_flag.load(Ordering::SeqCst)
          && READY_FLAG.iter().any(|p| line.to_lowercase().contains(p))
        {
          self.game_ready_flag.store(true, Ordering::SeqCst);
          // record Instant::now as game start time
          let mut start_time_lock = self.start_time.lock().unwrap();
          if start_time_lock.is_none() {
            *start_time_lock = Some(Instant::now());
          }
          let _ = self.ready_tx.send(());
        }
      }
    })
  }
}

fn play_time_checkpoint(elapsed_seconds: u64, finishing: bool) -> u64 {
  if finishing {
    elapsed_seconds
  } else {
    elapsed_seconds / PLAY_TIME_SAVE_INTERVAL_SECONDS * PLAY_TIME_SAVE_INTERVAL_SECONDS
  }
}

/// Add played seconds to the saved config. The config is read again inside the
/// lifecycle lock and only `play_time` changes, so a loader scan or claim that
/// read it earlier cannot save an older copy over the added seconds. Nothing is
/// written when the config cannot be read; the caller retries with the next delta.
async fn persist_play_time(
  lifecycle: &LoaderLifecycle,
  at: &Instance,
  delta_seconds: u64,
) -> USTBLResult<Instance> {
  lifecycle
    .edit(at, |instance| {
      instance.play_time = instance.play_time.saturating_add(u128::from(delta_seconds));
    })
    .await
}

async fn record_play_time_delta(
  app: &AppHandle,
  instance_id: &str,
  delta_seconds: u64,
) -> USTBLResult<u128> {
  let instance_in_mem = {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    let instance = binding
      .lock()?
      .get(instance_id)
      .cloned()
      .ok_or(InstanceError::InstanceNotFoundByID)?;
    instance
  };

  let play_time = persist_play_time(&LOADER_LIFECYCLE, &instance_in_mem, delta_seconds)
    .await?
    .play_time;

  let binding = app.state::<Mutex<HashMap<String, Instance>>>();
  if let Ok(mut instances) = binding.lock() {
    if let Some(current) = instances.get_mut(instance_id) {
      current.play_time = play_time;
    }
  }

  let _ = app.emit(
    INSTANCE_PLAY_TIME_UPDATED_EVENT,
    InstancePlayTimeUpdated {
      instance_id: instance_id.to_string(),
      play_time,
    },
  );
  Ok(play_time)
}

/// Path of the game log of one launching session.
pub fn game_log_path(app: &AppHandle, id: u64) -> USTBLResult<PathBuf> {
  Ok(app.path().resolve::<PathBuf>(
    format!("game/game_log_{id}.log").into(),
    BaseDirectory::AppLog,
  )?)
}

/// Creates the (new) game log file. Called before the game process is spawned.
pub fn create_game_log(app: &AppHandle, id: u64) -> USTBLResult<File> {
  Ok(create_log_file(&game_log_path(app, id)?)?)
}

fn create_log_file(path: &Path) -> std::io::Result<File> {
  if let Some(parent_dir) = path.parent() {
    fs::create_dir_all(parent_dir)?;
  }
  std::fs::OpenOptions::new()
    .create_new(true)
    .write(true)
    .read(true)
    .open(path)
}

/// Waits for the game process on a blocking thread, then for its output readers.
/// Returns whether the game exited normally after reporting readiness.
async fn wait_for_game_exit(
  mut child: Child,
  readers: Vec<thread::JoinHandle<()>>,
  log_file: Arc<Mutex<File>>,
  game_ready_flag: Arc<AtomicBool>,
) -> bool {
  tokio::task::spawn_blocking(move || match child.wait() {
    Ok(status) => {
      for reader in readers {
        let _ = reader.join();
      }
      if !game_ready_flag.load(Ordering::SeqCst) {
        false
      } else {
        if let Ok(mut file) = log_file.lock() {
          let _ = file.flush();
        }
        status.success()
      }
    }
    Err(e) => {
      if let Ok(mut file) = log_file.lock() {
        let _ = writeln!(file, "[FATAL] Game process was killed Reason: {e}.");
      }
      false
    }
  })
  .await
  .unwrap_or(false)
}

pub async fn monitor_process(
  app: AppHandle,
  id: u64,
  mut child: Child,
  log_file: File,
  instance_id: String,
  display_log_window: bool,
  custom_title: &str,
  launcher_visibility: LauncherVisiablity,
  ready_tx: Sender<()>,
  post_exit_command: Option<String>,
) {
  // create unique log window
  let label = format!("game_log_{id}");
  let log_file = Arc::new(Mutex::new(log_file));

  let log_window = if display_log_window {
    create_webview_window(&app, &label, "game_log", None)
      .await
      .ok()
  } else {
    None
  };

  let game_ready_flag = Arc::new(AtomicBool::new(false));
  let start_time: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None)); // used to calculate play time
  let instance_name = {
    let binding = app.state::<Mutex<HashMap<String, Instance>>>();
    binding.lock().ok().and_then(|instances| {
      instances
        .get(&instance_id)
        .map(|instance| instance.shown_name().to_string())
    })
  };
  let playtime_stop = Arc::new(Notify::new());
  let playtime_task = {
    let app = app.clone();
    let instance_id = instance_id.clone();
    let start_time = start_time.clone();
    let playtime_stop = playtime_stop.clone();
    tokio::spawn(async move {
      let mut persisted_seconds = 0_u64;
      let mut reported_seconds = 0_u64;
      loop {
        let finishing = tokio::select! {
          _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => false,
          _ = playtime_stop.notified() => true,
        };
        let elapsed_seconds = start_time
          .lock()
          .ok()
          .and_then(|start| *start)
          .map(|start| start.elapsed().as_secs())
          .unwrap_or(0);
        let checkpoint = play_time_checkpoint(elapsed_seconds, finishing);
        let persist_seconds = checkpoint.saturating_sub(persisted_seconds);
        if persist_seconds > 0 {
          match record_play_time_delta(&app, &instance_id, persist_seconds).await {
            Ok(_) => persisted_seconds = checkpoint,
            Err(error) => log::warn!("Failed to persist instance play time: {error:?}"),
          }
        }

        let sync_seconds = checkpoint.saturating_sub(reported_seconds);
        if sync_seconds > 0
          && playtime_sync::queue_playtime_delta(
            &app,
            &instance_id,
            instance_name.as_deref(),
            sync_seconds,
          )
          .await
          .is_ok()
        {
          reported_seconds = reported_seconds.saturating_add(sync_seconds);
        }
        if finishing {
          break;
        }
      }
    })
  };

  let stdout = child.stdout.take().map(|out| {
    (OutputPipe {
      app: app.clone(),
      label: label.clone(),
      out,
      start_time: start_time.clone(),
      log_file: log_file.clone(),
      display_log_window,
      ready_tx: ready_tx.clone(),
      game_ready_flag: game_ready_flag.clone(),
    })
    .listen_from_output()
  });

  // handle game process stderr
  let stderr = child.stderr.take().map(|out| {
    (OutputPipe {
      app: app.clone(),
      label: label.clone(),
      out,
      start_time: start_time.clone(),
      log_file: log_file.clone(),
      display_log_window,
      ready_tx: ready_tx.clone(),
      game_ready_flag: game_ready_flag.clone(),
    })
    .listen_from_output()
  });

  // polling thread (for changing window title, etc.)
  let stop_polling_flag = Arc::new(AtomicBool::new(false));
  {
    let stop_polling_flag = stop_polling_flag.clone();
    let pid = child.id();
    let custom_title = custom_title.to_string();
    thread::spawn(move || {
      while !stop_polling_flag.load(Ordering::SeqCst) {
        thread::sleep(std::time::Duration::from_millis(
          POLLING_OPERATION_INTERVAL_MS,
        ));
        let _ = change_process_window_title(pid, &custom_title).is_err();
      }
    });
  };

  // handle game process exit
  let game_ready_flag = game_ready_flag.clone();
  let stop_polling_flag = stop_polling_flag.clone();

  tokio::spawn(async move {
    let readers = stdout.into_iter().chain(stderr).collect();
    let exit_ok = wait_for_game_exit(child, readers, log_file.clone(), game_ready_flag).await;

    stop_polling_flag.store(true, Ordering::SeqCst);
    playtime_stop.notify_one();
    let _ = playtime_task.await;
    crate::account::helpers::vustb_presence::track_game_stopped(id);
    let presence_app = app.clone();
    tauri::async_runtime::spawn(async move {
      if let Err(error) = crate::account::helpers::vustb_presence::sync(&presence_app).await {
        log::debug!("vUSTB presence update after game exit skipped: {error:?}");
      }
    });
    drop(log_file);
    // handle launcher main window visiablity
    match launcher_visibility {
      LauncherVisiablity::RunningHidden => {
        if let Some(main_window) = app.get_webview_window("main") {
          let _ = main_window.show();
          let _ = main_window.set_focus();
        }
      }
      LauncherVisiablity::StartHidden => {
        // If the main window is still hidden (not shown again due to the single instance plugin when the user runs the launcher again), exit the launcher process
        if let Some(main_window) = app.get_webview_window("main") {
          if let Ok(is_visible) = main_window.is_visible() {
            if !is_visible {
              app.exit(0);
            }
          } else {
            app.exit(0);
          }
        }
      }
      _ => {}
    }

    if exit_ok {
      if let Some(ref window) = log_window {
        let _ = window.destroy();
      }

      let launching_queue_state = app.state::<Mutex<Vec<LaunchingState>>>();
      if let Ok(mut launching_queue) = launching_queue_state.lock() {
        launching_queue.retain(|state| state.id != id);
      };
    } else {
      let launching_option = {
        let launching_queue_state = app.state::<Mutex<Vec<LaunchingState>>>();
        launching_queue_state
          .lock()
          .ok()
          .and_then(|queue| queue.iter().find(|s| s.id == id).cloned())
      };

      if let Some(launching) = launching_option {
        if launching.current_step == 0 {
          // it was marked as manually cancelled, then remove from launching_queue and not show game error window
          let launching_queue_state = app.state::<Mutex<Vec<LaunchingState>>>();
          if let Ok(mut launching_queue) = launching_queue_state.lock() {
            launching_queue.retain(|state| state.id != id);
          };
        } else if let Err(error) =
          create_webview_window(&app, &format!("game_error_{id}"), "game_error", None).await
        {
          log::error!("Failed to open game error window for session {id}: {error:?}");
        }
      }
    }

    if let Some(cmdline) = post_exit_command.as_ref().filter(|s| !s.trim().is_empty()) {
      let _ = execute_command_line(cmdline);
    }
  });
}

#[cfg(test)]
mod tests {
  use super::{persist_play_time, play_time_checkpoint, wait_for_game_exit};
  use crate::instance::helpers::loader_lifecycle::LoaderLifecycle;
  use crate::instance::models::misc::Instance;
  use std::fs::File;
  use std::path::{Path, PathBuf};
  use std::process::{Child, Command, Stdio};
  use std::sync::atomic::{AtomicBool, Ordering};
  use std::sync::{Arc, Mutex};
  use std::time::Duration;
  use tokio::sync::oneshot;

  fn harmless_sleeping_child() -> Child {
    #[cfg(target_os = "windows")]
    let mut command = {
      let mut command = Command::new("cmd");
      command.args(["/C", "ping -n 3 127.0.0.1 >NUL"]);
      command
    };
    #[cfg(not(target_os = "windows"))]
    let mut command = {
      let mut command = Command::new("sleep");
      command.arg("2");
      command
    };
    command
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .spawn()
      .unwrap()
  }

  fn scratch_log() -> Arc<Mutex<File>> {
    let path = std::env::temp_dir().join(format!("ustbl-monitor-{}.log", uuid::Uuid::new_v4()));
    Arc::new(Mutex::new(File::create(path).unwrap()))
  }

  // `child.wait()` used to run directly in a tokio task, pinning a runtime worker until the
  // game exited. With a single worker, a task spawned meanwhile never ran.
  #[test]
  fn waiting_for_the_game_does_not_block_other_async_tasks() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
      .worker_threads(1)
      .enable_time()
      .build()
      .unwrap();
    let ran = Arc::new(AtomicBool::new(false));

    runtime.block_on(async {
      let waiter = tokio::spawn(wait_for_game_exit(
        harmless_sleeping_child(),
        Vec::new(),
        scratch_log(),
        Arc::new(AtomicBool::new(true)),
      ));
      tokio::time::sleep(Duration::from_millis(200)).await;
      let probe = ran.clone();
      tokio::spawn(async move { probe.store(true, Ordering::SeqCst) });
      tokio::time::sleep(Duration::from_millis(500)).await;
      assert!(
        ran.load(Ordering::SeqCst),
        "a task spawned while the game runs must not wait for the game to exit"
      );
      assert!(waiter.await.unwrap(), "a clean exit after readiness is ok");
    });
  }

  #[test]
  fn game_log_is_created_new_and_never_reuses_an_existing_file() {
    let root = std::env::temp_dir().join(format!("ustbl-game-log-{}", uuid::Uuid::new_v4()));
    let path = root.join("game").join("game_log_1.log");
    super::create_log_file(&path).unwrap();
    assert_eq!(
      super::create_log_file(&path).unwrap_err().kind(),
      std::io::ErrorKind::AlreadyExists
    );
    std::fs::remove_dir_all(root).unwrap();
  }

  #[test]
  fn an_unwritable_log_location_is_an_error_the_launch_can_stop_on() {
    let root = std::env::temp_dir().join(format!("ustbl-game-log-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    // A file where the `game` directory should be.
    std::fs::write(root.join("game"), b"x").unwrap();
    assert!(super::create_log_file(&root.join("game").join("game_log_1.log")).is_err());
    std::fs::remove_dir_all(root).unwrap();
  }

  #[test]
  fn a_game_that_never_reported_readiness_is_a_failed_launch() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let exit_ok = runtime.block_on(wait_for_game_exit(
      harmless_sleeping_child(),
      Vec::new(),
      scratch_log(),
      Arc::new(AtomicBool::new(false)),
    ));
    assert!(!exit_ok);
  }

  #[test]
  fn running_play_time_is_persisted_at_ten_minute_boundaries() {
    assert_eq!(play_time_checkpoint(0, false), 0);
    assert_eq!(play_time_checkpoint(599, false), 0);
    assert_eq!(play_time_checkpoint(600, false), 600);
    assert_eq!(play_time_checkpoint(1201, false), 1200);
  }

  #[test]
  fn exiting_game_persists_the_remaining_seconds() {
    assert_eq!(play_time_checkpoint(61, true), 61);
    assert_eq!(play_time_checkpoint(1201, true), 1201);
  }

  fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("ustbl-playtime-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    root
  }

  fn instance_at(root: &Path) -> Instance {
    Instance {
      version_path: root.to_path_buf(),
      ..Default::default()
    }
  }

  /// A loader refresh: reads the config, pauses, then saves its copy whole.
  async fn refresh_paused(
    lifecycle: &LoaderLifecycle,
    root: &Path,
    read: oneshot::Sender<()>,
    go: oneshot::Receiver<()>,
  ) {
    lifecycle
      .run(async {
        let mut cfg = instance_at(root).load_json_cfg().await.unwrap();
        read.send(()).unwrap();
        go.await.unwrap();
        cfg.description = "refreshed".into();
        cfg.save_json_cfg().await.unwrap();
      })
      .await
  }

  fn seed_play_time(root: &Path, play_time: u128) {
    let mut instance = instance_at(root);
    instance.play_time = play_time;
    std::fs::write(
      root.join(crate::instance::constants::INSTANCE_CFG_FILE_NAME),
      serde_json::to_string(&instance).unwrap(),
    )
    .unwrap();
  }

  /// Regression: play time used to be written under its own lock, which a loader
  /// refresh does not hold. A refresh that read the config before the play time
  /// write saved its stale copy and dropped the added seconds.
  /// Expected: the play time queues behind the refresh and 160 seconds stay.
  #[tokio::test]
  async fn play_time_added_during_a_refresh_is_not_overwritten_by_it() {
    let root = temp_root("refresh-race");
    seed_play_time(&root, 100);
    let lifecycle = LoaderLifecycle::new();

    let (read_tx, read_rx) = oneshot::channel();
    let (go_tx, go_rx) = oneshot::channel();
    let refresh = refresh_paused(&lifecycle, &root, read_tx, go_rx);
    let located = instance_at(&root);
    let playtime = persist_play_time(&lifecycle, &located, 60);
    let release = async {
      read_rx.await.unwrap();
      go_tx.send(()).unwrap();
    };
    // `refresh` is polled first, so it takes the lock before `playtime` queues.
    let ((), added, ()) = tokio::join!(refresh, playtime, release);
    assert_eq!(added.unwrap().play_time, 160);
    let saved = instance_at(&root).load_json_cfg().await.unwrap();
    assert_eq!(saved.play_time, 160);
    assert_eq!(saved.description, "refreshed");
    std::fs::remove_dir_all(root).unwrap();
  }

  #[tokio::test]
  async fn play_time_is_not_written_when_the_config_cannot_be_read() {
    let root = temp_root("unreadable");
    let result = persist_play_time(&LoaderLifecycle::new(), &instance_at(&root), 60).await;
    assert!(result.is_err());
    assert!(!root
      .join(crate::instance::constants::INSTANCE_CFG_FILE_NAME)
      .exists());
    std::fs::remove_dir_all(root).unwrap();
  }
}
pub fn kill_process(pid: u32) -> USTBLResult<()> {
  // KNOWN ISSUE: kill process means exit abnormally, which will not close the game-log window automatically.
  #[cfg(any(target_os = "linux", target_os = "macos"))]
  {
    Command::new("kill")
      .args(["-9", &pid.to_string()])
      .output()
      .map_err(|_| LaunchError::KillProcessFailed)?;
  }

  #[cfg(target_os = "windows")]
  {
    use std::os::windows::process::CommandExt;

    Command::new("taskkill")
      .args(["/F", "/T", "/PID", &pid.to_string()])
      .creation_flags(0x08000000) // CREATE_NO_WINDOW
      .output()
      .map_err(|_| LaunchError::KillProcessFailed)?;
  }

  Ok(())
}

pub fn set_process_priority(pid: u32, priority: &ProcessPriority) -> USTBLResult<()> {
  #[cfg(any(target_os = "macos", target_os = "linux"))]
  {
    let nice_value = match *priority {
      ProcessPriority::Low => 5,
      ProcessPriority::BelowNormal => 1,
      ProcessPriority::Normal => 0,
      // FIXME: above normal need permission
      ProcessPriority::AboveNormal => -1,
      ProcessPriority::High => -5,
    };

    let _ = Command::new("renice")
      .args([nice_value.to_string(), "-p".to_string(), pid.to_string()])
      .output()
      .map_err(|_| LaunchError::SetProcessPriorityFailed)?;
  }

  #[cfg(target_os = "windows")]
  {
    use winapi::shared::minwindef::{DWORD, FALSE};
    use winapi::um::handleapi::CloseHandle;
    use winapi::um::processthreadsapi::{OpenProcess, SetPriorityClass};
    use winapi::um::winbase::{
      ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS, HIGH_PRIORITY_CLASS,
      IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS,
    };
    use winapi::um::winnt::PROCESS_SET_INFORMATION;

    unsafe {
      let h_process = OpenProcess(PROCESS_SET_INFORMATION, FALSE, pid as DWORD);
      if h_process.is_null() {
        return Err(LaunchError::SetProcessPriorityFailed.into());
      }

      let priority_class = match *priority {
        ProcessPriority::Low => IDLE_PRIORITY_CLASS,
        ProcessPriority::BelowNormal => BELOW_NORMAL_PRIORITY_CLASS,
        ProcessPriority::Normal => NORMAL_PRIORITY_CLASS,
        ProcessPriority::AboveNormal => ABOVE_NORMAL_PRIORITY_CLASS,
        ProcessPriority::High => HIGH_PRIORITY_CLASS,
      };

      if SetPriorityClass(h_process, priority_class) == 0 {
        CloseHandle(h_process);
        return Err(LaunchError::SetProcessPriorityFailed.into());
      }

      CloseHandle(h_process);
    }
  }

  Ok(())
}

pub fn change_process_window_title(pid: u32, new_title: &str) -> USTBLResult<()> {
  if new_title.trim().is_empty() {
    return Ok(());
  }
  #[cfg(target_os = "windows")]
  {
    use std::ffi::OsStr;
    use std::iter::once;
    use std::os::windows::ffi::OsStrExt;
    use winapi::shared::minwindef::{BOOL, DWORD, LPARAM, TRUE};
    use winapi::shared::windef::HWND;
    use winapi::um::winnt::LPCWSTR;
    use winapi::um::winuser::{EnumWindows, GetWindowThreadProcessId, SetWindowTextW};
    let new_title = new_title.to_string();
    let closure = |hwnd: HWND| unsafe {
      let mut window_pid: DWORD = 0;
      GetWindowThreadProcessId(hwnd, &mut window_pid);
      if window_pid == pid {
        let new_title: Vec<u16> = OsStr::new(&new_title)
          .encode_wide()
          .chain(once(0))
          .collect();
        SetWindowTextW(hwnd, new_title.as_ptr() as LPCWSTR);
      }
    };
    type ForEachCallback<'a> = Box<dyn FnMut(HWND) + 'a>;
    let wrapper: ForEachCallback = Box::new(closure);
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
      if let Some(boxed) = (lparam as *mut ForEachCallback).as_mut() {
        (*boxed)(hwnd);
      }
      TRUE
    }
    unsafe {
      EnumWindows(Some(enum_proc), &wrapper as *const _ as LPARAM);
    }
  }

  #[cfg(any(target_os = "macos", target_os = "linux"))]
  {
    // not support yet.
    let _ = (pid, new_title, LaunchError::ChangeWindowTitleFailed); // avoid unused warning
  }

  Ok(())
}
