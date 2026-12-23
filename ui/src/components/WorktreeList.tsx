import { useSortable } from "@dnd-kit/sortable";
import { LockKeyhole, MoreHorizontal, Plus, Trash2 } from "lucide-react";
import { memo, useEffect, useMemo, useRef, useState, useSyncExternalStore, type ReactNode } from "react";
import { toast } from "sonner";

import type { ActivitySummary } from "../lib/activity";
import { copyTextToClipboard } from "../lib/clipboard";
import { openContextMenu, type NativeMenuEntry, type NativeMenuPoint } from "../lib/contextMenu";
import { getPairedHostPlatforms, resolvePairedHostPlatform, subscribePairedHostPlatforms } from "../lib/pairedHostPlatform";
import { getPairedHostReachability, subscribePairedHostReachability } from "../lib/pairedHostReachability";
import type { LaneLifecycleState } from "../lib/sidebarPersistence";
import type { LaneLifecycleAction } from "../state/workspaceStore";
import { getHostPlatform, type HostPlatform } from "../lib/platform";
import { resolveSshHostPlatform, useSshHosts } from "../lib/sshHosts";
import { useTailscaleTargetsByHost } from "../lib/tailscaleDiscovery";
import { revealPath } from "../lib/tauri";
import { sessionPreview, type SessionPreviewSource } from "../lib/sessionPreview";
import { useSupervisor } from "../lib/supervisor";
import { worktreeIdentity, type ActiveAgent, type DirtyState, type HostConnectivity, type Worktree } from "../lib/types";
import { remoteHostStore } from "../state/remoteHostStore";
import { SidebarDragRow } from "./sidebar-dnd/SidebarDragRow";
import { worktreeRowLive, type SidebarRowLive } from "./sidebar/sidebarModel";
import { SidebarEmptyStatus, SidebarWorktreeRow } from "./sidebar/SidebarWorktreeRow";
import { SidebarHoverCardProvider } from "./sidebar/SidebarHoverCard";
import { worktreeLabel, worktreeRowHost } from "./sidebar/sidebarLabels";
import { worktreeSortableId } from "./sidebar/sidebarRows";
import { isSameWorktreePath, normalizeWorktreePath, supervisorTypingIn } from "./sidebar/sidebarSupervisor";
import { IconButton } from "./ui/IconButton";
import { SessionPreviewLine } from "./SessionPreviewLine";

export { isSameWorktreePath, normalizeWorktreePath, supervisorTypingIn, worktreeSortableId };

/** Hooks a row into sidebar scrub selection (`lib/sidebarScrub.ts`); the caller owns the controller. */
export type WorktreeRowScrubProps = {
  /** The id the scrub controller's `getRowIdAtPoint` resolves from `data-sidebar-scrub-row`. */
  readonly rowId: string;
  /** Renders a `data-sidebar-scrub-rail` strip: a press there starts scrubbing at once. */
  readonly rail?: boolean;
  /** Marks the row `data-dnd-handle`, so a press on it never starts a sweep. */
  readonly dndHandle?: boolean;
};

/** Pointer/focus hover hooks a caller uses to preload a row's workspace before it is opened. */
export type WorktreeRowHoverPreloadProps = {
  readonly onHoverStart?: (worktree: Worktree) => void;
  readonly onHoverEnd?: (worktree: Worktree) => void;
};

type WorktreeListProps = {
  readonly worktrees: readonly Worktree[];
  readonly repoRoot?: string | null;
  readonly activePath: string;
  readonly activeWorkspaceId?: string;
  readonly agents: readonly ActiveAgent[];
  readonly statuses: Record<string, DirtyState | undefined>;
  readonly unreadWorktreePaths?: Record<string, boolean>;
  readonly activityByWorktreePath?: Record<string, ActivitySummary | undefined>;
  /** Per-path preview inputs (daemon `lastAction`, opted-in summary); free with the hub stopped. */
  readonly previewByWorktreePath?: Record<string, SessionPreviewSource | undefined>;
  /** Lets a row fall back to the hub summary when it has no `lastAction`. */
  readonly summariesEnabled?: boolean;
  readonly scrubProps?: (worktree: Worktree) => WorktreeRowScrubProps | undefined;
  readonly hoverPreloadProps?: WorktreeRowHoverPreloadProps;
  readonly onSelect: (worktree: Worktree) => void;
  readonly onCreateWorktree?: (worktree: Worktree) => void;
  readonly onDelete: (worktree: Worktree) => void;
  readonly onResetAgentState?: (worktree: Worktree) => void;
  readonly sortableWorkspaceId?: string;
  readonly label?: string;
  /** Rendered when the list is empty. The sidebar passes a hint; other callers keep an empty list silent. */
  readonly emptyState?: ReactNode;
};

