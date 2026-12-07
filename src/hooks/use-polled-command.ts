import { useEffect, useRef } from "react";
import { useToast } from "@/contexts/toast";
import { InvokeResponse } from "@/models/response";
import { pollAsync } from "@/utils/polling";

interface PolledCommandOptions<TStatus> {
  fetchStatus: () => Promise<InvokeResponse<TStatus>>;
  intervalMs?: number;
  onStatusSuccess: (data: TStatus) => void;
  onStatusError?: (
    response: Extract<InvokeResponse<TStatus>, { status: "error" }>
  ) => void;
  onPollException?: (error: unknown) => void;
}

interface RunCommandOptions<T> {
  setBusy: (busy: boolean) => void;
  onStart?: () => void;
  onError?: (response: Extract<InvokeResponse<T>, { status: "error" }>) => void;
}

/**
 * Coordinates periodic status polling with exclusive async mutations so stale
 * poll replies cannot overwrite fresher mutation outcomes.
 */
export function usePolledCommand<TStatus>({
  fetchStatus,
  intervalMs = 3000,
  onStatusSuccess,
  onStatusError,
  onPollException,
}: PolledCommandOptions<TStatus>) {
  const toast = useToast();
  const session = useRef<object>();
  const pending = useRef(false);
  const revision = useRef(0);

  const callbacksRef = useRef({
    fetchStatus,
    onStatusSuccess,
    onStatusError,
    onPollException,
  });
  callbacksRef.current = {
    fetchStatus,
    onStatusSuccess,
    onStatusError,
    onPollException,
  };

  useEffect(() => {
    session.current = {};
    const stop = pollAsync(
      async () => {
        if (pending.current) return;
        const version = revision.current;
        return { version, response: await callbacksRef.current.fetchStatus() };
      },
      (result) => {
        if (!result || result.version !== revision.current || pending.current)
          return;
        if (result.response.status === "success") {
          callbacksRef.current.onStatusSuccess(result.response.data);
        } else {
          callbacksRef.current.onStatusError?.(result.response);
        }
      },
      intervalMs,
      (error) => callbacksRef.current.onPollException?.(error)
    );
    return () => {
      session.current = undefined;
      stop();
    };
  }, [intervalMs]);

  const run = async <T>(
    action: () => Promise<InvokeResponse<T>>,
    accept: (data: T) => void,
    options: RunCommandOptions<T>
  ) => {
    if (pending.current) return;
    const currentSession = session.current;
    pending.current = true;
    revision.current++;
    options.setBusy(true);
    options.onStart?.();
    try {
      const response = await action();
      if (session.current !== currentSession) return;
      if (response.status === "success") {
        accept(response.data);
      } else {
        options.onError?.(response);
        toast({
          title: response.message,
          description: response.details,
          status: "error",
        });
      }
    } finally {
      pending.current = false;
      if (session.current === currentSession) options.setBusy(false);
    }
  };

  return { pending, revision, run };
}
