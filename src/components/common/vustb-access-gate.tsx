import { Button, Center, Spinner, Text, VStack } from "@chakra-ui/react";
import { useRouter } from "next/router";
import React from "react";
import { useLauncherConfig } from "@/contexts/config";
import { useVustbAccount } from "@/contexts/vustb-account";

interface VustbAccessGateProps {
  children: React.ReactNode;
  unauthenticatedText: string;
  goToAccountsText: string;
  loadingText?: string;
  showError?: boolean;
  fullHeight?: boolean;
}

/**
 * Shared gate for pages that require a signed-in vUSTB account.
 */
export const VustbAccessGate: React.FC<VustbAccessGateProps> = ({
  children,
  unauthenticatedText,
  goToAccountsText,
  loadingText,
  showError = false,
  fullHeight = false,
}) => {
  const router = useRouter();
  const { config } = useLauncherConfig();
  const primaryColor = config.appearance.theme.primaryColor;
  const { vustbAccount, isLoading, error, refreshVustbAccount } =
    useVustbAccount();

  const boxProps = fullHeight ? { h: "100%" } : { minH: "240px", px: 6 };

  if (isLoading) {
    return (
      <Center {...boxProps}>
        {loadingText ? <Text>{loadingText}</Text> : <Spinner />}
      </Center>
    );
  }

  if (showError && error) {
    return (
      <Center {...boxProps}>
        <VStack spacing={4}>
          <Text color="red.500">{error}</Text>
          <Button variant="outline" onClick={() => void refreshVustbAccount()}>
            重新加载
          </Button>
        </VStack>
      </Center>
    );
  }

  if (!vustbAccount) {
    return (
      <Center {...boxProps}>
        <VStack spacing={4} maxW="520px" textAlign="center">
          <Text>{unauthenticatedText}</Text>
          <Button
            colorScheme={fullHeight ? "blue" : primaryColor}
            onClick={() => void router.push("/accounts")}
          >
            {goToAccountsText}
          </Button>
        </VStack>
      </Center>
    );
  }

  return <>{children}</>;
};
