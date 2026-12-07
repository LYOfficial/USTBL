import { Box, Button, HStack, Icon, VStack } from "@chakra-ui/react";
import { useRouter } from "next/router";
import { useTranslation } from "react-i18next";
import { LuBell, LuMessageCircle, LuServer } from "react-icons/lu";
import { VustbAccessGate } from "@/components/common/vustb-access-gate";

const MessagesLayout: React.FC<{ children: React.ReactNode }> = ({
  children,
}) => {
  const router = useRouter();
  const { t } = useTranslation();
  const items = [
    { route: "/messages/announcements", key: "announcement", icon: LuBell },
    { route: "/messages/server", key: "server", icon: LuServer },
    { route: "/messages/friends", key: "friends", icon: LuMessageCircle },
  ];
  return (
    <VStack align="stretch" spacing={4} h="100%" minH={0}>
      <HStack
        w="100%"
        spacing={0}
        flexShrink={0}
        borderBottom="1px solid"
        borderColor="blackAlpha.200"
        pb={2}
      >
        {items.map((item) => (
          <Button
            key={item.route}
            variant={router.pathname === item.route ? "solid" : "ghost"}
            colorScheme={router.pathname === item.route ? "blue" : undefined}
            flex={1}
            justifyContent="center"
            borderRadius={0}
            onClick={() => void router.push(item.route)}
            leftIcon={<Icon as={item.icon} />}
          >
            {t(`MessagesPage.${item.key}`)}
          </Button>
        ))}
      </HStack>
      <Box flex={1} minH={0}>
        <VustbAccessGate
          fullHeight
          showError
          loadingText="正在检查像素北科账号…"
          unauthenticatedText="请先登录像素北科账号后再使用消息功能"
          goToAccountsText="前往账户页面登录"
        >
          {children}
        </VustbAccessGate>
      </Box>
    </VStack>
  );
};

export default MessagesLayout;
