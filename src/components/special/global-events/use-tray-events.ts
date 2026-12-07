import { useEffect } from "react";
import type { useSharedModals } from "@/contexts/shared-modal";
import type { useToast } from "@/contexts/toast";
import type { InstanceSummary } from "@/models/instance/misc";
import { subscribeTauriEvent } from "@/utils/subscription";

export function useTrayEvents(
  openSharedModal: ReturnType<typeof useSharedModals>["openSharedModal"],
  selectedInstance: InstanceSummary | undefined,
  toast: ReturnType<typeof useToast>
) {
  useEffect(() => {
    const cleanups = [
      subscribeTauriEvent<string>("ustbl:tray-launch", (instanceId) => {
        if (instanceId) openSharedModal("launch", { instanceId });
      }),
      subscribeTauriEvent("ustbl:tray-launch-request", () => {
        if (selectedInstance) {
          openSharedModal("launch", { instanceId: selectedInstance.id });
        }
      }),
      subscribeTauriEvent<string>("ustbl:tray-launch-failed", (description) => {
        toast({
          title: "启动游戏失败",
          description,
          status: "error",
        });
      }),
      subscribeTauriEvent("ustbl:tray-friends", () => {
        openSharedModal("vustb-friends", { isTray: true });
      }),
      subscribeTauriEvent("ustbl:tray-acceleration-started", () => {
        toast({ title: "GitHub 加速已启动", status: "success" });
      }),
      subscribeTauriEvent<string>(
        "ustbl:tray-acceleration-failed",
        (description) => {
          toast({
            title: "GitHub 加速启动失败",
            description,
            status: "error",
          });
        }
      ),
    ];
    return () => {
      cleanups.forEach((stop) => stop());
    };
  }, [openSharedModal, selectedInstance, toast]);
}
