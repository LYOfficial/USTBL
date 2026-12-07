import { HStack } from "@chakra-ui/react";
import { revealItemInDir } from "@tauri-apps/plugin-opener";
import { useTranslation } from "react-i18next";
import { CommonIconButton } from "@/components/common/common-icon-button";
import { OptionItem } from "@/components/common/option-item";
import { Section } from "@/components/common/section";
import SelectableCard, {
  SelectableCardProps,
} from "@/components/common/selectable-card";
import { InstanceResourceListSection } from "@/components/instance-resource-list-section";
import { useLauncherConfig } from "@/contexts/config";
import { useInstanceSharedData } from "@/contexts/instance";
import { useSharedModals } from "@/contexts/shared-modal";
import { InstanceSubdirType } from "@/enums/instance";
import { OtherResourceType } from "@/enums/resource";
import { ShaderPackInfo } from "@/models/instance/misc";

const InstanceShaderPacksPage = () => {
  const { config, update } = useLauncherConfig();
  const { t } = useTranslation();
  const {
    summary,
    getShaderPackList,
    isShaderPackListLoading: isLoading,
  } = useInstanceSharedData();
  const { openSharedModal } = useSharedModals();
  const accordionStates = config.states.instanceShaderPacksPage.accordionStates;

  const shaderItemMenuOperations = (pack: ShaderPackInfo) => [
    {
      label: "",
      icon: "copyOrMove",
      onClick: () => {
        openSharedModal("copy-or-move", {
          srcResName: pack.fileName,
          srcFilePath: pack.filePath,
        });
      },
    },
    {
      label: "",
      icon: "revealFile",
      onClick: () => revealItemInDir(pack.filePath),
    },
  ];

  const selectableCardItems: SelectableCardProps[] = [
    {
      title: "OptiFine",
      iconSrc: "/images/icons/OptiFine.png",
      description:
        summary?.optifine?.status === "Installed"
          ? summary?.optifine?.version
          : t("InstanceShaderPacksPage.shaderLoaderList.notInstalled"),
      displayMode: "entry",
      isSelected: summary?.optifine?.status === "Installed",
      onSelect: () => {},
      // TODO: add OptiFine installation support
      isDisabled: true,
      isChevronShown: false,
    },
  ];

  return (
    <>
      <Section
        title={t("InstanceShaderPacksPage.shaderLoaderList.title")}
        isAccordion
        initialIsOpen={accordionStates[0]}
        onAccordionToggle={(isOpen) => {
          update(
            "states.instanceShaderPacksPage.accordionStates",
            accordionStates.toSpliced(0, 1, isOpen)
          );
        }}
      >
        <HStack spacing={3.5} w="100%">
          {selectableCardItems.map((item, index) => (
            <SelectableCard
              key={index}
              {...item}
              flex={1}
              minH="max-content"
              h="100%"
            />
          ))}
        </HStack>
      </Section>
      <InstanceResourceListSection
        title={t("InstanceShaderPacksPage.shaderPackList.title")}
        isAccordion
        initialIsOpen={accordionStates[1]}
        onAccordionToggle={(isOpen) => {
          update(
            "states.instanceShaderPacksPage.accordionStates",
            accordionStates.toSpliced(1, 1, isOpen)
          );
        }}
        getList={getShaderPackList}
        isLoading={isLoading}
        refreshOn={OtherResourceType.ShaderPack}
        downloadType={OtherResourceType.ShaderPack}
        importOptions={{
          tgtDirType: InstanceSubdirType.ShaderPacks,
          filterName: t("InstanceDetailsLayout.instanceTabList.shaderpacks"),
          filterExt: ["zip"],
        }}
        renderItem={(pack) => (
          <OptionItem key={pack.fileName} title={pack.fileName}>
            <HStack spacing={0}>
              {shaderItemMenuOperations(pack).map((item, index) => (
                <CommonIconButton
                  key={index}
                  icon={item.icon}
                  label={item.label}
                  onClick={item.onClick}
                  h={18}
                />
              ))}
            </HStack>
          </OptionItem>
        )}
      />
    </>
  );
};

export default InstanceShaderPacksPage;