export type WorktreeRowProps = {
  readonly hoverCardDisabled?: boolean;
  readonly rowHostPlatform?: HostPlatform | null;
  readonly rowHostConnectivity?: HostConnectivity | null;
  readonly worktree: Worktree;
  readonly repoRoot?: string | null;
  readonly active: boolean;
  readonly agent: ActiveAgent | undefined;
  readonly status: DirtyState | undefined;
  /** The raw unread mark; worktreeRowLive decides whether the row shows it. */
  readonly unread: boolean;
  readonly activitySummary: ActivitySummary | undefined;
  /** The row's preview inputs; the line is hidden when it would repeat the row label. */
  readonly preview?: SessionPreviewSource;
  readonly summariesEnabled?: boolean;
  readonly scrubProps?: WorktreeRowScrubProps;
  readonly hoverPreloadProps?: WorktreeRowHoverPreloadProps;
  readonly onSelect: (worktree: Worktree) => void;
  readonly onCreateWorktree?: (worktree: Worktree) => void;
  readonly onDelete: (worktree: Worktree) => void;
  readonly onResetAgentState?: (worktree: Worktree) => void;
  /** The server-reported lifecycle state of this row, when one was read. */
  readonly laneState?: LaneLifecycleState | null;
  /**
   * Pin / settle / snooze / archive this row. The 5 s undo window lives in the store, so the row
   * only names the action; it never writes the server itself.
   */
  readonly onLaneAction?: (worktree: Worktree, action: LaneLifecycleAction) => void;
  /** Precomputed row state (sidebarLiveState); without it the row derives its own. */
  readonly live?: SidebarRowLive;
};

/** What one list row needs besides the worktree: the list's selection and live inputs. */
export type WorktreeListRowContext = Pick<
  WorktreeListProps,
  "repoRoot" | "activePath" | "activeWorkspaceId" | "statuses" | "unreadWorktreePaths" | "activityByWorktreePath" |
  "previewByWorktreePath" | "summariesEnabled" |
  "onSelect" | "onCreateWorktree" | "onDelete" | "onResetAgentState" | "sortableWorkspaceId"
> & {
  readonly agentsByPath: ReadonlyMap<string, ActiveAgent>;
  readonly laneState?: LaneLifecycleState | null;
  readonly onLaneAction?: (worktree: Worktree, action: LaneLifecycleAction) => void;
};

/** Row props for one worktree of a list; the sidebar container and WorktreeList share it. */
export function worktreeListRowProps(worktree: Worktree, context: WorktreeListRowContext): WorktreeRowProps {
  const effectiveWorkspaceId = worktree.workspaceId ?? context.sortableWorkspaceId;
  const active =
    isSameWorktreePath(worktree.path, context.activePath) &&
    (!context.activeWorkspaceId || !effectiveWorkspaceId || effectiveWorkspaceId === context.activeWorkspaceId);
  // Paired terminal proxy is unavailable: path-only local terminal data
  // must never light up a machine row with the same absolute path.
  const paired = worktree.workspaceId?.startsWith("daemon:");
  const preview = paired ? undefined : context.previewByWorktreePath?.[worktree.path];
  return {
    worktree,
    repoRoot: context.repoRoot,
    active,
    agent: paired ? undefined : context.agentsByPath.get(worktree.path),
    status: paired ? undefined : context.statuses[worktree.path],
    unread: Boolean(context.unreadWorktreePaths?.[worktree.path]),
    activitySummary: context.activityByWorktreePath?.[worktree.path],
    ...(preview ? { preview } : {}),
    ...(context.summariesEnabled ? { summariesEnabled: true } : {}),
    onSelect: (row: Worktree) => context.onSelect(ownedWorktreeRow(row, effectiveWorkspaceId)),
    onCreateWorktree: context.onCreateWorktree,
    onDelete: context.onDelete,
    onResetAgentState: context.onResetAgentState,
    laneState: context.laneState ?? null,
    ...(context.onLaneAction ? { onLaneAction: (row: Worktree, action: LaneLifecycleAction) =>
      context.onLaneAction?.(ownedWorktreeRow(row, effectiveWorkspaceId), action) } : {}),
  };
}

