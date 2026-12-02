import { useToast as useChakraToast } from "@chakra-ui/react";
import { useRouter } from "next/router";
import React, { createContext, useContext, useState } from "react";
import { useTranslation } from "react-i18next";
import { useLauncherConfig } from "@/contexts/config";
import { useGlobalData } from "@/contexts/global-data";
import { useSharedModals } from "@/contexts/shared-modal";
import { useInstallRecords } from "@/contexts/task/use-install-records";
import { useLoaderCompletion } from "@/contexts/task/use-loader-completion";
import { usePublishRecords } from "@/contexts/task/use-publish-records";
import {
  useGeneralTaskPercent,
  useTaskGroups,
} from "@/contexts/task/use-task-groups";
import { useUpdateResults } from "@/contexts/task/use-update-results";
import { useToast } from "@/contexts/toast";
import type {
  CampusInstallProgress,
  CampusUnfinishedInstall,
  CampusUnfinishedPublish,
} from "@/models/campus-modpack";
import type { ModpackUpdateFinished } from "@/models/modpack-update";
import {
  TaskGroupDesc,
  TaskParam,
  TaskPayload,
  TaskTypeEnums,
} from "@/models/task";

export { parseTaskGroup } from "@/contexts/task/task-group";

interface TaskContextType {
  installProgress: Record<string, CampusInstallProgress>;
  updateResults: Record<string, ModpackUpdateFinished>;
  tasks: TaskGroupDesc[];
  generalPercent: number | undefined; // General progress percentage for all tasks
  /** Publish records waiting on the user (§3.2.3); the nav-bar task button
   * counts these too, so it stays visible after a restart. */
  unfinishedPublishes: CampusUnfinishedPublish[];
  unfinishedInstalls: CampusUnfinishedInstall[];
  refreshUnfinishedInstalls: () => void;
  refreshUnfinishedPublishes: () => void;
  handleScheduleProgressiveTaskGroup: (
    taskGroup: string,
    params: TaskParam[]
  ) => void;
  handleCancelProgressiveTaskGroup: (taskGroup: string) => void;
  handleStopProgressiveTaskGroup: (taskGroup: string) => void;
  handleResumeProgressiveTaskGroup: (taskGroup: string) => void;
  handleClearHistoryTaskGroups: () => void;
}

export const TaskContext = createContext<TaskContextType | undefined>(
  undefined
);

export const TaskContextProvider: React.FC<{ children: React.ReactNode }> = ({
  children,
}) => {
  const toast = useToast();
  const { close: closeToast } = useChakraToast();
  const { getInstanceList, checkModpackUpdate } = useGlobalData();
  const router = useRouter();
  const { getJavaInfos } = useLauncherConfig();
  const { openSharedModal, openGenericConfirmDialog } = useSharedModals();
  const [tasks, setTasks] = useState<TaskGroupDesc[]>([]);
  const { t } = useTranslation();

  // Keep the loader completion effect before task retrieval and the aggregate
  // progress effect after the native listeners.
  useLoaderCompletion({ tasks, getInstanceList, toast, t, closeToast });
  const {
    handleScheduleProgressiveTaskGroup,
    handleCancelProgressiveTaskGroup,
    handleStopProgressiveTaskGroup,
    handleResumeProgressiveTaskGroup,
    handleClearHistoryTaskGroups,
  } = useTaskGroups({
    tasks,
    setTasks,
    t,
    toast,
    closeToast,
    getInstanceList,
    getJavaInfos,
    openSharedModal,
    openGenericConfirmDialog,
  });
  const updateResults = useUpdateResults({
    getInstanceList,
    checkModpackUpdate,
    openSharedModal,
    router,
    t,
    toast,
  });
  const { installProgress, unfinishedInstalls, refreshUnfinishedInstalls } =
    useInstallRecords({ setTasks, getInstanceList, t, toast });
  const { unfinishedPublishes, refreshUnfinishedPublishes } = usePublishRecords(
    {
      refreshUnfinishedInstalls,
      getInstanceList,
      t,
      toast,
    }
  );
  const generalPercent = useGeneralTaskPercent(tasks);

  return (
    <TaskContext.Provider
      value={{
        tasks,
        installProgress,
        updateResults,
        generalPercent,
        unfinishedPublishes,
        refreshUnfinishedPublishes,
        unfinishedInstalls,
        refreshUnfinishedInstalls,
        handleScheduleProgressiveTaskGroup,
        handleCancelProgressiveTaskGroup,
        handleStopProgressiveTaskGroup,
        handleResumeProgressiveTaskGroup,
        handleClearHistoryTaskGroups,
      }}
    >
      {children}
    </TaskContext.Provider>
  );
};

export const useTaskContext = (): TaskContextType => {
  const context = useContext(TaskContext);
  if (!context) {
    throw new Error("useTaskContext must be used within a TaskContextProvider");
  }
  return context;
};

/** Where a download writes to; other kinds of task have no destination. */
export const destOf = (payload: TaskPayload): string | undefined =>
  payload.taskType === TaskTypeEnums.Download ? payload.dest : undefined;
