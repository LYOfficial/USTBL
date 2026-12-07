import {
  Box,
  Button,
  Center,
  Modal,
  ModalBody,
  ModalCloseButton,
  ModalContent,
  ModalFooter,
  ModalHeader,
  ModalOverlay,
  ModalProps,
  Select,
  Text,
  VStack,
  useDisclosure,
} from "@chakra-ui/react";
import { t } from "i18next";
import { useRouter } from "next/router";
import { useCallback, useEffect, useMemo, useState } from "react";
import { BeatLoader } from "react-spinners";
import {
  OptionItemGroup,
  OptionItemGroupProps,
} from "@/components/common/option-item";
import SegmentedControl from "@/components/common/segmented";
import { InstanceBasicSettings } from "@/components/instance-basic-settings";
import {
  gameTypesToIcon,
  loaderTypesToIcon,
} from "@/components/modals/create-instance-modal";
import { useLauncherConfig } from "@/contexts/config";
import { useGlobalData } from "@/contexts/global-data";
import { useToast } from "@/contexts/toast";
import { ModLoaderType } from "@/enums/instance";
import { runCampusInstall } from "@/features/campus-install/campus-install";
import { localizeCampusInstallError } from "@/features/campus-install/campus-install-task";
import { ledgerLocalUpdatable } from "@/features/modpack-ledger/modpack-ledger";
import { useLocalModpackUpdate } from "@/features/modpack-update/local-modpack-update";
import { OptionalFilesList } from "@/features/modpack-update/optional-files-list";
import { useFolderConflict } from "@/hooks/folder-conflict";
import { ModpackMetaInfo } from "@/models/instance/misc";
import {
  ModpackOptionalFile,
  ModpackUnofficialDownloads,
} from "@/models/modpack-update";
import { defaultModLoaderResourceInfo } from "@/models/resource";
import { CampusModpackService } from "@/services/campus-modpack";
import { InstanceService } from "@/services/instance";
import { ModpackUpdateService } from "@/services/modpack-update";
import { ResourceService } from "@/services/resource";
import { isDirNameInvalid, sanitizeFileName } from "@/utils/string";

type ImportMode = "create" | "update";

interface ImportModpackModalProps extends Omit<ModalProps, "children"> {
  path: string;
}

