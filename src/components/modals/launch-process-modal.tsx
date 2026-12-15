import {
  Box,
  Button,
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
  Step,
  StepDescription,
  StepIcon,
  StepIndicator,
  StepNumber,
  StepSeparator,
  StepStatus,
  StepTitle,
  Stepper,
  Text,
} from "@chakra-ui/react";
import { useRouter } from "next/router";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { LuX } from "react-icons/lu";
import { BeatLoader } from "react-spinners";
import { useLauncherConfig } from "@/contexts/config";
import { useGlobalData } from "@/contexts/global-data";
import { useSharedModals } from "@/contexts/shared-modal";
import { useToast } from "@/contexts/toast";
import { PlayerType } from "@/enums/account";
import { LaunchServiceError } from "@/enums/service-error";
import { InstanceSummary } from "@/models/instance/misc";
import { LaunchSelection } from "@/models/launch";
import { ResponseError } from "@/models/response";
import { AccountService } from "@/services/account";
import { LaunchService } from "@/services/launch";
import { isVustbPlayer } from "@/utils/account";
import { findInstanceById } from "@/utils/instance";

// This modal will use shared-modal-context
interface LaunchProcessModal extends Omit<ModalProps, "children"> {
  instanceId: string; // may not be select instance id
  quickPlaySingleplayer?: string;
  quickPlayMultiplayer?: string;
}

