import { useEffect } from "react";
import type { useToast } from "@/contexts/toast";
import { subscribeTauriEvent } from "@/utils/subscription";

export function useSessionExpiry(
  isStandAlone: boolean,
  toast: ReturnType<typeof useToast>
) {
  useEffect(() => {
    if (isStandAlone) return;
    return subscribeTauriEvent("ustbl:vustb-session-expired", () => {
      toast({
        title: "像素北科登录已过期",
        description: "请在浏览器中重新授权，完成后会自动恢复账户同步。",
        status: "warning",
      });
    });
  }, [isStandAlone, toast]);
}
