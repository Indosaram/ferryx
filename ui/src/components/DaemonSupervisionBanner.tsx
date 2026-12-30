import { AlertTriangle, Clock } from "lucide-react";
import { useEffect, useState } from "react";
import { invoke, isTauri } from "@tauri-apps/api/core";

import { isDesktopShell } from "../lib/clientRuntime";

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
    const refresh = () => {
      const requestId = ++latestRequest;
      invoke<{ banner?: string | null; deferredUpdateBanner?: string | null } | undefined>(
        "cmd_daemon_supervision_status",
      )
        .then((status) => {
          if (cancelled || requestId !== latestRequest) return;
          setBanner(typeof status?.banner === "string" && status.banner.trim() !== "" ? status.banner : null);
          setDeferredUpdateBanner(
            typeof status?.deferredUpdateBanner === "string" && status.deferredUpdateBanner.trim() !== ""
              ? status.deferredUpdateBanner
              : null,
          );
        })
        .catch(() => undefined);
    };
    refresh();
    window.addEventListener("focus", refresh);
    return () => {
      cancelled = true;
      window.removeEventListener("focus", refresh);
    };
  }, [refreshKey]);
  if (banner !== null) {
    return (
      <div
        role="alert"
        data-testid="daemon-supervision-banner"
        className="flex items-center gap-2 bg-destructive px-4 py-2 text-[12px] font-medium text-destructive-foreground"
      >
        <AlertTriangle className="size-3.5 shrink-0" />
        <span>{banner}</span>
      </div>
    );
  }
  if (deferredUpdateBanner !== null) {
    return (
      <div
        role="status"
        data-testid="daemon-deferred-update-banner"
        className="flex items-center gap-2 border-b border-border bg-card px-4 py-2 text-[12px] font-medium text-foreground"
      >
        <Clock className="size-3.5 shrink-0 text-status-warning" />
        <span>{deferredUpdateBanner}</span>
      </div>
    );
  }
  return null;
}
