import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { ExternalLink, Square } from "lucide-react";
import { isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import { routeHttpLink } from "../../../lib/linkRouting";
import {
  listPairedForwards,
  PAIRED_FORWARDS_CHANGED_EVENT,
  stopPairedForward,
  type PairedForwardView,
} from "../../../lib/pairedForwards";
import { remoteHostStore, type RemoteHostStore } from "../../../state/remoteHostStore";
import { MicroButton } from "../primitives";

const PAIRED_HOST_INVENTORY_CHANGED_EVENT = "paired_host_inventory_changed";

export interface PairedForwardsPanelProps {
  store?: RemoteHostStore;
  enabled?: boolean;
}

export function PairedForwardsPanel({
  store = remoteHostStore,
  enabled = isTauri(),
}: PairedForwardsPanelProps) {
  const hostState = useSyncExternalStore(store.subscribe, store.getState);
  const [forwards, setForwards] = useState<PairedForwardView[]>([]);
  const [stoppingId, setStoppingId] = useState<string | null>(null);
  const mountedRef = useRef(true);
  const refreshSeqRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const refresh = useCallback(async () => {
    const seq = ++refreshSeqRef.current;
    if (!enabled) {
      if (mountedRef.current) setForwards([]);
      return;
    }
    try {
      const next = await listPairedForwards();
      if (mountedRef.current && refreshSeqRef.current === seq) {
        setForwards(next);
      }
    } catch {
      // Ignore transient unavailable errors when settings opens outside desktop runtime.
    }
  }, [enabled]);

  useEffect(() => {
    if (!enabled) return;
    void refresh();
    const onChanged = () => void refresh();
    window.addEventListener(PAIRED_FORWARDS_CHANGED_EVENT, onChanged);
    window.addEventListener("focus", onChanged);
    let disposed = false;
    let unlisten: (() => void) | null = null;
    if (isTauri()) {
      void listen(PAIRED_HOST_INVENTORY_CHANGED_EVENT, onChanged)
        .then((stop) => {
          if (disposed) stop();
          else unlisten = stop;
        })
        .catch(() => undefined);
    }
    return () => {
      disposed = true;
      unlisten?.();
      window.removeEventListener(PAIRED_FORWARDS_CHANGED_EVENT, onChanged);
      window.removeEventListener("focus", onChanged);
    };
  }, [enabled, refresh]);

  useEffect(() => {
    if (!enabled) return;
    void refresh();
  }, [enabled, hostState.hosts, refresh]);

  if (!enabled || forwards.length === 0) {
    return null;
  }

  const handleStop = async (forwardId: string) => {
    setStoppingId(forwardId);
    try {
      await stopPairedForward(forwardId);
      await refresh();
    } finally {
      setStoppingId(null);
    }
  };

  return (
    <section aria-label="Paired port forwards" data-testid="paired-forwards-panel" className="space-y-2">
      <div className="flex items-center justify-between px-1">
        <h2 className="text-[13px] font-semibold text-foreground">Paired port forwards</h2>
        <span className="text-[11px] text-muted-foreground">Auto-closes after 30 min idle</span>
      </div>
      <div className="divide-y divide-border rounded-[10px] border border-border bg-panel/60">
        {forwards.map((forward) => {
          const host = hostState.hosts[forward.hostId];
          const hostLabel = host?.displayName?.trim() || host?.name?.trim() || forward.hostId;
          const localUrl = `http://localhost:${forward.localPort}`;
          const targetHostDisplay = forward.remoteHost === "::1" ? "[::1]" : forward.remoteHost;
          return (
            <div
              key={forward.forwardId}
              data-testid={`paired-forward-row-${forward.forwardId}`}
              className="flex flex-wrap items-center justify-between gap-2 px-3.5 py-2.5 text-[12px]"
            >
              <div className="min-w-0 flex-1">
                <div className="flex items-center gap-2">
                  <span className="font-medium text-foreground">{hostLabel}</span>
                  <span className="font-mono text-[11px] text-muted-foreground">
                    {`localhost:${forward.localPort} → ${targetHostDisplay}:${forward.remotePort}`}
                  </span>
                </div>
              </div>
              <div className="flex items-center gap-1.5">
                <MicroButton
                  type="button"
                  variant="outline"
                  onClick={() => void routeHttpLink(localUrl, { source: "app" })}
                >
                  <ExternalLink className="mr-1 size-3" aria-hidden="true" />
                  Open
                </MicroButton>
                <MicroButton
                  type="button"
                  variant="outline"
                  disabled={stoppingId === forward.forwardId}
                  onClick={() => void handleStop(forward.forwardId)}
                >
                  <Square className="mr-1 size-3" aria-hidden="true" />
                  Stop
                </MicroButton>
              </div>
            </div>
          );
        })}
      </div>
    </section>
  );
}
