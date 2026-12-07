import { useEffect, useRef, useState } from "react";
import { usePolledCommand } from "@/hooks/use-polled-command";
import { InvokeResponse } from "@/models/response";
import {
  Ipv6AccelerationService,
  Ipv6Node,
  Ipv6Status,
} from "@/services/ipv6-acceleration";

export function useIpv6Acceleration() {
  const [status, setStatus] = useState<Ipv6Status>();
  const [busy, setBusy] = useState(false);
  const [nodes, setNodes] = useState<Ipv6Node[]>([]);
  const [bypass, updateBypass] = useState("");
  const [error, setError] = useState("");
  const initialized = useRef(false);
  const bypassEdited = useRef(false);

  const {
    pending,
    revision,
    run: runCommand,
  } = usePolledCommand<Ipv6Status>({
    fetchStatus: Ipv6AccelerationService.status,
    onStatusSuccess: (data) => {
      setStatus(data);
      if (!initialized.current && !bypassEdited.current)
        updateBypass(data.settings.bypass.join("\n"));
      initialized.current = true;
      if (data.error) setError(data.error);
    },
    onStatusError: (response) => setError(response.details || response.message),
    onPollException: (err) => setError(String(err)),
  });

  useEffect(() => {
    if (!status?.running) {
      setNodes([]);
      return;
    }
    let disposed = false;
    const version = revision.current;
    void Ipv6AccelerationService.nodes().then((response) => {
      if (disposed || pending.current || version !== revision.current) return;
      if (response.status === "success") setNodes(response.data);
      else setError(response.details || response.message);
    });
    return () => {
      disposed = true;
    };
  }, [status?.running, pending, revision]);

  const run = <T>(
    action: () => Promise<InvokeResponse<T>>,
    accept: (data: T) => void
  ) =>
    runCommand(action, accept, {
      setBusy,
      onStart: () => setError(""),
      onError: (response) => setError(response.details || response.message),
    });
  const acceptStatus = (data: Ipv6Status) => {
    setStatus(data);
    setNodes([]);
    setError(data.error || "");
  };
  const setBypass = (value: string) => {
    bypassEdited.current = true;
    updateBypass(value);
  };
  const toggle = () =>
    run(
      () =>
        status?.running
          ? Ipv6AccelerationService.stop()
          : Ipv6AccelerationService.start({
              bypass: bypass.split(/\r?\n/).filter((line) => line.trim()),
            }),
      acceptStatus
    );
  const install = () => run(Ipv6AccelerationService.install, acceptStatus);
  const refreshNodes = (test = false) =>
    run(() => Ipv6AccelerationService.nodes(test), setNodes);
  const selectNode = (name: string) =>
    run(
      () => Ipv6AccelerationService.select(name),
      () =>
        setNodes((items) =>
          items.map((node) => ({ ...node, selected: node.name === name }))
        )
    );
  return {
    status,
    busy,
    nodes,
    bypass,
    setBypass,
    error,
    toggle,
    install,
    refreshNodes,
    selectNode,
  };
}
