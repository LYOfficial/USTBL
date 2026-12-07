import { useCallback, useEffect, useRef, useState } from "react";
import { useGlobalData } from "@/contexts/global-data";
import type { useToast } from "@/contexts/toast";
import { publishTargetAfterLoad } from "@/features/modpack-publish/modpack-publish-tree";
import { CampusModpackProject } from "@/models/campus-modpack";
import { CampusModpackService } from "@/services/campus-modpack";

export const NEW_PROJECT = "__new__";

export function usePublishTarget(
  instanceId: string,
  instanceName: string,
  isOpen: boolean,
  toast: ReturnType<typeof useToast>
) {
  const { getInstanceList } = useGlobalData();
  const [projects, setProjects] = useState<CampusModpackProject[]>([]);
  const [projectChoice, setProjectChoice] = useState(NEW_PROJECT);
  // The project list is in and the default target is set; the tree waits for
  // it so that it is not built for a target that is replaced at once.
  const [projectsReady, setProjectsReady] = useState(false);
  // What the user picked (null is "new project"); undefined until they do.
  const userChoice = useRef<string | null | undefined>(undefined);
  const origin = getInstanceList()?.find(
    (instance) => instance.id === instanceId
  )?.origin;
  const originRef = useRef(origin);
  originRef.current = origin;
  const [projectName, setProjectName] = useState(instanceName);
  const [summary, setSummary] = useState("");
  const [versionNumber, setVersionNumber] = useState("");
  const [changelog, setChangelog] = useState("");
  // The publishability gate: "unknown" while the check is in flight, a reason
  // string when the instance cannot be published, "" when it passed.
  const [publishBlockReason, setPublishBlockReason] = useState<
    string | "unknown"
  >("unknown");

  const isNewProject = projectChoice === NEW_PROJECT;

  const checkNameError = useCallback((value: string): number => {
    const trimmed = value.trim();
    if (trimmed === "") return 1;
    if (trimmed.length > 128) return 2;
    return 0;
  }, []);

  const checkSummaryError = useCallback((value: string): number => {
    return value.length > 512 ? 1 : 0;
  }, []);

  const checkVersionError = useCallback((value: string): number => {
    const trimmed = value.trim();
    if (trimmed === "") return 1;
    if (trimmed.length > 64) return 2;
    return 0;
  }, []);

  const checkChangelogError = useCallback((value: string): number => {
    return value.length > 20000 ? 1 : 0;
  }, []);

  useEffect(() => {
    if (!isOpen) return;
    let isActive = true;
    setPublishBlockReason("unknown");
    setProjectsReady(false);
    setProjectChoice(NEW_PROJECT);
    setProjectName(instanceName);
    setSummary("");
    setVersionNumber("");
    setChangelog("");
    userChoice.current = undefined;

    CampusModpackService.checkCampusModpackPublishable(instanceId).then(
      (response) => {
        if (!isActive) return;
        if (response.status !== "success") {
          setPublishBlockReason(response.details || response.message);
          return;
        }
        setPublishBlockReason("");

        CampusModpackService.listCampusModpackProjects().then((response) => {
          if (!isActive) return;
          if (response.status === "success") {
            setProjects(response.data);
            // Default to the project the instance came from, once per open
            // and never over a choice the user already made.
            setProjectChoice(
              publishTargetAfterLoad(
                userChoice.current,
                originRef.current,
                response.data
              ) ?? NEW_PROJECT
            );
          } else {
            toast({
              title: response.message,
              description: response.details,
              status: "error",
            });
          }
          setProjectsReady(true);
        });
      }
    );

    return () => {
      isActive = false;
      setProjectsReady(false);
    };
  }, [instanceId, instanceName, isOpen, toast]);

  const chooseProject = (value: string) => {
    userChoice.current = value === NEW_PROJECT ? null : value;
    setProjectChoice(value);
  };

  return {
    projects,
    projectChoice,
    projectsReady,
    publishBlockReason,
    isNewProject,
    chooseProject,
    projectName,
    setProjectName,
    summary,
    setSummary,
    versionNumber,
    setVersionNumber,
    changelog,
    setChangelog,
    checkNameError,
    checkSummaryError,
    checkVersionError,
    checkChangelogError,
  };
}
