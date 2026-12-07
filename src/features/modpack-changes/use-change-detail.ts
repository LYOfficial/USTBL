import { useCallback, useEffect, useState } from "react";
import type { useToast } from "@/contexts/toast";
import {
  ModpackChangeDetail,
  ModpackIgnoredItem,
} from "@/models/modpack-update";
import { ModpackUpdateService } from "@/services/modpack-update";

export function useChangeDetail(
  instanceId: string,
  toast: ReturnType<typeof useToast>
) {
  const [detail, setDetail] = useState<ModpackChangeDetail | null>(null);
  const [failed, setFailed] = useState(false);
  const [ignored, setIgnored] = useState<ModpackIgnoredItem[]>([]);

  const load = useCallback(
    async (keepShown = false) => {
      if (!keepShown) {
        setDetail(null);
        setFailed(false);
      }
      const [response, ignores] = await Promise.all([
        ModpackUpdateService.listModpackChangeDetail(instanceId),
        ModpackUpdateService.listModpackIgnores(instanceId),
      ]);
      if (response.status === "success") {
        setDetail(response.data);
      } else {
        toast({
          title: response.message,
          description: response.details,
          status: "error",
        });
        if (!keepShown) setFailed(true);
      }
      if (ignores.status === "success") setIgnored(ignores.data);
    },
    [instanceId, toast]
  );

  useEffect(() => {
    load();
  }, [load]);

  const revealFile = useCallback(
    async (path: string) => {
      const response = await ModpackUpdateService.revealModpackConflictFile(
        instanceId,
        path
      );
      if (response.status !== "success") {
        toast({
          title: response.message,
          description: response.details,
          status: "error",
        });
      }
    },
    [instanceId, toast]
  );

  return { detail, failed, ignored, load, revealFile };
}
