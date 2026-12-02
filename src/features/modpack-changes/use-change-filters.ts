import { useDeferredValue, useMemo, useState } from "react";
import {
  ChangeFilter,
  countByClass,
  filterEntries,
  sortEntriesByDiff,
  splitByGroup,
} from "@/features/modpack-changes/modpack-change-detail";
import { ModpackChangeDetail } from "@/models/modpack-update";
import {
  AUTO_EXPAND_LIMIT,
  createPathMatcher,
  isQueryActive,
} from "@/utils/fuzzy-filter";

export function useChangeFilters(detail: ModpackChangeDetail | null) {
  const [filter, setFilter] = useState<ChangeFilter | null>(null);
  const [query, setQuery] = useState("");

  const entries = useMemo(() => detail?.entries ?? [], [detail]);
  const groups = useMemo(() => splitByGroup(entries), [entries]);
  // The counts and the filter cover the body only.
  const counts = useMemo(() => countByClass(groups.main), [groups.main]);
  // The list follows the filter one render behind, so typing and clicks stay quick.
  const shownFilter = useDeferredValue(filter);
  const shownQuery = useDeferredValue(query);
  const queryActive = isQueryActive(shownQuery);
  const matchesPath = useMemo(
    () => createPathMatcher(shownQuery),
    [shownQuery]
  );
  const shownMain = useMemo(
    () =>
      filterEntries(groups.main, shownFilter).filter((entry) =>
        matchesPath(entry.path)
      ),
    [groups.main, shownFilter, matchesPath]
  );
  const shownWillDelete = useMemo(
    () =>
      sortEntriesByDiff(
        groups.willDelete.filter((entry) => matchesPath(entry.path))
      ),
    [groups.willDelete, matchesPath]
  );
  // Hits open their parents without touching the remembered expansion, so
  // clearing the query brings back what the user had open.
  const expandAll = queryActive && shownMain.length <= AUTO_EXPAND_LIMIT;

  return {
    entries,
    groups,
    counts,
    filter,
    setFilter,
    query,
    setQuery,
    queryActive,
    shownMain,
    shownWillDelete,
    expandAll,
  };
}
