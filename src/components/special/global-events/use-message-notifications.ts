import { invoke } from "@tauri-apps/api/core";
import { getAllWindows } from "@tauri-apps/api/window";
import { useEffect, useRef } from "react";
import { AccountService } from "@/services/account";
import { appendFriendMessage } from "@/services/friend-message-cache";

export function useMessageNotifications() {
  const knownMessageIds = useRef<Set<number> | null>(null);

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
}
