import { listen } from "@tauri-apps/api/event";
import { useEffect } from "react";
import type { useSharedModals } from "@/contexts/shared-modal";
import type { useToast } from "@/contexts/toast";
import type { InstanceSummary } from "@/models/instance/misc";

export function useTrayEvents(
  openSharedModal: ReturnType<typeof useSharedModals>["openSharedModal"],
  selectedInstance: InstanceSummary | undefined,
  toast: ReturnType<typeof useToast>
) {
  useEffect(() => {
    let disposed = false;
    const setup = async () => {
      const [
        launchUnlisten,
        launchRequestUnlisten,
        launchErrorUnlisten,
        friendsUnlisten,
        accelerationUnlisten,
        accelerationErrorUnlisten,
      ] = await Promise.all([
        listen<string>("ustbl:tray-launch", (event) => {
          if (!disposed && event.payload)
            openSharedModal("launch", { instanceId: event.payload });
        }),
        listen("ustbl:tray-launch-request", () => {
          if (selectedInstance && !disposed) {
            openSharedModal("launch", { instanceId: selectedInstance.id });
          }
        }),
        listen<string>("ustbl:tray-launch-failed", (event) => {
          if (!disposed)
            toast({
              title: "启动游戏失败",
              description: event.payload,
              status: "error",
            });
        }),
        listen("ustbl:tray-friends", () => {
          if (!disposed) openSharedModal("vustb-friends", { isTray: true });
        }),
        listen("ustbl:tray-acceleration-started", () => {
          if (!disposed)
            toast({ title: "GitHub 加速已启动", status: "success" });
        }),
        listen<string>("ustbl:tray-acceleration-failed", (event) => {
          if (!disposed)
            toast({
              title: "GitHub 加速启动失败",
              description: event.payload,
              status: "error",
            });
        }),
      ]);
      return () => {
        launchUnlisten();
        launchRequestUnlisten();
        launchErrorUnlisten();
        friendsUnlisten();
        accelerationUnlisten();
        accelerationErrorUnlisten();
      };
    };
    const cleanup = setup();
    return () => {
      disposed = true;
      void cleanup.then((value) => value?.());
    };
  }, [openSharedModal, selectedInstance, toast]);
}
