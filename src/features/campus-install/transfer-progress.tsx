import { Text } from "@chakra-ui/react";
import { useTranslation } from "react-i18next";
import { transferStageProgress } from "@/features/campus-install/campus-install-task";
import type { CampusInstallProgress } from "@/models/campus-modpack";
import { formatByteSize } from "@/utils/string";

export function TransferProgressText({
  progress,
  compact = false,
}: {
  progress: CampusInstallProgress;
  compact?: boolean;
}) {
  const { t } = useTranslation();
  const { stage, label, done, total, bytes, percent, speed } =
    transferStageProgress(progress);
  const details: string[] = [];
  if (!compact || label !== stage)
    details.push(t(`DownloadTasksPage.installStage.${label}`));
  if (
    total > 0 &&
    (progress.stage === "applying" || progress.stage === "fetching")
  ) {
    details.push(`${done} / ${total}`);
  }
  if (bytes && (bytes.total > 0 || bytes.done > 0)) {
    details.push(
      bytes.total > 0
        ? `${formatByteSize(bytes.done)} / ${formatByteSize(bytes.total)}`
        : formatByteSize(bytes.done)
    );
  }
  if (percent !== null) details.push(`${Math.floor(percent)}%`);
  if (
    speed !== undefined &&
    bytes &&
    (speed > 0 || bytes.done > 0) &&
    (!bytes.total || bytes.done < bytes.total)
  ) {
    details.push(`${formatByteSize(speed)}/s`);
  }
  return details.length ? (
    <Text
      fontSize="xs"
      className="secondary-text"
      sx={{ fontVariantNumeric: "tabular-nums" }}
    >
      {details.join(" · ")}
    </Text>
  ) : null;
}
