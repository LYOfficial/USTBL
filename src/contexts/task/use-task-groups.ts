import React, { useCallback, useEffect, useState } from "react";
import type { Dispatch, SetStateAction } from "react";
import type { useSharedModals } from "@/contexts/shared-modal";
import { getTaskGroupCompletion } from "@/contexts/task/dispatch";
import type { TaskGroupCompletionOptions } from "@/contexts/task/dispatch";
import { parseTaskGroup } from "@/contexts/task/task-group";
import type { useToast } from "@/contexts/toast";
import {
  GTaskEventPayload,
  GTaskEventStatusEnums,
  PTaskEventPayload,
  PTaskEventStatusEnums,
  TaskGroupDesc,
  TaskParam,
} from "@/models/task";
import { InstanceService } from "@/services/instance";
import { TaskService } from "@/services/task";
import {
  applyGroupEvent,
  applyTaskEvent,
  withGroupInfo,
} from "@/utils/task-state";

interface TaskGroupOptions extends TaskGroupCompletionOptions {
  tasks: TaskGroupDesc[];
  setTasks: Dispatch<SetStateAction<TaskGroupDesc[]>>;
  closeToast: ReturnType<typeof useToast>["close"];
  openSharedModal: ReturnType<typeof useSharedModals>["openSharedModal"];
}

