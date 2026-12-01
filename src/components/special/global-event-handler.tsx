import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getAllWindows } from "@tauri-apps/api/window";
import { useRouter } from "next/router";
import { useCallback, useEffect, useMemo, useRef } from "react";
import { useLauncherConfig } from "@/contexts/config";
import { useGlobalData } from "@/contexts/global-data";
import { useSharedModals } from "@/contexts/shared-modal";
import { useToast } from "@/contexts/toast";
import useDeepLink from "@/hooks/deep-link";
import { useDragAndDrop, useTauriFileDrop } from "@/hooks/drag-and-drop";
import useKeyboardShortcut from "@/hooks/keyboard-shortcut";
import { useMemorySuggestions } from "@/hooks/memory-suggestion";
import { AccountService } from "@/services/account";
import { appendFriendMessage } from "@/services/friend-message-cache";
import { ModpackUpdateService } from "@/services/modpack-update";
import { shouldCheckInstance } from "@/utils/installing-instance";
import { buildUpdateNotificationMessage } from "@/utils/tray-notification";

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
  // version that has already been announced, so a repeated check does not
  // notify twice, while a later release still notifies again.
  const notifiedVersionRef = useRef<string | null>(null);
  const knownMessageIds = useRef<Set<number> | null>(null);

  // Modpack memory recommendations found after an install or an update.
  useMemorySuggestions(!isStandAlone);

  useEffect(() => {
    if (isStandAlone) return;
    const unlisten = listen("ustbl:vustb-session-expired", () => {
      toast({
        title: "像素北科登录已过期",
        description: "请在浏览器中重新授权，完成后会自动恢复账户同步。",
        status: "warning",
      });
    });
    return () => {
      void unlisten.then((stop) => stop());
    };
  }, [isStandAlone, toast]);

  const toastRef = useRef(toast);
  toastRef.current = toast;
  const startupWarningsFetchedRef = useRef(false);

  useEffect(() => {
    if (isStandAlone || startupWarningsFetchedRef.current) return;
    startupWarningsFetchedRef.current = true;
    // Both backend commands drain their state on first read, so they must run
    // once per app mount and never be cancelled by a toast identity change.
    invoke<string[]>("take_startup_corrupt_files")
      .then((files) => {
        for (const file of files) {
          const isAccount = file.includes("ustbl.account.json");
          toastRef.current({
            title: isAccount ? "账号文件已损坏" : "启动器设置文件已损坏",
            description: isAccount
              ? `需要重新登录。原文件备份为 ${file}`
              : `已恢复默认设置。原文件备份为 ${file}`,
            status: "warning",
          });
        }
      })
      .catch((error) => logger.error(error));

    invoke<string[]>("take_startup_write_protected_files")
      .then((files) => {
        for (const file of files) {
          const isAccount = file.includes("ustbl.account.json");
          toastRef.current({
            description: isAccount
              ? "无法读取账号文件（可能被其他程序占用）。本次登录及账号修改不会保存。请关闭占用程序后重启启动器。"
              : "无法读取启动器设置文件（可能被其他程序占用）。本次使用默认设置，运行期间的修改不会保存。请关闭占用程序后重启启动器。",
            status: "warning",
          });
        }
      })
      .catch((error) => logger.error(error));
  }, [isStandAlone]);

  const isMainWindowHidden = async () => {
    let mainWindow;
    try {
      mainWindow = (await getAllWindows()).find(
        (window) => window.label === "main"
      );
    } catch {
      return false;
    }
    if (!mainWindow) return false;
    const [visible, minimized] = await Promise.all([
      mainWindow.isVisible().catch(() => true),
      mainWindow.isMinimized().catch(() => false),
    ]);
    return !visible || minimized;
  };

  // True when the main window is not the active window: minimized to the tray,
  // hidden, or simply behind other windows. Used to decide whether a notice also
  // needs the bottom-right popup, which focuses itself and would otherwise steal
  // focus from a launcher the user is actively using.
  const isMainWindowUnfocused = async () => {
    let mainWindow;
    try {
      mainWindow = (await getAllWindows()).find(
        (window) => window.label === "main"
      );
    } catch {
      return false;
    }
    if (!mainWindow) return false;
    const [visible, minimized, focused] = await Promise.all([
      mainWindow.isVisible().catch(() => true),
      mainWindow.isMinimized().catch(() => false),
      mainWindow.isFocused().catch(() => true),
    ]);
    return !visible || minimized || !focused;
  };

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

  useEffect(() => {
    let disposed = false;
    let streamStarted = false;
    let nextAccountRetryAt = 0;
    let accountRetryDelay = 30000;
    let nextServerMessageRetryAt = 0;
    const poll = async () => {
      const now = Date.now();
      if (now < nextAccountRetryAt) return;
      const account = await AccountService.retrieveVustbAccount();
      if (disposed || account.status !== "success" || !account.data) {
        streamStarted = false;
        knownMessageIds.current = null;
        nextAccountRetryAt = Date.now() + accountRetryDelay;
        accountRetryDelay = Math.min(accountRetryDelay * 2, 300000);
        return;
      }
      nextAccountRetryAt = 0;
      accountRetryDelay = 30000;
      if (!streamStarted) {
        streamStarted = true;
        void AccountService.startVustbFriendMessageStream();
      }
      if (Date.now() < nextServerMessageRetryAt) return;
      const response = await AccountService.retrieveVustbServerMessages();
      if (disposed || response.status !== "success") {
        nextServerMessageRetryAt = Date.now() + 30000;
        return;
      }
      nextServerMessageRetryAt = 0;
      const messages = response.data.flatMap((group) => group.messages);
      const ids = new Set(messages.map((message) => message.id));
      if (knownMessageIds.current === null) {
        knownMessageIds.current = ids;
        return;
      }
      const quiet =
        window.localStorage.getItem("ustbl.message.quiet.global") === "true";
      if (!quiet) {
        const hidden = await isMainWindowHidden();
        if (hidden) {
          const freshMessages = messages
            .filter((message) => !knownMessageIds.current?.has(message.id))
            .filter(
              (message) =>
                window.localStorage.getItem(
                  `ustbl.message.quiet.server.${message.serverId}`
                ) !== "true"
            )
            .slice(-5);
          for (const message of freshMessages) {
            void invoke("show_message_notification", {
              message: `${message.serverName} · ${message.sender}: ${message.content}`,
            });
          }
        }
      }
      knownMessageIds.current = ids;
    };
    void poll();
    const timer = window.setInterval(() => void poll(), 30000);
    return () => {
      disposed = true;
      window.clearInterval(timer);
    };
  }, []);

  useEffect(() => {
    let disposed = false;
    void AccountService.startVustbFriendMessageStream();
    const unlisten = AccountService.onVustbFriendMessage(async (message) => {
      if (disposed) return;
      const account = await AccountService.retrieveVustbAccount();
      if (account.status !== "success" || !account.data) return;
      const currentUserId = Number(account.data.subject);
      const friendId =
        message.sender_id === currentUserId
          ? message.recipient_id
          : message.sender_id;
      appendFriendMessage(currentUserId, friendId, message);
      if (message.sender_id === currentUserId) return;
      if (window.localStorage.getItem("ustbl.message.quiet.global") === "true")
        return;
      if (
        window.localStorage.getItem(
          `ustbl.message.quiet.friend.${friendId}`
        ) === "true"
      )
        return;
      if (await isMainWindowHidden()) {
        void invoke("show_message_notification", {
          message: `${message.sender}: ${message.content}`,
        });
      }
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  // ----------------- Keyboard Shortcuts -----------------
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

  // ------------------- Drag and Drops -------------------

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

  // ---------------------- Deeplinks ---------------------

  // Note: These triggers appear to be ordinary strings on the surface,
  //       but they are actually syntactic sugar for JavaScript,
  //       being parsed into RegExp objects,
  //       which can affect the `Object.is()` comparison.
  const addAuthServerTrigger = useMemo(
    () => /^add-auth-server\/?(?:\?.*)?$/,
    []
  );
  const launchTrigger = useMemo(() => /^launch\/?(?:\?.*)?$/, []);

  const addAuthServerByDeeplink = useCallback(
    (path: string | URL) => {
      const url = new URL(path).searchParams.get("url") || "";
      const decodeUrl = decodeURIComponent(url);
      if (!isStandAlone && decodeUrl) {
        openSharedModal("add-auth-server", { presetUrl: decodeUrl });
      }
    },
    [isStandAlone, openSharedModal]
  );

  const quickLaunchGame = useCallback(
    (path: string | URL) => {
      const id = new URL(path).searchParams.get("id") || "";
      const decodeId = decodeURIComponent(id);
      if (!isStandAlone && decodeId) {
        // Delay the modal opening to ensure required app state/data (e.g. selected player in global-data context) is ready.
        // This is important when the app is opened via deeplink.
        // FIXME: find a better way to handle this.
        setTimeout(() => {
          openSharedModal("launch", { instanceId: decodeId });
        }, 500);
      }
    },
    [isStandAlone, openSharedModal]
  );

  useDeepLink({
    trigger: addAuthServerTrigger,
    onCall: addAuthServerByDeeplink,
  });

  useDeepLink({
    trigger: launchTrigger,
    onCall: quickLaunchGame,
  });

  return <>{children}</>;
};

export default GlobalEventHandler;
