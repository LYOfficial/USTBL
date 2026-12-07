import { HStack, useDisclosure } from "@chakra-ui/react";
import { convertFileSrc } from "@tauri-apps/api/core";
import { revealItemInDir } from "@tauri-apps/plugin-opener";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { LuEye } from "react-icons/lu";
import { CommonIconButton } from "@/components/common/common-icon-button";
import { OptionItem } from "@/components/common/option-item";
import { InstanceResourceListSection } from "@/components/instance-resource-list-section";
import ViewSchematicModal from "@/components/modals/view-schematic-modal";
import { useInstanceSharedData } from "@/contexts/instance";
import { useSharedModals } from "@/contexts/shared-modal";
import { InstanceSubdirType } from "@/enums/instance";
import { SchematicInfo } from "@/models/instance/misc";

const InstanceSchematicsPage = () => {
  const { t } = useTranslation();
  const { getSchematicList, isSchematicListLoading: isLoading } =
    useInstanceSharedData();
  const { openSharedModal } = useSharedModals();

  const [selectedSchematic, setSelectedSchematic] =
    useState<SchematicInfo | null>(null);

  const {
    isOpen: isViewModalOpen,
    onOpen: onViewModalOpen,
    onClose: onViewModalClose,
  } = useDisclosure();

  const schemItemMenuOperations = (schematic: SchematicInfo) => [
    {
      label: t("InstanceSchematicsPage.schematicList.preview"),
      icon: LuEye,
      onClick: () => {
        setSelectedSchematic(schematic);
        onViewModalOpen();
      },
    },
    {
      label: "",
      icon: "copyOrMove",
      onClick: () => {
        openSharedModal("copy-or-move", {
          srcResName: schematic.name,
          srcFilePath: schematic.filePath,
        });
      },
    },
    {
      label: "",
      icon: "revealFile",
      onClick: () => revealItemInDir(schematic.filePath),
    },
  ];

  return (
    <>
      <InstanceResourceListSection
        title={t("InstanceSchematicsPage.schematicList.title")}
        getList={getSchematicList}
        isLoading={isLoading}
        importOptions={{
          tgtDirType: InstanceSubdirType.Schematics,
          filterName: t("InstanceDetailsLayout.instanceTabList.schematics"),
          filterExt: ["schematic", "litematic"],
        }}
        renderItem={(schem) => (
          <OptionItem key={schem.name} title={schem.name}>
            <HStack spacing={0}>
              {schemItemMenuOperations(schem).map((item, index) => (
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
      <ViewSchematicModal
        isOpen={isViewModalOpen}
        onClose={onViewModalClose}
        fileUrl={convertFileSrc(selectedSchematic?.filePath || "")}
      />
    </>
  );
};

export default InstanceSchematicsPage;
