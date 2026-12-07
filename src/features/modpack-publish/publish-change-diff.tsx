import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { diffReasonKey } from "@/features/modpack-changes/diff-reason";
import { FileDiffBody } from "@/features/modpack-changes/file-diff-body";
import { PublishChange } from "@/features/modpack-publish/modpack-publish-tree";
import { PublishFileDiff } from "@/models/modpack-update";
import { CampusModpackService } from "@/services/campus-modpack";
import { formatByteSize } from "@/utils/string";

interface PublishChangeDiffProps {
  instanceId: string;
  change: PublishChange;
}

/**
 * How a file's content differs from the previous release.
 */
const PublishChangeDiff: React.FC<PublishChangeDiffProps> = ({
  instanceId,
  change,
}) => {
  const { t } = useTranslation();
  // undefined while loading.
  const [diff, setDiff] = useState<PublishFileDiff | null | undefined>();

  useEffect(() => {
    if (!change.previousSha1) {
      setDiff({ hunks: null, unavailable: "baseMissing" });
      return;
    }
    let isActive = true;
    setDiff(undefined);
    CampusModpackService.diffCampusModpackPublishFile(
      instanceId,
      change.path,
      change.previousSha1,
      change.previousVersionId ?? "",
      change.previousProjectId ?? ""
    ).then((response) => {
      if (isActive) {
        if (response.status === "success") {
          setDiff(response.data);
        } else {
          setDiff(null);
        }
      }
    });
    return () => {
      isActive = false;
    };
  }, [
    instanceId,
    change.path,
    change.previousSha1,
    change.previousProjectId,
    change.previousVersionId,
  ]);

  const sizes = {
    previous: formatByteSize(change.previousSize ?? 0),
    local: formatByteSize(change.localSize ?? 0),
  };

  const noticeText =
    diff === undefined
      ? null
      : diff === null || diff.hunks === null || diff.hunks.length === 0
        ? t(
            diffReasonKey(diff?.unavailable) ??
              (diff === null
                ? "PublishModpackModal.tree.diff.unavailable"
                : diff.hunks === null
                  ? "PublishModpackModal.tree.diff.differs"
                  : "PublishModpackModal.tree.diff.formatOnly"),
            sizes
          )
        : null;

  return (
    <FileDiffBody
      loading={diff === undefined}
      hunks={diff?.hunks ?? null}
      noticeText={noticeText}
    />
  );
};

export default PublishChangeDiff;
