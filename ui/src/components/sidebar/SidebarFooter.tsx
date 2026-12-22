import { Activity, CloudOff, Settings2 } from "lucide-react";

import { cn } from "../../lib/cn";
import { IconButton } from "../ui/IconButton";
import type { SidebarDensity } from "./SidebarWorktreeRow";
import { sidebarSyncText, type SidebarSyncStatus } from "./sidebarSyncStatus";

export type SidebarFooterProps = {
  readonly summary: string;
  /** Shown as one line above the summary only while the sidebar is not synced. */
  readonly syncStatus?: SidebarSyncStatus;
  readonly onOpenResources?: () => void;
  readonly onOpenSettings?: () => void;
  readonly settingsShortcut?: string;
  readonly density?: SidebarDensity;
};

/** Footer: the not-synced line when there is one, the running / needs-input summary, then the resource and settings buttons when offered. */
export function SidebarFooter({ summary, syncStatus, onOpenResources, onOpenSettings, settingsShortcut, density = "compact" }: SidebarFooterProps) {
  const textSize = density === "touch" ? "text-xs" : "text-[10px]";
  const row = (
    <div data-slot={syncStatus ? undefined : "sidebar-footer"} className={cn("flex shrink-0 items-center justify-end gap-1 px-2 py-1.5", !syncStatus && "border-t border-worktree-sidebar-border")}>
      <span data-testid="sidebar-status-footer" className={cn("mr-auto min-w-0 truncate pl-0.5 text-muted-foreground", textSize)}>
        {summary}
      </span>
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
  );
  if (!syncStatus) return row;
  const text = sidebarSyncText(syncStatus);
  return (
    <div data-slot="sidebar-footer" className="shrink-0 border-t border-worktree-sidebar-border">
      <p
        role="status"
        data-testid="sidebar-sync-status"
        data-reason={syncStatus.reason}
        title={text}
        className={cn("flex min-w-0 items-center gap-1 px-2.5 pt-1.5 text-muted-foreground", textSize)}
      >
        <CloudOff aria-hidden className="size-3 shrink-0 text-status-warning" />
        <span className="min-w-0 truncate">{text}</span>
      </p>
      {row}
    </div>
  );
}
