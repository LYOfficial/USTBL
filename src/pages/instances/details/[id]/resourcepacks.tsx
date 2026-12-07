import { HStack, Image } from "@chakra-ui/react";
import { revealItemInDir } from "@tauri-apps/plugin-opener";
import { useTranslation } from "react-i18next";
import { CommonIconButton } from "@/components/common/common-icon-button";
import { FormattedMCText } from "@/components/common/formatted-mc-text";
import { OptionItem } from "@/components/common/option-item";
import { InstanceResourceListSection } from "@/components/instance-resource-list-section";
import { useLauncherConfig } from "@/contexts/config";
import { useInstanceSharedData } from "@/contexts/instance";
import { useSharedModals } from "@/contexts/shared-modal";
import { InstanceSubdirType } from "@/enums/instance";
import { OtherResourceType } from "@/enums/resource";
import { ResourcePackInfo } from "@/models/instance/misc";
import { base64ImgSrc } from "@/utils/string";

const InstanceResourcePacksPage = () => {
  const { t } = useTranslation();
  const { config, update } = useLauncherConfig();
  const {
    getResourcePackList,
    isResourcePackListLoading,
    getServerResourcePackList,
    isServerResourcePackListLoading,
  } = useInstanceSharedData();
  const accordionStates =
    config.states.instanceResourcePacksPage.accordionStates;
  const { openSharedModal } = useSharedModals();

  const updateAccordion = (index: number, isOpen: boolean) => {
    update(
      "states.instanceResourcePacksPage.accordionStates",
      accordionStates.toSpliced(index, 1, isOpen)
    );
  };

  const defaultIcon = "/images/icons/DefaultPack.webp";
  const renderPack = (pack: ResourcePackInfo, canCopyOrMove: boolean) => (
    <OptionItem
      key={pack.name}
      title={pack.name}
      description={
        <FormattedMCText fontSize="xs" className="secondary-text">
          {pack.description}
        </FormattedMCText>
      }
      prefixElement={
        <Image
          src={pack.iconSrc ? base64ImgSrc(pack.iconSrc) : defaultIcon}
          alt={pack.name}
          boxSize="28px"
          style={{ borderRadius: "4px" }}
          onError={(e) => {
            e.currentTarget.src = defaultIcon;
          }}
        />
      }
    >
      <HStack spacing={0}>
        {canCopyOrMove && (
          <CommonIconButton
            icon="copyOrMove"
            onClick={() => {
              openSharedModal("copy-or-move", {
                srcResName: pack.name,
                srcFilePath: pack.filePath,
              });
            }}
          />
        )}
        <CommonIconButton
          icon="revealFile"
          onClick={() => revealItemInDir(pack.filePath)}
        />
      </HStack>
    </OptionItem>
  );

  return (
    <>
      <InstanceResourceListSection
        title={t("InstanceResourcePacksPage.resourcePackList.title")}
        isAccordion
        initialIsOpen={accordionStates[0]}
        onAccordionToggle={(isOpen) => updateAccordion(0, isOpen)}
        getList={getResourcePackList}
        isLoading={isResourcePackListLoading}
        refreshOn={OtherResourceType.ResourcePack}
        downloadType={OtherResourceType.ResourcePack}
        importOptions={{
          tgtDirType: InstanceSubdirType.ResourcePacks,
          filterName: t("InstanceDetailsLayout.instanceTabList.resourcepacks"),
          filterExt: ["zip"],
        }}
        renderItem={(pack) => renderPack(pack, true)}
      />
      <InstanceResourceListSection
        title={t("InstanceResourcePacksPage.serverResPackList.title")}
        isAccordion
        initialIsOpen={accordionStates[1]}
        onAccordionToggle={(isOpen) => updateAccordion(1, isOpen)}
        getList={getServerResourcePackList}
        isLoading={isServerResourcePackListLoading}
        refreshOn={OtherResourceType.ResourcePack}
        renderItem={(pack) => renderPack(pack, false)}
      />
    </>
  );
};

export default InstanceResourcePacksPage;
