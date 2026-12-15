import {
  Button,
  Flex,
  HStack,
  IconButton,
  Progress,
  Text,
  Tooltip,
  VStack,
} from "@chakra-ui/react";
import { revealItemInDir } from "@tauri-apps/plugin-opener";
import { useRouter } from "next/router";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { LuChevronRight, LuSettings, LuTrash2 } from "react-icons/lu";
import {
  LuChevronDown,
  LuPause,
  LuPlay,
  LuRotateCcw,
  LuX,
} from "react-icons/lu";
import { CommonIconButton } from "@/components/common/common-icon-button";
import Empty from "@/components/common/empty";
import { OptionItem, OptionItemGroup } from "@/components/common/option-item";
import { Section } from "@/components/common/section";
import { useLauncherConfig } from "@/contexts/config";
import { useGlobalData } from "@/contexts/global-data";
import { useSharedModals } from "@/contexts/shared-modal";
import { destOf, parseTaskGroup, useTaskContext } from "@/contexts/task";
import { useToast } from "@/contexts/toast";
import { InstanceError } from "@/enums/service-error";
import {
  campusInstallCardState,
  campusInstallGroupInstanceId,
  campusInstallGroupLabel,
  campusInstallStageKey,
  campusInstallTaskIndeterminate,
  canDiscardRunningInstall,
  isCampusInstallGroup,
  localizeCampusInstallError,
  transferStageProgress,
} from "@/features/campus-install/campus-install-task";
import { useDiscardCampusInstall } from "@/features/campus-install/discard-campus-install";
import { TransferProgressText } from "@/features/campus-install/transfer-progress";
import { UnfinishedInstalls } from "@/features/campus-install/unfinished-installs";
import { UnfinishedPublishes } from "@/features/modpack-publish/unfinished-publishes";
import {
  isModpackUpdateGroup,
  localizeModpackUpdateError,
} from "@/features/modpack-update/modpack-update-task";
import {
  GTaskEventStatusEnums,
  TaskDesc,
  TaskDescStatusEnums,
  TaskGroupDesc,
  TaskParam,
  TaskTypeEnums,
} from "@/models/task";
import { ModpackUpdateService } from "@/services/modpack-update";
import { formatTimeInterval } from "@/utils/datetime";
import { localizeFileError } from "@/utils/file-error";
import { formatByteSize } from "@/utils/string";

