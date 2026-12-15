import {
  Button,
  Modal,
  ModalBody,
  ModalCloseButton,
  ModalContent,
  ModalFooter,
  ModalHeader,
  ModalOverlay,
  ModalProps,
  VStack,
} from "@chakra-ui/react";
import { useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { OptionItemGroup } from "@/components/common/option-item";
import { InstanceBasicSettings } from "@/components/instance-basic-settings";
import { useLauncherConfig } from "@/contexts/config";
import { useToast } from "@/contexts/toast";
import { ModLoaderType } from "@/enums/instance";
import { useCreateModpackInstance } from "@/features/campus-install/use-create-modpack-instance";
import {
  CampusModpackLine,
  CampusModpackProject,
  canonicalCampusLoaderVersion,
} from "@/models/campus-modpack";
import { ResourceService } from "@/services/resource";
import {
  gameTypesToIcon,
  loaderTypeFromSlug,
  loaderTypesToIcon,
} from "@/utils/instance";
import { isDirNameInvalid, sanitizeFileName } from "@/utils/string";

interface InstallCampusModpackModalProps extends Omit<ModalProps, "children"> {
  project: CampusModpackProject;
  line: CampusModpackLine;
}

/** A long summary is folded to this many lines until it is edited. */
const SUMMARY_LINES = 3;

const InstallCampusModpackModal: React.FC<InstallCampusModpackModalProps> = ({
  project,
  line,
  ...modalProps
}) => {
  const { t } = useTranslation();
  const { config } = useLauncherConfig();
  const toast = useToast();
  const primaryColor = config.appearance.theme.primaryColor;
  const { createModpackInstance, folderConflictDialog } =
    useCreateModpackInstance(modalProps.onClose);

  const loaderType = loaderTypeFromSlug(line.loaderType);
  const canInstall =
    loaderType !== undefined &&
    loaderType !== ModLoaderType.Quilt &&
    loaderType !== ModLoaderType.LiteLoader;
  const canonicalVersion = useMemo(
    () => canonicalCampusLoaderVersion(line.loaderType, line.loaderVersion),
    [line.loaderType, line.loaderVersion]
  );

  const [name, setName] = useState(sanitizeFileName(project.name));
  const [description, setDescription] = useState(project.summary);
  const [iconSrc, setIconSrc] = useState(
    canInstall && loaderType !== ModLoaderType.Unknown
      ? loaderTypesToIcon[loaderType]
      : gameTypesToIcon["release"]
  );
  const [gameDirectory, setGameDirectory] = useState(
    config.localGameDirectories[0]
  );
  const [isLoading, setIsLoading] = useState(false);

  const infoItems = useMemo(
    () => [
      {
        title: t("InstallCampusModpackModal.label.gameVersion"),
        children: line.gameVersion,
      },
      {
        title: t("InstallCampusModpackModal.label.modLoader"),
        children:
          loaderType === ModLoaderType.Unknown
            ? "-"
            : `${line.loaderType} ${canonicalVersion}`,
      },
      {
        title: t("InstallCampusModpackModal.label.modpackVersion"),
        children: line.versionNumber,
      },
    ],
    [canonicalVersion, line, loaderType, t]
  );

  const resolveLoader = async (loader: ModLoaderType) => {
    const loaderResp = await ResourceService.fetchModLoaderVersionList(
      line.gameVersion,
      loader,
      [canonicalVersion, line.loaderVersion]
    );
    if (loaderResp.status !== "success") {
      toast({
        title: loaderResp.message,
        description: loaderResp.details,
        status: "error",
      });
      return;
    }
    const found = loaderResp.data.find(
      (item) =>
        item.version === canonicalVersion || item.version === line.loaderVersion
    );
    if (!found) {
      toast({
        title: t("InstallCampusModpackModal.error.loaderUnavailable", {
          loader: line.loaderType,
          version: canonicalVersion,
        }),
        status: "error",
      });
    }
    return found;
  };

  const handleInstall = async () => {
    if (!gameDirectory || isDirNameInvalid(name) !== 0 || !canInstall) return;
    setIsLoading(true);
    try {
      await createModpackInstance({
        gameDirectory,
        name,
        description,
        iconSrc,
        gameVersion: line.gameVersion,
        label: project.name,
        resolveLoader:
          loaderType === ModLoaderType.Unknown
            ? undefined
            : () => resolveLoader(loaderType),
        origin: {
          platform: "campus",
          projectId: project.slug,
          versionId: "",
          expectedSha1: "",
        },
      });
    } finally {
      setIsLoading(false);
    }
  };

  return (
    <>
      <Modal
        scrollBehavior="inside"
        size={{ base: "2xl", lg: "3xl", xl: "4xl" }}
        autoFocus={false}
        {...modalProps}
      >
        <ModalOverlay />
        <ModalContent>
          <ModalHeader>
            {t("InstallCampusModpackModal.header.title")}
          </ModalHeader>
          <ModalCloseButton />
          <ModalBody>
            <VStack w="100%" spacing={4}>
              <InstanceBasicSettings
                name={name}
                setName={setName}
                description={description}
                setDescription={setDescription}
                iconSrc={iconSrc}
                setIconSrc={setIconSrc}
                gameDirectory={gameDirectory}
                setGameDirectory={setGameDirectory}
                descriptionLabel={t("InstallCampusModpackModal.label.summary")}
                descriptionMaxLines={SUMMARY_LINES}
              />
              <OptionItemGroup
                title={t("InstallCampusModpackModal.label.modpackInfo")}
                items={infoItems}
                w="100%"
              />
            </VStack>
          </ModalBody>
          <ModalFooter>
            <Button
              colorScheme={primaryColor}
              onClick={handleInstall}
              isLoading={isLoading}
              isDisabled={!canInstall}
            >
              {t("InstallCampusModpackModal.button.install")}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>
      {folderConflictDialog}
    </>
  );
};

export default InstallCampusModpackModal;
