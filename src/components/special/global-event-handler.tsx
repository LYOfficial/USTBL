import { useRouter } from "next/router";
import { useLauncherDeepLinks } from "@/components/special/global-events/use-launcher-deep-links";
import { useLauncherFileDrop } from "@/components/special/global-events/use-launcher-file-drop";
import { useMessageNotifications } from "@/components/special/global-events/use-message-notifications";
import { useModpackUpdateNotification } from "@/components/special/global-events/use-modpack-update-notification";
import { useSessionExpiry } from "@/components/special/global-events/use-session-expiry";
import { useSpotlightShortcut } from "@/components/special/global-events/use-spotlight-shortcut";
import { useStartupWarnings } from "@/components/special/global-events/use-startup-warnings";
import { useTrayEvents } from "@/components/special/global-events/use-tray-events";
import { useVersionNotification } from "@/components/special/global-events/use-version-notification";
import { useLauncherConfig } from "@/contexts/config";
import { useGlobalData } from "@/contexts/global-data";
import { useSharedModals } from "@/contexts/shared-modal";
import { useToast } from "@/contexts/toast";
import { useMemorySuggestions } from "@/hooks/memory-suggestion";

// Handle global keyboard shortcuts, DnD events, etc.
const GlobalEventHandler: React.FC<{ children: React.ReactNode }> = ({
  children,
}) => {
  const { openSharedModal } = useSharedModals();
  const toast = useToast();
  const {
    selectedInstance,
    getInstanceList,
    modpackChecks,
    startupChecksDone,
  } = useGlobalData();
  const { newerVersion } = useLauncherConfig();
  const router = useRouter();
  const isStandAlone =
    router.pathname.startsWith("/standalone") ||
    router.pathname === "/tray-popup";

  // Modpack memory recommendations found after an install or an update.
  useMemorySuggestions(!isStandAlone);
  useSessionExpiry(isStandAlone, toast);
  useStartupWarnings(isStandAlone, toast);
  useTrayEvents(openSharedModal, selectedInstance, toast);
  useVersionNotification(isStandAlone, newerVersion, openSharedModal);
  useModpackUpdateNotification({
    isStandAlone,
    startupChecksDone,
    modpackChecks,
    getInstanceList,
    openSharedModal,
  });
  useMessageNotifications();
  useSpotlightShortcut(isStandAlone, openSharedModal);
  useLauncherFileDrop(isStandAlone, openSharedModal);
  useLauncherDeepLinks(isStandAlone, openSharedModal);

  return <>{children}</>;
};

export default GlobalEventHandler;
