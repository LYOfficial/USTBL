import type { ModalProps } from "@chakra-ui/react";
import type { TFunction } from "i18next";
import { useCallback, useEffect, useRef, useState } from "react";
import { useGlobalData } from "@/contexts/global-data";
import { useToast } from "@/contexts/toast";
import { InstanceError } from "@/enums/service-error";
import {
  failedUpdatePlans,
  rememberedChoices,
  resolvePlanChoices,
  withDefaultChoices,
} from "@/features/modpack-update/modpack-update-choices";
import { useConflictChoices } from "@/features/modpack-update/use-conflict-choices";
import { CampusInstallProgress } from "@/models/campus-modpack";
import { ModpackUpdateCheck, ModpackUpdatePlan } from "@/models/modpack-update";
import { CampusModpackService } from "@/services/campus-modpack";
import { ModpackUpdateService } from "@/services/modpack-update";
import { pendingUpdateLabels } from "@/utils/rename-suggestion";

type CheckPhase = "checking" | "checked" | "applying";

type PlanPhase = "idle" | "planning" | "planned" | "planFailed";

interface PlanError {
  message: string;
  details?: string;
}

export function useModpackUpdateFlow(
  instanceId: string,
  instanceName: string,
  modalProps: Pick<ModalProps, "onClose">,
  t: TFunction
) {
  const toast = useToast();
  const { getInstanceList, checkModpackUpdate } = useGlobalData();

  // A file picked to update a local import is only kept while this dialog is
  // open. An applied update clears it itself, so this is a no-op then.
  const handleClose = useCallback(() => {
    const platform = getInstanceList()?.find(
      (instance) => instance.id === instanceId
    )?.origin?.platform;
    if (platform === "local") {
      void ModpackUpdateService.discardLocalModpackUpdate(instanceId);
    }
    modalProps.onClose();
  }, [getInstanceList, instanceId, modalProps]);

  const [checkPhase, setCheckPhase] = useState<CheckPhase>("checking");
  const [planPhase, setPlanPhase] = useState<PlanPhase>("planning");
  const [check, setCheck] = useState<ModpackUpdateCheck | null>(null);
  const [plan, setPlan] = useState<ModpackUpdatePlan | null>(null);
  const { choices, choicesRef, setChoices, chooseAll, chooseOne, chooseMany } =
    useConflictChoices(plan);
  const [progress, setProgress] = useState<CampusInstallProgress | null>(null);
  const [confirmingRollback, setConfirmingRollback] = useState(false);
  const [planError, setPlanError] = useState<PlanError | null>(null);
  // Picks among the optional files this version added. They are part of the
  // plan: the backend hashes them, so a change prepares the plan again.
  const [optionalPicks, setOptionalPicks] = useState<string[]>([]);
  const [replanning, setReplanning] = useState(false);
  const optionalPicksRef = useRef(optionalPicks);
  optionalPicksRef.current = optionalPicks;
  const plannedPicksRef = useRef<string[]>([]);
  const replanInFlight = useRef(false);
  // Each run of the open/retry flow gets a token; a preview that answers to
  // an older token is stale (cancelled by the check or a retry) and dropped.
  const roundRef = useRef(0);
  // After a failed apply the choices stay until the re-check proves the plan
  // still is the one they were made for. The failed plan's hash travels in a
  // ref: runCheck clears the displayed plan before the new prepare answers.
  const keepChoicesForRecheckRef = useRef(false);
  const failedPlanHashRef = useRef<string | null>(null);
  // Synchronous in-flight guards so two clicks inside the same render frame
  // cannot both enter the backend. State updates alone are async and leave a
  // window for double submission.
  const applyInFlight = useRef(false);
  const checkInFlight = useRef(false);
  const rollbackInFlight = useRef(false);
  const resumeInFlight = useRef(false);
  const prepareInFlight = useRef(false);

  const preparePlan = useCallback(
    async (round: number) => {
      if (prepareInFlight.current) return;
      prepareInFlight.current = true;
      try {
        const response = await ModpackUpdateService.prepareModpackUpdate(
          instanceId,
          optionalPicksRef.current
        );
        if (roundRef.current !== round) return;
        if (response.status === "success") {
          plannedPicksRef.current = optionalPicksRef.current;
          const recheck = keepChoicesForRecheckRef.current;
          keepChoicesForRecheckRef.current = false;
          const failedPlanHash = failedPlanHashRef.current;
          failedPlanHashRef.current = null;
          failedUpdatePlans.delete(instanceId);
          const resolved = resolvePlanChoices({
            instanceId,
            newPlanHash: response.data.planHash,
            failedPlanHash,
            recheckAfterFailure: recheck,
            remembered: rememberedChoices,
            currentChoices: choicesRef.current,
          });
          setChoices(resolved.choices);
          if (resolved.toastPlanChanged) {
            toast({
              title: t("UpdateModpackModal.toast.planChanged"),
              status: "info",
            });
          }
          setPlan(response.data);
          setPlanPhase("planned");
        } else if (
          response.raw_error !== InstanceError.ModpackUpdatePrepareCancelled
        ) {
          setPlanError({
            message: response.message,
            details: response.details,
          });
          setPlanPhase("planFailed");
        } else {
          setPlanPhase("idle");
        }
      } finally {
        prepareInFlight.current = false;
      }
    },
    [instanceId, t, toast, choicesRef, setChoices]
  );

  const runCheck = useCallback(async () => {
    if (checkInFlight.current) return;
    checkInFlight.current = true;
    try {
      const round = ++roundRef.current;
      const failedHash = failedUpdatePlans.get(instanceId);
      if (failedHash) {
        keepChoicesForRecheckRef.current = true;
        failedPlanHashRef.current = failedHash;
        choicesRef.current = rememberedChoices.get(instanceId)?.choices ?? {};
        setChoices(choicesRef.current);
      }
      setCheckPhase("checking");
      setPlanPhase("planning");
      setPlan(null);
      setPlanError(null);
      if (!keepChoicesForRecheckRef.current) {
        setChoices({});
      }
      setConfirmingRollback(false);
      // A campus installation belongs to the task page, never the update planner.
      if (
        getInstanceList()?.find((instance) => instance.id === instanceId)
          ?.campusInstallPending
      ) {
        setCheck(await checkModpackUpdate(instanceId));
        setCheckPhase("checked");
        setPlanPhase("idle");
        return;
      }
      // An interrupted update is rolled back before anything is compared.
      const recovered =
        await ModpackUpdateService.recoverModpackUpdate(instanceId);
      if (
        recovered.status !== "success" &&
        recovered.raw_error === InstanceError.ModpackUpdateBusy
      ) {
        setCheck({
          status: "unknown",
          follow: true,
          canRollBack: false,
          reason: InstanceError.ModpackUpdateBusy,
        });
        setCheckPhase("checked");
        setPlanPhase("idle");
        return;
      }
      if (recovered.status === "success" && recovered.data) {
        getInstanceList(true);
      }
      // Check and preview run at the same time: the preview hits its cache
      // when nothing changed, and the check is the light listing request.
      const preparePromise = preparePlan(round);
      const result = await checkModpackUpdate(instanceId, false);
      if (roundRef.current !== round) return;
      setCheck(result);
      setCheckPhase("checked");
      if (result.status !== "available") {
        // No update: the preview is not worth waiting for; its answer, whenever
        // it comes, belongs to a finished round and is dropped.
        roundRef.current += 1;
        void ModpackUpdateService.cancelModpackUpdatePrepare(instanceId);
        setPlanPhase("idle");
        if (result.status === "upToDate") {
          // Only now is the local scan worth its hashing.
          const scanned = await checkModpackUpdate(instanceId, true);
          setCheck(scanned);
        }
      }
      await preparePromise;
    } finally {
      checkInFlight.current = false;
    }
  }, [
    instanceId,
    getInstanceList,
    checkModpackUpdate,
    preparePlan,
    choicesRef,
    setChoices,
  ]);

  // The opening check runs once per instance. runCheck also depends on
  // getInstanceList, whose identity changes on every instance list update
  // (e.g. play time writes), so it must not retrigger this effect: that
  // would restart recover + scan + prepare and discard the choices.
  const runCheckRef = useRef(runCheck);
  runCheckRef.current = runCheck;
  useEffect(() => {
    void runCheckRef.current();
  }, [instanceId]);

  // Save before submitting: even a completion before the acknowledgement can
  // clear these, without a later unmount writing stale choices back.
  useEffect(() => {
    if (plan && checkPhase !== "applying") {
      rememberedChoices.set(instanceId, {
        planHash: plan.planHash,
        choices,
      });
    }
  }, [instanceId, plan, choices, checkPhase]);

  useEffect(() => {
    return CampusModpackService.onInstallProgress((payload) => {
      if (payload.instanceId === instanceId) setProgress(payload);
    });
  }, [instanceId]);

  const replanForPicks = useCallback(async () => {
    if (replanInFlight.current) return;
    const round = roundRef.current;
    replanInFlight.current = true;
    setReplanning(true);
    try {
      let asked: string[];
      do {
        asked = optionalPicksRef.current;
        const response = await ModpackUpdateService.prepareModpackUpdate(
          instanceId,
          asked
        );
        if (roundRef.current !== round) return;
        if (response.status === "success") {
          plannedPicksRef.current = asked;
          setPlan(response.data);
        } else {
          toast({
            title: response.message,
            description: response.details,
            status: "error",
          });
          optionalPicksRef.current = plannedPicksRef.current;
          setOptionalPicks(plannedPicksRef.current);
          break;
        }
      } while (optionalPicksRef.current !== asked);
    } finally {
      replanInFlight.current = false;
      if (roundRef.current === round) {
        setReplanning(false);
      }
    }
  }, [instanceId, toast]);

  const handlePicksChange = useCallback(
    (picks: string[]) => {
      optionalPicksRef.current = picks;
      setOptionalPicks(picks);
      void replanForPicks();
    },
    [replanForPicks]
  );

  const handleApply = useCallback(async () => {
    if (!plan || applyInFlight.current) return;
    applyInFlight.current = true;
    try {
      rememberedChoices.set(instanceId, { planHash: plan.planHash, choices });
      setProgress(null);
      setCheckPhase("applying");
      // Take the plan off the screen so its buttons stop rendering.
      setPlanPhase("idle");
      // Note the old and new version labels for the rename suggestion once
      // the update finishes; without an old label nothing is suggested.
      const fromLabel = getInstanceList()?.find(
        (instance) => instance.id === instanceId
      )?.modpackVersion;
      if (fromLabel && plan.toLabel) {
        pendingUpdateLabels.set(instanceId, {
          from: fromLabel,
          to: plan.toLabel,
        });
      } else {
        pendingUpdateLabels.delete(instanceId);
      }
      const response = await ModpackUpdateService.applyModpackUpdate(
        instanceId,
        plan.planHash,
        withDefaultChoices(plan.conflicts, choices),
        optionalPicksRef.current
      );
      if (response.status !== "success") pendingUpdateLabels.delete(instanceId);
      if (response.status === "success") {
        toast({
          title: t("DownloadTasksPage.updateStarted"),
          description: instanceName,
          status: "info",
        });
        modalProps.onClose();
      } else {
        toast({
          title: response.message,
          description: response.details,
          status: "error",
        });
        // The plan may be stale or rolled back; start over from a fresh check.
        // The choices stay for the re-check: it clears them itself when the
        // plan turns out to be another one (and says so).
        keepChoicesForRecheckRef.current = true;
        failedPlanHashRef.current = plan.planHash;
        runCheck();
      }
    } finally {
      applyInFlight.current = false;
    }
  }, [
    plan,
    instanceId,
    choices,
    instanceName,
    getInstanceList,
    toast,
    t,
    modalProps,
    runCheck,
  ]);

  const handleRollback = useCallback(async () => {
    if (rollbackInFlight.current) return;
    rollbackInFlight.current = true;
    try {
      setCheckPhase("applying");
      setPlanPhase("idle");
      setProgress(null);
      const response =
        await ModpackUpdateService.rollbackModpackUpdate(instanceId);
      getInstanceList(true);
      if (response.status === "success") {
        toast({
          title: response.message,
          status: response.data ? "success" : "info",
        });
      } else {
        toast({
          title: response.message,
          description: response.details,
          status: "error",
        });
      }
      runCheck();
    } finally {
      rollbackInFlight.current = false;
    }
  }, [instanceId, getInstanceList, runCheck, toast]);

  const revealConflictFile = useCallback(
    async (path: string) => {
      const response = await ModpackUpdateService.revealModpackConflictFile(
        instanceId,
        path
      );
      if (response.status !== "success") {
        toast({
          title: response.message,
          description: response.details,
          status: "error",
        });
      }
    },
    [instanceId, toast]
  );

  const handleResume = useCallback(async () => {
    if (resumeInFlight.current) return;
    resumeInFlight.current = true;
    try {
      const response = await ModpackUpdateService.setModpackFollow(
        instanceId,
        true
      );
      if (response.status === "success") {
        getInstanceList(true);
        runCheck();
      } else {
        toast({
          title: response.message,
          description: response.details,
          status: "error",
        });
      }
    } finally {
      resumeInFlight.current = false;
    }
  }, [instanceId, getInstanceList, runCheck, toast]);

  const retryPlan = () => {
    const round = ++roundRef.current;
    setPlanPhase("planning");
    setPlanError(null);
    void preparePlan(round);
  };

  return {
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
  };
}
