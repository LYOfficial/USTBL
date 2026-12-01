import { open } from "@tauri-apps/plugin-dialog";
import { useRouter } from "next/router";
import React, {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useState,
} from "react";
import { useGlobalData, useGlobalDataDispatch } from "@/contexts/global-data";
import { useToast } from "@/contexts/toast";
import { InstanceSubdirType } from "@/enums/instance";
import { GetStateFlag, usePromisedGetState } from "@/hooks/get-state";
import { GameConfig } from "@/models/config";
import {
  InstanceSummary,
  LocalModInfo,
  ResourcePackInfo,
  SchematicInfo,
  ScreenshotInfo,
  ShaderPackInfo,
} from "@/models/instance/misc";
import { WorldInfo } from "@/models/instance/world";
import { InstanceService } from "@/services/instance";
import { UtilsService } from "@/services/utils";
import { isInstallingInstance } from "@/utils/installing-instance";
import {
  createLocalModUpdateBuffer,
  mergeLocalModUpdates,
} from "@/utils/local-mod-updates";
import { updatedByKeyPath } from "@/utils/partial";

export interface InstanceContextType {
  instanceId: string | undefined;
  summary: InstanceSummary | undefined;
  updateSummaryInContext: (path: string, value: any) => void;
  gameConfig: GameConfig | undefined;
  openInstanceSubdir: (dirType: InstanceSubdirType) => void;
  // retrieve instance resource data with frontend cache
  getWorldList: (
    sync?: boolean
  ) => Promise<WorldInfo[] | GetStateFlag | undefined>;
  isWorldListLoading: boolean;
  getLocalModList: (
    sync?: boolean
  ) => Promise<LocalModInfo[] | GetStateFlag | undefined>;
  isLocalModListLoading: boolean;
  getResourcePackList: (
    sync?: boolean
  ) => Promise<ResourcePackInfo[] | GetStateFlag | undefined>;
  isResourcePackListLoading: boolean;
  getServerResourcePackList: (
    sync?: boolean
  ) => Promise<ResourcePackInfo[] | GetStateFlag | undefined>;
  isServerResourcePackListLoading: boolean;
  getSchematicList: (
    sync?: boolean
  ) => Promise<SchematicInfo[] | GetStateFlag | undefined>;
  isSchematicListLoading: boolean;
  getShaderPackList: (
    sync?: boolean
  ) => Promise<ShaderPackInfo[] | GetStateFlag | undefined>;
  isShaderPackListLoading: boolean;
  getScreenshotList: (
    sync?: boolean
  ) => Promise<ScreenshotInfo[] | GetStateFlag | undefined>;
  isScreenshotListLoading: boolean;
  // getInstanceGameConfig: (sync?: boolean) => GameConfig | undefined;
  // shared service handler
  handleRetrieveInstanceSubdirPath: (
    dirType: InstanceSubdirType
  ) => Promise<string | null>;
  handleImportResource: (option: any) => void;
  handleUpdateInstanceConfig: (path: string, value: any) => void;
  handleRestoreInstanceGameConfig: () => void;
}

export const InstanceContext = createContext<InstanceContextType | undefined>(
  undefined
);