const LaunchProcessModal: React.FC<LaunchProcessModal> = ({
  instanceId,
  quickPlaySingleplayer,
  quickPlayMultiplayer,
  ...props
}) => {
  const { t } = useTranslation();
  const router = useRouter();
  const toast = useToast();
  const { config } = useLauncherConfig();
  const primaryColor = config.appearance.theme.primaryColor;
  const { selectedPlayer, getInstanceList } = useGlobalData();
  const { openSharedModal, openGenericConfirmDialog, closeSharedModal } =
    useSharedModals();

  const [launchingInstance, setLaunchingInstance] = useState<InstanceSummary>();
  const [errorPaused, setErrorPaused] = useState<boolean>(false);
  const [errorDesc, setErrorDesc] = useState<string>("");
  const [activeStep, setActiveStep] = useState<number>(0);
  const [selection, setSelection] = useState<LaunchSelection>();
  const previousStep = useRef<number>(-1);
  // Issued by step 1; every later step and the cancel command act on this launch only.
  const launchingIdRef = useRef<number | null>(null);
  // Set when the modal is closed before step 1 has returned an id.
  const cancelledEarlyRef = useRef<boolean>(false);

  useEffect(() => {
    // A desktop shortcut made by an older version still carries the old id.
    setLaunchingInstance(findInstanceById(getInstanceList(), instanceId));
  }, [getInstanceList, instanceId]);

  const handleCloseModalWithCancel = useCallback(() => {
    if (launchingIdRef.current === null) {
      // Nothing to cancel yet; if step 1 is still running, cancel once it returns.
      cancelledEarlyRef.current = true;
    } else {
      LaunchService.cancelLaunchProcess(launchingIdRef.current);
    }
    setErrorPaused(false);
    props.onClose();
  }, [props]);

  const launchProcessSteps: Array<{
    label: string;
    function: () => Promise<any>;
    isOK: (data: any) => boolean;
    onResCallback: (data: any) => void; // TODO: change return type to bool? so we can back to process after some operations.
    onErrCallback: (error: ResponseError) => void;
  }> = useMemo(
    () => [
      {
        label: "selectSuitableJRE",
        function: () => LaunchService.selectSuitableJRE(instanceId),
        isOK: (data: LaunchSelection) => {
          launchingIdRef.current = data.launchingId;
          if (cancelledEarlyRef.current) {
            // The modal was closed while step 1 was running.
            LaunchService.cancelLaunchProcess(data.launchingId);
            return false;
          }
          setSelection(data);
          return true;
        },
        onResCallback: (data: any) => {},
        onErrCallback: (error: ResponseError) => {
          if (error.raw_error === LaunchServiceError.LaunchInstanceInstalling) {
            toast({
              title: error.details,
              status: "warning",
            });
          }
          if (
            error.raw_error === LaunchServiceError.NoSuitableJava ||
            error.raw_error === LaunchServiceError.Java25Required ||
            error.raw_error === LaunchServiceError.CleanroomBootstrapJava ||
            String(error.raw_error).startsWith(
              `${LaunchServiceError.JavaRuntimeMismatch}:`
            )
          ) {
            openGenericConfirmDialog({
              title: t("NoSuitableJavaDialog.title"),
              body:
                error.raw_error === LaunchServiceError.NoSuitableJava
                  ? t("NoSuitableJavaDialog.body")
                  : error.details,
              onOKCallback: () => {
                router.push("/settings/java");
                closeSharedModal("launch");
              },
            });
          }
        },
      },
      {
        label: "validateGameFiles",
        function: () =>
          LaunchService.validateGameFiles(launchingIdRef.current as number),
        isOK: (data: any) => true,
        onResCallback: (data: any) => {}, // TODO
        onErrCallback: (error: ResponseError) => {
          toast({
            title: error.message,
            description: error.details,
            status: "error",
          });
          if (error.raw_error === LaunchServiceError.GameFilesIncomplete) {
            handleCloseModalWithCancel();
            router.push("/downloads");
          }
        },
      },
      {
        label: "validateSelectedPlayer",
        function: async () => {
          if (selectedPlayer && isVustbPlayer(selectedPlayer)) {
            const validation = await LaunchService.validateSelectedPlayer(
              launchingIdRef.current as number
            );
            if (validation.status !== "success" || validation.data) {
              return validation;
            }
            const refreshed = await AccountService.refreshPlayer(
              selectedPlayer.id
            );
            if (refreshed.status !== "success") return refreshed;
            return LaunchService.validateSelectedPlayer(
              launchingIdRef.current as number
            );
          }
          if (
            selectedPlayer?.playerType === PlayerType.ThirdParty &&
            selectedPlayer.refreshToken
          ) {
            const refreshResponse = await AccountService.refreshPlayer(
              selectedPlayer.id
            );
            if (refreshResponse.status !== "success") {
              return refreshResponse;
            }
          }
          return LaunchService.validateSelectedPlayer(
            launchingIdRef.current as number
          );
        },
        isOK: (data: boolean) => data,
        onResCallback: (data: boolean) => {
          const reValidate = () =>
            LaunchService.validateSelectedPlayer(
              launchingIdRef.current as number
            ).then((response) => {
              if (response.status === "success" && response.data) {
                setActiveStep(activeStep + 1);
              } else {
                setErrorPaused(true);
                setErrorDesc(
                  response.status === "success"
                    ? t("LaunchProcessModal.error.tokenInvalidAfterRefresh")
                    : response.details
                );
              }
            });
          if (
            selectedPlayer?.playerType === PlayerType.ThirdParty &&
            selectedPlayer.refreshToken
          ) {
            setErrorPaused(true);
            setErrorDesc(
              t("LaunchProcessModal.error.authServerRejectedOAuthToken")
            );
            return;
          }
          AccountService.refreshPlayer(selectedPlayer?.id || "").then(
            (response) => {
              if (response.status !== "success") {
                openSharedModal("relogin", {
                  player: selectedPlayer,
                  onSuccess: () => {
                    reValidate();
                  },
                  onError: () => {
                    setErrorPaused(true);
                    setErrorDesc(response.details);
                    logger.error(response.details);
                  },
                });
              } else {
                reValidate();
              }
            }
          );
        },
        onErrCallback: (error: ResponseError) => {
          if (
            selectedPlayer?.playerType === PlayerType.ThirdParty &&
            selectedPlayer.refreshToken
          ) {
            openSharedModal("relogin", {
              player: selectedPlayer,
              onSuccess: () => {
                LaunchService.validateSelectedPlayer(
                  launchingIdRef.current as number
                ).then((response) => {
                  if (response.status === "success" && response.data) {
                    setErrorPaused(false);
                    setActiveStep(activeStep + 1);
                  } else {
                    setErrorPaused(true);
                    setErrorDesc(
                      response.status === "success"
                        ? t("LaunchProcessModal.error.tokenInvalidAfterRefresh")
                        : response.details
                    );
                  }
                });
              },
            });
          }
        },
      },
      {
        label: "launchGame",
        function: () =>
          LaunchService.launchGame(
            launchingIdRef.current as number,
            quickPlaySingleplayer,
            quickPlayMultiplayer
          ),
        isOK: (data: any) => true,
        onResCallback: (data: any) => {},
        onErrCallback: (error: ResponseError) => {},
      },
    ],
    [
      activeStep,
      closeSharedModal,
      handleCloseModalWithCancel,
      instanceId,
      openGenericConfirmDialog,
      openSharedModal,
      quickPlaySingleplayer,
      quickPlayMultiplayer,
      router,
      selectedPlayer,
      t,
      toast,
    ]
  );

  // The last step hands the game process over to the user. Closing the modal at that
  // point must only dismiss it: `cancelLaunchProcess` would kill the running game.
  const handleCloseModal = useCallback(() => {
    if (activeStep >= launchProcessSteps.length) {
      props.onClose();
    } else {
      handleCloseModalWithCancel();
    }
  }, [
    activeStep,
    launchProcessSteps.length,
    handleCloseModalWithCancel,
    props,
  ]);

  useEffect(() => {
    if (!selectedPlayer) {
      toast({
        title: t("LaunchProcessModal.toast.noSelectedPlayer"),
        status: "warning",
      });
      void router.push("/accounts");
      handleCloseModalWithCancel();
      return;
    }
    if (activeStep >= launchProcessSteps.length) {
      // Final launching state, we don't use handleCloseModalWithCancel (it includes cancel logic)
      setErrorPaused(false);
      props.onClose();
      return;
    }
    const currentStep = launchProcessSteps[activeStep];

    if (previousStep.current !== activeStep) {
      previousStep.current = activeStep;
      currentStep.function().then((response) => {
        if (response.status === "success") {
          if (currentStep.isOK(response.data)) {
            setActiveStep(activeStep + 1);
          } else {
            currentStep.onResCallback(response.data);
          }
        } else {
          setErrorPaused(true);
          setErrorDesc(response.details);
          currentStep.onErrCallback(response);
          logger.error(response.details);
        }
      });
    }
  }, [
    activeStep,
    setActiveStep,
    launchProcessSteps,
    handleCloseModalWithCancel,
    props,
    selectedPlayer,
    t,
    toast,
    router,
  ]);

  return (
    <Modal
      size="sm"
      closeOnEsc={false}
      closeOnOverlayClick={false}
      {...props}
      onClose={handleCloseModal}
    >
      <ModalOverlay />
      <ModalContent>
        <ModalHeader>
          {t("LaunchProcessModal.header.title", {
            name: launchingInstance?.name,
          })}
        </ModalHeader>
        <ModalCloseButton />
        <ModalBody minH="12rem">
          <Stepper
            index={activeStep}
            orientation="vertical"
            h="12rem"
            gap="0"
            size="sm"
            colorScheme={errorPaused ? "red" : primaryColor}
          >
            {launchProcessSteps.map((step, index) => (
              <Step key={index}>
                <StepIndicator>
                  <StepStatus
                    complete={<StepIcon />}
                    incomplete={<StepNumber />}
                    active={
                      errorPaused ? (
                        <Icon as={LuX} color="red.500" />
                      ) : (
                        <StepNumber />
                      )
                    }
                  />
                </StepIndicator>
                <Box minW="0">
                  <StepTitle>
                    <HStack>
                      <Text>{t(`LaunchProcessModal.step.${step.label}`)}</Text>
                      {index === activeStep && !errorPaused && (
                        <BeatLoader size={12} color="gray" />
                      )}
                    </HStack>
                  </StepTitle>
                  {errorPaused && errorDesc && index === activeStep && (
                    <StepDescription color="red.600">
                      {errorDesc}
                    </StepDescription>
                  )}
                  {index === 0 && selection && (
                    <StepDescription>
                      {t("LaunchProcessModal.step.selectedJava", {
                        name: selection.java.name,
                      })}
                      {selection.runtime === "direct" && " · Cleanroom"}
                      {selection.runtime === "bootstrap" &&
                        " · Cleanroom Relauncher"}
                    </StepDescription>
                  )}
                </Box>
                <StepSeparator />
              </Step>
            ))}
          </Stepper>
        </ModalBody>
        <ModalFooter>
          <Button variant="ghost" onClick={handleCloseModal}>
            {t("General.cancel")}
          </Button>
        </ModalFooter>
      </ModalContent>
    </Modal>
  );
};

export default LaunchProcessModal;
