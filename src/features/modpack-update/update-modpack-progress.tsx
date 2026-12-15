import { Progress, Text, VStack } from "@chakra-ui/react";
import type { TFunction } from "i18next";
import { transferStageProgress } from "@/features/campus-install/campus-install-task";
import { TransferProgressText } from "@/features/campus-install/transfer-progress";
import { CampusInstallProgress } from "@/models/campus-modpack";

interface UpdateModpackProgressProps {
  progress: CampusInstallProgress | null;
  primaryColor: string;
  t: TFunction;
  planning?: boolean;
}

export const UpdateModpackProgress: React.FC<UpdateModpackProgressProps> = ({
  progress,
  primaryColor,
  t,
  planning,
}) => {
  const percent = progress && transferStageProgress(progress).percent;
  return (
    <VStack align="stretch" spacing={2}>
      {!planning && <Text>{t("UpdateModpackModal.status.applying")}</Text>}
      <Progress
        size="sm"
        colorScheme={primaryColor}
        isIndeterminate={percent === null}
        value={percent ?? 0}
        borderRadius="full"
      />
      {progress && <TransferProgressText progress={progress} />}
    </VStack>
  );
};
