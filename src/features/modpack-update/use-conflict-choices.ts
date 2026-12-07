import { useCallback, useRef, useState } from "react";
import {
  ModpackConflictChoice,
  ModpackUpdatePlan,
} from "@/models/modpack-update";

export function useConflictChoices(plan: ModpackUpdatePlan | null) {
  const [choices, setChoices] = useState<Record<string, ModpackConflictChoice>>(
    {}
  );
  const choicesRef = useRef(choices);
  choicesRef.current = choices;

  /** Answer every conflict, block by block where a file has blocks. */
  const chooseAll = useCallback(
    (choice: ModpackConflictChoice) => {
      if (!plan) return;
      const next: Record<string, ModpackConflictChoice> = {};
      for (const conflict of plan.conflicts) {
        if (conflict.hunks.length === 0) {
          next[conflict.path] = choice;
        } else {
          conflict.hunks.forEach((_, index) => {
            next[`${conflict.path}#${index}`] = choice;
          });
        }
      }
      setChoices(next);
    },
    [plan]
  );

  const chooseOne = useCallback(
    (key: string, choice: ModpackConflictChoice) =>
      setChoices((prev) => ({ ...prev, [key]: choice })),
    []
  );

  /** Answer all blocks of one file with a single update. */
  const chooseMany = useCallback(
    (keys: string[], choice: ModpackConflictChoice) =>
      setChoices((prev) => {
        const next = { ...prev };
        for (const key of keys) next[key] = choice;
        return next;
      }),
    []
  );

  return { choices, choicesRef, setChoices, chooseAll, chooseOne, chooseMany };
}