/**
 * The row as its list owns it. A row with no workspace of its own belongs to the list's project;
 * stamping it keeps a local root that shares its path with a remote root from resolving, by path,
 * to the remote project when it is selected.
 */
export function ownedWorktreeRow(row: Worktree, workspaceId: string | undefined): Worktree {
  return row.workspaceId || !workspaceId ? row : { ...row, workspaceId };
}

export function agentsByWorktreePath(agents: readonly ActiveAgent[]): Map<string, ActiveAgent> {
  return new Map(agents.map((agent) => [agent.worktreePath, agent]));
}

/** Why a row cannot open right now (stale paired list, disabled row), or null when it can. */
export function worktreeUnavailableReason(worktree: Worktree): string | null {
  const isStale = Boolean(worktree.stale || worktree.freshness?.stale);
  if (!worktree.disabled && !isStale) return null;
  return isStale
    ? `${worktree.hostSummary ?? "Stale"}: this is the last list the machine sent. The row turns back on when the machine reconnects.`
    : "This worktree is unavailable right now.";
}

export function fileManagerActionLabel() {
  const platform = getHostPlatform();
  if (platform === "macos") return "Reveal in Finder";
  if (platform === "windows") return "Show in File Explorer";
  return "Open in File Manager";
}

/**
 * The repository root worktree is identified by comparing its path against the project repo root.
 * If no repo root is available, falls back to checking if the branch is not an `orca/<ws>/<slug>` worktree branch.
 */
export function isPrimaryWorktree(worktree: Worktree, repoRoot?: string | null): boolean {
  if (repoRoot && repoRoot.trim().length > 0) {
    return isSameWorktreePath(worktree.path, repoRoot);
  }
  return worktreeIdentity(worktree) === null;
}

