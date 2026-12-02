import { getAllWindows } from "@tauri-apps/api/window";

// True when the main window is not the active window: minimized to the tray,
// hidden, or simply behind other windows. Used to decide whether a notice also
// needs the bottom-right popup, which focuses itself and would otherwise steal
// focus from a launcher the user is actively using.
export const isMainWindowUnfocused = async () => {
  let mainWindow;
  try {
    mainWindow = (await getAllWindows()).find(
      (window) => window.label === "main"
    );
  } catch {
    return false;
  }
  if (!mainWindow) return false;
  const [visible, minimized, focused] = await Promise.all([
    mainWindow.isVisible().catch(() => true),
    mainWindow.isMinimized().catch(() => false),
    mainWindow.isFocused().catch(() => true),
  ]);
  return !visible || minimized || !focused;
};
