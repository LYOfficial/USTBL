import { useEffect, useMemo, useState } from "react";
import type { useToast } from "@/contexts/toast";
import {
  PreviousRelease,
  PublishChange,
  PublishContext,
  PublishDraft,
  summarizePublish,
} from "@/features/modpack-publish/modpack-publish-tree";
import { CampusModpackService } from "@/services/campus-modpack";

interface PublishDraftOptions {
  instanceId: string;
  isOpen: boolean;
  isNewProject: boolean;
  projectChoice: string;
  projectsReady: boolean;
  publishBlockReason: string;
  toast: ReturnType<typeof useToast>;
}

const NO_CHANGES: PublishChange[] = [];

export function usePublishDraft({
  instanceId,
  isOpen,
  isNewProject,
  projectChoice,
  projectsReady,
  publishBlockReason,
  toast,
}: PublishDraftOptions) {
  const [context, setContext] = useState<PublishContext | null>(null);
  const [draft, setDraft] = useState<PublishDraft | null>(null);
  const [changes, setChanges] = useState<PublishChange[]>(NO_CHANGES);
  const [previous, setPrevious] = useState<PreviousRelease | null>(null);
  const [isModelLoading, setIsModelLoading] = useState(false);
  // Set when the line's previous release could not be read: publishing on a
  // guessed default would drop its files and rules, so it stays blocked.
  const [previousFailed, setPreviousFailed] = useState(false);

  // Start the tree from what the line's current release lists (§4 defaults,
  // worked out by the launcher); picking another target starts over.
  useEffect(() => {
    if (!isOpen || publishBlockReason !== "" || !projectsReady) {
      return;
    }
    let isActive = true;
    setPreviousFailed(false);
    setIsModelLoading(true);
    setContext(null);
    setDraft(null);
    setChanges(NO_CHANGES);
    setPrevious(null);
    CampusModpackService.prepareCampusModpackPublishTree(
      instanceId,
      isNewProject ? null : projectChoice
    )
      .then((response) => {
        if (!isActive) return;
        if (response.status === "success") {
          const { files, ghosts, rules, included, once } = response.data;
          setContext({ files, ghosts });
          setDraft({
            rules,
            included: new Set(included),
            once: new Set(once),
          });
          setChanges(response.data.changes);
          setPrevious(response.data.previous);
        } else {
          // Without a new project there is a release to start from; a
          // guessed default would drop its files and rules.
          if (!isNewProject) setPreviousFailed(true);
          toast({
            title: response.message,
            description: response.details,
            status: "error",
          });
        }
      })
      .finally(() => {
        if (isActive) setIsModelLoading(false);
      });
    return () => {
      isActive = false;
    };
  }, [
    instanceId,
    isNewProject,
    isOpen,
    projectChoice,
    projectsReady,
    publishBlockReason,
    toast,
  ]);

  // Worked out from the same payload `handlePublish` sends.
  const pushSummary = useMemo(
    () =>
      context && draft && !previousFailed
        ? summarizePublish(context, draft, previous, changes)
        : null,
    [changes, context, draft, previous, previousFailed]
  );

  return {
    context,
    draft,
    setDraft,
    changes,
    previous,
    isModelLoading,
    previousFailed,
    pushSummary,
  };
}
