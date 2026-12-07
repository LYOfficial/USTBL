import type { ModalProps } from "@chakra-ui/react";
import type { TFunction } from "i18next";
import { useCallback, useEffect, useRef, useState } from "react";
import type { useToast } from "@/contexts/toast";
import {
  MAX_RULES,
  PublishContext,
  PublishDraft,
  toPublishPayload,
} from "@/features/modpack-publish/modpack-publish-tree";
import { CampusPublishProgress } from "@/models/campus-modpack";
import { CampusModpackService } from "@/services/campus-modpack";

interface CampusPublishOptions {
  instanceId: string;
  modalProps: Pick<ModalProps, "isOpen" | "onClose">;
  isNewProject: boolean;
  projectChoice: string;
  projectName: string;
  summary: string;
  versionNumber: string;
  changelog: string;
  checkNameError: (value: string) => number;
  checkSummaryError: (value: string) => number;
  checkVersionError: (value: string) => number;
  context: PublishContext | null;
  draft: PublishDraft | null;
  previousFailed: boolean;
  t: TFunction;
  toast: ReturnType<typeof useToast>;
}

export function useCampusPublish({
  instanceId,
  modalProps,
  isNewProject,
  projectChoice,
  projectName,
  summary,
  versionNumber,
  changelog,
  checkNameError,
  checkSummaryError,
  checkVersionError,
  context,
  draft,
  previousFailed,
  t,
  toast,
}: CampusPublishOptions) {
  const [isPublishing, setIsPublishing] = useState(false);
  const publishingRef = useRef(false);
  const [progress, setProgress] = useState<CampusPublishProgress | null>(null);

  useEffect(() => {
    if (!modalProps.isOpen) return;
    return CampusModpackService.onPublishProgress((payload) => {
      if (payload.instanceId === instanceId) setProgress(payload);
    });
  }, [instanceId, modalProps.isOpen]);

  const handlePublish = useCallback(async () => {
    if (publishingRef.current) return;
    if (checkVersionError(versionNumber) !== 0) {
      toast({
        title: t("PublishModpackModal.error.invalidVersion"),
        status: "warning",
      });
      return;
    }
    if (!context || !draft || previousFailed) {
      toast({
        title: t("PublishModpackModal.error.previousRelease"),
        status: "warning",
      });
      return;
    }
    const { files, rules, conflicts } = toPublishPayload(context, draft);
    if (files.length === 0 && rules.length === 0) {
      toast({
        title: t("PublishModpackModal.error.noFileSelected"),
        status: "warning",
      });
      return;
    }
    if (rules.length > MAX_RULES) {
      toast({
        title: t("PublishModpackModal.error.tooManyRules", { max: MAX_RULES }),
        status: "warning",
      });
      return;
    }
    if (conflicts.length > 0) {
      toast({
        title: t("PublishModpackModal.error.bothVariants", {
          path: conflicts[0],
        }),
        status: "warning",
      });
      return;
    }
    if (
      isNewProject &&
      (checkNameError(projectName) !== 0 || checkSummaryError(summary) !== 0)
    ) {
      toast({
        title: t("PublishModpackModal.error.invalidProject"),
        status: "warning",
      });
      return;
    }

    publishingRef.current = true;
    setIsPublishing(true);
    setProgress(null);
    try {
      // The platform names a new project itself and returns its identifier.
      const response = await CampusModpackService.publishCampusModpack(
        instanceId,
        isNewProject ? null : projectChoice,
        isNewProject
          ? { name: projectName.trim(), summary: summary.trim() }
          : null,
        versionNumber.trim(),
        changelog,
        files,
        rules
      );
      if (response.status === "success") {
        // The upload goes on in the background; its result is told when done.
        toast({
          title: t("PublishModpackModal.started.title"),
          description: t("PublishModpackModal.started.description"),
          status: "info",
        });
        modalProps.onClose();
      } else {
        toast({
          title: response.message,
          description: response.details,
          status: "error",
        });
      }
    } finally {
      publishingRef.current = false;
      setIsPublishing(false);
      setProgress(null);
    }
  }, [
    changelog,
    checkNameError,
    checkSummaryError,
    checkVersionError,
    context,
    draft,
    instanceId,
    isNewProject,
    modalProps,
    previousFailed,
    projectChoice,
    projectName,
    summary,
    t,
    toast,
    versionNumber,
  ]);

  return { handlePublish, isPublishing, progress };
}