const ImportModpackModal: React.FC<ImportModpackModalProps> = ({
  path,
  ...modalProps
}) => {
  const { config } = useLauncherConfig();
  const { getInstanceList } = useGlobalData();
  const { resolveFolder, folderConflictDialog } = useFolderConflict();
  const router = useRouter();
  const toast = useToast();
  const primaryColor = config.appearance.theme.primaryColor;
  const { onClose } = modalProps;
  const { updateFromPath, pickingId } = useLocalModpackUpdate();

  const [mode, setMode] = useState<ImportMode>("create");
  const [pickedId, setPickedId] = useState("");
  const updatable = ledgerLocalUpdatable(getInstanceList() ?? []);
  const updateTarget =
    updatable.find((instance) => instance.id === pickedId) ?? updatable[0];

  const [modpack, setModpack] = useState<ModpackMetaInfo>();
  const [name, setName] = useState("");
  const [description, setDescription] = useState("");
  const [iconSrc, setIconSrc] = useState("");
  const [gameDirectory, setGameDirectory] = useState(
    config.localGameDirectories[0]
  );
  const [isPageLoading, setIsPageLoading] = useState(true);
  const [isBtnLoading, setIsBtnLoading] = useState(false);
  const [optionalFiles, setOptionalFiles] = useState<ModpackOptionalFile[]>([]);
  const [optionalPicks, setOptionalPicks] = useState<string[]>([]);
  const {
    isOpen: isOptionalOpen,
    onOpen: onOptionalOpen,
    onClose: onOptionalClose,
  } = useDisclosure();
  const [unofficial, setUnofficial] = useState<ModpackUnofficialDownloads>();
  const {
    isOpen: isUnofficialOpen,
    onOpen: onUnofficialOpen,
    onClose: onUnofficialClose,
  } = useDisclosure();

  // The list is a convenience: when it cannot be read the pack installs with
  // no optional file, the default.
  useEffect(() => {
    let cancelled = false;
    setOptionalFiles([]);
    setOptionalPicks([]);
    ModpackUpdateService.listLocalModpackOptionalFiles(path)
      .then((response) => {
        if (!cancelled && response.status === "success") {
          setOptionalFiles(response.data);
        }
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [path]);

  const modpackInfoGroup: OptionItemGroupProps[] = useMemo(() => {
    if (!modpack) return [];
    return [
      {
        title: t("ImportModpackModal.label.modpackInfo"),
        items: [
          {
            title: t("ImportModpackModal.label.modpackName"),
            children: modpack.name,
          },
          {
            title: t("ImportModpackModal.label.modpackVersion"),
            children: modpack.version || "-",
          },
          {
            title: t("ImportModpackModal.label.author"),
            children: modpack.author || "-",
          },
          {
            title: t("ImportModpackModal.label.modLoader"),
            children: modpack.modLoader
              ? `${modpack.modLoader.loaderType} ${modpack.modLoader.version} ${
                  modpack.modLoader.branch
                    ? `(${modpack.modLoader.branch})`
                    : ""
                }`
              : "-",
          },
          {
            title: t("ImportModpackModal.label.gameVersion"),
            children: modpack.clientVersion,
          },
        ],
      },
    ];
  }, [modpack]);

  const handleImportModpack = useCallback(
    async (confirmed = false) => {
      if (!modpack || isDirNameInvalid(name) !== 0 || !gameDirectory) return;
      try {
        setIsBtnLoading(true);
        // Read at click time, not on open, so a click can never outrun the
        // check. When the list cannot be read the import goes on: an archive
        // that cannot be parsed fails the import itself.
        if (!confirmed) {
          const unofficialResp =
            await ModpackUpdateService.listLocalModpackUnofficialDownloads(
              path
            );
          if (
            unofficialResp.status === "success" &&
            unofficialResp.data.fileCount > 0
          ) {
            setUnofficial(unofficialResp.data);
            onUnofficialOpen();
            return;
          }
        }
        // first get client resource info
        const versionResp = await ResourceService.fetchGameVersionSpecific(
          modpack.clientVersion
        );
        if (versionResp.status !== "success") {
          toast({
            title: versionResp.message,
            description: versionResp.details,
            status: "error",
          });
          return;
        }
        const clientResourceInfo = versionResp.data;

        // The instance is created empty with the archive as its origin. The
        // update engine installs the pack once the game client is ready, like
        // any other modpack install.
        const label = modpack.version || modpack.name;
        const folder = await resolveFolder(gameDirectory, name);
        if (folder === null) return;
        const createResp = await InstanceService.createInstance(
          gameDirectory,
          folder,
          description,
          iconSrc,
          clientResourceInfo,
          defaultModLoaderResourceInfo,
          undefined,
          false,
          undefined,
          {
            platform: "local",
            projectId: modpack.name,
            versionId: "",
            expectedSha1: "",
            label,
            loaderType: modpack.modLoader?.loaderType ?? ModLoaderType.Unknown,
            localPath: path,
          }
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
      } catch (error) {
        logger.error("Error creating instance:", error);
      } finally {
        setIsBtnLoading(false);
      }
    },
    [
      description,
      gameDirectory,
      getInstanceList,
      iconSrc,
      onClose,
      onUnofficialOpen,
      modpack,
      name,
      optionalPicks,
      path,
      resolveFolder,
      router,
      toast,
    ]
  );

  // The file is already chosen here; the shared flow confirms unofficial
  // addresses, stages it and opens the update dialog.
  const handleUpdateExisting = useCallback(async () => {
    if (!updateTarget) return;
    if (await updateFromPath(updateTarget.id, updateTarget.name, path)) {
      onClose();
    }
  }, [updateTarget, updateFromPath, path, onClose]);

  const handleCancelUnofficial = useCallback(() => {
    onUnofficialClose();
    onClose();
  }, [onUnofficialClose, onClose]);

  const handleTrustUnofficial = useCallback(() => {
    onUnofficialClose();
    handleImportModpack(true);
  }, [onUnofficialClose, handleImportModpack]);

  useEffect(() => {
    setIsPageLoading(true);
    InstanceService.retrieveModpackMetaInfo(path)
      .then((response) => {
        if (response.status === "success") {
          setModpack(response.data);
          setName(sanitizeFileName(response.data.name));
          setDescription(response.data.description || "");
          setIconSrc(
            response.data.modLoader
              ? loaderTypesToIcon[response.data.modLoader.loaderType]
              : gameTypesToIcon["release"]
          );
        } else {
          toast({
            title: t("ImportModpackModal.error.invalidModpack"),
            description: response.details,
            status: "error",
          });
          onClose();
        }
      })
      .catch((error) => {
        logger.error("Error fetching modpack info:", error);
      })
      .finally(() => {
        setIsPageLoading(false);
      });
  }, [path, toast, onClose]);

  return (
    <>
      <Modal
        scrollBehavior="inside"
        size={{ base: "2xl", lg: "3xl", xl: "4xl" }}
        autoFocus={false}
        {...modalProps}
      >
        <ModalOverlay />
        <ModalContent h="100%">
          <ModalHeader>{t("ImportModpackModal.header.title")}</ModalHeader>
          <ModalCloseButton />
          <ModalBody h="100%">
            {isPageLoading ? (
              <Center h="100%">
                <BeatLoader size={16} color="gray" />
              </Center>
            ) : (
              <VStack w="100%" spacing={4}>
                <SegmentedControl
                  size="sm"
                  alignSelf="flex-start"
                  selected={mode}
                  onSelectItem={(value) => setMode(value as ImportMode)}
                  items={[
                    {
                      value: "create",
                      label: t("ImportModpackModal.mode.create"),
                    },
                    {
                      value: "update",
                      label: t("ImportModpackModal.mode.update"),
                    },
                  ]}
                />
                {mode === "create" ? (
                  <InstanceBasicSettings
                    name={name}
                    setName={setName}
                    description={description}
                    setDescription={setDescription}
                    iconSrc={iconSrc}
                    setIconSrc={setIconSrc}
                    gameDirectory={gameDirectory}
                    setGameDirectory={setGameDirectory}
                  />
                ) : updatable.length === 0 ? (
                  <Text className="secondary-text">
                    {t("ImportModpackModal.update.noInstance")}
                  </Text>
                ) : (
                  <VStack align="stretch" w="100%" spacing={2}>
                    <Text fontSize="xs-sm" fontWeight="medium">
                      {t("ImportModpackModal.update.instance")}
                    </Text>
                    <Select
                      size="sm"
                      value={updateTarget?.id ?? ""}
                      onChange={(event) => setPickedId(event.target.value)}
                    >
                      {updatable.map((instance) => (
                        <option key={instance.id} value={instance.id}>
                          {instance.name}
                        </option>
                      ))}
                    </Select>
                  </VStack>
                )}
                {modpackInfoGroup.map((group, index) => (
                  <OptionItemGroup
                    title={group.title}
                    items={group.items}
                    key={index}
                    w="100%"
                  />
                ))}
                {mode === "create" && optionalFiles.length > 0 && (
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
            )}
          </ModalBody>
          <ModalFooter>
            {mode === "create" ? (
              <Button
                colorScheme={primaryColor}
                onClick={() => handleImportModpack(false)}
                isLoading={isBtnLoading || isPageLoading}
              >
                {t("General.import")}
              </Button>
            ) : (
              <Button
                colorScheme={primaryColor}
                onClick={handleUpdateExisting}
                isDisabled={!updateTarget}
                isLoading={pickingId !== null || isPageLoading}
              >
                {t("ImportModpackModal.update.confirm")}
              </Button>
            )}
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
      <Modal
        isOpen={isUnofficialOpen}
        onClose={handleCancelUnofficial}
        closeOnOverlayClick={false}
        scrollBehavior="inside"
        autoFocus={false}
      >
        <ModalOverlay />
        <ModalContent>
          <ModalHeader>{t("ImportModpackModal.unofficial.title")}</ModalHeader>
          <ModalCloseButton />
          <ModalBody>
            <VStack align="stretch" spacing={3}>
              <Text fontSize="xs-sm">
                {t("ImportModpackModal.unofficial.description", {
                  count: unofficial?.fileCount ?? 0,
                })}
              </Text>
              <Box
                maxH="40vh"
                overflowY="auto"
                borderWidth="1px"
                borderRadius="md"
                p={2}
              >
                {(unofficial?.addresses ?? []).map((address) => (
                  <Text
                    key={address}
                    fontSize="xs"
                    fontFamily="mono"
                    wordBreak="break-all"
                  >
                    {address}
                  </Text>
                ))}
              </Box>
            </VStack>
          </ModalBody>
          <ModalFooter>
            <Button variant="ghost" onClick={handleCancelUnofficial}>
              {t("ImportModpackModal.unofficial.cancel")}
            </Button>
            <Button colorScheme={primaryColor} onClick={handleTrustUnofficial}>
              {t("ImportModpackModal.unofficial.trust")}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>
      {folderConflictDialog}
    </>
  );
};

export default ImportModpackModal;
