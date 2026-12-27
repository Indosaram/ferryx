import { AlertTriangle, CloudOff, KeyRound, LogIn } from "lucide-react";
import { useEffect, useState } from "react";

import { openSettingsSection } from "../../../lib/browserExtensions";
import {
  deriveSidebarSyncAttention,
  getBrowserSyncStatus,
  onBrowserSyncChanged,
  type BrowserSyncStatus,
  type SidebarSyncAttentionKind,
} from "../../../lib/browserSync";

export type MahoSyncStatusBadgeProps = {
  /** Optional externally supplied status (for tests); omitted reads live daemon status in Tauri. */
  status?: BrowserSyncStatus | null;
  /** Optional click handler; defaults to opening Settings > Account or Browser. */
  onOpenSettings?: (section: "account" | "browser") => void;
};

function SyncAttentionIcon({ kind }: { kind: SidebarSyncAttentionKind }) {
  switch (kind) {
    case "offline":
      return <CloudOff aria-hidden="true" />;
    case "needsKey":
      return <KeyRound aria-hidden="true" />;
    case "signedOut":
      return <LogIn aria-hidden="true" />;
    case "accountMismatch":
    case "error":
    default:
      return <AlertTriangle aria-hidden="true" />;
  }
}

/**
 * Compact browser sidebar sync status pill. Renders ONLY when sync needs attention
 * (`signedOut`, `needsKey`, `offline`, `accountMismatch`, or error); renders nothing while
 * synced or disabled.
 */
export function MahoSyncStatusBadge({ status: statusProp, onOpenSettings }: MahoSyncStatusBadgeProps) {
  const [liveStatus, setLiveStatus] = useState<BrowserSyncStatus | null>(null);

  useEffect(() => {
    if (statusProp !== undefined) return;
    if (typeof window === "undefined" || !("__TAURI_INTERNALS__" in window)) return;
    let disposed = false;

    const refresh = () => {
      void getBrowserSyncStatus()
        .then((next) => {
          if (!disposed) setLiveStatus(next);
        })
        .catch(() => {
          if (!disposed) setLiveStatus(null);
        });
    };

    refresh();
    const unlistenPromise = Promise.resolve()
      .then(() => onBrowserSyncChanged(() => refresh()))
      .catch(() => null);

    return () => {
      disposed = true;
      void unlistenPromise.then((dispose) => dispose?.());
    };
  }, [statusProp]);

  const resolvedStatus = statusProp !== undefined ? statusProp : liveStatus;
  const attention = deriveSidebarSyncAttention(resolvedStatus);
  if (!attention) return null;

  return (
    <div className="maho-sidebar__sync-status">
      <button
        type="button"
        className="maho-sync-status"
        data-testid="maho-sync-status"
        data-sync-attention={attention.kind}
        title={attention.detail}
        aria-label={`${attention.label}: ${attention.detail}`}
        onClick={() => {
          if (onOpenSettings) onOpenSettings(attention.settingsSection);
          else openSettingsSection(attention.settingsSection);
        }}
      >
        <span className="maho-sync-status__icon">
          <SyncAttentionIcon kind={attention.kind} />
        </span>
        <span className="maho-sync-status__label">{attention.label}</span>
        <span className="maho-sync-status__action">{attention.actionLabel}</span>
      </button>
    </div>
  );
}