export function useTaskGroups({
  tasks,
  setTasks,
  t,
  toast,
  closeToast,
  getInstanceList,
  getJavaInfos,
  openSharedModal,
  openGenericConfirmDialog,
}: TaskGroupOptions) {
  const tasksRef = React.useRef<TaskGroupDesc[]>([]);
  tasksRef.current = tasks;
  const taskListRequest = React.useRef(0);
  const loaderPreparationsClaimed = React.useRef(new Set<string>());

  const handleRetrieveProgressTasks = useCallback(() => {
    const request = taskListRequest.current + 1;
    taskListRequest.current = request;
    TaskService.retrieveProgressiveTaskList().then((response) => {
      if (request !== taskListRequest.current) return;
      if (response.status === "success") {
        logger.info("Retrieved progressive tasks:", response.data);
        setTasks((prevTasks) => {
          let tasks = response.data
            .map((group) => {
              const prevGroup = prevTasks.find(
                (task) => task.taskGroup === group.taskGroup
              );
              return withGroupInfo(prevGroup || group);
            })
            .filter(
              (group) => group.status !== GTaskEventStatusEnums.Cancelled
            );
          tasks.sort((a, b) => {
            let { timestamp: aTime } = parseTaskGroup(a.taskGroup);
            let { timestamp: bTime } = parseTaskGroup(b.taskGroup);
            return bTime - aTime;
          });
          return tasks;
        });
      } else {
        toast({
          title: response.message,
          description: response.details,
          status: "error",
        });
      }
    });
  }, [setTasks, toast]);

  useEffect(() => {
    handleRetrieveProgressTasks();
  }, [handleRetrieveProgressTasks]);

  const handleScheduleProgressiveTaskGroup = useCallback(
    (taskGroup: string, params: TaskParam[]) => {
      TaskService.scheduleProgressiveTaskGroup(taskGroup, params).then(
        (response) => {
          // success toast will now be called by task context group listener
          if (response.status !== "success") {
            toast({
              title: response.message,
              description: response.details,
              status: "error",
            });
          }
        }
      );
    },
    [toast]
  );

  const handleCancelProgressiveTaskGroup = useCallback(
    (taskGroup: string) => {
      TaskService.cancelProgressiveTaskGroup(taskGroup).then((response) => {
        if (response.status !== "success") {
          toast({
            title: response.message,
            description: response.details,
            status: "error",
          });
        }
      });
    },
    [toast]
  );

  const handleStopProgressiveTaskGroup = useCallback(
    (taskGroup: string) => {
      TaskService.stopProgressiveTaskGroup(taskGroup).then((response) => {
        if (response.status !== "success") {
          toast({
            title: response.message,
            description: response.details,
            status: "error",
          });
        }
      });
    },
    [toast]
  );

  const handleResumeProgressiveTaskGroup = useCallback(
    (taskGroup: string) => {
      TaskService.resumeProgressiveTaskGroup(taskGroup).then((response) => {
        if (response.status !== "success") {
          toast({
            title: response.message,
            description: response.details,
            status: "error",
          });
        }
      });
    },
    [toast]
  );

  const isActiveGroup = (t: TaskGroupDesc) =>
    t.status === GTaskEventStatusEnums.Started ||
    t.status === GTaskEventStatusEnums.Stopped;

  const handleClearHistoryTaskGroups = useCallback(() => {
    tasks
      .filter((task) => !isActiveGroup(task))
      .forEach((group) => {
        void TaskService.deleteProgressiveTaskGroup(group.taskGroup);
      });
    setTasks((previous) => previous.filter(isActiveGroup));
  }, [setTasks, tasks]);

  useEffect(() => {
    const unlisten = TaskService.onProgressiveTaskUpdate(
      (payload: PTaskEventPayload) => {
        if (payload.event.status === PTaskEventStatusEnums.Failed) {
          logger.error(
            `Task ${payload.id} failed in group ${payload.taskGroup}: ${payload.event.reason}`
          );
        }
        setTasks((previous) => applyTaskEvent(previous, payload));
      }
    );

    return () => {
      unlisten();
    };
  }, [setTasks]);

  useEffect(() => {
    const unlisten = TaskService.onTaskGroupUpdate(
      (payload: GTaskEventPayload) => {
        logger.info(`Received task group update: ${payload.event}`);
        setTasks((previous) => applyGroupEvent(previous, payload));

        const { name, version } = parseTaskGroup(payload.taskGroup);

        if (
          (name === "loader-installer" || name === "optifine-installer") &&
          payload.event === GTaskEventStatusEnums.Completed &&
          version &&
          !loaderPreparationsClaimed.current.has(payload.taskGroup)
        ) {
          const instanceId = version;
          const component =
            name === "optifine-installer" ? "optifine" : "loader";
          loaderPreparationsClaimed.current.add(payload.taskGroup);
          InstanceService.prepareModLoaderInstall(instanceId, component)
            .then((response) => {
              if (response.status !== "success") {
                toast({
                  status: "error",
                  title: response.message,
                  description: response.details,
                });
                getInstanceList(true);
              }
            })
            .catch((error) => {
              logger.error(
                "Failed to prepare mod loader after installer download:",
                error
              );
              getInstanceList(true);
            });
        }

        // Modpack jobs report their own final result, independently of dialogs.
        // Installer-only groups continue into loader preparation silently.
        if (
          name !== "modpack-publish" &&
          name !== "modpack-install" &&
          name !== "modpack-update" &&
          name !== "loader-installer" &&
          name !== "optifine-installer"
        )
          toast({
            status:
              payload.event === GTaskEventStatusEnums.Failed
                ? "error"
                : "success",
            title: t(
              `Services.task.onTaskGroupUpdate.status.${payload.event}`,
              {
                param: t(`DownloadTasksPage.task.${name}`, {
                  param: version || "",
                }),
              }
            ),
          });

        if (payload.event === GTaskEventStatusEnums.Completed) {
          getTaskGroupCompletion(name, payload, tasksRef, {
            getInstanceList,
            getJavaInfos,
            openGenericConfirmDialog,
            toast,
            t,
          })?.();
        }
      }
    );
    return () => {
      unlisten();
    };
  }, [
    setTasks,
    t,
    toast,
    closeToast,
    getInstanceList,
    getJavaInfos,
    openSharedModal,
    openGenericConfirmDialog,
  ]);

  return {
    handleScheduleProgressiveTaskGroup,
    handleCancelProgressiveTaskGroup,
    handleStopProgressiveTaskGroup,
    handleResumeProgressiveTaskGroup,
    handleClearHistoryTaskGroups,
  };
}

export function useGeneralTaskPercent(tasks: TaskGroupDesc[]) {
  const [generalPercent, setGeneralPercent] = useState<number>();

  useEffect(() => {
    if (!tasks || !tasks.length) setGeneralPercent(undefined);
    else {
      let filteredTasks = tasks.filter(
        (t) => t.status === GTaskEventStatusEnums.Started
      );

      if (filteredTasks.length === 0) setGeneralPercent(undefined);
      else {
        setGeneralPercent(
          filteredTasks.reduce(
            (acc, group) => acc + (group.progress ?? 0) / filteredTasks.length,
            0
          )
        );
      }
    }
  }, [tasks]);

  return generalPercent;
}
