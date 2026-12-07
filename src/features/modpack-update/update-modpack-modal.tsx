import {
  Alert,
  AlertIcon,
  Button,
  Modal,
  ModalBody,
  ModalCloseButton,
  ModalContent,
  ModalFooter,
  ModalHeader,
  ModalOverlay,
  ModalProps,
  Text,
  VStack,
} from "@chakra-ui/react";
import { useCallback, useDeferredValue, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { useLauncherConfig } from "@/contexts/config";
import { DiffExpandSignal } from "@/features/modpack-changes/diff-view";
import { FilePanelToolbar } from "@/features/modpack-changes/file-panel";
import { componentDisplayName } from "@/features/modpack-update/modpack-components";
import { PlanChangeGroups } from "@/features/modpack-update/modpack-update-lists";
import { sortConflicts } from "@/features/modpack-update/modpack-update-order";
import { VersionChangeRow } from "@/features/modpack-update/modpack-version-change";
import { OptionalFilesList } from "@/features/modpack-update/optional-files-list";
import { UpdateConflictPanel } from "@/features/modpack-update/update-conflict-panel";
import { UpdateModpackProgress } from "@/features/modpack-update/update-modpack-progress";
import { useModpackUpdateFlow } from "@/features/modpack-update/use-modpack-update-flow";
import { createPathMatcher, isQueryActive } from "@/utils/fuzzy-filter";

interface UpdateModpackModalProps extends Omit<ModalProps, "children"> {
  instanceId: string;
  instanceName: string;
}

const UpdateModpackModal: React.FC<UpdateModpackModalProps> = ({
  instanceId,
  instanceName,
  ...modalProps
}) => {
  const { t } = useTranslation();
  const { config } = useLauncherConfig();
  const primaryColor = config.appearance.theme.primaryColor;
  const {
    checkPhase,
    planPhase,
    check,
    plan,
    choices,
    chooseAll,
    chooseOne,
    chooseMany,
    progress,
    confirmingRollback,
    setConfirmingRollback,
    planError,
    optionalPicks,
    replanning,
    handleClose,
    runCheck,
    retryPlan,
    handlePicksChange,
    handleApply,
    handleRollback,
    revealConflictFile,
    handleResume,
  } = useModpackUpdateFlow(instanceId, instanceName, modalProps, t);
  const [fileQuery, setFileQuery] = useState("");

  // Display only: answers and "all" buttons still cover every conflict.
  const shownQuery = useDeferredValue(fileQuery);
  const matchesPath = useMemo(
    () => createPathMatcher(shownQuery),
    [shownQuery]
  );
  const shownPlan = useMemo(() => {
    if (!plan || !isQueryActive(shownQuery)) return plan;
    return {
      ...plan,
      changes: plan.changes.filter((change) => matchesPath(change.path)),
      autoMerged: plan.autoMerged.filter((change) => matchesPath(change.path)),
    };
  }, [plan, shownQuery, matchesPath]);
  // Display order only: `choices` and the plan hash do not depend on it.
  const shownConflicts = useMemo(
    () =>
      plan
        ? sortConflicts(plan.conflicts).filter((conflict) =>
            matchesPath(conflict.path)
          )
        : [],
    [plan, matchesPath]
  );

  // The toolbar covers both groups and conflicts; the conflict row has its own controls.
  const [groupExpandSignal, setGroupExpandSignal] = useState<DiffExpandSignal>({
    open: false,
    token: 0,
  });
  // Conflict cards start open; the two buttons open or close every card at once.
  const [expandSignal, setExpandSignal] = useState<DiffExpandSignal>({
    open: true,
    token: 0,
  });
  const expandAll = useCallback(
    (open: boolean) =>
      setExpandSignal((prev) => ({ open, token: prev.token + 1 })),
    []
  );
  const expandEverything = useCallback(
    (open: boolean) => {
      setGroupExpandSignal((prev) => ({ open, token: prev.token + 1 }));
      expandAll(open);
    },
    [expandAll]
  );

  const reasonText = (code?: string) =>
    code
      ? t(`UpdateModpackModal.reason.${code}`, { defaultValue: code })
      : undefined;

  const renderChecked = () => {
    if (!check) return null;
    switch (check.status) {
      case "available":
        return (
          <VStack align="start" spacing={2}>
            <Text>
              {t("UpdateModpackModal.status.available", {
                latest: check.latestLabel,
              })}
            </Text>
            {check.currentLabel && (
              <Text fontSize="xs" className="secondary-text">
                {t("UpdateModpackModal.label.current", {
                  current: check.currentLabel,
                })}
              </Text>
            )}
          </VStack>
        );
      case "upToDate":
        return <Text>{t("UpdateModpackModal.status.upToDate")}</Text>;
      case "localChanges":
        return (
          <VStack align="start" spacing={1}>
            <Text>{t("UpdateModpackModal.status.upToDate")}</Text>
            <Text fontSize="xs" className="secondary-text">
              {t("UpdateModpackModal.status.localChanges", {
                count: check.localChanges ?? 0,
              })}
            </Text>
          </VStack>
        );
      case "waitingLoader":
        return <Text>{t("UpdateModpackModal.status.waitingLoader")}</Text>;
      case "installing":
        return <Text>{t("InstanceSyncPage.ledger.badge.installing")}</Text>;
      case "paused":
        return <Text>{t("UpdateModpackModal.status.paused")}</Text>;
      case "notFollowing":
        return <Text>{t("UpdateModpackModal.status.notFollowing")}</Text>;
      case "needsRepair":
      case "unknown":
        return (
          <Alert status={check.status === "unknown" ? "warning" : "error"}>
            <AlertIcon />
            <VStack align="start" spacing={1}>
              <Text>{t(`UpdateModpackModal.status.${check.status}`)}</Text>
              {check.reason && (
                <Text fontSize="xs">{reasonText(check.reason)}</Text>
              )}
            </VStack>
          </Alert>
        );
    }
  };

  const renderPlan = () => {
    if (!plan) return null;
    if (plan.reinstallRequired) {
      return (
        <Alert status="warning">
          <AlertIcon />
          {t("UpdateModpackModal.plan.reinstallRequired", {
            latest: plan.toLabel,
          })}
        </Alert>
      );
    }
    if (plan.fastForward) {
      return (
        <Text>
          {t("UpdateModpackModal.plan.fastForward", { latest: plan.toLabel })}
        </Text>
      );
    }
    return (
      <VStack align="stretch" spacing={3}>
        <Text>
          {t("UpdateModpackModal.plan.summary", { latest: plan.toLabel })}
        </Text>
        {!!plan.newOptional?.length && (
          <VStack align="stretch" spacing={2}>
            <Text fontWeight="bold">{t("OptionalFiles.newTitle")}</Text>
            <Text fontSize="xs-sm" className="secondary-text">
              {t("OptionalFiles.newDescription")}
            </Text>
            <OptionalFilesList
              files={plan.newOptional}
              selected={optionalPicks}
              onChange={handlePicksChange}
              isDisabled={replanning}
            />
          </VStack>
        )}
        {(!!plan.componentChanges?.length || plan.loaderChange) && (
          <VStack align="stretch" spacing={1}>
            <Text fontWeight="medium">
              {t("UpdateModpackModal.plan.componentChanges.title")}
            </Text>
            {plan.componentChanges?.length ? (
              plan.componentChanges.map((change) => (
                <VersionChangeRow
                  key={change.uid}
                  name={componentDisplayName(change.uid)}
                  from={change.from}
                  to={change.to}
                />
              ))
            ) : plan.loaderChange ? (
              <VersionChangeRow
                name={plan.loaderChange.to.type}
                from={plan.loaderChange.from.version}
                to={plan.loaderChange.to.version}
              />
            ) : null}
          </VStack>
        )}
        {plan.restoreComponents && (
          <Text fontSize="xs-sm">
            {t("UpdateModpackModal.plan.restoreComponents")}
          </Text>
        )}
        {plan.changes.length + plan.autoMerged.length + plan.conflicts.length >
          0 && (
          <FilePanelToolbar
            query={fileQuery}
            onQueryChange={setFileQuery}
            onExpandAll={() => expandEverything(true)}
            onCollapseAll={() => expandEverything(false)}
          />
        )}
        {shownPlan &&
          isQueryActive(shownQuery) &&
          shownPlan.changes.length +
            shownPlan.autoMerged.length +
            shownConflicts.length ===
            0 && (
            <Text fontSize="xs-sm" className="secondary-text">
              {t("FileFilter.empty")}
            </Text>
          )}
        <PlanChangeGroups
          instanceId={instanceId}
          plan={shownPlan ?? plan}
          expandSignal={groupExpandSignal}
        />
        {plan.conflicts.length > 0 && (
          <UpdateConflictPanel
            conflictCount={plan.conflicts.length}
            shownQuery={shownQuery}
            shownConflicts={shownConflicts}
            choices={choices}
            primaryColor={primaryColor}
            chooseAll={chooseAll}
            chooseOne={chooseOne}
            chooseMany={chooseMany}
            revealConflictFile={revealConflictFile}
            expandSignal={expandSignal}
            expandAll={expandAll}
            t={t}
          />
        )}
      </VStack>
    );
  };

  const applying = checkPhase === "applying";
  const checking = checkPhase === "checking";
  // Waiting for the player: the actions on the instance are open.
  const idle =
    !applying &&
    !checking &&
    (planPhase === "idle" ||
      planPhase === "planned" ||
      planPhase === "planFailed");

  return (
    <Modal
      scrollBehavior="inside"
      // Diffs need the width; the rest of the flow stays compact.
      size={
        planPhase === "planned" && plan && plan.conflicts.length > 0
          ? { base: "2xl", lg: "4xl" }
          : { base: "lg", lg: "xl" }
      }
      autoFocus={false}
      closeOnOverlayClick={!applying}
      closeOnEsc={!applying}
      {...modalProps}
      onClose={handleClose}
    >
      <ModalOverlay />
      <ModalContent>
        <ModalHeader>
          {t("UpdateModpackModal.header.title", { name: instanceName })}
        </ModalHeader>
        {!applying && <ModalCloseButton />}
        <ModalBody>
          {(checking || planPhase === "planning") && (
            <Text className="secondary-text" mb={3}>
              {t(
                checking
                  ? "UpdateModpackModal.status.checking"
                  : "UpdateModpackModal.status.planning"
              )}
            </Text>
          )}
          {planPhase === "planning" && progress && (
            <Text className="secondary-text" fontSize="xs" mb={3}>
              {t(`Services.campusInstall.stage.${progress.stage}`, {
                done: progress.done,
                total: progress.total,
              })}
            </Text>
          )}
          {!checking && renderChecked()}
          {!checking && planPhase === "planFailed" && planError && (
            <Alert status="error" mt={3}>
              <AlertIcon />
              <VStack align="start" spacing={1}>
                <Text>{planError.message}</Text>
                {planError.details && (
                  <Text fontSize="xs">{reasonText(planError.details)}</Text>
                )}
              </VStack>
            </Alert>
          )}
          {planPhase === "planned" && renderPlan()}
          {idle && check?.canRollBack && (
            <VStack align="start" spacing={2} mt={4}>
              <Text fontSize="xs" className="secondary-text">
                {t("UpdateModpackModal.rollback.hint")}
              </Text>
              {confirmingRollback && (
                <Alert status="warning">
                  <AlertIcon />
                  {t("UpdateModpackModal.rollback.confirm")}
                </Alert>
              )}
            </VStack>
          )}
          {applying && (
            <UpdateModpackProgress
              progress={progress}
              primaryColor={primaryColor}
              t={t}
            />
          )}
        </ModalBody>
        <ModalFooter gap={2}>
          {idle && check?.canRollBack && (
            <Button
              variant="ghost"
              colorScheme={confirmingRollback ? "red" : undefined}
              onClick={() =>
                confirmingRollback
                  ? handleRollback()
                  : setConfirmingRollback(true)
              }
            >
              {t(
                confirmingRollback
                  ? "UpdateModpackModal.button.confirmRollback"
                  : "UpdateModpackModal.button.rollback"
              )}
            </Button>
          )}
          {idle && check?.status === "paused" && (
            <Button colorScheme={primaryColor} onClick={handleResume}>
              {t("UpdateModpackModal.button.resume")}
            </Button>
          )}
          {idle &&
            (check?.status === "unknown" ||
              check?.status === "needsRepair") && (
              <Button variant="ghost" onClick={runCheck}>
                {t("UpdateModpackModal.button.retry")}
              </Button>
            )}
          {!applying && planPhase === "planFailed" && (
            <Button colorScheme={primaryColor} onClick={retryPlan}>
              {t("UpdateModpackModal.button.retry")}
            </Button>
          )}
          {!applying &&
            planPhase === "planned" &&
            plan &&
            !plan.reinstallRequired && (
              <Button
                colorScheme={primaryColor}
                onClick={handleApply}
                isDisabled={replanning}
              >
                {t(
                  plan.fastForward
                    ? "UpdateModpackModal.button.sync"
                    : "UpdateModpackModal.button.apply"
                )}
              </Button>
            )}
        </ModalFooter>
      </ModalContent>
    </Modal>
  );
};

export default UpdateModpackModal;
