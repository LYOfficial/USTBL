import {
  Alert,
  AlertIcon,
  Button,
  HStack,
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
} from "@chakra-ui/react";
import { useTranslation } from "react-i18next";
import Editable from "@/components/common/editable";
import {
  OptionItemGroup,
  OptionItemGroupProps,
} from "@/components/common/option-item";
import { useLauncherConfig } from "@/contexts/config";
import { useToast } from "@/contexts/toast";
import {
  PublishContext,
  PublishDraft,
} from "@/features/modpack-publish/modpack-publish-tree";
import PublishFileTree from "@/features/modpack-publish/publish-file-tree";
import PublishSummary from "@/features/modpack-publish/publish-summary";
import { useCampusPublish } from "@/features/modpack-publish/use-campus-publish";
import { usePublishDraft } from "@/features/modpack-publish/use-publish-draft";
import {
  NEW_PROJECT,
  usePublishTarget,
} from "@/features/modpack-publish/use-publish-target";

interface PublishModpackModalProps extends Omit<ModalProps, "children"> {
  instanceId: string;
  instanceName: string;
}

const EMPTY_CONTEXT: PublishContext = { files: [], ghosts: [] };
const EMPTY_DRAFT: PublishDraft = {
  rules: [],
  included: new Set(),
  once: new Set(),
};

