import { convertFileSrc } from "@tauri-apps/api/core";
import { t } from "i18next";
import { ModLoaderType } from "@/enums/instance";
import { canonicalCampusLoaderVersion } from "@/models/campus-modpack";
import { GameDirectory } from "@/models/config";
import { InstanceSummary } from "@/models/instance/misc";
import { isDirNameInvalid } from "@/utils/string";

export const gameTypesToIcon: Record<string, string> = {
  release: "/images/icons/JEIcon_Release.png",
  snapshot: "/images/icons/JEIcon_Snapshot.png",
  old_beta: "/images/icons/StoneOldBeta.png",
  april_fools: "/images/icons/YellowGlazedTerracotta.png",
};

export const loaderTypesToIcon: Record<string, string> = {
  Unknown: "",
  Fabric: "/images/icons/Fabric.png",
  Forge: "/images/icons/Anvil.png", // Differs from the loader selector icon.
  Cleanroom: "/images/icons/Cleanroom.png",
  NeoForge: "/images/icons/NeoForge.png",
  OptiFine: "/images/icons/OptiFine.png",
};

/** The slug the platforms use for a loader type. */
export const loaderSlug = (loader: ModLoaderType): string =>
  loader === ModLoaderType.Unknown ? "vanilla" : loader.toLowerCase();

const loaderTypesBySlug = new Map(
  Object.values(ModLoaderType).map((loader) => [loaderSlug(loader), loader])
);

export const loaderTypeFromSlug = (slug: string): ModLoaderType | undefined =>
  loaderTypesBySlug.get(slug);

export const generateInstanceDesc = (instance: InstanceSummary) => {
  if (instance.modLoader.loaderType === ModLoaderType.Unknown) {
    return instance.version || "";
  }
  return [
    instance.version,
    `${instance.modLoader.loaderType} ${parseModLoaderVersion(instance.modLoader.version || "", instance.modLoader.loaderType)}`,
  ]
    .filter(Boolean)
    .join(", ");
};

const SPECIAL_GAME_DIR_NAMES = [
  "CURRENT_DIR",
  "APP_DATA_SUBDIR",
  "OFFICIAL_DIR",
];

export const isSpecialGameDir = (dir: string | GameDirectory): boolean => {
  const name = typeof dir === "string" ? dir : dir.name;
  return SPECIAL_GAME_DIR_NAMES.includes(name);
};

export const getGameDirName = (dir: string | GameDirectory) => {
  const name = typeof dir === "string" ? dir : dir.name;

  return isSpecialGameDir(name)
    ? t(
        `GlobalGameSettingsPage.directories.settings.directories.special.${name}`
      )
    : name;
};

export const getInstanceIconSrc = (
  src?: string,
  versionPath?: string
): string => {
  if (!src) return "";
  if (!versionPath) return src;

  return src === "custom"
    ? convertFileSrc(`${versionPath}/icon`) + `?t=${Date.now()}`
    : src;
};

/**
 * Find an instance by id. An id written by an older version, `<game dir>:<folder>`
 * (kept by desktop shortcuts), is matched by game directory and folder.
 */
export const findInstanceById = (
  instances: InstanceSummary[] | undefined,
  id: string
): InstanceSummary | undefined => {
  const exact = instances?.find((instance) => instance.id === id);
  if (exact) return exact;
  const split = id.lastIndexOf(":");
  if (split <= 0) return undefined;
  const gameDir = id.slice(0, split);
  const folder = id.slice(split + 1);
  return instances?.find(
    (instance) => instance.gameDir === gameDir && instance.folder === folder
  );
};

export const ownsInstanceFiles = (instance: InstanceSummary): boolean =>
  instance.origin != null ||
  instance.modpackVersion != null ||
  instance.modLoader.loaderType !== ModLoaderType.Unknown ||
  instance.optifine != null;

export const parseModLoaderVersion = (
  version: string,
  loaderType?: string
): string => {
  if (loaderType) {
    return canonicalCampusLoaderVersion(loaderType, version);
  }
  const trimmed = version.trim();
  const lower = trimmed.toLowerCase();
  if (lower.startsWith("neoforge-")) {
    return canonicalCampusLoaderVersion("neoforge", trimmed);
  }
  if (lower.includes("-forge") || lower.startsWith("forge-")) {
    return canonicalCampusLoaderVersion("forge", trimmed);
  }
  return trimmed;
};

export const isInstanceNameInvalid = (value: string): number => {
  // return number as specific error index (e.g. for displaying error message in Editable)
  if (value.toLowerCase() === "ustblcfg") return 2;
  return isDirNameInvalid(value);
};
