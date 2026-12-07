import {
  Button,
  HStack,
  Icon,
  IconButton,
  Text,
  Tooltip,
  VStack,
} from "@chakra-ui/react";
import type { TFunction } from "i18next";
import { LuFoldVertical, LuUnfoldVertical } from "react-icons/lu";
import { DiffExpandSignal } from "@/features/modpack-changes/diff-view";
import { ConflictItem } from "@/features/modpack-update/modpack-update-lists";
import {
  ModpackConflict,
  ModpackConflictChoice,
} from "@/models/modpack-update";
import { isQueryActive } from "@/utils/fuzzy-filter";

interface UpdateConflictPanelProps {
  conflictCount: number;
  shownQuery: string;
  shownConflicts: ModpackConflict[];
  choices: Record<string, ModpackConflictChoice>;
  primaryColor: string;
  chooseAll: (choice: ModpackConflictChoice) => void;
  chooseOne: (key: string, choice: ModpackConflictChoice) => void;
  chooseMany: (keys: string[], choice: ModpackConflictChoice) => void;
  revealConflictFile: (path: string) => Promise<void>;
  expandSignal: DiffExpandSignal;
  expandAll: (open: boolean) => void;
  t: TFunction;
}

export const UpdateConflictPanel: React.FC<UpdateConflictPanelProps> = ({
  conflictCount,
  shownQuery,
  shownConflicts,
  choices,
  primaryColor,
  chooseAll,
  chooseOne,
  chooseMany,
  revealConflictFile,
  expandSignal,
  expandAll,
  t,
}) => (
  <VStack align="stretch" spacing={3}>
    <HStack justify="space-between" spacing={2}>
      <HStack spacing={2} minW={0}>
        <Text fontWeight="medium">
          {t("UpdateModpackModal.plan.conflicts", {
            count: conflictCount,
          })}
        </Text>
        {isQueryActive(shownQuery) && (
          <Text fontSize="xs" className="secondary-text">
            {t("FileFilter.shown", {
              shown: shownConflicts.length,
              total: conflictCount,
            })}
          </Text>
        )}
      </HStack>
      <HStack spacing={1} flexShrink={0}>
        <HStack spacing={1} mr={1}>
          <Tooltip label={t("FilePanel.expandAll")}>
            <IconButton
              size="xs"
              variant="ghost"
              aria-label={t("FilePanel.expandAll")}
              icon={<Icon as={LuUnfoldVertical} />}
              onClick={() => expandAll(true)}
            />
          </Tooltip>
          <Tooltip label={t("FilePanel.collapseAll")}>
            <IconButton
              size="xs"
              variant="ghost"
              aria-label={t("FilePanel.collapseAll")}
              icon={<Icon as={LuFoldVertical} />}
              onClick={() => expandAll(false)}
            />
          </Tooltip>
        </HStack>
        <Button
          size="xs"
          variant="ghost"
          onClick={() => chooseAll("keepLocal")}
        >
          {t("UpdateModpackModal.choice.allKeepLocal")}
        </Button>
        <Button
          size="xs"
          variant="ghost"
          onClick={() => chooseAll("takeRemote")}
        >
          {t("UpdateModpackModal.choice.allTakeRemote")}
        </Button>
      </HStack>
    </HStack>
    {shownConflicts.map((conflict) => (
      <ConflictItem
        key={conflict.path}
        conflict={conflict}
        choices={choices}
        primaryColor={primaryColor}
        onChoose={chooseOne}
        onChooseMany={chooseMany}
        onReveal={revealConflictFile}
        expandSignal={expandSignal}
      />
    ))}
  </VStack>
);
