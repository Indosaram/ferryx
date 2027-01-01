import { AlertTriangle, Clock } from "lucide-react";
import { useEffect, useState } from "react";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import { isDesktopShell } from "../lib/clientRuntime";

const DEFERRED_UPDATE_CHANGED_EVENT = "daemon-deferred-update-changed";

/**
 * The crash supervisor's refusal, shown while it stands: the daemon died and was not restarted,
 * because supervision is off (no live keeper) or the restart budget is spent. When no crash
 * refusal is active, also surfaces a calm notice while a background update is deferred for busy
 * work (`HANDOVER_BUSY`).
 */
export type DaemonSupervisionBannerProps = {
  /** Re-queries `cmd_daemon_supervision_status` whenever daemon connection state changes. */
  refreshKey?: unknown;
};

export function DaemonSupervisionBanner({ refreshKey }: DaemonSupervisionBannerProps = {}) {
  const [banner, setBanner] = useState<string | null>(null);
  const [deferredUpdateBanner, setDeferredUpdateBanner] = useState<string | null>(null);
  useEffect(() => {
    if (!isDesktopShell(isTauri())) return;
    let cancelled = false;
    let latestRequest = 0;
    let unlisten: (() => void) | null = null;
    const normalize = (value: unknown): string | null =>
      typeof value === "string" && value.trim() !== "" ? value : null;
    const refresh = () => {
      const requestId = ++latestRequest;
      invoke<{ banner?: string | null; deferredUpdateBanner?: string | null } | undefined>(
        "cmd_daemon_supervision_status",
      )
        .then((status) => {
          if (cancelled || requestId !== latestRequest) return;
          setBanner(normalize(status?.banner));
          setDeferredUpdateBanner(normalize(status?.deferredUpdateBanner));
        })
        .catch(() => undefined);
    };
    window.addEventListener("focus", refresh);
    void listen<{ banner?: string | null }>(DEFERRED_UPDATE_CHANGED_EVENT, (event) => {
      if (cancelled) return;
      ++latestRequest;
      setDeferredUpdateBanner(normalize(event.payload?.banner));
    })
      .then((fn) => {
        if (cancelled) fn();
        else {
          unlisten = fn;
          refresh();
        }
      })
      .catch(() => {
        if (!cancelled) refresh();
      });
    return () => {
      cancelled = true;
      window.removeEventListener("focus", refresh);
      unlisten?.();
    };
  }, [refreshKey]);
  if (banner !== null) {
    // The line comes from the restart log, so one written by an earlier build can still name the
    // retired keeper. The log keeps the original; the UI does not repeat it.
    const detail = /keeper/i.test(banner) ? "Recorded by an earlier version of Ferryx." : banner;
    return (
      <div
        role="alert"
        data-testid="daemon-supervision-banner"
        style={{ paddingLeft: "calc(1rem + var(--workspace-traffic-light-clearance, 0px))" }}
        className="flex items-start gap-2 bg-destructive px-4 py-2 text-[12px] font-medium text-destructive-foreground"
      >
        <AlertTriangle aria-hidden="true" className="mt-0.5 size-3.5 shrink-0" />
        <div className="min-w-0 flex-1">
          <span>
            The background service stopped and didn't restart automatically. Quit and reopen Ferryx to start it again.
          </span>
          <details className="mt-1 text-[11px] font-normal text-destructive-foreground/80">
            <summary className="w-fit cursor-pointer select-none">
              Details
            </summary>
            <p data-testid="error-detail" className="mt-1 whitespace-pre-wrap break-all font-mono">
              {detail}
            </p>
          </details>
        </div>
      </div>
    );
  }
  if (deferredUpdateBanner !== null) {
    return (
      <div
        role="status"
        data-testid="daemon-deferred-update-banner"
        style={{ paddingLeft: "calc(1rem + var(--workspace-traffic-light-clearance, 0px))" }}
        className="flex items-center gap-2 border-b border-border bg-card px-4 py-2 text-[12px] font-medium text-foreground"
      >
        <Clock aria-hidden="true" className="size-3.5 shrink-0 text-status-warning" />
        <span>
          An update is ready and will finish once your current work completes.
        </span>
      </div>
    );
  }
  return null;
}
