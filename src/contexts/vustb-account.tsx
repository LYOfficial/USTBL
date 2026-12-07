import React, {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useRef,
  useState,
} from "react";
import { VustbAccount } from "@/models/vustb";
import { AccountService } from "@/services/account";
import { subscribeTauriEvent } from "@/utils/subscription";

interface VustbAccountContextType {
  vustbAccount: VustbAccount | null;
  isLoading: boolean;
  error: string | undefined;
  refreshVustbAccount: () => Promise<VustbAccount | null>;
  setVustbAccount: (account: VustbAccount | null) => void;
}

const VustbAccountContext = createContext<VustbAccountContextType | undefined>(
  undefined
);

export const VustbAccountContextProvider: React.FC<{
  children: React.ReactNode;
}> = ({ children }) => {
  const [vustbAccount, setVustbAccountState] = useState<VustbAccount | null>(
    null
  );
  const [isLoading, setIsLoading] = useState(true);
  const [error, setError] = useState<string>();
  const requestSeq = useRef(0);

  const setVustbAccount = useCallback((account: VustbAccount | null) => {
    requestSeq.current++;
    setVustbAccountState(account);
    setError(undefined);
    setIsLoading(false);
  }, []);

  const refreshVustbAccount = useCallback(async () => {
    const seq = ++requestSeq.current;
    try {
      const response = await AccountService.retrieveVustbAccount();
      if (seq !== requestSeq.current) {
        return response.status === "success" ? response.data : null;
      }
      if (response.status === "success") {
        setVustbAccountState(response.data);
        setError(undefined);
        setIsLoading(false);
        return response.data;
      }
      setVustbAccountState(null);
      setError(
        response.details || response.message || "账号状态获取失败，请稍后重试"
      );
      setIsLoading(false);
      return null;
    } catch (err) {
      if (seq === requestSeq.current) {
        setVustbAccountState(null);
        setError(String(err));
        setIsLoading(false);
      }
      return null;
    }
  }, []);

  useEffect(() => {
    void refreshVustbAccount();
    return subscribeTauriEvent("ustbl:vustb-session-expired", () => {
      void refreshVustbAccount();
    });
  }, [refreshVustbAccount]);

  return (
    <VustbAccountContext.Provider
      value={{
        vustbAccount,
        isLoading,
        error,
        refreshVustbAccount,
        setVustbAccount,
      }}
    >
      {children}
    </VustbAccountContext.Provider>
  );
};

export const useVustbAccount = () => {
  const context = useContext(VustbAccountContext);
  if (!context) {
    throw new Error(
      "useVustbAccount must be used within a VustbAccountContextProvider"
    );
  }
  return context;
};
