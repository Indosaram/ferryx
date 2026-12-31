import { Activity, CloudOff, Loader2, Settings2 } from "lucide-react";

import { cn } from "../../lib/cn";
import { IconButton } from "../ui/IconButton";
import type { SidebarDensity } from "./SidebarWorktreeRow";
import { sidebarSyncText, type SidebarSyncStatus } from "./sidebarSyncStatus";

export type SidebarFooterProps = {
  /** Shown as the footer status line only while the sidebar is not synced. */
  readonly syncStatus?: SidebarSyncStatus;
  readonly onOpenResources?: () => void;
  readonly onOpenSettings?: () => void;
  readonly settingsShortcut?: string;
  readonly density?: SidebarDensity;
};

/** Footer: the not-synced line when there is one, and the resource/settings buttons when offered. Hidden when empty. */
export function SidebarFooter({ syncStatus, onOpenResources, onOpenSettings, settingsShortcut, density = "compact" }: SidebarFooterProps) {
  const hasActions = Boolean(onOpenResources || onOpenSettings);
  if (!syncStatus && !hasActions) return null;
  const textSize = density === "touch" ? "text-xs" : "text-[10px]";
  const text = syncStatus ? sidebarSyncText(syncStatus) : null;
  return (
    <div data-slot="sidebar-footer" className="shrink-0 border-t border-worktree-sidebar-border">
      {syncStatus && text ? (
        <p
          role="status"
          data-testid="sidebar-sync-status"
          data-reason={syncStatus.reason}
          title={text}
          className={cn(
            "flex min-w-0 items-center gap-1 px-2.5 text-muted-foreground",
            hasActions ? "pt-1.5" : "py-1.5",
            textSize,
          )}
        >
          {syncStatus.reason === "holderUnreachable" ? (
            <Loader2 aria-hidden className="size-3 shrink-0 animate-spin motion-reduce:animate-none" />
          ) : (
            <CloudOff aria-hidden className="size-3 shrink-0 text-status-warning" />
          )}
          <span className="min-w-0 truncate">{text}</span>
        </p>
      ) : null}
      {hasActions ? (
        <div className="flex shrink-0 items-center justify-end gap-1 px-2 py-1.5">
          {onOpenResources ? (
            <IconButton label="System resources" size="sm" onClick={onOpenResources}>
              <Activity className="size-3.5" />
            </IconButton>
          ) : null}
          {onOpenSettings ? (
            <IconButton data-shortcut={settingsShortcut} label="Settings" size="sm" onClick={onOpenSettings}>
              <Settings2 className="size-3.5" />
            </IconButton>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}
