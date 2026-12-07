import {
  Badge,
  Box,
  Button,
  HStack,
  Text,
  Tooltip,
  VStack,
} from "@chakra-ui/react";
import type { TFunction } from "i18next";
import {
  DiffFile,
  DiffHunks,
  regionHunk,
} from "@/features/modpack-changes/diff-view";
import type { useChangeIgnores } from "@/features/modpack-changes/use-change-ignores";
import { ModpackIgnoredItem } from "@/models/modpack-update";

interface IgnoredChangeEntryProps {
  item: ModpackIgnoredItem;
  ignores: ReturnType<typeof useChangeIgnores>;
  hoverText: (key: string) => string;
  t: TFunction;
}

export function IgnoredChangeEntry({
  item,
  ignores: { busy, undoIgnore },
  hoverText,
  t,
}: IgnoredChangeEntryProps) {
  return (
    <DiffFile
      path={item.path}
      defaultOpen={false}
      tags={
        <Badge flexShrink={0}>
          {item.added
            ? t("ModpackLocalChangesModal.ignored.addedFile")
            : item.whole
              ? t("ModpackLocalChangesModal.ignored.wholeFile")
              : t("ModpackLocalChangesModal.ignored.spots", {
                  count: item.regions.length,
                })}
        </Badge>
      }
      actions={
        <Tooltip label={hoverText("ModpackLocalChangesModal.ignored.undoHint")}>
          <Button
            size="xs"
            variant="ghost"
            isDisabled={busy}
            onClick={() => undoIgnore(item.path)}
          >
            {t(
              item.added
                ? "ModpackLocalChangesModal.ignored.undo"
                : "ModpackLocalChangesModal.ignored.undoAll"
            )}
          </Button>
        </Tooltip>
      }
    >
      <Text fontSize="xs" className="secondary-text" px={3} py={2}>
        {t(
          item.added
            ? "ModpackLocalChangesModal.ignored.next.added"
            : item.whole
              ? "ModpackLocalChangesModal.ignored.next.whole"
              : "ModpackLocalChangesModal.ignored.next.spots",
          { count: item.regions.length }
        )}
      </Text>
      {!item.whole && item.regions.length > 0 && (
        <VStack align="stretch" spacing={0}>
          {item.regions.map((region, index) => (
            <Box
              key={`${region.start}-${region.end}`}
              borderTopWidth={index > 0 ? "1px" : 0}
            >
              <HStack justify="space-between" px={3} py={1.5} spacing={2}>
                <Text fontSize="xs" className="secondary-text">
                  {t("ModpackLocalChangesModal.ignored.lines", {
                    from: region.start + 1,
                    to: Math.max(region.end, region.start + 1),
                  })}
                </Text>
                <Tooltip
                  label={hoverText("ModpackLocalChangesModal.ignored.undoHint")}
                >
                  <Button
                    size="xs"
                    variant="outline"
                    isDisabled={busy}
                    onClick={() =>
                      undoIgnore(item.path, {
                        start: region.start,
                        end: region.end,
                      })
                    }
                  >
                    {t("ModpackLocalChangesModal.ignored.undo")}
                  </Button>
                </Tooltip>
              </HStack>
              <DiffHunks
                hideHunkHeaders
                hunks={[
                  regionHunk(
                    region.start + 1,
                    region.baseLines,
                    region.localLines
                  ),
                ]}
              />
            </Box>
          ))}
        </VStack>
      )}
    </DiffFile>
  );
}