export const DownloadTasksPage = () => {
  const { t } = useTranslation();
  const router = useRouter();
  const { openSharedModal } = useSharedModals();
  const toast = useToast();
  const { config } = useLauncherConfig();
  const { getInstanceList } = useGlobalData();
  const primaryColor = config.appearance.theme.primaryColor;

  const {
    tasks,
    installProgress,
    updateResults,
    handleScheduleProgressiveTaskGroup,
    handleCancelProgressiveTaskGroup,
    handleStopProgressiveTaskGroup,
    handleResumeProgressiveTaskGroup,
    handleClearHistoryTaskGroups,
  } = useTaskContext();

  const { discard, discarding } = useDiscardCampusInstall();

  const [taskGroupList, setTaskGroupList] = useState<
    [TaskGroupDesc, boolean][]
  >([]); // boolean is used to record accordion state.
  const [cancellingUpdates, setCancellingUpdates] = useState<string[]>([]);

  const cancelUpdate = async (instanceId: string) => {
    if (cancellingUpdates.includes(instanceId)) return;
    setCancellingUpdates((previous) => [...previous, instanceId]);
    try {
      const response =
        await ModpackUpdateService.cancelModpackUpdateApply(instanceId);
      if (response.status !== "success") {
        const busy = response.raw_error === InstanceError.ModpackUpdateBusy;
        toast({
          title: busy
            ? t("DownloadTasksPage.cancelUpdateBusy")
            : response.message,
          description: busy ? undefined : response.details,
          status: busy ? "info" : "error",
        });
      }
    } finally {
      setCancellingUpdates((previous) =>
        previous.filter((id) => id !== instanceId)
      );
    }
  };

  useEffect(() => {
    setTaskGroupList((prev) => {
      return tasks.map((task) => {
        return [
          task,
          prev.find((t) => t[0].taskGroup === task.taskGroup)?.[1] ?? true,
        ] as [TaskGroupDesc, boolean];
      });
    });
  }, [tasks, setTaskGroupList]);

  const toggleTaskExpansion = (taskGroup: string) => {
    setTaskGroupList((prevGroups) =>
      prevGroups.map((group) =>
        group[0].taskGroup === taskGroup ? [group[0], !group[1]] : group
      )
    );
  };

  const showTaskProgressInfo = (task: TaskDesc) => {
    let text = [];
    if (task.total > 0) {
      text.push(
        `${formatByteSize(task.current)} / ${formatByteSize(task.total)}`
      );
    } else if (task.current > 0) {
      text.push(formatByteSize(task.current));
    }
    if (task.speed !== undefined && (task.speed > 0 || task.current > 0)) {
      text.push(`${formatByteSize(task.speed)}/s`);
    }
    return text.join(" - ");
  };

  // An upload starts over by publishing again, not by retrying.
  const isRetryable = (group: TaskGroupDesc) =>
    group.taskDescs.every(
      (task) => task.payload.taskType === TaskTypeEnums.Download
    );

  const knownInstanceIds = (getInstanceList() ?? []).map((i) => i.id);

  const parseGroupTitle = (taskGroup: string) => {
    let { name, version, isRetry } = parseTaskGroup(taskGroup);

    return `${isRetry ? `${t(`DownloadTasksPage.task.retry`)} ` : ""}${t(
      `DownloadTasksPage.task.${name}`,
      {
        param: isModpackTransferGroup(taskGroup)
          ? campusInstallGroupLabel(taskGroup, knownInstanceIds)
          : version || "",
      }
    )}`;
  };

  const localizeReason = (group: TaskGroupDesc, reason?: string) =>
    isModpackUpdateGroup(group.taskGroup)
      ? localizeModpackUpdateError(t, reason)
      : isCampusInstallGroup(group.taskGroup)
        ? localizeCampusInstallError(t, reason)
        : localizeFileError(t, reason) ||
          reason ||
          t("DownloadTasksPage.label.error");

  const localizeTaskTitle = (group: TaskGroupDesc, task: TaskDesc) => {
    const { name } = parseTaskGroup(group.taskGroup);
    if (name !== "modpack-install" && name !== "modpack-update")
      return task.payload.filename;
    const stage = campusInstallStageKey(task.payload.filename);
    return t(`DownloadTasksPage.installStage.${stage}`, {
      defaultValue: task.payload.filename,
    });
  };

  const canPause = (group: TaskGroupDesc) =>
    !isModpackTransferGroup(group.taskGroup);

  const taskInstanceId = (taskGroup: string) =>
    installProgress[taskGroup]?.instanceId ??
    campusInstallGroupInstanceId(taskGroup, knownInstanceIds);

  const visibleGroups = taskGroupList.map(([group, expanded]) => {
    const active =
      group.status === GTaskEventStatusEnums.Started
        ? installProgress[group.taskGroup]
        : undefined;
    return {
      group,
      expanded,
      active,
      stage: active && transferStageProgress(active),
    };
  });

  return (
    <Section
      className="content-full-y"
      title={t("DownloadTasksPage.title")}
      withBackButton
      headExtra={
        <HStack>
          <CommonIconButton
            icon={LuTrash2}
            label={t("DownloadTasksPage.button.clearHistory")}
            onClick={handleClearHistoryTaskGroups}
            isDisabled={tasks.every(
              (t) =>
                t.status === GTaskEventStatusEnums.Started ||
                t.status === GTaskEventStatusEnums.Stopped
            )}
            size="xs"
            fontSize="sm"
            h={21}
          />
          <CommonIconButton
            icon={LuSettings}
            label={t("DownloadTasksPage.button.settings")}
            onClick={() => {
              router.push("/settings/download");
            }}
            size="xs"
            fontSize="sm"
            h={21}
          />
        </HStack>
      }
    >
      <VStack align="stretch" px="10%" spacing={4}>
        <UnfinishedPublishes />
        <UnfinishedInstalls />
        {taskGroupList.length === 0 && <Empty withIcon={false} size="sm" />}
        {visibleGroups.map(({ group, expanded, active, stage }) => (
          <OptionItemGroup
            key={group.taskGroup}
            items={[
              <VStack align="stretch" key={group.taskGroup}>
                <Flex justify="space-between" alignItems="center">
                  <Text fontSize="xs-sm" fontWeight="bold">
                    {parseGroupTitle(group.taskGroup)}
                  </Text>

                  <HStack alignItems="center">
                    {isModpackUpdateGroup(group.taskGroup) &&
                      updateResults[group.taskGroup]?.error && (
                        <Button
                          size="xs"
                          variant="ghost"
                          onClick={() => {
                            const result = updateResults[group.taskGroup];
                            openSharedModal("update-modpack", {
                              instanceId: result.instanceId,
                              instanceName: result.instanceName,
                            });
                          }}
                        >
                          {t("DownloadTasksPage.recheckUpdate")}
                        </Button>
                      )}
                    <Text fontSize="xs" className="secondary-text">
                      {group.finishedCount} / {group.taskDescs.length}
                    </Text>
                    {group.status === GTaskEventStatusEnums.Started &&
                      group.estimatedTime && (
                        <Text fontSize="xs" className="secondary-text">
                          {formatTimeInterval(group.estimatedTime.secs)}
                        </Text>
                      )}

                    {group.status === GTaskEventStatusEnums.Stopped && (
                      <Text fontSize="xs" className="secondary-text">
                        {t("DownloadTasksPage.label.paused")}
                      </Text>
                    )}

                    {group.status === GTaskEventStatusEnums.Completed && (
                      <Text fontSize="xs" className="secondary-text">
                        {t("DownloadTasksPage.label.completed")}
                      </Text>
                    )}

                    {campusInstallCardState(group.status, group.reason) ===
                      "failed" && (
                      <Text fontSize="xs" color="red.600">
                        {localizeReason(
                          group,
                          updateResults[group.taskGroup]?.error ||
                            group.reason ||
                            group.taskDescs.find(
                              (task) =>
                                task.status === TaskDescStatusEnums.Failed
                            )?.reason
                        )}
                      </Text>
                    )}

                    {group.status === GTaskEventStatusEnums.Cancelled && (
                      <Text fontSize="xs" color="red.600">
                        {t("DownloadTasksPage.label.cancelled")}
                      </Text>
                    )}

                    {canPause(group) &&
                      (group.status === GTaskEventStatusEnums.Stopped ||
                        group.status === GTaskEventStatusEnums.Started) && (
                        <Tooltip
                          label={t(
                            `DownloadTasksPage.button.${
                              group.status === GTaskEventStatusEnums.Started
                                ? "pause"
                                : "begin"
                            }`
                          )}
                        >
                          <IconButton
                            aria-label="pause / download"
                            icon={
                              group.status === GTaskEventStatusEnums.Started ? (
                                <LuPause />
                              ) : (
                                <LuPlay />
                              )
                            }
                            size="xs"
                            fontSize="sm"
                            h={21}
                            ml={1}
                            variant="ghost"
                            onClick={() => {
                              group.status === GTaskEventStatusEnums.Started
                                ? handleStopProgressiveTaskGroup(
                                    group.taskGroup
                                  )
                                : handleResumeProgressiveTaskGroup(
                                    group.taskGroup
                                  );
                            }}
                          />
                        </Tooltip>
                      )}

                    {(group.status === GTaskEventStatusEnums.Failed ||
                      group.status === GTaskEventStatusEnums.Cancelled) &&
                      isRetryable(group) && (
                        <Tooltip label={t("DownloadTasksPage.button.retry")}>
                          <IconButton
                            aria-label="retry"
                            icon={<LuRotateCcw />}
                            size="xs"
                            fontSize="sm"
                            h={21}
                            ml={1}
                            variant="ghost"
                            onClick={() =>
                              handleScheduleProgressiveTaskGroup(
                                "retry-" +
                                  parseTaskGroup(
                                    group.taskGroup
                                  ).rawName.replace(/^retry-/, ""),
                                group.taskDescs
                                  .filter(
                                    (t) =>
                                      t.status !== TaskDescStatusEnums.Completed
                                  )
                                  .map((t) => t.payload as TaskParam)
                              )
                            }
                          />
                        </Tooltip>
                      )}

                    {!isModpackTransferGroup(group.taskGroup) &&
                      group.status !== GTaskEventStatusEnums.Cancelled &&
                      group.status !== GTaskEventStatusEnums.Completed && (
                        <Tooltip label={t("General.cancel")}>
                          <IconButton
                            aria-label="cancel"
                            icon={<LuX />}
                            size="xs"
                            fontSize="sm"
                            h={21}
                            variant="ghost"
                            onClick={() =>
                              handleCancelProgressiveTaskGroup(group.taskGroup)
                            }
                          />
                        </Tooltip>
                      )}

                    {isModpackUpdateGroup(group.taskGroup) &&
                      group.status === GTaskEventStatusEnums.Started &&
                      taskInstanceId(group.taskGroup) && (
                        <Button
                          size="xs"
                          variant="ghost"
                          colorScheme="red"
                          isDisabled={cancellingUpdates.includes(
                            taskInstanceId(group.taskGroup)!
                          )}
                          onClick={() =>
                            void cancelUpdate(taskInstanceId(group.taskGroup)!)
                          }
                        >
                          {t("DownloadTasksPage.cancelUpdate")}
                        </Button>
                      )}

                    {isCampusInstallGroup(group.taskGroup) &&
                      group.status === GTaskEventStatusEnums.Started &&
                      taskInstanceId(group.taskGroup) && (
                        <Button
                          size="xs"
                          variant="ghost"
                          colorScheme="red"
                          isDisabled={
                            discarding ||
                            !canDiscardRunningInstall(
                              taskInstanceId(group.taskGroup)!,
                              tasks,
                              installProgress,
                              knownInstanceIds
                            )
                          }
                          onClick={() =>
                            discard(taskInstanceId(group.taskGroup)!)
                          }
                        >
                          {t("DownloadTasksPage.unfinishedInstall.discard")}
                        </Button>
                      )}

                    <IconButton
                      aria-label="toggle expansion"
                      icon={expanded ? <LuChevronDown /> : <LuChevronRight />}
                      size="xs"
                      fontSize="sm"
                      h={21}
                      variant="ghost"
                      onClick={() => toggleTaskExpansion(group.taskGroup)}
                    />
                  </HStack>
                </Flex>

                {group.status !== GTaskEventStatusEnums.Completed && (
                  <Progress
                    size="xs"
                    value={
                      !expanded && stage ? (stage.percent ?? 0) : group.progress
                    }
                    colorScheme={primaryColor}
                    // Every task in flight has no total (e.g. the platform
                    // stage of a publish): the bar is indeterminate instead
                    // of stalled mid-way by the estimated total.
                    isIndeterminate={
                      !expanded && stage
                        ? stage.percent === null
                        : group.taskDescs.some(
                            (t) => t.status === TaskDescStatusEnums.InProgress
                          ) &&
                          group.taskDescs
                            .filter(
                              (t) => t.status === TaskDescStatusEnums.InProgress
                            )
                            .every((t) => !t.total)
                    }
                    borderRadius="sm"
                    mb={1}
                  />
                )}
                {!expanded && active && (
                  <TransferProgressText progress={active} />
                )}
              </VStack>,

              ...(expanded
                ? group.taskDescs.map((task) => {
                    const current =
                      stage &&
                      stage.stage ===
                        campusInstallStageKey(task.payload.filename)
                        ? stage
                        : undefined;
                    return (
                      <OptionItem
                        key={`${task.taskId}-detail`}
                        title={localizeTaskTitle(group, task)}
                        description={
                          current && active ? (
                            <TransferProgressText progress={active} compact />
                          ) : (
                            task.status === TaskDescStatusEnums.InProgress &&
                            !isModpackTransferGroup(group.taskGroup) && (
                              <Text
                                fontSize="xs"
                                className="secondary-text"
                                mt={0.5}
                              >
                                {showTaskProgressInfo(task)}
                              </Text>
                            )
                          )
                        }
                      >
                        {task.status !== TaskDescStatusEnums.Completed &&
                          task.status !== TaskDescStatusEnums.Failed && (
                            <Progress
                              w={36}
                              size="xs"
                              aria-label={localizeTaskTitle(group, task)}
                              value={current?.percent ?? task.progress}
                              colorScheme={primaryColor}
                              // In progress without a total (e.g. the platform
                              // stage of a publish) is indeterminate too.
                              isIndeterminate={
                                current
                                  ? current.percent === null
                                  : isModpackTransferGroup(group.taskGroup)
                                    ? campusInstallTaskIndeterminate(task)
                                    : task.status ===
                                        TaskDescStatusEnums.Waiting ||
                                      (task.status ===
                                        TaskDescStatusEnums.InProgress &&
                                        !task.total)
                              }
                              borderRadius="sm"
                            />
                          )}
                        {task.status === TaskDescStatusEnums.Failed && (
                          <Tooltip label={localizeReason(group, task.reason)}>
                            <Text color="red.600" fontSize="xs">
                              {localizeReason(group, task.reason)}
                            </Text>
                          </Tooltip>
                        )}
                        {task.status === TaskDescStatusEnums.Completed &&
                          destOf(task.payload) && (
                            <CommonIconButton
                              icon="revealFile"
                              size="xs"
                              fontSize="sm"
                              h={21}
                              onClick={() =>
                                revealItemInDir(destOf(task.payload) ?? "")
                              }
                            />
                          )}
                      </OptionItem>
                    );
                  })
                : []),
            ]}
            maxFirstVisibleItems={6}
            enableShowAll={false}
          />
        ))}
      </VStack>
    </Section>
  );
};

export default DownloadTasksPage;

const isModpackTransferGroup = (group: string) =>
  isCampusInstallGroup(group) || isModpackUpdateGroup(group);
