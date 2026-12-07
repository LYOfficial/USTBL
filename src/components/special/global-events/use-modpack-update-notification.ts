import { invoke } from "@tauri-apps/api/core";
import { useEffect, useRef } from "react";
import { isMainWindowUnfocused } from "@/components/special/global-events/main-window-state";
import type { useGlobalData } from "@/contexts/global-data";
import type { useSharedModals } from "@/contexts/shared-modal";
import { ModpackUpdateService } from "@/services/modpack-update";
import { shouldCheckInstance } from "@/utils/installing-instance";

export function useModpackUpdateNotification({
  isStandAlone,
  startupChecksDone,
  modpackChecks,
  getInstanceList,
  openSharedModal,
}: Pick<
  ReturnType<typeof useGlobalData>,
  "startupChecksDone" | "modpackChecks" | "getInstanceList"
> & {
  isStandAlone: boolean;
  openSharedModal: ReturnType<typeof useSharedModals>["openSharedModal"];
}) {
  // Announce modpack updates found by the startup check, once per launch,
  // after every followed instance has been checked.
  const modpackNoticeAnnounced = useRef(false);
  useEffect(() => {
    if (isStandAlone || !startupChecksDone || modpackNoticeAnnounced.current)
      return;
    modpackNoticeAnnounced.current = true;

    const available = Object.entries(modpackChecks).filter(
      ([id, check]) =>
        check.status === "available" &&
        check.latestVersionId &&
        shouldCheckInstance(
          getInstanceList()?.find((instance) => instance.id === id)
        )
    );
    if (available.length === 0) return;

    (async () => {
      const updates: {
        instanceId: string;
        instanceName: string;
        currentLabel?: string;
        latestLabel?: string;
      }[] = [];
      for (const [instanceId, check] of available) {
        if (
          !shouldCheckInstance(
            getInstanceList()?.find((instance) => instance.id === instanceId)
          )
        )
          continue;
        const noticed =
          await ModpackUpdateService.getModpackUpdateNotice(instanceId);
        const noticedVersionId =
          noticed.status === "success" ? noticed.data : null;
        if (noticedVersionId !== check.latestVersionId) {
          const instance = getInstanceList()?.find((i) => i.id === instanceId);
          updates.push({
            instanceId,
            instanceName: instance?.name ?? instanceId,
            currentLabel: check.currentLabel,
            latestLabel: check.latestLabel,
          });
        }
      }
      if (updates.length === 0) return;

      // Record before announcing, so a repeated startup does not re-announce.
      for (const update of updates) {
        await ModpackUpdateService.setModpackUpdateNotice(
          update.instanceId,
          modpackChecks[update.instanceId].latestVersionId!
        );
      }

      openSharedModal("notify-modpack-updates", { updates });

      const unfocused = await isMainWindowUnfocused();
      if (unfocused) {
        const summary = updates
          .map((u) => `${u.instanceName} → ${u.latestLabel ?? "?"}`)
          .join("; ");
        void invoke("show_message_notification", {
          message: summary,
        });
      }
    })();
  }, [
    isStandAlone,
    startupChecksDone,
    modpackChecks,
    getInstanceList,
    openSharedModal,
  ]);
}
