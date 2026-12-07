import { useCallback, useState } from "react";
import type { useGlobalData } from "@/contexts/global-data";
import type { useToast } from "@/contexts/toast";
import { InvokeResponse } from "@/models/response";
import { ModpackUpdateService } from "@/services/modpack-update";

export function useChangeIgnores(
  instanceId: string,
  load: (keepShown?: boolean) => Promise<void>,
  toast: ReturnType<typeof useToast>,
  checkModpackUpdate: ReturnType<typeof useGlobalData>["checkModpackUpdate"]
) {
  const [busy, setBusy] = useState(false);

  /** Run an ignore or undo, then show the lists as they are now. */
  const changeIgnores = useCallback(
    async (action: () => Promise<InvokeResponse<null>>) => {
      setBusy(true);
      const response = await action();
      if (response.status !== "success") {
        toast({
          title: response.message,
          description: response.details,
          status: "error",
        });
      }
      await load(true);
      // The ledger's count excludes ignored parts.
      checkModpackUpdate(instanceId, true);
      setBusy(false);
    },
    [instanceId, load, toast, checkModpackUpdate]
  );

  const ignoreFile = (path: string, added: boolean, baseSha1?: string) =>
    changeIgnores(() =>
      added
        ? ModpackUpdateService.ignoreModpackAddedFile(instanceId, path)
        : ModpackUpdateService.ignoreModpackLocalChange(
            instanceId,
            path,
            baseSha1 ?? ""
          )
    );

  const ignoreRegion = (
    path: string,
    baseSha1: string | undefined,
    range: { start: number; end: number }
  ) =>
    changeIgnores(() =>
      ModpackUpdateService.ignoreModpackLocalChange(
        instanceId,
        path,
        baseSha1 ?? "",
        range
      )
    );

  const undoIgnore = (path: string, range?: { start: number; end: number }) =>
    changeIgnores(() =>
      ModpackUpdateService.unignoreModpackLocalChange(instanceId, path, range)
    );

  return { busy, ignoreFile, ignoreRegion, undoIgnore };
}
