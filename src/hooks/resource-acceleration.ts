import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { useToast } from "@/contexts/toast";
import { usePolledCommand } from "@/hooks/use-polled-command";
import { InvokeResponse } from "@/models/response";
import {
  ResourceAccelerationLatency,
  ResourceAccelerationService,
  ResourceAccelerationStatus,
} from "@/services/resource-acceleration";
import { subscribeTauriEvent } from "@/utils/subscription";

export interface AccelerationProgress {
  completed: number;
  total: number;
  message: string;
}

const emptyProgress: AccelerationProgress = {
  completed: 0,
  total: 0,
  message: "",
};
const initialStatus: ResourceAccelerationStatus = {
  running: false,
  loading: false,
  githubEnabled: false,
  hostsTotal: 0,
  hostsCompleted: 0,
  startedAt: null,
};

export function useResourceAcceleration() {
  const { t } = useTranslation();
  const toast = useToast();
  const [githubEnabled, setGithubEnabled] = useState(true);
  const [status, setStatus] = useState(initialStatus);
  const [loading, setLoading] = useState(false);
  const [progress, setProgress] = useState(emptyProgress);
  const [elapsed, setElapsed] = useState(0);
  const [latencyLoading, setLatencyLoading] = useState(false);
  const [latencies, setLatencies] = useState<ResourceAccelerationLatency[]>([]);

  const { run: runCommand } = usePolledCommand<ResourceAccelerationStatus>({
    fetchStatus: ResourceAccelerationService.status,
    onStatusSuccess: (data) => {
      setStatus(data);
      if (data.running) setGithubEnabled(data.githubEnabled);
    },
  });

  useEffect(() => {
    return subscribeTauriEvent<AccelerationProgress>(
      "resource-acceleration-progress",
      setProgress
    );
  }, []);

  useEffect(() => {
    const startedAt = status.startedAt;
    if (!status.running || !startedAt) {
      setElapsed(0);
      return;
    }
    const update = () =>
      setElapsed(Math.max(0, Math.floor((Date.now() - startedAt) / 1000)));
    update();
    const timer = window.setInterval(update, 1000);
    return () => window.clearInterval(timer);
  }, [status.running, status.startedAt]);

  useEffect(() => {
    setLatencies([]);
  }, [status.running, status.startedAt]);

  const run = <T>(
    action: () => Promise<InvokeResponse<T>>,
    accept: (data: T) => void,
    latency = false
  ) =>
    runCommand(action, accept, {
      setBusy: latency ? setLatencyLoading : setLoading,
    });

  const toggle = () => {
    const running = status.running;
    return run(
      () =>
        running
          ? ResourceAccelerationService.stop()
          : ResourceAccelerationService.start(githubEnabled),
      (data) => {
        setStatus(data);
        setLatencies([]);
        setProgress(emptyProgress);
        toast({
          title: t(
            `ResourceAccelerationSettingsPage.toast.${running ? "stopped" : "started"}`
          ),
          status: "success",
        });
      }
    );
  };
  const testLatency = () =>
    run(
      () =>
        ResourceAccelerationService.testLatency(
          status.running ? status.githubEnabled : githubEnabled
        ),
      setLatencies,
      true
    );

  return {
    githubEnabled,
    setGithubEnabled,
    status,
    loading,
    progress,
    elapsed,
    latencyLoading,
    latencies,
    toggle,
    testLatency,
  };
}
