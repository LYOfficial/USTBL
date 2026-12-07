import { useRouter } from "next/router";
import { useCallback } from "react";
import { useTranslation } from "react-i18next";
import { useGlobalData } from "@/contexts/global-data";
import { useToast } from "@/contexts/toast";
import { runCampusInstall } from "@/features/campus-install/campus-install";
import { localizeCampusInstallError } from "@/features/campus-install/campus-install-task";
import { useFolderConflict } from "@/hooks/folder-conflict";
import { GameDirectory } from "@/models/config";
import { ModpackOriginInput } from "@/models/instance/misc";
import {
  ModLoaderResourceInfo,
  defaultModLoaderResourceInfo,
} from "@/models/resource";
import { CampusModpackService } from "@/services/campus-modpack";
import { InstanceService } from "@/services/instance";
import { ResourceService } from "@/services/resource";

interface CreateModpackInstanceOptions {
  gameDirectory: GameDirectory;
  name: string;
  description: string;
  iconSrc: string;
  gameVersion: string;
  origin: ModpackOriginInput;
  label: string;
  optionalPicks?: string[];
  /** Resolve the initial loader after checking the game version, or abort. */
  resolveLoader?: () => Promise<ModLoaderResourceInfo | undefined>;
}

export function useCreateModpackInstance(onClose: () => void) {
  const { t } = useTranslation();
  const router = useRouter();
  const toast = useToast();
  const { getInstanceList } = useGlobalData();
  const { resolveFolder, folderConflictDialog } = useFolderConflict();

  const createModpackInstance = useCallback(
    async ({
      gameDirectory,
      name,
      description,
      iconSrc,
      gameVersion,
      origin,
      label,
      optionalPicks,
      resolveLoader,
    }: CreateModpackInstanceOptions) => {
      const gameResp =
        await ResourceService.fetchGameVersionSpecific(gameVersion);
      if (gameResp.status !== "success") {
        toast({
          title: gameResp.message,
          description: gameResp.details,
          status: "error",
        });
        return;
      }

      const loaderInfo = resolveLoader
        ? await resolveLoader()
        : defaultModLoaderResourceInfo;
      if (!loaderInfo) return;

      // The update engine installs the pack into this empty instance.
      const folder = await resolveFolder(gameDirectory, name);
      if (folder === null) return;
      const createResp = await InstanceService.createInstance(
        gameDirectory,
        folder,
        description,
        iconSrc,
        gameResp.data,
        loaderInfo,
        undefined,
        false,
        undefined,
        origin
      );
      if (createResp.status !== "success") {
        toast({
          title: createResp.message,
          description: createResp.details,
          status: "error",
        });
        return;
      }

      const instanceId = createResp.data;
      const registered =
        await CampusModpackService.registerCampusModpackInstall(
          instanceId,
          label,
          optionalPicks
        );
      if (registered.status !== "success") {
        toast({
          title: t("Services.instance.installCampusModpack.error.title"),
          description: localizeCampusInstallError(
            t,
            String(registered.raw_error ?? registered.details ?? "")
          ),
          status: "error",
        });
        return;
      }

      getInstanceList(true);
      runCampusInstall({ instanceId, label }, toast, t);
      onClose();
      router.push("/downloads");
    },
    [getInstanceList, onClose, resolveFolder, router, t, toast]
  );

  return { createModpackInstance, folderConflictDialog };
}
