import { emit } from "@tauri-apps/api/event";
import type { TFunction } from "i18next";
import type { MutableRefObject } from "react";
import type { useLauncherConfig } from "@/contexts/config";
import type { useGlobalData } from "@/contexts/global-data";
import type { useSharedModals } from "@/contexts/shared-modal";
import type { useToast } from "@/contexts/toast";
import { OtherResourceType } from "@/enums/resource";
import type { GTaskEventPayload, TaskGroupDesc } from "@/models/task";
import { ConfigService } from "@/services/config";

export interface TaskGroupCompletionOptions {
  getInstanceList: ReturnType<typeof useGlobalData>["getInstanceList"];
  getJavaInfos: ReturnType<typeof useLauncherConfig>["getJavaInfos"];
  openGenericConfirmDialog: ReturnType<
    typeof useSharedModals
  >["openGenericConfirmDialog"];
  toast: ReturnType<typeof useToast>;
  t: TFunction;
}

export function getTaskGroupCompletion(
  name: string,
  payload: GTaskEventPayload,
  tasksRef: MutableRefObject<TaskGroupDesc[]>,
  {
    getInstanceList,
    getJavaInfos,
    openGenericConfirmDialog,
    toast,
    t,
  }: TaskGroupCompletionOptions
): (() => void) | undefined {
  switch (name) {
    case "game-client":
    case "change-mod-loader":
      return () => {
        getInstanceList(true);
      };
    case "mod":
    case "mod-update":
      return () => {
        emit("instance:refresh-resource-list", OtherResourceType.Mod);
      };
    case "resourcepack":
      return () => {
        emit("instance:refresh-resource-list", OtherResourceType.ResourcePack);
      };
    case "shader":
      return () => {
        emit("instance:refresh-resource-list", OtherResourceType.ShaderPack);
      };
    case "launcher-update":
      return () => {
        const group = tasksRef.current.find(
          (t) => t.taskGroup === payload.taskGroup
        );
        const filename = group?.taskDescs[0]?.payload.filename || "";
        if (!filename) return;
        void ConfigService.verifyLauncherUpdate(filename).then((response) => {
          if (response.status !== "success") {
            toast({
              title: response.message,
              description: response.details,
              status: "error",
            });
            return;
          }
          openGenericConfirmDialog({
            title: t("RestartForUpdateConfirmDialog.title"),
            body: t("RestartForUpdateConfirmDialog.body", {
              version: response.data,
            }),
            btnOK: t("RestartForUpdateConfirmDialog.button.install"),
            btnCancel: t("RestartForUpdateConfirmDialog.button.later"),
            onOKCallback: () => {
              void ConfigService.installLauncherUpdate(filename, true).then(
                (installResponse) => {
                  if (installResponse.status !== "success") {
                    toast({
                      title: installResponse.message,
                      description: installResponse.details,
                      status: "error",
                    });
                  }
                }
              );
            },
          });
        });
      };
    case "mojang-java":
      return () => {
        getJavaInfos(true);
      };
    default:
      return undefined;
  }
}
