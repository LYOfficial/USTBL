import { Box, Text } from "@chakra-ui/react";
import React from "react";
import { BeatLoader } from "react-spinners";
import { DiffHunks } from "@/features/modpack-changes/diff-view";
import { ModpackDiffHunk } from "@/models/modpack-update";

interface FileDiffBodyProps {
  loading: boolean;
  hunks: ModpackDiffHunk[] | null;
  noticeText: string | null;
  mt?: number;
}

/**
 * Shared diff content area for modpack update and publish file-diff panels:
 * loading spinner, fallback notice text, or scrollable hunk view.
 */
export const FileDiffBody: React.FC<FileDiffBodyProps> = ({
  loading,
  hunks,
  noticeText,
  mt,
}) => {
  if (loading) {
    return (
      <Box mt={mt}>
        <BeatLoader size={6} color="gray" />
      </Box>
    );
  }
  if (noticeText !== null || !hunks || hunks.length === 0) {
    return (
      <Text fontSize="xs" className="secondary-text" mt={mt}>
        {noticeText ?? ""}
      </Text>
    );
  }
  return (
    <Box mt={mt} maxH="64" overflow="auto" borderWidth="1px" borderRadius="md">
      <DiffHunks hunks={hunks} />
    </Box>
  );
};
