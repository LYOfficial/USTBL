import { useCallback, useMemo } from "react";
import type { useSharedModals } from "@/contexts/shared-modal";
import useKeyboardShortcut from "@/hooks/keyboard-shortcut";

export function useSpotlightShortcut(
  isStandAlone: boolean,
  openSharedModal: ReturnType<typeof useSharedModals>["openSharedModal"]
) {
  const spotlightShortcuts = useMemo(
    () => ({
      macos: { metaKey: true, key: "S" },
      windows: { ctrlKey: true, key: "S" },
      linux: { ctrlKey: true, key: "S" },
    }),
    []
  );

  const openSpotlightSearch = useCallback(() => {
    if (!isStandAlone) openSharedModal("spotlight-search");
  }, [isStandAlone, openSharedModal]);

  useKeyboardShortcut(spotlightShortcuts, openSpotlightSearch);
}
