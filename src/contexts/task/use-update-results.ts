import type { TFunction } from "i18next";
import type { NextRouter } from "next/router";
import React, { useEffect, useState } from "react";
import type { useGlobalData } from "@/contexts/global-data";
import type { useSharedModals } from "@/contexts/shared-modal";
import type { useToast } from "@/contexts/toast";
import { InstanceError } from "@/enums/service-error";
import {
  finishModpackUpdate,
  localizeModpackUpdateError,
} from "@/features/modpack-update/modpack-update-task";
import type { ModpackUpdateFinished } from "@/models/modpack-update";
import { ModpackUpdateService } from "@/services/modpack-update";
import { enqueueSuggestionModal } from "@/utils/modal-queue";
import { takeRenameSuggestion } from "@/utils/rename-suggestion";

interface UpdateResultsOptions {
  getInstanceList: ReturnType<typeof useGlobalData>["getInstanceList"];
  checkModpackUpdate: ReturnType<typeof useGlobalData>["checkModpackUpdate"];
  openSharedModal: ReturnType<typeof useSharedModals>["openSharedModal"];
  router: NextRouter;
  t: TFunction;
  toast: ReturnType<typeof useToast>;
}

export function useUpdateResults({
  getInstanceList,
  checkModpackUpdate,
  openSharedModal,
  router,
  t,
  toast,
}: UpdateResultsOptions) {
  const [updateResults, setUpdateResults] = useState<
    Record<string, ModpackUpdateFinished>
  >({});

  // Keep the native listener mounted across list refreshes and navigation.
  const updateFinishedHandler = React.useRef<
    (payload: ModpackUpdateFinished) => void
  >(() => {});
  updateFinishedHandler.current = (payload) => {
    setUpdateResults((previous) => ({
      ...previous,
      [payload.group]: payload,
    }));
    finishModpackUpdate(payload, {
      refresh: () => {
        getInstanceList(true);
      },
      check: checkModpackUpdate,
      notify: (failed, error) => {
        const cancelled = error === InstanceError.ModpackInstallInterrupted;
        toast({
          title: t(
            cancelled
              ? "Services.instance.applyModpackUpdate.cancelled"
              : failed
                ? "Services.instance.applyModpackUpdate.error.title"
                : "Services.instance.applyModpackUpdate.success"
          ),
          description: error
            ? cancelled
              ? undefined
              : localizeModpackUpdateError(t, error)
            : payload.instanceName,
          status: cancelled ? "info" : failed ? "error" : "success",
        });
      },
      loaderPending: () => {
        toast({
          title: t("UpdateModpackModal.toast.loaderPending"),
          status: "info",
        });
        void router.push("/downloads");
      },
      suggestRename: (instanceId) => {
        const name = getInstanceList()?.find(
          (instance) => instance.id === instanceId
        )?.name;
        const suggestion = takeRenameSuggestion(instanceId, name);
        if (!suggestion) return;
        enqueueSuggestionModal((release) =>
          openSharedModal("rename-suggestion", {
            instanceId,
            version: suggestion.version,
            suggestedName: suggestion.suggested,
            onDone: release,
          })
        );
      },
    });
  };
  useEffect(
    () =>
      ModpackUpdateService.onUpdateFinished((payload) =>
        updateFinishedHandler.current(payload)
      ),
    []
  );

  return updateResults;
}
