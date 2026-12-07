import { Progress, Text, VStack } from "@chakra-ui/react";
import type { TFunction } from "i18next";
import { CampusInstallProgress } from "@/models/campus-modpack";

interface UpdateModpackProgressProps {
  progress: CampusInstallProgress | null;
  primaryColor: string;
  t: TFunction;
}

export const UpdateModpackProgress: React.FC<UpdateModpackProgressProps> = ({
  progress,
  primaryColor,
  t,
}) => (
  <VStack align="stretch" spacing={2}>
    <Text>{t("UpdateModpackModal.status.applying")}</Text>
    <Progress
      size="sm"
      colorScheme={primaryColor}
      isIndeterminate={
        !progress ||
        progress.total === 0 ||
        progress.stage === "preparing" ||
        progress.stage === "locating"
      }
      value={
        progress && progress.total > 0
          ? (progress.done / progress.total) * 100
          : 0
      }
      borderRadius="full"
    />
    {progress && (
      <Text fontSize="xs" className="secondary-text">
        {t(`Services.campusInstall.stage.${progress.stage}`, {
          done: progress.done,
          total: progress.total,
        })}
      </Text>
    )}
  </VStack>
);