const PublishModpackModal: React.FC<PublishModpackModalProps> = ({
  instanceId,
  instanceName,
  ...modalProps
}) => {
  const { t } = useTranslation();
  const { config } = useLauncherConfig();
  const toast = useToast();
  const primaryColor = config.appearance.theme.primaryColor;

  const {
    projects,
    projectChoice,
    projectsReady,
    publishBlockReason,
    isNewProject,
    chooseProject,
    projectName,
    setProjectName,
    summary,
    setSummary,
    versionNumber,
    setVersionNumber,
    changelog,
    setChangelog,
    checkNameError,
    checkSummaryError,
    checkVersionError,
    checkChangelogError,
  } = usePublishTarget(instanceId, instanceName, modalProps.isOpen, toast);

  const {
    context,
    draft,
    setDraft,
    changes,
    previous,
    isModelLoading,
    previousFailed,
    pushSummary,
  } = usePublishDraft({
    instanceId,
    isOpen: modalProps.isOpen,
    isNewProject,
    projectChoice,
    projectsReady,
    publishBlockReason,
    toast,
  });

  const { handlePublish, isPublishing, progress } = useCampusPublish({
    instanceId,
    modalProps,
    isNewProject,
    projectChoice,
    projectName,
    summary,
    versionNumber,
    changelog,
    checkNameError,
    checkSummaryError,
    checkVersionError,
    context,
    draft,
    previousFailed,
    t,
    toast,
  });

  const editableProps = {
    textProps: { className: "secondary-text", fontSize: "xs-sm" },
    inputProps: { fontSize: "xs-sm" },
    formErrMsgProps: { fontSize: "xs-sm" },
  };

  const optionGroups: OptionItemGroupProps[] = [
    {
      title: t("PublishModpackModal.label.project"),
      items: [
        ...(publishBlockReason !== "" && publishBlockReason !== "unknown"
          ? [
              {
                title: "",
                children: (
                  <Alert status="error" borderRadius="md">
                    <AlertIcon />
                    {publishBlockReason}
                  </Alert>
                ),
              },
            ]
          : []),
        {
          title: t("PublishModpackModal.label.target"),
          children: (
            <Select
              size="xs"
              w="auto"
              minW="48"
              value={projectChoice}
              aria-label={t("PublishModpackModal.label.target")}
              isDisabled={isPublishing}
              onChange={(event) => chooseProject(event.target.value)}
            >
              <option value={NEW_PROJECT}>
                {t("PublishModpackModal.label.newProject")}
              </option>
              {projects.map((project) => (
                <option key={project.id} value={project.slug}>
                  {project.name}
                </option>
              ))}
            </Select>
          ),
        },
        ...(isNewProject
          ? [
              {
                title: t("PublishModpackModal.label.projectName"),
                children: (
                  <Editable
                    isTextArea={false}
                    value={projectName}
                    onEditSubmit={setProjectName}
                    checkError={checkNameError}
                    localeKey="PublishModpackModal.errorMessage.name"
                    {...editableProps}
                  />
                ),
              },
              {
                title: t("PublishModpackModal.label.summary"),
                children: (
                  <Editable
                    isTextArea={true}
                    value={summary}
                    onEditSubmit={setSummary}
                    checkError={checkSummaryError}
                    localeKey="PublishModpackModal.errorMessage.summary"
                    {...editableProps}
                    inputProps={{
                      fontSize: "xs-sm",
                      placeholder: t("General.optional"),
                    }}
                  />
                ),
              },
            ]
          : []),
      ],
    },
    {
      title: t("PublishModpackModal.label.version"),
      items: [
        {
          title: t("PublishModpackModal.label.versionNumber"),
          children: (
            <Editable
              isTextArea={false}
              value={versionNumber}
              onEditSubmit={setVersionNumber}
              checkError={checkVersionError}
              localeKey="PublishModpackModal.errorMessage.version"
              {...editableProps}
            />
          ),
        },
        {
          title: t("PublishModpackModal.label.changelog"),
          children: (
            <Editable
              isTextArea={true}
              value={changelog}
              onEditSubmit={setChangelog}
              checkError={checkChangelogError}
              localeKey="PublishModpackModal.errorMessage.changelog"
              {...editableProps}
              inputProps={{
                fontSize: "xs-sm",
                placeholder: t("General.optional"),
              }}
            />
          ),
        },
      ],
    },
    ...(pushSummary
      ? [
          {
            title: t("PublishModpackModal.summary.title"),
            items: [<PublishSummary key="summary" summary={pushSummary} />],
          },
        ]
      : []),
    {
      title: t("PublishModpackModal.label.includedFiles"),
      items: [
        ...(previousFailed
          ? [
              <Alert key="previous-failed" status="error" borderRadius="md">
                <AlertIcon />
                {t("PublishModpackModal.error.previousRelease")}
              </Alert>,
            ]
          : []),
        <PublishFileTree
          key="included-files-tree"
          instanceId={instanceId}
          context={context ?? EMPTY_CONTEXT}
          draft={draft ?? EMPTY_DRAFT}
          changes={changes}
          previous={previous}
          isLoading={
            isModelLoading || (publishBlockReason === "" && !projectsReady)
          }
          onDraftChange={(updater) =>
            setDraft((prev) => (prev ? updater(prev) : prev))
          }
        />,
      ],
    },
  ];

  return (
    <Modal
      scrollBehavior="inside"
      size={{ base: "2xl", lg: "3xl", xl: "4xl" }}
      closeOnOverlayClick={!isPublishing}
      {...modalProps}
    >
      <ModalOverlay />
      <ModalContent maxH="calc(100vh - 7.5rem)">
        <ModalHeader>
          {t("PublishModpackModal.header.title", { param: instanceName })}
        </ModalHeader>
        <ModalCloseButton isDisabled={isPublishing} />
        <ModalBody>
          <VStack spacing={4} align="stretch">
            {optionGroups.map((group, index) => (
              <OptionItemGroup {...group} key={index} />
            ))}
          </VStack>
        </ModalBody>
        <ModalFooter>
          <HStack spacing={2} justify="flex-end">
            {progress && (
              <Text fontSize="xs" className="secondary-text">
                {t(`PublishModpackModal.stage.${progress.stage}`, {
                  done: progress.done,
                  total: progress.total,
                })}
              </Text>
            )}
            <Button
              variant="ghost"
              onClick={modalProps.onClose}
              isDisabled={isPublishing}
            >
              {t("General.cancel")}
            </Button>
            <Button
              colorScheme={primaryColor}
              onClick={handlePublish}
              isLoading={isPublishing}
              isDisabled={
                publishBlockReason !== "" ||
                previousFailed ||
                !context ||
                !draft
              }
            >
              {t("PublishModpackModal.button.publish")}
            </Button>
          </HStack>
        </ModalFooter>
      </ModalContent>
    </Modal>
  );
};

export default PublishModpackModal;
