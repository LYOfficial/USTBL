import type { TFunction } from "i18next";
import { useCallback, useEffect, useState } from "react";
import type { useGlobalData } from "@/contexts/global-data";
import type { useToast } from "@/contexts/toast";
import type { CampusUnfinishedPublish } from "@/models/campus-modpack";
import { CampusModpackService } from "@/services/campus-modpack";
import { localizeFileError } from "@/utils/file-error";

interface PublishRecordsOptions {
  refreshUnfinishedInstalls: () => void;
  getInstanceList: ReturnType<typeof useGlobalData>["getInstanceList"];
  t: TFunction;
  toast: ReturnType<typeof useToast>;
}

export function usePublishRecords({
  refreshUnfinishedInstalls,
  getInstanceList,
  t,
  toast,
}: PublishRecordsOptions) {
  const [unfinishedPublishes, setUnfinishedPublishes] = useState<
    CampusUnfinishedPublish[]
  >([]);

  const refreshUnfinishedPublishes = useCallback(() => {
    CampusModpackService.listCampusModpackPublishJobs().then((response) => {
      if (response.status === "success") setUnfinishedPublishes(response.data);
    });
  }, []);

  // The records drive the nav-bar task button too, so they are fetched here
  // once, on every publish ending, and on a slow timer — the components
  // showing them never poll on their own (§3.2.2, 10-23 addition).
  useEffect(() => {
    refreshUnfinishedPublishes();
    refreshUnfinishedInstalls();
    const timer = setInterval(() => {
      refreshUnfinishedPublishes();
      refreshUnfinishedInstalls();
    }, 3000);
    return () => clearInterval(timer);
  }, [refreshUnfinishedInstalls, refreshUnfinishedPublishes]);

  // A publish runs in the background; this is where its result is told.
  useEffect(() => {
    return CampusModpackService.onPublishFinished((payload) => {
      refreshUnfinishedPublishes();
      if (payload.error !== undefined) {
        toast({
          title: t("Services.instance.publishCampusModpack.error.title"),
          description:
            localizeFileError(t, payload.error) ??
            t(
              `Services.instance.publishCampusModpack.error.description.${payload.error}`,
              { defaultValue: payload.error }
            ),
          status: "error",
        });
        return;
      }
      const adoption = payload.outcome?.adoption;
      if (adoption === "followed") getInstanceList(true);
      const skipped = payload.outcome?.skipped.length ?? 0;
      const locallyDeleted = payload.outcome?.locallyDeleted ?? 0;
      const notes = [
        skipped > 0 ? t("PublishModpackModal.skipped", { count: skipped }) : "",
        adoption && adoption !== "followed"
          ? t(`PublishModpackModal.adoption.${adoption}`)
          : locallyDeleted > 0
            ? t("PublishModpackModal.adoption.localDeleted", {
                count: locallyDeleted,
              })
            : "",
        adoption && adoption !== "followed" && locallyDeleted > 0
          ? t("PublishModpackModal.adoption.localDeleted", {
              count: locallyDeleted,
            })
          : "",
      ].filter(Boolean);
      toast({
        title: t("Services.instance.publishCampusModpack.success"),
        description: notes.length > 0 ? notes.join(" ") : undefined,
        status: "success",
      });
    });
  }, [getInstanceList, refreshUnfinishedPublishes, t, toast]);

  return { unfinishedPublishes, refreshUnfinishedPublishes };
}
