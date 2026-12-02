import { invoke } from "@tauri-apps/api/core";
import { useEffect, useRef } from "react";
import type { useToast } from "@/contexts/toast";

export function useStartupWarnings(
  isStandAlone: boolean,
  toast: ReturnType<typeof useToast>
) {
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
}