export const InstanceContextProvider: React.FC<{
  children: React.ReactNode;
}> = ({ children }) => {
  const router = useRouter();
  const toast = useToast();
  const { getInstanceList } = useGlobalData();
  const { setInstanceList } = useGlobalDataDispatch();

  const [instanceSummary, setInstanceSummary] = useState<
    InstanceSummary | undefined
  >(undefined);
  const [instanceGameConfig, setInstanceGameConfig] = useState<
    GameConfig | undefined
  >(undefined);

  const [worlds, setWorlds] = useState<WorldInfo[]>();
  const [localMods, setLocalMods] = useState<LocalModInfo[]>();
  const [resourcePacks, setResourcePacks] = useState<ResourcePackInfo[]>();
  const [serverResourcePacks, setServerResourcePacks] =
    useState<ResourcePackInfo[]>();
  const [schematics, setSchematics] = useState<SchematicInfo[]>();
  const [shaderPacks, setShaderPacks] = useState<ShaderPackInfo[]>();
  const [screenshots, setScreenshots] = useState<ScreenshotInfo[]>();

  const instanceIdRaw = router.query.id;
  const instanceId = Array.isArray(instanceIdRaw)
    ? instanceIdRaw[0]
    : instanceIdRaw;

  const localModUpdateBuffer = React.useRef(createLocalModUpdateBuffer());

  const summaryIdRef = React.useRef<string | undefined>(undefined);
  if (instanceId) {
    summaryIdRef.current = instanceId;
  } else {
    summaryIdRef.current = undefined;
  }

  const resourceRequests = React.useRef<Record<string, number>>({});
  const configRequest = React.useRef(0);
  const beginResourceRequest = useCallback((kind: string, id: string) => {
    const generation = (resourceRequests.current[kind] || 0) + 1;
    resourceRequests.current[kind] = generation;
    return generation;
  }, []);
  const isCurrentResourceRequest = useCallback(
    (kind: string, id: string, generation: number) =>
      summaryIdRef.current === id &&
      resourceRequests.current[kind] === generation,
    []
  );

  const clearAllResState = useCallback(() => {
    setWorlds(undefined);
    setLocalMods(undefined);
    setResourcePacks(undefined);
    setServerResourcePacks(undefined);
    setSchematics(undefined);
    setShaderPacks(undefined);
    setScreenshots(undefined);
  }, []);

  const updateSummaryInContext = useCallback(
    (path: string, value: any) => {
      if (path === "id") return;
      const id = summaryIdRef.current;
      setInstanceSummary((current) =>
        current && current.id === id
          ? updatedByKeyPath(current, path, value)
          : current
      );
      if (id) {
        const instanceList = getInstanceList() || [];
        setInstanceList(
          instanceList.map((instance) =>
            instance.id === id
              ? updatedByKeyPath(instance, path, value)
              : instance
          ) as InstanceSummary[]
        );
      }
    },
    [getInstanceList, setInstanceList]
  );

  const handleRetrieveInstanceGameConfig = useCallback(
    (id: string) => {
      if (!id) return;
      const generation = configRequest.current + 1;
      configRequest.current = generation;
      InstanceService.retrieveInstanceGameConfig(id).then((response) => {
        if (id !== summaryIdRef.current || generation !== configRequest.current)
          return;
        if (response.status === "success") {
          setInstanceGameConfig(response.data);
        } else {
          toast({
            title: response.message,
            description: response.details,
            status: "error",
          });
        }
      });
    },
    [setInstanceGameConfig, toast]
  );

  useEffect(() => {
    // get summary
    const instanceList = getInstanceList() || [];
    if (instanceId !== undefined) {
      const summary = instanceList.find(
        (instance) => instance.id === instanceId
      );
      if (summary && summary?.id) {
        setInstanceSummary(summary);
        // An installing instance is not known to the backend's instance
        // table yet, so its game config cannot be read.
        if (!isInstallingInstance(summary)) {
          handleRetrieveInstanceGameConfig(instanceId);
        }
      }
    }
  }, [instanceId, getInstanceList, handleRetrieveInstanceGameConfig]);

  const handleRetrieveInstanceSubdirPath = useCallback(
    (dirType: InstanceSubdirType): Promise<string | null> => {
      if (instanceId !== undefined) {
        return InstanceService.retrieveInstanceSubdirPath(
          instanceId,
          dirType
        ).then((response) => {
          if (response.status === "success") {
            return response.data;
          } else {
            toast({
              title: response.message,
              description: response.details,
              status: "error",
            });
            return null;
          }
        });
      }
      return Promise.resolve(null);
    },
    [instanceId, toast]
  );

  const openInstanceSubdir = useCallback(
    (dirType: InstanceSubdirType) => {
      handleRetrieveInstanceSubdirPath(dirType).then((path) => {
        if (path) void UtilsService.openDirectory(path);
      });
    },
    [handleRetrieveInstanceSubdirPath]
  );

  type ImportResourceOptions = {
    filterName: string;
    filterExt: string[];
    tgtDirType: InstanceSubdirType;
    decompress?: boolean;
    onSuccessCallback: () => void;
  };

  const handleImportResource = useCallback(
    (options: ImportResourceOptions) => {
      const {
        filterName,
        filterExt,
        tgtDirType,
        decompress = false,
        onSuccessCallback,
      } = options;
      if (instanceId !== undefined) {
        open({
          multiple: false,
          filters: [
            {
              name: filterName,
              extensions: filterExt,
            },
          ],
        }).then((selectedPath) => {
          if (!selectedPath) return;
          InstanceService.copyResourceToInstances(
            selectedPath,
            [instanceId],
            tgtDirType,
            decompress
          ).then((response) => {
            if (response.status === "success") {
              toast({
                title: response.message,
                status: "success",
              });
              onSuccessCallback();
              // KNOWN ISSUE: When the successfully copied file cannot be loaded as world/mod etc. But this handler will still toast success.
            } else
              toast({
                title: response.message,
                description: response.details,
                status: "error",
              });
          });
        });
      }
    },
    [instanceId, toast]
  );

  const handleRetrieveWorldList = useCallback(async () => {
    const id = summaryIdRef.current;
    if (id === undefined) return;
    const generation = beginResourceRequest("worlds", id);
    const response = await InstanceService.retrieveWorldList(id);
    if (!isCurrentResourceRequest("worlds", id, generation)) {
      return "%CANCELLED%";
    }
    if (response.status === "success") {
      const sorted = [...response.data].sort(
        (a, b) => b.lastPlayedAt - a.lastPlayedAt
      );
      setWorlds(sorted);
      return sorted;
    } else {
      toast({
        title: response.message,
        description: response.details,
        status: "error",
      });
      setWorlds([]);
      return [];
    }
  }, [beginResourceRequest, isCurrentResourceRequest, setWorlds, toast]);

  const handleRetrieveLocalModList = useCallback(async () => {
    const id = summaryIdRef.current;
    if (id === undefined) return;
    const generation = beginResourceRequest("localMods", id);
    // Names found in the background may be announced before this response is
    // handled, so collect them from now on.
    localModUpdateBuffer.current.reset(id);
    const response = await InstanceService.retrieveLocalModList(id);
    if (!isCurrentResourceRequest("localMods", id, generation)) {
      return "%CANCELLED%";
    }
    if (response.status === "success") {
      const mods = mergeLocalModUpdates(
        response.data,
        localModUpdateBuffer.current.updates()
      );
      setLocalMods(mods);
      return mods;
    } else {
      toast({
        title: response.message,
        description: response.details,
        status: "error",
      });
      setLocalMods([]);
      return [];
    }
  }, [beginResourceRequest, isCurrentResourceRequest, setLocalMods, toast]);

  const handleRetrieveResourcePackList = useCallback(async () => {
    const id = summaryIdRef.current;
    if (id === undefined) return;
    const generation = beginResourceRequest("resourcePacks", id);
    const response = await InstanceService.retrieveResourcePackList(id);
    if (!isCurrentResourceRequest("resourcePacks", id, generation)) {
      return "%CANCELLED%";
    }
    if (response.status === "success") {
      setResourcePacks(response.data);
      return response.data;
    } else {
      toast({
        title: response.message,
        description: response.details,
        status: "error",
      });
      setResourcePacks([]);
      return [];
    }
  }, [beginResourceRequest, isCurrentResourceRequest, setResourcePacks, toast]);

  const handleServerRetrieveResourcePackList = useCallback(async () => {
    const id = summaryIdRef.current;
    if (id === undefined) return;
    const generation = beginResourceRequest("serverResourcePacks", id);
    const response = await InstanceService.retrieveServerResourcePackList(id);
    if (!isCurrentResourceRequest("serverResourcePacks", id, generation)) {
      return "%CANCELLED%";
    }
    if (response.status === "success") {
      setServerResourcePacks(response.data);
      return response.data;
    } else {
      toast({
        title: response.message,
        description: response.details,
        status: "error",
      });
      setServerResourcePacks([]);
      return [];
    }
  }, [
    beginResourceRequest,
    isCurrentResourceRequest,
    setServerResourcePacks,
    toast,
  ]);

  const handleRetrieveSchematicList = useCallback(async () => {
    const id = summaryIdRef.current;
    if (id === undefined) return;
    const generation = beginResourceRequest("schematics", id);
    const response = await InstanceService.retrieveSchematicList(id);
    if (!isCurrentResourceRequest("schematics", id, generation)) {
      return "%CANCELLED%";
    }
    if (response.status === "success") {
      setSchematics(response.data);
      return response.data;
    } else {
      toast({
        title: response.message,
        description: response.details,
        status: "error",
      });
      setSchematics([]);
      return [];
    }
  }, [beginResourceRequest, isCurrentResourceRequest, setSchematics, toast]);

  const handleRetrieveShaderPackList = useCallback(async () => {
    const id = summaryIdRef.current;
    if (id === undefined) return;
    const generation = beginResourceRequest("shaderPacks", id);
    const response = await InstanceService.retrieveShaderPackList(id);
    if (!isCurrentResourceRequest("shaderPacks", id, generation)) {
      return "%CANCELLED%";
    }
    if (response.status === "success") {
      setShaderPacks(response.data);
      return response.data;
    } else {
      toast({
        title: response.message,
        description: response.details,
        status: "error",
      });
      setShaderPacks([]);
      return [];
    }
  }, [beginResourceRequest, isCurrentResourceRequest, setShaderPacks, toast]);

  const handleRetrieveScreenshotList = useCallback(async () => {
    const id = summaryIdRef.current;
    if (id === undefined) return;
    const generation = beginResourceRequest("screenshots", id);
    const response = await InstanceService.retrieveScreenshotList(id);
    if (!isCurrentResourceRequest("screenshots", id, generation)) {
      return "%CANCELLED%";
    }
    if (response.status === "success") {
      const sorted = [...response.data].sort((a, b) => b.time - a.time);
      setScreenshots(sorted);
      return sorted;
    } else {
      toast({
        title: response.message,
        description: response.details,
        status: "error",
      });
      setScreenshots([]);
      return [];
    }
  }, [beginResourceRequest, isCurrentResourceRequest, setScreenshots, toast]);

  const handleUpdateInstanceConfig = useCallback(
    (path: string, value: any) => {
      if (instanceId !== undefined) {
        InstanceService.updateInstanceConfig(instanceId, path, value).then(
          (response) => {
            if (response.status !== "success") {
              toast({
                title: response.message,
                description: response.details,
                status: "error",
              });
            } else {
              if (path.startsWith("specGameConfig")) {
                setInstanceGameConfig((current) =>
                  current
                    ? updatedByKeyPath(
                        current,
                        path.replace("specGameConfig.", ""),
                        value
                      )
                    : current
                );
                clearAllResState();
                if (path === "specGameConfig.versionIsolation") {
                  getInstanceList(true);
                }
              } else if (path === "useSpecGameConfig") {
                if (value) handleRetrieveInstanceGameConfig(instanceId);
                // clear all cached resource state due to version isolation may change.
                clearAllResState();
                getInstanceList(true);
              } else {
                updateSummaryInContext(path, value);
              }
            }
          }
        );
      }
    },
    [
      instanceId,
      getInstanceList,
      handleRetrieveInstanceGameConfig,
      setInstanceGameConfig,
      toast,
      updateSummaryInContext,
      clearAllResState,
    ]
  );

  const handleRestoreInstanceGameConfig = useCallback(() => {
    if (instanceId !== undefined) {
      InstanceService.restoreInstanceGameConfig(instanceId).then((response) => {
        if (response.status === "success") {
          toast({
            title: response.message,
            status: "success",
          });
          handleRetrieveInstanceGameConfig(instanceId);
        } else
          toast({
            title: response.message,
            description: response.details,
            status: "error",
          });
      });
    }
  }, [instanceId, handleRetrieveInstanceGameConfig, toast]);

  const [getWorldList, isWorldListLoading] = usePromisedGetState(
    worlds,
    summaryIdRef,
    handleRetrieveWorldList
  );

  const [getLocalModList, isLocalModListLoading] = usePromisedGetState(
    localMods,
    summaryIdRef,
    handleRetrieveLocalModList
  );

  const [getResourcePackList, isResourcePackListLoading] = usePromisedGetState(
    resourcePacks,
    summaryIdRef,
    handleRetrieveResourcePackList
  );

  const [getServerResourcePackList, isServerResourcePackListLoading] =
    usePromisedGetState(
      serverResourcePacks,
      summaryIdRef,
      handleServerRetrieveResourcePackList
    );

  const [getSchematicList, isSchematicListLoading] = usePromisedGetState(
    schematics,
    summaryIdRef,
    handleRetrieveSchematicList
  );

  const [getShaderPackList, isShaderPackListLoading] = usePromisedGetState(
    shaderPacks,
    summaryIdRef,
    handleRetrieveShaderPackList
  );

  const [getScreenshotList, isScreenshotListLoading] = usePromisedGetState(
    screenshots,
    summaryIdRef,
    handleRetrieveScreenshotList
  );

  // Load the resource lists once the list has told what the instance is, and
  // again when an install finishes. An installing instance has none to read.
  const canLoadResources =
    !!instanceId &&
    instanceSummary?.id === instanceId &&
    !isInstallingInstance(instanceSummary);

  useEffect(() => {
    return InstanceService.onLocalModUpdates((payload) => {
      if (payload.instanceId !== summaryIdRef.current) return;
      if (!localModUpdateBuffer.current.add(payload)) return;
      setLocalMods((mods) =>
        mods ? mergeLocalModUpdates(mods, payload.mods) : mods
      );
    });
  }, []);

  useEffect(() => {
    if (instanceId && canLoadResources) {
      getLocalModList(true).then((mods) => {
        if (mods === GetStateFlag.Cancelled) return;
        setLocalMods(mods);
      });
      getWorldList(true).then((worlds) => {
        if (worlds === GetStateFlag.Cancelled) return;
        setWorlds(worlds);
      });
      getResourcePackList(true).then((packs) => {
        if (packs === GetStateFlag.Cancelled) return;
        setResourcePacks(packs);
      });
      getServerResourcePackList(true).then((packs) => {
        if (packs === GetStateFlag.Cancelled) return;
        setServerResourcePacks(packs);
      });
      getSchematicList(true).then((schematics) => {
        if (schematics === GetStateFlag.Cancelled) return;
        setSchematics(schematics);
      });
      getShaderPackList(true).then((packs) => {
        if (packs === GetStateFlag.Cancelled) return;
        setShaderPacks(packs);
      });
      getScreenshotList(true).then((screenshots) => {
        if (screenshots === GetStateFlag.Cancelled) return;
        setScreenshots(screenshots);
      });
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [instanceId, canLoadResources]);

  // const getInstanceGameConfig = useGetState(
  //   instanceGameConfig,
  //   handleRetrieveInstanceGameConfig
  // );

  return (
    <InstanceContext.Provider
      value={{
        instanceId: instanceId,
        summary: instanceSummary,
        updateSummaryInContext,
        gameConfig: instanceGameConfig,
        openInstanceSubdir,
        getWorldList,
        isWorldListLoading,
        getLocalModList,
        isLocalModListLoading,
        getResourcePackList,
        isResourcePackListLoading,
        getServerResourcePackList,
        isServerResourcePackListLoading,
        getSchematicList,
        isSchematicListLoading,
        getShaderPackList,
        isShaderPackListLoading,
        getScreenshotList,
        isScreenshotListLoading,
        // getInstanceGameConfig,
        handleRetrieveInstanceSubdirPath,
        handleImportResource,
        handleUpdateInstanceConfig,
        handleRestoreInstanceGameConfig,
      }}
    >
      {children}
    </InstanceContext.Provider>
  );
};

export const useInstanceSharedData = (): InstanceContextType => {
  const context = useContext(InstanceContext);
  if (!context) {
    throw new Error(
      "useInstanceSharedData must be used within a InstanceContextProvider"
    );
  }
  return context;
};