export const WorktreeRow = memo(function WorktreeRow({
  worktree,
  repoRoot,
  active,
  agent,
  unread,
  activitySummary,
  preview,
  summariesEnabled,
  scrubProps,
  hoverPreloadProps,
  onSelect,
  onCreateWorktree,
  onDelete,
  onResetAgentState,
  laneState,
  onLaneAction,
  live,
  hoverCardDisabled,
  rowHostPlatform,
  rowHostConnectivity,
}: WorktreeRowProps) {
  const menuUnlistenRef = useRef<(() => void) | null>(null);

  useEffect(() => {
    return () => {
      menuUnlistenRef.current?.();
      menuUnlistenRef.current = null;
    };
  }, []);

  const isPaired = Boolean(worktree.workspaceId?.startsWith("daemon:"));
  const isRemote = Boolean(worktree.workspaceId?.startsWith("ssh:")) || isPaired;
  const isPrimary = isPrimaryWorktree(worktree, repoRoot);
  const primary = !isRemote && isPrimary;
  const isRemotePrimary = isRemote && isPrimary;
  const canDelete = !primary && !isPaired;
  const deleteActionLabel = isRemotePrimary ? "Remove Project" : "Delete Worktree";
  const deleteButtonLabel = isRemotePrimary ? "Remove project" : "Delete worktree";
  const displayName = worktreeLabel(worktree);
  const { snapshot: supervisor, now: supervisorNow } = useSupervisor();
  const hostName = worktreeRowHost(worktree);
  const rowLive: SidebarRowLive = live ?? worktreeRowLive(worktree, active, {
    activityByWorktreePath: { [worktree.path]: activitySummary },
    unreadWorktreePaths: { [worktree.path]: unread },
    agentStateByPath: { [worktree.path]: agent?.state },
    isSupervisorTyping: (path) => supervisorTypingIn(supervisor, supervisorNow, path),
  });

  const revealLabel = isPaired
    ? "Local reveal unavailable on paired machine"
    : isRemote
      ? "Local reveal unavailable over SSH"
      : fileManagerActionLabel();
  const openWorktreeMenu = (position: NativeMenuPoint) => {
    const items: NativeMenuEntry[] = [
      { kind: "item", id: "reveal", label: revealLabel, enabled: !isRemote && !isDisabled, icon: "reveal" },
      { kind: "item", id: "copy-path", label: isRemote ? "Copy Remote Path" : "Copy Worktree Path" },
    ];
    if (worktree.branch) {
      items.push({ kind: "item", id: "copy-branch", label: "Copy Branch Name" });
    }
    if (onResetAgentState) {
      items.push({ kind: "item", id: "reset-agent-state", label: "Reset Agent State", enabled: !isDisabled, icon: "refresh" });
    }
    // The server-owned lifecycle. Offered on every row the server can key (all of them: a row's
    // worktree identity is its key), so a snoozed or settled row is reachable from the row itself.
    if (onLaneAction) {
      items.push({ kind: "separator" });
      items.push({
        kind: "item",
        id: "lane-pin-toggle",
        label: laneState === "pinned" ? "Unpin Row" : "Pin Row",
        enabled: !isDisabled,
      });
      if (laneState === "settled" || laneState === "snoozed" || laneState === "archived") {
        items.push({
          kind: "item",
          id: "lane-activate",
          label: laneState === "settled" ? "Unsettle Row" : laneState === "snoozed" ? "Wake Row" : "Unarchive Row",
          enabled: !isDisabled,
        });
      }
      items.push({ kind: "item", id: "lane-settle", label: "Settle Row", enabled: !isDisabled && laneState !== "settled" });
      items.push({ kind: "item", id: "lane-snooze", label: "Snooze Row for 24h", enabled: !isDisabled && laneState !== "snoozed" });
      items.push({ kind: "item", id: "lane-archive", label: "Archive Row", enabled: !isDisabled && laneState !== "archived" });
    }
    if (!isPaired) {
      items.push({ kind: "separator" });
      items.push({ kind: "item", id: "delete", label: deleteActionLabel, enabled: canDelete && !isDisabled, icon: "trash", destructive: true });
    }
    menuUnlistenRef.current?.();
    const controller = new AbortController();
    menuUnlistenRef.current = () => controller.abort();
    void openContextMenu(
      "cmd_native_sidebar_context_menu",
      items,
      position,
      (id) => {
        menuUnlistenRef.current?.();
        menuUnlistenRef.current = null;
        if (id === "reveal") handleReveal();
        else if (id === "copy-path") copyPath();
        else if (id === "copy-branch") {
          const branchName = (worktree.branch ?? "").replace(/^refs\/heads\//, "");
          if (branchName) {
            void copyTextToClipboard(branchName).then((ok) => {
              if (ok) toast.success("Branch name copied to clipboard");
              else toast.error("Failed to copy to clipboard");
            });
          }
        } else if (id === "reset-agent-state") {
          onResetAgentState?.(worktree);
        } else if (id === "lane-pin-toggle") {
          onLaneAction?.(worktree, laneState === "pinned" ? "activate" : "pin");
        } else if (id === "lane-activate") {
          onLaneAction?.(worktree, "activate");
        } else if (id === "lane-settle") {
          onLaneAction?.(worktree, "settle");
        } else if (id === "lane-snooze") {
          onLaneAction?.(worktree, "snooze");
        } else if (id === "lane-archive") {
          onLaneAction?.(worktree, "archive");
        } else if (id === "delete") onDelete(worktree);
      },
      { signal: controller.signal, ariaLabel: `Worktree actions for ${displayName}` },
    ).catch((error: unknown) => console.warn("Could not open native worktree menu", error));
  };

  const handleContextMenu = (event: React.MouseEvent) => {
    event.preventDefault();
    event.stopPropagation();
    openWorktreeMenu({ x: event.clientX, y: event.clientY });
  };

  const copyPath = () => {
    void copyTextToClipboard(worktree.path).then((ok) => {
      if (ok) toast.success("Path copied to clipboard");
      else toast.error("Failed to copy to clipboard");
    });
  };

  const handleReveal = () => {
    revealPath(worktree.path).catch((err: unknown) => {
      toast.error(`Failed to reveal path: ${err instanceof Error ? err.message : String(err)}`);
    });
  };

  const isStale = Boolean(worktree.stale || worktree.freshness?.stale);
  const isDisabled = Boolean(worktree.disabled || isStale);
  // A stale row shows the last list a paired machine sent before it dropped off. It must not open
  // (that machine cannot serve it now), but it must say why instead of swallowing the click.
  const unavailableReason = worktreeUnavailableReason(worktree);
  const hasPreview = sessionPreview({ title: displayName, activity: preview, summariesEnabled }) !== null;

  const row = (
    <SidebarWorktreeRow
      node={{
        ...worktree,
        hostPlatform: worktree.hostPlatform ?? rowHostPlatform ?? null,
        hostConnectivity: worktree.hostConnectivity ?? rowHostConnectivity ?? null,
        label: displayName,
        hostLabel: hostName ?? null,
        stale: isStale,
        lifecycle: laneState ?? null,
      }}
      live={rowLive}
      disabled={isDisabled}
      hoverCardDisabled={hoverCardDisabled}
      onContextMenu={handleContextMenu}
      onSelect={() => {
        if (unavailableReason) {
          toast.info(unavailableReason);
          return;
        }
        onSelect(worktree);
      }}
      shortcutWorkspaceId={worktree.workspaceId ?? ""}
      hoverDetail={unavailableReason ?? worktree.path}
      trailing={
        <>
          {worktree.locked ? <LockKeyhole className="mr-0.5 size-3 text-status-warning" /> : null}
          {onCreateWorktree ? (
            <IconButton
              label="Add worktree"
              size="sm"
              disabled={isDisabled}
              className="size-5"
              onClick={isDisabled ? undefined : () => onCreateWorktree(worktree)}
              onPointerDown={(event) => event.stopPropagation()}
            >
              <Plus className="size-3" />
            </IconButton>
          ) : null}
          {canDelete ? (
            <IconButton
              label={deleteButtonLabel}
              size="sm"
              disabled={isDisabled}
              className="size-5 hover:text-destructive"
              onClick={isDisabled ? undefined : () => onDelete(worktree)}
              onPointerDown={(event) => event.stopPropagation()}
            >
              <Trash2 className="size-3" />
            </IconButton>
          ) : null}
          <IconButton
            label="Worktree actions"
            size="sm"
            className="size-5"
            onClick={(event) => {
              event.stopPropagation();
              const rect = event.currentTarget.getBoundingClientRect();
              openWorktreeMenu({ x: rect.left, y: rect.bottom + 4 });
            }}
            onPointerDown={(event) => event.stopPropagation()}
          >
            <MoreHorizontal className="size-3" />
          </IconButton>
        </>
      }
    />
  );
  if (!hasPreview && !scrubProps && !hoverPreloadProps) return row;
  const hoverStart = hoverPreloadProps?.onHoverStart;
  const hoverEnd = hoverPreloadProps?.onHoverEnd;
  return (
    <div
      className="relative"
      data-sidebar-scrub-row={scrubProps?.rowId}
      data-dnd-handle={scrubProps?.dndHandle ? "" : undefined}
      onPointerEnter={hoverStart ? (event) => { if (event.pointerType !== "touch") hoverStart(worktree); } : undefined}
      onPointerLeave={hoverEnd ? () => hoverEnd(worktree) : undefined}
      onFocus={hoverStart ? () => hoverStart(worktree) : undefined}
      onBlur={hoverEnd ? () => hoverEnd(worktree) : undefined}
    >
      {scrubProps?.rail ? (
        <span data-sidebar-scrub-rail="" aria-hidden="true" className="absolute inset-y-0 left-0 z-10 w-1.5 cursor-ns-resize" />
      ) : null}
      {row}
      {hasPreview ? (
        <SessionPreviewLine title={displayName} activity={preview} summariesEnabled={summariesEnabled} className="pb-0.5 pl-7 pr-2" />
      ) : null}
    </div>
  );
});

type SortableWorktreeRowProps = WorktreeRowProps & {
  readonly workspaceId: string;
};

export const SortableWorktreeRow = memo(function SortableWorktreeRow({
  workspaceId,
  ...rowProps
}: SortableWorktreeRowProps) {
  const worktreePath = rowProps.worktree.path;
  const rowWorkspaceId = rowProps.worktree.workspaceId;
  const sortable = useSortable({
    id: worktreeSortableId(workspaceId, worktreePath, rowWorkspaceId),
    data: { type: "sidebar-worktree", workspaceId, worktreePath, rowWorkspaceId },
  });

  return (
    <SidebarDragRow
      kind="worktree"
      setNodeRef={sortable.setNodeRef}
      setActivatorNodeRef={sortable.setActivatorNodeRef}
      attributes={sortable.attributes}
      listeners={sortable.listeners}
      transform={sortable.transform}
      transition={sortable.transition}
      dragging={sortable.isDragging}
    >
      <WorktreeRow {...rowProps} />
    </SidebarDragRow>
  );
});

export function WorktreeList({
  worktrees,
  repoRoot,
  activePath,
  activeWorkspaceId,
  agents,
  statuses,
  unreadWorktreePaths,
  activityByWorktreePath,
  previewByWorktreePath,
  summariesEnabled,
  scrubProps,
  hoverPreloadProps,
  onSelect,
  onCreateWorktree,
  onDelete,
  onResetAgentState,
  sortableWorkspaceId,
  label = "Worktrees",
  emptyState,
}: WorktreeListProps) {
  const agentsByPath = useMemo(() => agentsByWorktreePath(agents), [agents]);
  const { hosts: sshHosts } = useSshHosts();
  const platforms = useSyncExternalStore(subscribePairedHostPlatforms, getPairedHostPlatforms, getPairedHostPlatforms);
  const remoteState = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState, remoteHostStore.getState);
  const tailscaleTargets = useTailscaleTargetsByHost();
  const [, setReachVersion] = useState(0);
  useEffect(() => subscribePairedHostReachability(() => setReachVersion((v) => v + 1)), []);

  const resolveRowMeta = (worktree: Worktree): { rowHostPlatform?: HostPlatform | null; rowHostConnectivity?: HostConnectivity | null } => {
    const needPlatform = worktree.hostPlatform === undefined;
    const needConnectivity = worktree.hostConnectivity === undefined;
    if (!needPlatform && !needConnectivity) return {};
    const wsId = worktree.workspaceId;
    if (!wsId) return {};
    const isStale = Boolean(worktree.stale || worktree.freshness?.stale);
    if (wsId.startsWith("ssh:")) {
      const hostId = sshHosts.find((h) => wsId === `ssh:${h.id}` || wsId.startsWith(`ssh:${h.id}:`))?.id ?? wsId.slice(4).split(":")[0];
      return {
        ...(needPlatform ? { rowHostPlatform: resolveSshHostPlatform(hostId, tailscaleTargets.get(hostId), sshHosts) } : {}),
        ...(needConnectivity ? { rowHostConnectivity: isStale || worktree.offline ? "offline" : "ssh" } : {}),
      };
    }
    if (wsId.startsWith("daemon:")) {
      const hostId = Object.keys(remoteState.hosts).find((id) => wsId === `daemon:${id}` || wsId.startsWith(`daemon:${id}:`))
        ?? Object.keys(platforms.entries).find((id) => wsId === `daemon:${id}` || wsId.startsWith(`daemon:${id}:`))
        ?? wsId.slice(7).split(":")[0];
      const host = remoteState.hosts[hostId];
      const state = getPairedHostReachability(hostId).entry?.state;
      return {
        ...(needPlatform ? { rowHostPlatform: resolvePairedHostPlatform(hostId, host?.generation, platforms) } : {}),
        ...(needConnectivity ? {
          rowHostConnectivity: isStale || worktree.offline || host?.online === false || state === "offline"
            ? "offline" : state === "checking" ? "checking" : state === "online" || host?.online === true ? "online" : "checking",
        } : {}),
      };
    }
    return {};
  };

  if (worktrees.length === 0) {
    return emptyState ? <SidebarEmptyStatus>{emptyState}</SidebarEmptyStatus> : null;
  }

  return (
    <SidebarHoverCardProvider>
    <div role="list" data-sidebar-boundary="true" aria-label={label} className="m-0 p-0">
      {worktrees.map((worktree) => {
        const rowProps = worktreeListRowProps(worktree, {
          repoRoot, activePath, activeWorkspaceId, statuses, unreadWorktreePaths, activityByWorktreePath,
          previewByWorktreePath, summariesEnabled,
          onSelect, onCreateWorktree, onDelete, onResetAgentState, sortableWorkspaceId, agentsByPath,
        });
        const rowMeta = resolveRowMeta(worktree);
        const rowScrub = scrubProps?.(worktree);
        const rowExtras = {
          ...(rowScrub ? { scrubProps: rowScrub } : {}),
          ...(hoverPreloadProps ? { hoverPreloadProps } : {}),
        };
        const rowKey = worktree.workspaceId ? `${worktree.workspaceId}:${worktree.path}` : worktree.path;

        return sortableWorkspaceId ? (
          <SortableWorktreeRow key={rowKey} workspaceId={sortableWorkspaceId} {...rowProps} {...rowMeta} {...rowExtras} />
        ) : (
          <div key={rowKey} role="listitem">
            <WorktreeRow {...rowProps} {...rowMeta} {...rowExtras} />
          </div>
        );
      })}
    </div>
    </SidebarHoverCardProvider>
  );
}
