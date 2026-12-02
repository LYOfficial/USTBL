import { Badge, Box, Button, Text, Tooltip } from "@chakra-ui/react";
import type { TFunction } from "i18next";
import { diffReasonKey } from "@/features/modpack-changes/diff-reason";
import { DiffFile, DiffHunks } from "@/features/modpack-changes/diff-view";
import { ChangeTag } from "@/features/modpack-changes/file-panel";
import {
  ChangeFilter,
  isRuleDeleted,
  revealPath,
} from "@/features/modpack-changes/modpack-change-detail";
import type { useChangeIgnores } from "@/features/modpack-changes/use-change-ignores";
import { ModpackChangeDetailEntry } from "@/models/modpack-update";
import { formatByteSize } from "@/utils/string";

interface LocalChangeEntryProps {
  entry: ModpackChangeDetailEntry;
  label: string;
  withIgnore: boolean;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  revealFile: (path: string) => Promise<void>;
  ignores: ReturnType<typeof useChangeIgnores>;
  hoverText: (key: string) => string;
  t: TFunction;
}

export function LocalChangeEntry({
  entry,
  label,
  withIgnore,
  open,
  onOpenChange,
  revealFile,
  ignores: { busy, ignoreFile, ignoreRegion },
  hoverText,
  t,
}: LocalChangeEntryProps) {
  const ignoreFileButton = (entry: ModpackChangeDetailEntry) => {
    const added = entry.class === "added";
    const baseSha1 = entry.baseline?.sha1;
    return (
      <Tooltip
        label={hoverText(
          added
            ? "ModpackLocalChangesModal.ignore.addedHint"
            : "ModpackLocalChangesModal.ignore.fileHint"
        )}
      >
        <Button
          size="xs"
          variant="ghost"
          isDisabled={busy || (!added && !baseSha1)}
          onClick={() => ignoreFile(entry.path, added, baseSha1)}
        >
          {t(
            added
              ? "ModpackLocalChangesModal.ignore.added"
              : "ModpackLocalChangesModal.ignore.file"
          )}
        </Button>
      </Tooltip>
    );
  };

  const renderDiff = (entry: ModpackChangeDetailEntry) => {
    const note = (text: string) => (
      <Text fontSize="xs" className="secondary-text" px={3} py={2}>
        {text}
      </Text>
    );
    switch (entry.class) {
      case "modified":
        if (entry.hunks && entry.hunks.length > 0) {
          const baseSha1 = entry.baseline?.sha1;
          return (
            <DiffHunks
              hunks={entry.hunks}
              renderEditAction={(edit) => (
                <Tooltip
                  label={hoverText("ModpackLocalChangesModal.ignore.spotHint")}
                >
                  <Button
                    size="xs"
                    variant="outline"
                    isDisabled={busy || !baseSha1}
                    onClick={() =>
                      ignoreRegion(entry.path, baseSha1, {
                        start: edit.start,
                        end: edit.end,
                      })
                    }
                  >
                    {t("ModpackLocalChangesModal.ignore.spot")}
                  </Button>
                </Tooltip>
              )}
            />
          );
        }
        return note(
          t(
            diffReasonKey(entry.noDiff ?? "notTextType") ??
              `ModpackLocalChangesModal.noDiff.${entry.noDiff}`
          )
        );
      default:
        return null;
    }
  };

  const renderBody = (entry: ModpackChangeDetailEntry) => (
    <>
      {/* What the next update does with this entry. */}
      {!isRuleDeleted(entry) && (
        <Text fontSize="xs" className="secondary-text" px={3} py={2}>
          {t(`ModpackLocalChangesModal.next.${entry.class}`)}
          {entry.size !== undefined &&
            entry.class === "added" &&
            ` (${formatByteSize(entry.size)})`}
        </Text>
      )}
      {renderDiff(entry)}
    </>
  );

  const reveal = revealPath(entry);
  const labelClass: ChangeFilter =
    entry.class === "modified"
      ? "modified"
      : entry.class === "toggled"
        ? entry.disabled
          ? "disable"
          : "enable"
        : entry.class === "addedExcluded"
          ? "added"
          : entry.class;
  return (
    <Box>
      <DiffFile
        path={label}
        hunks={entry.hunks}
        open={open}
        onOpenChange={onOpenChange}
        tags={
          <>
            <ChangeTag visual={labelClass} />
            {entry.class === "modified" && entry.toggled && (
              <ChangeTag visual={entry.disabled ? "disable" : "enable"} />
            )}
            {entry.disabled && !entry.toggled && (
              <Badge flexShrink={0}>
                {t("ModpackLocalChangesModal.disabled")}
              </Badge>
            )}
          </>
        }
        actions={
          <>
            {reveal && (
              <Button
                size="xs"
                variant="ghost"
                onClick={() => revealFile(reveal)}
              >
                {t("UpdateModpackModal.choice.revealFile")}
              </Button>
            )}
            {withIgnore && ignoreFileButton(entry)}
          </>
        }
      >
        {renderBody(entry)}
      </DiffFile>
    </Box>
  );
}
