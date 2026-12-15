import type {
  PreviousRelease,
  PublishChange,
} from "@/features/modpack-publish/modpack-publish-tree";

export interface CampusModpackLine {
  id: number;
  gameVersion: string;
  loaderType: string;
  loaderVersion: string;
  versionNumber: string;
  /** Changelog of the newest version; absent from older platforms. */
  changelog?: string | null;
}

const stripTrailingMc = (rest: string, mcPrefix: string): string => {
  if (mcPrefix && rest.endsWith(`-${mcPrefix}`)) {
    const trimmed = rest.slice(0, -(mcPrefix.length + 1));
    if (trimmed) return trimmed;
  }
  return rest;
};

/**
 * Normalizes loader versions stored by older publishers or version JSONs (e.g.
 * `1.20.1-forge-47.4.28`, `1.12.2-forge1.12.2-14.23.5.2847`,
 * `1.7.10-Forge10.13.4.1614-1.7.10`, `neoforge-26.1.2.87`, or 1.20.1 NeoForge
 * `1.20.1-forge-47.1.106`) to the bare version used by loader version lists
 * (`47.4.28`, `14.23.5.2847`, `10.13.4.1614`, `26.1.2.87`, `1.20.1-47.1.106`).
 * Mirrors `canonical_loader_version` on the Rust side.
 */
export const canonicalCampusLoaderVersion = (
  loaderType: string,
  version: string
): string => {
  const trimmed = version.trim();
  const kind = loaderType.trim().toLowerCase();
  if (kind === "neoforge") {
    const stripped =
      trimmed.length > "neoforge-".length &&
      trimmed.slice(0, "neoforge-".length).toLowerCase() === "neoforge-"
        ? trimmed.slice("neoforge-".length)
        : trimmed;
    const lower = stripped.toLowerCase();
    const marker = "-forge-";
    const markerIdx = lower.lastIndexOf(marker);
    if (markerIdx !== -1 && markerIdx + marker.length < stripped.length) {
      const prefix = stripped.slice(0, markerIdx);
      const rest = stripped.slice(markerIdx + marker.length);
      if (prefix.startsWith("1.") && /^\d/.test(rest)) {
        return `${prefix}-${rest}`;
      }
    }
    return stripped;
  }
  if (kind === "forge" || kind === "legacyforge") {
    const lower = trimmed.toLowerCase();
    const marker = "-forge-";
    const markerIdx = lower.lastIndexOf(marker);
    if (markerIdx !== -1 && markerIdx + marker.length < trimmed.length) {
      const prefix = trimmed.slice(0, markerIdx);
      const rest = trimmed.slice(markerIdx + marker.length);
      return stripTrailingMc(rest, prefix);
    }
    const bareMarker = "-forge";
    const bareIdx = lower.lastIndexOf(bareMarker);
    if (bareIdx !== -1 && bareIdx + bareMarker.length < trimmed.length) {
      const prefix = trimmed.slice(0, bareIdx);
      let rest = trimmed.slice(bareIdx + bareMarker.length);
      if (prefix.startsWith("1.") && rest) {
        if (rest.startsWith(`${prefix}-`)) {
          rest = rest.slice(prefix.length + 1);
        }
        rest = stripTrailingMc(rest, prefix);
        if (/^\d/.test(rest)) {
          return rest;
        }
      }
    }
    if (lower.startsWith("forge-") && trimmed.length > "forge-".length) {
      return trimmed.slice("forge-".length);
    }
    const dash = trimmed.indexOf("-");
    if (dash > 0) {
      const prefix = trimmed.slice(0, dash);
      const rest = trimmed.slice(dash + 1);
      if (prefix.startsWith("1.") && /^\d/.test(rest)) {
        return stripTrailingMc(rest, prefix);
      }
    }
  }
  return trimmed;
};

export interface CampusModpackProject {
  id: number;
  slug: string;
  name: string;
  summary: string;
  lines: CampusModpackLine[];
}

