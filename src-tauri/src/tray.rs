//! The tray icon and the popup window it opens.

use tauri::Manager;
use tauri::{Emitter, PhysicalPosition, PhysicalSize, Position, Size};

pub fn show_tray_popup(app: &tauri::AppHandle, view: &str, message: Option<String>) {
  if let Some(window) = app.get_webview_window("tray_popup") {
    position_tray_popup(app, &window, view);
    let _ = window.set_skip_taskbar(true);
    let _ = window.show();
    let _ = window.set_focus();
    let _ = window.emit(
      "tray-popup-open",
      serde_json::json!({ "view": view, "message": message }),
    );
  }
}

pub(crate) fn position_tray_popup(
  app: &tauri::AppHandle,
  window: &tauri::WebviewWindow,
  view: &str,
) {
  if let Ok(Some(monitor)) = app.primary_monitor() {
    let work_area = monitor.work_area();
    let scale = monitor.scale_factor();
    let popup_width = ((if view == "friends" { 360.0 } else { 268.0 }) * scale).ceil() as u32;
    let popup_height_logical = match view {
      "friends" => 560.0,
      "notification" => 200.0,
      _ => 300.0,
    };
    let requested_height = (popup_height_logical * scale).ceil() as u32;
    let popup_height =
      requested_height.min(work_area.size.height.saturating_sub((24.0 * scale) as u32));
    let x = work_area.position.x + work_area.size.width as i32
      - popup_width as i32
      - (12.0 * scale) as i32;
    let y = work_area.position.y + work_area.size.height as i32
      - popup_height as i32
      - (12.0 * scale) as i32;
    let _ = window.set_size(Size::Physical(PhysicalSize::new(popup_width, popup_height)));
    let _ = window.set_position(Position::Physical(PhysicalPosition::new(x, y)));
  }
}

pub(crate) fn prepare_tray_popup(app: &tauri::App) {
  if let Some(tray_popup) = app.get_webview_window("tray_popup") {
    let _ = tray_popup.set_skip_taskbar(true);
    let app_handle = app.handle().clone();
    tray_popup.on_window_event(move |event| {
      if matches!(event, tauri::WindowEvent::Focused(false)) {
        if let Some(window) = app_handle.get_webview_window("tray_popup") {
          let _ = window.hide();
        }
      }
    });
  }
}

/// On platforms other than macOS, set the menu to empty to hide the default menu.
/// On macOS, some shortcuts depend on default menu: https://github.com/tauri-apps/tauri/issues/12458
pub(crate) fn build_tray_icon(app: &tauri::App) -> tauri::Result<()> {
  #[cfg(not(target_os = "macos"))]
  {
    use tauri::tray::{MouseButton, TrayIconBuilder, TrayIconEvent};
    let mut tray = TrayIconBuilder::with_id("main").tooltip("USTBL");
    if let Some(icon) = app.default_window_icon().cloned() {
      tray = tray.icon(icon);
    }
    tray
      .on_tray_icon_event(|tray, event| {
        if let TrayIconEvent::Click {
          button: MouseButton::Left,
          ..
        } = event
        {
          if let Some(window) = tray.app_handle().get_webview_window("main") {
            let _ = window.show();
            let _ = window.set_focus();
          }
        } else if let TrayIconEvent::Click {
          button: MouseButton::Right,
          ..
        } = event
        {
          show_tray_popup(tray.app_handle(), "menu", None);
        }
      })
      .build(app)?;
  }
  #[cfg(target_os = "macos")]
  let _ = app;
  Ok(())
}
