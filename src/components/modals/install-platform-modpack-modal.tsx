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
  Text,
  VStack,
  useDisclosure,
} from "@chakra-ui/react";
import { useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { OptionItemGroup } from "@/components/common/option-item";
import { InstanceBasicSettings } from "@/components/instance-basic-settings";
import { useLauncherConfig } from "@/contexts/config";
import { ModLoaderType } from "@/enums/instance";
import { OtherResourceSource } from "@/enums/resource";
import { useCreateModpackInstance } from "@/features/campus-install/use-create-modpack-instance";
import { OptionalFilesList } from "@/features/modpack-update/optional-files-list";
import { ModpackOptionalFile } from "@/models/modpack-update";
import { OtherResourceFileInfo } from "@/models/resource";
import { ModpackUpdateService } from "@/services/modpack-update";
import {
  gameTypesToIcon,
  loaderTypeFromSlug,
  loaderTypesToIcon,
} from "@/utils/instance";
import { isDirNameInvalid, sanitizeFileName } from "@/utils/string";

interface InstallPlatformModpackModalProps extends Omit<
  ModalProps,
  "children"
> {
  projectName: string;
  projectDescription: string;
  projectIconSrc: string;
  projectId: string;
  source: OtherResourceSource;
  file: OtherResourceFileInfo;
  gameVersion: string;
}

const InstallPlatformModpackModal: React.FC<
  InstallPlatformModpackModalProps
> = ({
  projectName,
  projectDescription,
  projectIconSrc,
  projectId,
  source,
  file,
  gameVersion,
  ...modalProps
}) => {
  const { t } = useTranslation();
  const { config } = useLauncherConfig();
  const primaryColor = config.appearance.theme.primaryColor;
  const { createModpackInstance, folderConflictDialog } =
    useCreateModpackInstance(modalProps.onClose);
  const loaderType =
    loaderTypeFromSlug(file.loader?.toLowerCase() ?? "") ??
    ModLoaderType.Unknown;

  const [name, setName] = useState(sanitizeFileName(projectName));
  const [description, setDescription] = useState(projectDescription);
  const [iconSrc, setIconSrc] = useState(
    loaderType === ModLoaderType.Unknown
      ? projectIconSrc || gameTypesToIcon.release
      : loaderTypesToIcon[loaderType]
  );
  const [gameDirectory, setGameDirectory] = useState(
    config.localGameDirectories[0]
  );
  const [isLoading, setIsLoading] = useState(false);
  const [optionalFiles, setOptionalFiles] = useState<ModpackOptionalFile[]>([]);
  const [optionalPicks, setOptionalPicks] = useState<string[]>([]);
  const {
    isOpen: isOptionalOpen,
    onOpen: onOptionalOpen,
    onClose: onOptionalClose,
  } = useDisclosure();

  // The list is a convenience: when it cannot be read the pack installs with
  // no optional file, the default.
  useEffect(() => {
    let cancelled = false;
    setOptionalFiles([]);
    setOptionalPicks([]);
    if (!file.downloadUrl || !file.sha1) return;
    ModpackUpdateService.listModpackOptionalFiles(file.downloadUrl, file.sha1)
      .then((response) => {
        if (!cancelled && response.status === "success") {
          setOptionalFiles(response.data);
        }
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [file.downloadUrl, file.sha1]);

  const infoItems = useMemo(
    () => [
      {
        title: t("InstallPlatformModpackModal.label.gameVersion"),
        children: gameVersion,
      },
      {
        title: t("InstallPlatformModpackModal.label.modLoader"),
        children:
          file.loader || t("InstallPlatformModpackModal.label.manifest"),
      },
      {
        title: t("InstallPlatformModpackModal.label.modpackVersion"),
        children: file.name,
      },
    ],
    [file, gameVersion, t]
  );

  const handleInstall = async () => {
    if (!gameDirectory || isDirNameInvalid(name) !== 0) return;
    setIsLoading(true);
    try {
      await createModpackInstance({
        gameDirectory,
        name,
        description,
        iconSrc,
        gameVersion,
        label: file.name,
        optionalPicks,
        origin: {
          platform:
            source === OtherResourceSource.CurseForge
              ? "curseforge"
              : "modrinth",
          projectId,
          versionId: file.fileId,
          expectedSha1: file.sha1,
          url: file.downloadUrl,
          label: file.name,
          loaderType,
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
            {t("InstallPlatformModpackModal.header.title")}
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
                descriptionLabel={t(
                  "InstallPlatformModpackModal.label.summary"
                )}
                descriptionMaxLines={3}
              />
              <OptionItemGroup
                title={t("InstallPlatformModpackModal.label.modpackInfo")}
                items={infoItems}
                w="100%"
              />
              {optionalFiles.length > 0 && (
                <Button
                  variant="outline"
                  alignSelf="flex-start"
                  onClick={onOptionalOpen}
                >
                  {t("OptionalFiles.entry", {
                    selected: optionalPicks.length,
                    total: optionalFiles.length,
                  })}
                </Button>
              )}
            </VStack>
          </ModalBody>
          <ModalFooter>
            <Button
              colorScheme={primaryColor}
              onClick={handleInstall}
              isLoading={isLoading}
            >
              {t("InstallPlatformModpackModal.button.install")}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>
      <Modal
        isOpen={isOptionalOpen}
        onClose={onOptionalClose}
        scrollBehavior="inside"
        autoFocus={false}
      >
        <ModalOverlay />
        <ModalContent>
          <ModalHeader>{t("OptionalFiles.title")}</ModalHeader>
          <ModalCloseButton />
          <ModalBody>
            <VStack align="stretch" spacing={3}>
              <Text fontSize="xs-sm" className="secondary-text">
                {t("OptionalFiles.description")}
              </Text>
              <OptionalFilesList
                files={optionalFiles}
                selected={optionalPicks}
                onChange={setOptionalPicks}
              />
            </VStack>
          </ModalBody>
        </ModalContent>
      </Modal>
      {folderConflictDialog}
    </>
  );
};

export default InstallPlatformModpackModal;