export interface CampusPublishOutcome {
  versionId: number;
  skipped: string[];
  /** What happened to the instance's own record of the modpack. */
  adoption: CampusPublishAdoption;
  locallyDeleted: number;
}

export type CampusPublishAdoption =
  | "followed"
  | "keptOther"
  | "notIsolated"
  | "localChanged"
  | "recordFailed"
  | "deleteFailed";

/** What happens before the upload, while the publish dialog is still open. */
export type CampusPublishStage = "hashing" | "packing";

export interface CampusPublishProgress {
  instanceId: string;
  stage: CampusPublishStage;
  done: number;
  total: number;
}

/** The upload went to the background; its task group is on the task list. */
export interface CampusPublishStarted {
  group: string;
  jobId: string;
}

export interface CampusPublishFile {
  /** Always the enabled name. */
  path: string;
  disabled: boolean;
  once: boolean;
}

export interface CampusPublishRule {
  path: string;
  kind: "file" | "dir";
  state: "ignore" | "delete";
}

/**
 * The publish tree's starting state, worked out by the launcher from the
 * files on disk and the line's current release.
 */
export interface CampusPublishDefaults {
  /** Enabled names; `conflict` when both variants are on disk. */
  files: { path: string; disabled: boolean; conflict: boolean }[];
  /** Paths the current release mentions that are not on disk any more. */
  ghosts: { path: string; kind: "file" | "dir" }[];
  rules: CampusPublishRule[];
  /** Lowercased paths of the files ticked explicitly. */
  included: string[];
  /** Lowercased paths of the files that install only once. */
  once: string[];
}

/**
 * The publish tree to open with: the starting state, how the files differ
 * from the line's current release, and that release (`null` for a new project
 * or a line without a release, where every file is an addition).
 */
export interface CampusPublishTree extends CampusPublishDefaults {
  changes: PublishChange[];
  previous: PreviousRelease | null;
}

export interface CampusNewProject {
  name: string;
  summary: string;
}

/** A local publish record that can survive launcher restarts. */
export interface CampusUnfinishedPublish {
  jobId: string;
  instanceId: string;
  instanceName: string;
  projectSlug: string;
  versionNumber: string;
  phase: "uploading" | "processing" | "failed";
  error: string | null;
  /** Whether "继续" may be offered; a terminal failure only gets "放弃". */
  resumable: boolean;
  createdAt: number;
}

export interface CampusPublishFinished {
  instanceId: string;
  group: string;
  jobId: string;
  outcome?: CampusPublishOutcome;
  /** Error code or message when the publish failed. */
  error?: string;
}

export interface CampusModpackRecommendation {
  slot: string;
  /** `campus`, or the platform of the project the slot points at. */
  platform: string;
  /** Set for a campus line. */
  project: CampusModpackProject | null;
  line: CampusModpackLine | null;
  /** Set for a project on another platform. */
  projectRef: string | null;
  /** Which line of that project to install. */
  gameVersion: string | null;
  loaderType: string | null;
}

export type CampusInstallStage =
  | "waitingClient"
  | "preparing"
  | "locating"
  | "fetching"
  | "applying"
  | "finalizing";

export interface CampusInstallProgress {
  instanceId: string;
  group?: string | null;
  stage: CampusInstallStage;
  detail?: "manifest" | "archive" | "comparing";
  speed?: number;
  done: number;
  total: number;
  bytesDone: number;
  bytesTotal: number;
}

export interface CampusInstallStarted {
  group: string;
}

export interface CampusInstallFinished {
  instanceId: string;
  group: string;
  error: string | null;
}

export interface CampusUnfinishedInstall {
  instanceId: string;
  instanceName: string;
  label: string;
  phase: "waitingClient" | "installing" | "failed";
  error: string | null;
  resumable: boolean;
  group: string | null;
  progress: Omit<CampusInstallProgress, "instanceId"> | null;
}

export interface CampusInstallOutcome {
  versionId: string;
  loaderInstallPending: boolean;
}
