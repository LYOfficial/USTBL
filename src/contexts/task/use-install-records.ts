import type { TFunction } from "i18next";
import { useCallback, useEffect, useState } from "react";
import type { Dispatch, SetStateAction } from "react";
import type { useGlobalData } from "@/contexts/global-data";
import type { useToast } from "@/contexts/toast";
import {
  localizeCampusInstallError,
  removeCampusInstallGroups,
} from "@/features/campus-install/campus-install-task";
import type {
  CampusInstallProgress,
  CampusUnfinishedInstall,
} from "@/models/campus-modpack";
import type { TaskGroupDesc } from "@/models/task";
import { CampusModpackService } from "@/services/campus-modpack";

interface InstallRecordsOptions {
  setTasks: Dispatch<SetStateAction<TaskGroupDesc[]>>;
  getInstanceList: ReturnType<typeof useGlobalData>["getInstanceList"];
  t: TFunction;
  toast: ReturnType<typeof useToast>;
}

export function useInstallRecords({
  setTasks,
  getInstanceList,
  t,
  toast,
}: InstallRecordsOptions) {
  const [installProgress, setInstallProgress] = useState<
    Record<string, CampusInstallProgress>
  >({});
  const [unfinishedInstalls, setUnfinishedInstalls] = useState<
    CampusUnfinishedInstall[]
  >([]);

  const refreshUnfinishedInstalls = useCallback(() => {
    CampusModpackService.listCampusModpackInstallJobs().then((response) => {
      if (response.status === "success") setUnfinishedInstalls(response.data);
    });
  }, []);

  useEffect(
    () =>
      CampusModpackService.onInstallGroupsRemoved((groups) => {
        setTasks((previous) => removeCampusInstallGroups(previous, groups));
        setInstallProgress((previous) =>
          Object.fromEntries(
            Object.entries(previous).filter(
              ([group]) => !groups.includes(group)
            )
          )
        );
      }),
    [setTasks]
  );

  useEffect(
    () =>
      CampusModpackService.onInstallProgress((progress) => {
        if (progress.group) {
          setInstallProgress((previous) => ({
            ...previous,
            [progress.group!]: progress,
          }));
        }
      }),
    []
  );

  useEffect(
    () =>
      CampusModpackService.onInstallFinished((payload) => {
        refreshUnfinishedInstalls();
        if (!payload.error) getInstanceList(true);
        toast({
          title: t(
            payload.error
              ? "Services.instance.installCampusModpack.error.title"
              : "Services.instance.installCampusModpack.success"
          ),
          description: payload.error
            ? localizeCampusInstallError(t, payload.error)
            : undefined,
          status: payload.error ? "error" : "success",
        });
      }),
    [getInstanceList, refreshUnfinishedInstalls, t, toast]
  );

  return { installProgress, unfinishedInstalls, refreshUnfinishedInstalls };
}
