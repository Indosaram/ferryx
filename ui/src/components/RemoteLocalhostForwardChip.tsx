import { useState } from "react";
import { Cable, Square, X } from "lucide-react";

import type { RemoteLocalhostForwardInfo } from "../lib/tauri";

export interface RemoteLocalhostForwardChipProps {
  readonly forwards: readonly RemoteLocalhostForwardInfo[];
  readonly onOpenUrl?: (forward: RemoteLocalhostForwardInfo) => void;
  readonly onStop: (forward: RemoteLocalhostForwardInfo) => Promise<void> | void;
  readonly onDismiss: (forwardId: string) => void;
}

/**
 * Compact dismissible active-forward chips rendered in a remote terminal pane header.
 * Each chip displays `remote:<port> -> 127.0.0.1:<local_port>` with one-click stop
 * and dismiss controls, stopping pointer propagation so pane dragging is unaffected.
 */
export function RemoteLocalhostForwardChips({
  forwards,
  onOpenUrl,
  onStop,
  onDismiss,
}: RemoteLocalhostForwardChipProps) {
  const [stoppingIds, setStoppingIds] = useState<ReadonlySet<string>>(() => new Set());

  if (forwards.length === 0) return null;

  const handleStop = async (forward: RemoteLocalhostForwardInfo) => {
    if (stoppingIds.has(forward.forwardId)) return;
    setStoppingIds((prev) => {
      const next = new Set(prev);
      next.add(forward.forwardId);
      return next;
    });
    try {
      await onStop(forward);
    } finally {
      setStoppingIds((prev) => {
        const next = new Set(prev);
        next.delete(forward.forwardId);
        return next;
      });
    }
  };

  return (
    <div
      className="flex min-w-0 items-center gap-1 overflow-x-auto"
      data-testid="remote-localhost-forward-chips"
      onPointerDown={(event) => event.stopPropagation()}
    >
      {forwards.map((forward) => {
        const label = `remote:${forward.remotePort} -> 127.0.0.1:${forward.localPort}`;
        const busy = stoppingIds.has(forward.forwardId);
        return (
          <div
            key={forward.forwardId}
            data-testid="remote-localhost-forward-chip"
            data-forward-id={forward.forwardId}
            className="inline-flex h-4 max-w-[16rem] shrink-0 items-center gap-1 rounded border border-border/60 bg-accent/60 px-1.5 font-mono text-[10px] leading-none text-foreground"
          >
            <Cable className="size-2.5 shrink-0 text-primary" aria-hidden="true" />
            {onOpenUrl ? (
              <button
                type="button"
                className="truncate text-left hover:underline"
                title={`Open ${forward.localUrl} in Ferryx browser`}
                onPointerDown={(event) => event.stopPropagation()}
                onClick={(event) => {
                  event.stopPropagation();
                  onOpenUrl(forward);
                }}
              >
                {label}
              </button>
            ) : (
              <span className="truncate" title={label}>
                {label}
              </span>
            )}
            <button
              type="button"
              data-testid="remote-localhost-forward-stop"
              aria-label={`Stop port forward remote:${forward.remotePort}`}
              title="Stop port forward"
              disabled={busy}
              className="inline-flex size-3.5 shrink-0 items-center justify-center rounded hover:bg-destructive/20 hover:text-destructive disabled:opacity-40"
              onPointerDown={(event) => event.stopPropagation()}
              onClick={(event) => {
                event.stopPropagation();
                void handleStop(forward);
              }}
            >
              <Square className="size-2 fill-current" />
            </button>
            <button
              type="button"
              data-testid="remote-localhost-forward-dismiss"
              aria-label={`Dismiss chip for remote:${forward.remotePort}`}
              title="Dismiss chip (keeps forward running)"
              className="inline-flex size-3.5 shrink-0 items-center justify-center rounded text-muted-foreground hover:bg-accent hover:text-foreground"
              onPointerDown={(event) => event.stopPropagation()}
              onClick={(event) => {
                event.stopPropagation();
                onDismiss(forward.forwardId);
              }}
            >
              <X className="size-2.5" />
            </button>
          </div>
        );
      })}
    </div>
  );
}
