import { Center, HStack } from "@chakra-ui/react";
import { useCallback, useEffect, useState } from "react";
import { BeatLoader } from "react-spinners";
import { CommonIconButton } from "@/components/common/common-icon-button";
import CountTag from "@/components/common/count-tag";
import Empty from "@/components/common/empty";
import { OptionItemGroup } from "@/components/common/option-item";
import { Section, SectionProps } from "@/components/common/section";
import { useInstanceSharedData } from "@/contexts/instance";
import { useSharedModals } from "@/contexts/shared-modal";
import { InstanceSubdirType } from "@/enums/instance";
import { OtherResourceType } from "@/enums/resource";
import { GetStateFlag } from "@/hooks/get-state";
import { ResourceService } from "@/services/resource";

interface InstanceResourceListSectionProps<T> extends Pick<
  SectionProps,
  "title" | "isAccordion" | "initialIsOpen" | "onAccordionToggle"
> {
  getList: (sync?: boolean) => Promise<T[] | GetStateFlag | undefined>;
  isLoading: boolean;
  renderItem: (item: T) => React.ReactElement;
  refreshOn?: OtherResourceType;
  downloadType?: OtherResourceType;
  importOptions?: {
    tgtDirType: InstanceSubdirType;
    filterName: string;
    filterExt: string[];
  };
}

export function InstanceResourceListSection<T>({
  getList,
  isLoading,
  renderItem,
  refreshOn,
  downloadType,
  importOptions,
  ...sectionProps
}: InstanceResourceListSectionProps<T>) {
  const { openInstanceSubdir, handleImportResource } = useInstanceSharedData();
  const { openSharedModal } = useSharedModals();
  const [items, setItems] = useState<T[]>([]);

  const loadList = useCallback(
    (sync?: boolean) => {
      getList(sync)
        .then((data) => {
          if (data !== GetStateFlag.Cancelled) setItems(data || []);
        })
        .catch(() => setItems([]));
    },
    [getList]
  );

  useEffect(() => {
    loadList();
  }, [loadList]);

  useEffect(() => {
    if (refreshOn === undefined) return;
    return ResourceService.onResourceRefresh((type) => {
      if (type === refreshOn) loadList(true);
    });
  }, [loadList, refreshOn]);

  const refresh = () => loadList(true);
  const menu = [
    importOptions && {
      icon: "openFolder",
      onClick: () => openInstanceSubdir(importOptions.tgtDirType),
    },
    downloadType !== undefined && {
      icon: "download",
      onClick: () =>
        openSharedModal("download-resource", {
          initialResourceType: downloadType,
        }),
    },
    importOptions && {
      icon: "add",
      onClick: () =>
        handleImportResource({
          ...importOptions,
          decompress: false,
          onSuccessCallback: refresh,
        }),
    },
    { icon: "refresh", onClick: refresh },
  ];

  return (
    <Section
      {...sectionProps}
      titleExtra={<CountTag count={items.length} />}
      headExtra={
        <HStack spacing={2}>
          {menu.map(
            (button) =>
              button && (
                <CommonIconButton
                  key={button.icon}
                  icon={button.icon}
                  onClick={button.onClick}
                  size="xs"
                  fontSize="sm"
                  h={21}
                />
              )
          )}
        </HStack>
      }
    >
      {isLoading ? (
        <Center mt={4}>
          <BeatLoader size={16} color="gray" />
        </Center>
      ) : items.length > 0 ? (
        <OptionItemGroup items={items.map(renderItem)} />
      ) : (
        <Empty withIcon={false} size="sm" />
      )}
    </Section>
  );
}
