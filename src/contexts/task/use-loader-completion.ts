import type { TFunction } from "i18next";
import React, { useEffect, useState } from "react";
import type { useGlobalData } from "@/contexts/global-data";
import type { useToast } from "@/contexts/toast";
import type { TaskGroupDesc } from "@/models/task";
import { InstanceService } from "@/services/instance";
import { takeLoaderCompletions } from "@/utils/loader-completion";

interface LoaderCompletionOptions {
  tasks: TaskGroupDesc[];
  getInstanceList: ReturnType<typeof useGlobalData>["getInstanceList"];
  toast: ReturnType<typeof useToast>;
  t: TFunction;
  closeToast: ReturnType<typeof useToast>["close"];
}

export function useLoaderCompletion({
  tasks,
  getInstanceList,
  toast,
  t,
  closeToast,
}: LoaderCompletionOptions) {
  const loaderCompletionClaims = React.useRef(new Map<string, Set<string>>());
  const loaderInstallsInFlight = React.useRef(new Set<string>());
  const [loaderCompletionTick, setLoaderCompletionTick] = useState(0);

  useEffect(() => {
    for (const instanceId of takeLoaderCompletions(
      tasks,
      loaderCompletionClaims.current,
      loaderInstallsInFlight.current
    )) {
      loaderInstallsInFlight.current.add(instanceId);
      const instanceName = getInstanceList()?.find(
        (i) => i.id === instanceId
      )?.name;
      const loadingToast = toast({
        title: t("Services.instance.finishModLoaderInstall.loading", {
          instanceName,
        }),
        status: "loading",
      });
      InstanceService.finishModLoaderInstall(instanceId)
        .then((response) => {
          if (response.status === "success" && !response.data) return;
          toast({
            title: response.message,
            description:
              response.status === "success" ? undefined : response.details,
            status: response.status === "success" ? "success" : "error",
          });
          if (response.status === "success") getInstanceList(true);
        })
        .catch((error) =>
          logger.error("Failed to finish loader install:", error)
        )
        .finally(() => {
          closeToast(loadingToast);
          loaderInstallsInFlight.current.delete(instanceId);
          // A second runtime group may have finished while this invocation
          // waited for the backend's scan to publish the instance.
          setLoaderCompletionTick((tick) => tick + 1);
        });
    }
  }, [tasks, loaderCompletionTick, getInstanceList, toast, t, closeToast]);
}
