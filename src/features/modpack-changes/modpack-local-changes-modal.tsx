import {
  Alert,
  AlertIcon,
  Badge,
  Box,
  Button,
  Collapse,
  HStack,
  Icon,
  Modal,
  ModalBody,
  ModalCloseButton,
  ModalContent,
  ModalFooter,
  ModalHeader,
  ModalOverlay,
  ModalProps,
  Spinner,
  Text,
  Tooltip,
  VStack,
  useDisclosure,
} from "@chakra-ui/react";
import { useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { LuChevronDown, LuChevronRight } from "react-icons/lu";
import TreeView, { TreeCommand } from "@/components/common/tree/tree-view";
import VirtualRows from "@/components/common/virtual-rows";
import { useLauncherConfig } from "@/contexts/config";
import { useGlobalData } from "@/contexts/global-data";
import { useSharedModals } from "@/contexts/shared-modal";
import { useToast } from "@/contexts/toast";
import {
  ChangeFilterButton,
  FilePanelEmpty,
  FilePanelToolbar,
  RecursiveToggle,
} from "@/features/modpack-changes/file-panel";
import { IgnoredChangeEntry } from "@/features/modpack-changes/ignored-change-entry";
import { LocalChangeEntry } from "@/features/modpack-changes/local-change-entry";
import {
  CLASS_ORDER,
  OPEN_LIMIT,
  buildChangeTree,
  expandedDepth,
  sortIgnoredByDiff,
} from "@/features/modpack-changes/modpack-change-detail";
import { useChangeDetail } from "@/features/modpack-changes/use-change-detail";
import { useChangeFilters } from "@/features/modpack-changes/use-change-filters";
import { useChangeIgnores } from "@/features/modpack-changes/use-change-ignores";
import { ModpackChangeDetailEntry } from "@/models/modpack-update";
import { VustbAccount, isVustbManager } from "@/models/vustb";
import { AccountService } from "@/services/account";
import { toTreeNodes } from "@/utils/path-tree";

interface ModpackLocalChangesModalProps extends Omit<ModalProps, "children"> {
  instanceId: string;
  instanceName: string;
}

/** A titled section that folds, for the groups under the tree. */
const ChangeGroup: React.FC<{
  title: string;
  description: string;
  defaultOpen?: boolean;
  children: React.ReactNode;
}> = ({ title, description, defaultOpen = false, children }) => {
  const { isOpen, onToggle } = useDisclosure({ defaultIsOpen: defaultOpen });
  return (
    <VStack align="stretch" spacing={2}>
      <HStack spacing={2}>
        <HStack
          as="button"
          type="button"
          spacing={1}
          onClick={onToggle}
          aria-expanded={isOpen}
        >
          <Icon as={isOpen ? LuChevronDown : LuChevronRight} />
          <Text fontSize="xs-sm" fontWeight="medium">
            {title}
          </Text>
        </HStack>
      </HStack>
      <Collapse in={isOpen} animateOpacity={false}>
        <VStack align="stretch" spacing={2}>
          <Text fontSize="xs" className="secondary-text">
            {description}
          </Text>
          {children}
        </VStack>
      </Collapse>
    </VStack>
  );
};

/**
 * What differs here from the release the instance last matched, grouped by
 * directory and class (plan 《整合包本地改动明细》§5). A manager can go on to
 * publish.
 */
const ModpackLocalChangesModal: React.FC<ModpackLocalChangesModalProps> = ({
  instanceId,
  instanceName,
  ...modalProps
}) => {
  const { t } = useTranslation();
  const { config } = useLauncherConfig();
  const primaryColor = config.appearance.theme.primaryColor;
  const toast = useToast();
  const { openSharedModal } = useSharedModals();
  const { modpackChecks, checkModpackUpdate, getInstanceList } =
    useGlobalData();

  const [vustbAccount, setVustbAccount] = useState<VustbAccount | null>(null);

  const { detail, failed, ignored, load, revealFile } = useChangeDetail(
    instanceId,
    toast
  );

  useEffect(() => {
    AccountService.retrieveVustbAccount().then((response) => {
      if (response.status === "success") setVustbAccount(response.data);
    });
  }, []);

  // Keep the ledger's count in step with what is shown here.
  useEffect(() => {
    checkModpackUpdate(instanceId, true);
  }, [instanceId, checkModpackUpdate]);

  const ignores = useChangeIgnores(instanceId, load, toast, checkModpackUpdate);
  const {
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
  } = useChangeFilters(detail);
  const sortedIgnored = useMemo(() => sortIgnoredByDiff(ignored), [ignored]);
  // TreeView resets its expansion whenever `nodes` changes identity.
  const tree = useMemo(
    () =>
      toTreeNodes(buildChangeTree(shownMain), (node) =>
        node.path.toLowerCase()
      ),
    [shownMain]
  );
  const openFiles = shownMain.length <= OPEN_LIMIT;
  // The tree draws only the cards in view, so which are open lives here.
  const [openCards, setOpenCards] = useState<Map<string, boolean>>(new Map());
  // What the cards without a choice of their own do; null follows the count.
  const [allCardsOpen, setAllCardsOpen] = useState<boolean | null>(null);
  const [command, setCommand] = useState<TreeCommand>();
  /** The two toolbar buttons: every directory and every card. */
  const openEverything = (open: boolean) => {
    setCommand({ type: open ? "expand" : "collapse" });
    setAllCardsOpen(open);
    setOpenCards(new Map());
  };
  const cardOpen = (path: string) =>
    openCards.get(path) ?? allCardsOpen ?? openFiles;

  const isManager = isVustbManager(vustbAccount);
  // Publishing goes on top of the latest version; behind it the platform
  // refuses, so the player updates first.
  // A local import has no line to publish to.
  const isLocalImport =
    getInstanceList()?.find((instance) => instance.id === instanceId)?.origin
      ?.platform === "local";
  const behind =
    !isLocalImport && modpackChecks[instanceId]?.status === "available";
  const publishBlocker = behind
    ? t("ModpackLocalChangesModal.publishHint.updateFirst")
    : null;

  // A publisher also learns that ignoring leaves publishing alone.
  const hoverText = (key: string) =>
    isManager
      ? `${t(key)} ${t("ModpackLocalChangesModal.ignore.publishUnaffected")}`
      : t(key);

  const openPublish = () => {
    modalProps.onClose();
    openSharedModal("publish-modpack", { instanceId, instanceName });
  };

  const renderEntry = (
    entry: ModpackChangeDetailEntry,
    label: string,
    withIgnore = true
  ) => (
    <LocalChangeEntry
      entry={entry}
      label={label}
      withIgnore={withIgnore}
      open={cardOpen(entry.path)}
      onOpenChange={(open) =>
        setOpenCards((prev) => new Map(prev).set(entry.path, open))
      }
      revealFile={revealFile}
      ignores={ignores}
      hoverText={hoverText}
      t={t}
    />
  );

  return (
    <Modal
      scrollBehavior="inside"
      size={{ base: "2xl", lg: "4xl" }}
      autoFocus={false}
      {...modalProps}
    >
      <ModalOverlay />
      <ModalContent>
        <ModalHeader>
          {t("ModpackLocalChangesModal.header.title", { name: instanceName })}
        </ModalHeader>
        <ModalCloseButton />
        <ModalBody display="flex" flexDirection="column" overflow="hidden">
          {detail === null ? (
            failed ? null : (
              <VStack py={6} spacing={2}>
                <Spinner size="sm" />
                <Text fontSize="xs" className="secondary-text">
                  {t("ModpackLocalChangesModal.loading")}
                </Text>
              </VStack>
            )
          ) : (
            <>
              <VStack align="stretch" spacing={1} flexShrink={0} mb={3}>
                <Text fontSize="xs" className="secondary-text">
                  {t("ModpackLocalChangesModal.comparedTo", {
                    label: detail.label,
                  })}
                </Text>
                {detail.incomplete && (
                  <Alert status="warning" fontSize="xs-sm">
                    <AlertIcon />
                    {t("ModpackLocalChangesModal.incomplete")}
                  </Alert>
                )}
                {groups.main.length === 0 ? (
                  groups.willDelete.length === 0 && (
                    <Text className="secondary-text">
                      {t("ModpackLocalChangesModal.empty")}
                    </Text>
                  )
                ) : (
                  <>
                    <FilePanelToolbar
                      query={query}
                      onQueryChange={setQuery}
                      onExpandAll={() => openEverything(true)}
                      onCollapseAll={() => openEverything(false)}
                      controls={CLASS_ORDER.filter(
                        (name) => counts[name] > 0
                      ).map((name) => (
                        <ChangeFilterButton
                          key={name}
                          visual={name}
                          count={counts[name]}
                          selected={filter === name}
                          onClick={() =>
                            setFilter((prev) => (prev === name ? null : name))
                          }
                        />
                      ))}
                    />
                    <Text fontSize="xs" className="secondary-text">
                      {t("ModpackLocalChangesModal.countingRule")}
                    </Text>
                  </>
                )}
              </VStack>
              <Box flex="1 1 auto" minH={0} overflowY="auto">
                <VStack align="stretch" spacing={3}>
                  {tree.length > 0 && (
                    <TreeView
                      nodes={tree}
                      defaultExpandedDepth={expandedDepth(shownMain.length)}
                      preserveExpanded
                      expandAll={expandAll}
                      command={command}
                      scrollParent
                      leafPlaceholderWidth={0}
                      renderNode={({
                        node: { data },
                        isExpanded,
                        expandSubtree,
                      }) =>
                        data.entry ? (
                          renderEntry(data.entry, data.name)
                        ) : (
                          <HStack spacing={2}>
                            <Text fontSize="xs-sm" fontWeight="medium">
                              {data.name}
                            </Text>
                            <Badge flexShrink={0}>{data.count}</Badge>
                            <RecursiveToggle
                              open={isExpanded}
                              onOpenChange={expandSubtree}
                            />
                          </HStack>
                        )
                      }
                    />
                  )}
                  {tree.length === 0 &&
                    shownWillDelete.length === 0 &&
                    queryActive && <FilePanelEmpty filtered />}
                  {shownWillDelete.length > 0 && (
                    <ChangeGroup
                      title={t("ModpackLocalChangesModal.willDelete.title", {
                        count: shownWillDelete.length,
                      })}
                      description={t(
                        "ModpackLocalChangesModal.willDelete.description"
                      )}
                      defaultOpen
                    >
                      <VirtualRows
                        rowCount={shownWillDelete.length}
                        rowKey={(index) => shownWillDelete[index].path}
                        renderRow={(index) => (
                          <Box pb={2}>
                            {renderEntry(
                              shownWillDelete[index],
                              shownWillDelete[index].path,
                              false
                            )}
                          </Box>
                        )}
                        layoutKey={shownWillDelete}
                        scrollParent
                      />
                    </ChangeGroup>
                  )}
                  {ignored.length > 0 && (
                    <Box>
                      <ChangeGroup
                        title={t("ModpackLocalChangesModal.ignored.title", {
                          count: ignored.length,
                        })}
                        description={t(
                          "ModpackLocalChangesModal.ignored.description"
                        )}
                      >
                        {sortedIgnored.map((item) => (
                          <IgnoredChangeEntry
                            key={item.path}
                            item={item}
                            ignores={ignores}
                            hoverText={hoverText}
                            t={t}
                          />
                        ))}
                      </ChangeGroup>
                    </Box>
                  )}
                </VStack>
              </Box>
            </>
          )}
          {behind && isManager && entries.length > 0 && (
            <Alert status="info" mt={3} fontSize="xs-sm" flexShrink={0}>
              <AlertIcon />
              {t("ModpackLocalChangesModal.publishHint.updateFirst")}
            </Alert>
          )}
        </ModalBody>
        <ModalFooter>
          <Button variant="ghost" mr={2} onClick={modalProps.onClose}>
            {t("General.close")}
          </Button>
          {isManager && !isLocalImport && (
            <Tooltip label={publishBlocker} isDisabled={!publishBlocker}>
              {/* A disabled button fires no hover, so the box carries the tooltip. */}
              <Box>
                <Button
                  colorScheme={primaryColor}
                  isDisabled={!!publishBlocker || entries.length === 0}
                  onClick={openPublish}
                >
                  {t("ModpackLocalChangesModal.button.publish")}
                </Button>
              </Box>
            </Tooltip>
          )}
        </ModalFooter>
      </ModalContent>
    </Modal>
  );
};

export default ModpackLocalChangesModal;
