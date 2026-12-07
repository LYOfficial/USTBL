import { invoke } from "@tauri-apps/api/core";
import { useEffect, useRef } from "react";
import { isMainWindowUnfocused } from "@/components/special/global-events/main-window-state";
import type { useLauncherConfig } from "@/contexts/config";
import type { useSharedModals } from "@/contexts/shared-modal";
import { buildUpdateNotificationMessage } from "@/utils/tray-notification";

export function useVersionNotification(
  isStandAlone: boolean,
  newerVersion: ReturnType<typeof useLauncherConfig>["newerVersion"],
  openSharedModal: ReturnType<typeof useSharedModals>["openSharedModal"]
) {
  // version that has already been announced, so a repeated check does not
  // notify twice, while a later release still notifies again.
  const notifiedVersionRef = useRef<string | null>(null);

  useEffect(() => {
    const version = newerVersion.version;
    if (isStandAlone || !version) return;
    // The config context re-checks for updates periodically, so only announce a
    // version that has not been announced yet.
    if (notifiedVersionRef.current === version) return;
    notifiedVersionRef.current = version;

    openSharedModal("notify-new-version", { newVersion: newerVersion });

    // The launcher may be minimized to the tray or behind other windows: mirror
    // the notice to the bottom-right popup so the update is still noticed.
    void isMainWindowUnfocused().then((unfocused) => {
      if (!unfocused) return;
      void invoke("show_message_notification", {
        message: buildUpdateNotificationMessage(version),
      });
    });
  }, [isStandAlone, newerVersion, openSharedModal]);
}
