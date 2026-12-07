import { useCallback } from "react";
import type { useSharedModals } from "@/contexts/shared-modal";
import { useDragAndDrop, useTauriFileDrop } from "@/hooks/drag-and-drop";

export function useLauncherFileDrop(
  isStandAlone: boolean,
  openSharedModal: ReturnType<typeof useSharedModals>["openSharedModal"]
) {
  const addAuthServerByDnD = useCallback(
    (data: string) => {
      const prefix = "authlib-injector:yggdrasil-server:";
      if (data.startsWith(prefix)) {
        const url = data.slice(prefix.length);
        const decodeUrl = decodeURIComponent(url);
        if (!isStandAlone && decodeUrl)
          openSharedModal("add-auth-server", { presetUrl: decodeUrl });
      }
    },
    [isStandAlone, openSharedModal]
  );

  useDragAndDrop({
    onDrop: addAuthServerByDnD,
  });

  const importModpackByDnD = useCallback(
    (path: string) => {
      if (!isStandAlone) openSharedModal("import-modpack", { path });
    },
    [isStandAlone, openSharedModal]
  );

  useTauriFileDrop({
    pattern: "\\.(zip|mrpack)$",
    onMatch: importModpackByDnD,
  });
}
