// The remote's sidebar: each machine's section drawn by the desktop's own SidebarView from the
// model that machine's desktop published. The remote adds only what the desktop cannot know:
// which groups this browser folded and which row is being attached right now.
import { isTauri } from "@tauri-apps/api/core";
import { ChevronDown, ChevronRight, Eye, GitBranch, LoaderCircle, SquarePen, Terminal } from "lucide-react";
import { useEffect, useId, useState, type ComponentProps, type ReactNode } from "react";
import { SidebarHoverCardProvider, sidebarActivityLabel, useSidebarHoverCardTrigger } from "../components/sidebar/SidebarHoverCard";

import { SIDEBAR_EMPTY_TEXT } from "../components/sidebar/sidebarLabels";
import { filterSidebarModel, sidebarLiveState } from "../components/sidebar/sidebarModel";
import type { SidebarModel, SidebarProjectNode, SidebarRowLive, SidebarWorktreeNode } from "../components/sidebar/sidebarModel";
import { SidebarFilter } from "../components/sidebar/SidebarFilter";
import { SidebarView } from "../components/sidebar/SidebarView";
import type { SidebarViewId } from "../components/sidebar/SidebarViewTabs";
import { SidebarWorktreeRow, type SidebarDensity } from "../components/sidebar/SidebarWorktreeRow";
import { MachinePlatformMark } from "../components/sidebar/MachinePlatformMark";
import { cn } from "../lib/cn";
import { openExternalUrl } from "../lib/browserTauri";
import { isMonochromeAgentLogo, resolveAgentLogo } from "../lib/agentIcon";
import { agentDisplayNameForType } from "../lib/agentTitle";
import { disambiguateTabTexts } from "../lib/tabTitle";
import { normalizeRemotePath, type RemoteSessionInventoryEntry } from "./remoteSessionInventory";
import { userFacingError } from "./userFacingError";
import { useBoundedRead } from "./useBoundedRead";
import type { RemoteSidebarSection } from "./useRemoteSidebarModel";

export const REMOTE_COLLAPSED_KEY_PREFIX = "ferryx.remote.sidebarCollapsed.";
export const NOT_SYNCED_CAPTION = "Not synced with desktop";

/**
 * The section does not show what the desktop shows right now: the model was rebuilt from the
 * inventory, or the desktop that published it is gone and the daemon dropped its live signals.
 * Either way rows and activity come from this machine's own session inventory.
 */
export function sidebarNotSynced(model: SidebarModel | null): boolean {
  return model !== null && (model.source === "inventory" || model.signals === undefined);
}

/** This browser's folded groups for one machine; never sent back to the desktop. */
function readCollapsed(machineId: string): string[] | null {
  let raw: string | null;
  try {
    raw = sessionStorage.getItem(REMOTE_COLLAPSED_KEY_PREFIX + machineId);
  } catch (err) {
    // Storage blocked by the browser (private mode): fall back to the desktop's set.
    if (err instanceof DOMException) return null;
    throw err;
  }
  if (raw === null) return null;
  try {
    const parsed: unknown = JSON.parse(raw);
    return Array.isArray(parsed) && parsed.every((id) => typeof id === "string") ? parsed : null;
  } catch (err) {
    if (err instanceof SyntaxError) return null;
    throw err;
  }
}

function writeCollapsed(machineId: string, ids: readonly string[]): void {
  try {
    sessionStorage.setItem(REMOTE_COLLAPSED_KEY_PREFIX + machineId, JSON.stringify(ids));
  } catch (err) {
    // A full or blocked store keeps the fold for this page view only.
    if (!(err instanceof DOMException)) throw err;
  }
}

export type RemoteSidebarTarget = {
  readonly machineId: string;
  readonly project: SidebarProjectNode;
  readonly node: SidebarWorktreeNode;
};

export type RemoteSidebarSessionTarget = RemoteSidebarTarget & {
  readonly session: RemoteSessionInventoryEntry;
};

/** The worktree being attached; `machineId` null matches the only machine of a direct link. */
export type RemoteSidebarPending = {
  readonly machineId?: string | null;
  readonly workspaceId: string;
  readonly worktreeSlug: string | null;
  readonly worktreePath?: string | null;
};

export type RemoteSidebarProps = {
  readonly sections: readonly RemoteSidebarSection[];
  readonly density: SidebarDensity;
  readonly groupedTouch?: boolean;
  readonly pending: RemoteSidebarPending | null;
  readonly onSelect: (target: RemoteSidebarTarget) => void;
  /** Phone home rows: opens a specific running session directly from a worktree. */
  readonly onSelectSession?: (target: RemoteSidebarSessionTarget) => void;
  /** Phone home rows: starts a new chat directly in a worktree. */
  readonly onNewChat?: (target: RemoteSidebarTarget) => void;
  /** Phone home rows: offers Delete on managed worktrees (never the main checkout); absent hides it. */
  readonly onDeleteWorktree?: (target: RemoteSidebarTarget) => void;
  readonly onRetrySection?: (machineId: string) => void;
  /** Opens the connection details for a machine whose read stalled. */
  readonly onViewConnectionDetails?: (machineId: string) => void;
  readonly onSelectedMachineChange?: (machineId: string | "all") => void;
  /** Phone home: search & machine filter owned by the top-right header popover. */
  readonly externalFilter?: {
    readonly query: string;
    readonly selectedMachineId: string | "all";
  };
  readonly view: SidebarViewId;
  readonly onViewChange?: (view: SidebarViewId) => void;
  readonly supervisor?: { readonly content: ReactNode };
  /** Account inventory loading/offline rows, shown above the tree. */
  readonly status?: ReactNode;
};

function isPendingRow(pending: RemoteSidebarPending | null, machineId: string, node: SidebarWorktreeNode): boolean {
  if (!pending) return false;
  if (pending.machineId !== undefined && pending.machineId !== null && pending.machineId !== machineId) return false;
  if (pending.workspaceId !== node.workspaceId || pending.worktreeSlug !== node.worktreeSlug) return false;
  if (node.worktreeSlug === null && pending.worktreePath) {
    return normalizeRemotePath(pending.worktreePath) === normalizeRemotePath(node.path);
  }
  return true;
}

/** `machineLabel` names the computer when nothing else on screen does (the grouped phone list
 * carries the machine only in its project headings, which a failed machine never draws). */
function SectionState({ section, sidebar, machineLabel }: {
  readonly section: RemoteSidebarSection;
  readonly sidebar: RemoteSidebarProps;
  readonly machineLabel?: string;
}) {
  const touch = sidebar.density === "touch";
  const classes = cn("px-3 py-2 text-muted-foreground", touch ? "text-sm" : "text-[11px]");
  const loading = section.state === "loading";
  const read = useBoundedRead(loading ? `sidebar.section:${section.machineId}` : null, !loading);
  const actionClasses = cn("rounded px-2 underline focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring", touch ? "min-h-11" : "min-h-6");
  if (read === "stalled") {
    return (
      <div data-testid="remote-sidebar-section-stalled" className={classes}>
        <p role="status">Loading worktrees is taking longer than expected.</p>
        {sidebar.onRetrySection ? (
          <button type="button" onClick={() => sidebar.onRetrySection?.(section.machineId)} className={actionClasses}>
            Retry
          </button>
        ) : null}
        {sidebar.onViewConnectionDetails ? (
          <button type="button" onClick={() => sidebar.onViewConnectionDetails?.(section.machineId)} className={actionClasses}>
            View connection details
          </button>
        ) : null}
      </div>
    );
  }
  if (loading) {
    return <p role="status" className={classes}>Loading worktrees…</p>;
  }
  if (!section.error && section.state !== "offline" && section.state !== "error") return null;
  /* An offline machine is a presence fact, not a failed request: the copy says it is unreachable
     instead of naming an action the user just watched fail. A real error is worded by its code. */
  const text = section.state === "offline"
    ? "Can't reach this computer right now."
    : userFacingError(section.error, { action: "load the worktrees" });
  if (touch) {
    return (
      <div className="mx-4 my-2 flex items-center justify-between gap-3 rounded-xl border border-chat-border/60 bg-chat-surface-raised px-3.5 py-2.5">
        <div className="min-w-0 flex-1">
          {machineLabel ? (
            <p data-testid="remote-sidebar-section-machine" className="truncate text-xs font-semibold text-chat-foreground">
              {machineLabel}
            </p>
          ) : null}
          <p role="status" className="text-xs leading-snug text-chat-foreground-secondary">
            {section.model ? `${text} Showing the last list.` : text}
          </p>
        </div>
        {sidebar.onRetrySection && (section.state === "error" || section.state === "offline") ? (
          <button
            type="button"
            onClick={() => sidebar.onRetrySection?.(section.machineId)}
            className="inline-flex min-h-9 shrink-0 items-center rounded-lg border border-chat-border bg-chat-screen px-3 text-xs font-medium text-chat-foreground transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            Retry
          </button>
        ) : null}
      </div>
    );
  }
  return (
    <div className={classes}>
      {machineLabel ? <p data-testid="remote-sidebar-section-machine" className="font-medium text-chat-foreground">{machineLabel}</p> : null}
      <p role="status">{section.model ? `${text} Showing the last list.` : text}</p>
      {sidebar.onRetrySection && (section.state === "error" || section.state === "offline") ? (
        <button type="button" onClick={() => sidebar.onRetrySection?.(section.machineId)} className={actionClasses}>
          Retry
        </button>
      ) : null}
    </div>
  );
}

/**
 * A reachable machine with a list takes the remaining height. An offline machine (even one still
 * showing its last list) or one with nothing to list yet sizes to its content, capped, so it never
 * squeezes the list the user can actually open.
 */
export function sectionFillsHeight(section: Pick<RemoteSidebarSection, "state" | "model">): boolean {
  switch (section.state) {
    case "offline":
    case "loading":
      return false;
    case "ok":
    case "disconnected":
    case "error":
      return section.model !== null;
    default: {
      const unreachable: never = section.state;
      return unreachable;
    }
  }
}

type SectionProps = {
  readonly section: RemoteSidebarSection;
  readonly sidebar: RemoteSidebarProps;
  readonly first: boolean;
  readonly heading: boolean;
  /** Touch: the page-wide filter the parent owns, so every machine shares one box. */
  readonly sharedQuery?: string;
};

const IDLE_TOUCH_ROW: SidebarRowLive = { active: false, slot: null, supervisorTyping: false };

const PROJECT_BADGE_TONES = [
  "bg-sky-500/15 text-sky-300 border-sky-400/20",
  "bg-emerald-500/15 text-emerald-300 border-emerald-400/20",
  "bg-violet-500/15 text-violet-300 border-violet-400/20",
  "bg-amber-500/15 text-amber-300 border-amber-400/20",
  "bg-rose-500/15 text-rose-300 border-rose-400/20",
  "bg-cyan-500/15 text-cyan-300 border-cyan-400/20",
] as const;

function projectBadgeTone(label: string): string {
  let hash = 0;
  for (let i = 0; i < label.length; i += 1) {
    hash = (hash * 31 + label.charCodeAt(i)) | 0;
  }
  return PROJECT_BADGE_TONES[Math.abs(hash) % PROJECT_BADGE_TONES.length]!;
}

function projectMonogram(label: string): string {
  const trimmed = label.trim();
  return trimmed ? trimmed[0]!.toUpperCase() : "P";
}

function worktreeSessionsForNode(
  sessions: readonly RemoteSessionInventoryEntry[] | undefined,
  node: SidebarWorktreeNode,
): RemoteSessionInventoryEntry[] {
  if (!sessions || sessions.length === 0) return [];
  const nodePath = normalizeRemotePath(node.path);
  const matched = sessions.filter((entry) => {
    if (!entry.running) return false;
    const entryPath = normalizeRemotePath(entry.cwd ?? null);
    if (nodePath && entryPath) {
      return entryPath === nodePath || entryPath.startsWith(`${nodePath}/`);
    }
    return entry.workspaceId === node.workspaceId && entry.worktreeSlug === node.worktreeSlug;
  });
  const rank = (entry: RemoteSessionInventoryEntry) => {
    if (entry.activityState === "waiting") return 0;
    if (entry.activityState === "working") return 1;
    if (entry.agentType && entry.agentType.trim()) return 2;
    return 3;
  };
  return matched.sort((a, b) => rank(a) - rank(b));
}

function worktreeSessionLabels(
  sessions: readonly RemoteSessionInventoryEntry[],
  worktreeLabel: string,
): string[] {
  return disambiguateTabTexts(
    sessions.map((entry) => {
      const raw = (entry.title ?? "").trim();
      const looksLikeOscPath = raw.includes("@") && raw.includes(":");
      const generic =
        !raw ||
        raw === "Terminal" ||
        raw === worktreeLabel ||
        raw === entry.worktreeLabel ||
        looksLikeOscPath;
      const agent = agentDisplayNameForType(entry.agentType ?? undefined);
      if (generic) return agent ?? (raw && !looksLikeOscPath ? raw : "Terminal");
      return raw;
    }),
  );
}

function touchSlotDotClass(slot: SidebarRowLive["slot"]): string | null {
  switch (slot) {
    case "working":
      return "bg-status-working animate-pulse motion-reduce:animate-none";
    case "waiting":
      return "bg-status-warning";
    case "done":
      return "bg-status-success";
    case "failed":
      return "bg-destructive";
    default:
      return null;
  }
}

function touchSlotLabel(slot: SidebarRowLive["slot"]): { text: string; tone: string } | null {
  switch (slot) {
    case "waiting":
      return { text: "Waiting", tone: "text-status-warning" };
    case "working":
      return { text: "Running", tone: "text-status-working" };
    case "done":
      return { text: "Done", tone: "text-status-success" };
    case "failed":
      return { text: "Failed", tone: "text-destructive" };
    default:
      return null;
  }
}

function GroupedTouchWorktreeButton({ node, live, unavailable, children, ...props }: ComponentProps<"button"> & {
  node: SidebarWorktreeNode;
  live: SidebarRowLive;
  unavailable: boolean;
}) {
  const id = useId();
  const hoverProps = useSidebarHoverCardTrigger({ id, payload: {
    title: node.label, hostLabel: node.hostLabel, hostPlatform: node.hostPlatform,
    hostConnectivity: node.hostConnectivity, stale: node.stale,
    activityLabel: sidebarActivityLabel(live),
    detail: node.stale ? "Out of date: this is the last list the machine sent. Reconnect to open this worktree." : unavailable ? "This worktree is unavailable right now." : node.path,
  } });
  return <button {...props} {...hoverProps}>{children}</button>;
}

function TouchWorktreeSection({
  section,
  sidebar,
  first,
  showMachineName,
  query,
}: {
  readonly section: RemoteSidebarSection;
  readonly sidebar: RemoteSidebarProps;
  readonly first: boolean;
  readonly showMachineName: boolean;
  readonly query: string;
}) {
  const model = section.model;
  const locked = sidebar.pending !== null;
  const [collapsed, setCollapsed] = useState<string[] | null>(() => readCollapsed(section.machineId));
  const [expandedSessions, setExpandedSessions] = useState<ReadonlySet<string>>(() => new Set());
  const toggleExpandedSessions = (nodeKey: string) => {
    setExpandedSessions((current) => {
      const next = new Set(current);
      if (!next.delete(nodeKey)) next.add(nodeKey);
      return next;
    });
  };
  const effectiveModel: SidebarModel | null = model
    ? { ...model, collapsedGroupIds: collapsed ?? model.collapsedGroupIds }
    : null;
  const collapsedSet = new Set(effectiveModel?.collapsedGroupIds ?? []);
  const toggleGroup = (groupId: string) => {
    const current = effectiveModel?.collapsedGroupIds ?? [];
    const next = current.includes(groupId) ? current.filter((id) => id !== groupId) : [...current, groupId];
    setCollapsed(next);
    writeCollapsed(section.machineId, next);
  };
  const live = effectiveModel && section.signals ? sidebarLiveState(effectiveModel, section.signals, query) : null;
  const entries = effectiveModel ? filterSidebarModel(effectiveModel, query) : [];

  const rowIdBase = useId();
  const select = (project: SidebarProjectNode, node: SidebarWorktreeNode) => {
    if (!locked) sidebar.onSelect({ machineId: section.machineId, project, node });
  };

  return (
    <section
      data-sidebar-boundary="true"
      data-testid="remote-sidebar-section"
      data-machine-id={section.machineId}
      aria-label={section.label}
      className="flex flex-none flex-col"
    >
      {first ? sidebar.status : null}
      <SectionState section={section} sidebar={sidebar} {...(showMachineName ? { machineLabel: section.label } : {})} />
      {model && live ? (
        model.emptyState === "noProjects" ? (
          <div className="px-4 py-2">
            <p className="rounded-xl bg-chat-surface-raised px-4 py-3 text-sm leading-relaxed text-chat-foreground-secondary">
              {SIDEBAR_EMPTY_TEXT.noProjects}
            </p>
          </div>
        ) : (
          <div className="flex flex-col pb-6 pt-1">
            {showMachineName ? (
              <div className="mb-1 flex items-center gap-1.5 px-4 pt-1 text-[11px] font-medium uppercase tracking-wider text-chat-foreground-tertiary">
                <MachinePlatformMark platform={section.platform} className="size-3 shrink-0" />
                <span className="truncate">{section.label}</span>
              </div>
            ) : null}
            {entries.map(({ group: project, rows }, groupIdx) => {
              const isCollapsed = query.trim().length === 0 && collapsedSet.has(project.groupId);
              return (
                <div key={project.groupId} className="flex flex-col">
                  <div className={cn("mb-0.5 flex items-center justify-between gap-2 px-3", groupIdx === 0 ? "mt-1" : "mt-4")}>
                    <button
                      type="button"
                      aria-expanded={!isCollapsed}
                      data-testid="remote-sidebar-group-toggle"
                      onClick={() => toggleGroup(project.groupId)}
                      className="flex min-h-9 min-w-0 flex-1 items-center gap-2 rounded-lg px-1.5 py-1 text-left transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                    >
                      {isCollapsed ? (
                        <ChevronRight aria-hidden="true" className="size-3.5 shrink-0 text-chat-foreground-tertiary" />
                      ) : (
                        <ChevronDown aria-hidden="true" className="size-3.5 shrink-0 text-chat-foreground-tertiary" />
                      )}
                      <span
                        aria-hidden="true"
                        className={cn(
                          "grid size-5 shrink-0 place-items-center rounded border text-[10px] font-semibold",
                          projectBadgeTone(project.label),
                        )}
                      >
                        {projectMonogram(project.label)}
                      </span>
                      <span className="truncate text-[13px] font-semibold tracking-[-0.01em] text-chat-foreground">
                        {project.label}
                      </span>
                      <span className="shrink-0 font-mono text-[11px] text-chat-foreground-tertiary">
                        {rows.length}
                      </span>
                    </button>
                  </div>
                  {isCollapsed ? null : (
                  <div
                    role="list"
                    aria-label={`${project.groupId} worktrees`}
                    className="ml-4 flex flex-col gap-0.5 border-l border-chat-border/40 pl-2 pr-2.5"
                  >
                    {rows.length === 0 ? (
                      <div role="status" className="px-3 py-2 text-sm text-chat-foreground-secondary">
                        {project.worktreesEmptyHint ?? SIDEBAR_EMPTY_TEXT.noWorktrees}
                      </div>
                    ) : (
                      rows.map((node, rowIdx) => {
                        const rowLive = live.rows[node.key] ?? IDLE_TOUCH_ROW;
                        const busy = isPendingRow(sidebar.pending, section.machineId, node);
                        const statusText = node.stale ? "Out of date" : undefined;
                        const disabled = locked || node.stale;
                        const slot = touchSlotLabel(rowLive.slot);
                        const slotDot = touchSlotDotClass(rowLive.slot);
                        const outcomeInSlot = rowLive.outcome !== undefined && (rowLive.slot === "done" || rowLive.slot === "failed");
                        const canDelete = Boolean(
                          sidebar.onDeleteWorktree &&
                          node.worktreeSlug &&
                          node.worktreeSlug !== "main" &&
                          !node.stale &&
                          !locked,
                        );
                        const childSessions = worktreeSessionsForNode(section.sessions, node);
                        const childLabels = worktreeSessionLabels(childSessions, node.label);

                        return (
                          <div
                            key={node.key}
                            role="listitem"
                            data-testid="remote-sidebar-row"
                            data-workspace-id={node.workspaceId}
                            data-worktree-slug={node.worktreeSlug ?? ""}
                            data-stale={node.stale ? "true" : undefined}
                            data-disabled={disabled ? "true" : undefined}
                            aria-busy={busy || undefined}
                            onContextMenu={
                              canDelete
                                ? (event) => {
                                    event.preventDefault();
                                    sidebar.onDeleteWorktree?.({ machineId: section.machineId, project, node });
                                  }
                                : undefined
                            }
                            className={cn(
                              "flex flex-col",
                              disabled && !(busy || statusText) && "opacity-60",
                            )}
                          >
                            <div
                              className={cn(
                                "relative flex items-center rounded-lg transition-colors",
                                rowLive.active && "bg-chat-surface-raised/90",
                              )}
                            >
                              <GroupedTouchWorktreeButton
                                node={node}
                                live={rowLive}
                                unavailable={disabled}
                                type="button"
                                onClick={() => { if (disabled) return; select(project, node); }}
                                data-shortcut-worktree-path={node.path}
                                aria-current={rowLive.active ? "true" : undefined}
                                aria-disabled={disabled ? "true" : undefined}
                                className="flex min-h-[44px] min-w-0 flex-1 items-center gap-2.5 rounded-lg px-2.5 py-2 text-left transition-colors hover:bg-chat-row-hover active:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring aria-disabled:cursor-not-allowed"
                              >
                                <span className="grid size-4 shrink-0 place-items-center">
                                  {slotDot ? (
                                    <span aria-hidden="true" className={cn("size-2 rounded-full", slotDot)} />
                                  ) : rowLive.active ? (
                                    <span aria-hidden="true" className="size-1.5 rounded-full bg-chat-foreground" />
                                  ) : (
                                    <GitBranch aria-hidden="true" className="size-3.5 text-chat-foreground-tertiary" />
                                  )}
                                </span>
                                <span className="min-w-0 flex-1">
                                  <span
                                    id={`${rowIdBase}-${groupIdx}-${rowIdx}`}
                                    className={cn(
                                      "block truncate text-[14.5px] leading-snug text-chat-foreground",
                                      rowLive.active ? "font-semibold" : "font-medium",
                                    )}
                                  >
                                    {node.label}
                                  </span>
                                  {node.hostLabel || (node.pullRequest && !node.pullRequest.url) ? (
                                    <span className="mt-0.5 flex min-w-0 items-center gap-1.5 truncate font-mono text-[11px] leading-tight text-chat-foreground-tertiary">
                                      {node.hostLabel ? (
                                        <>
                                          <MachinePlatformMark platform={node.hostPlatform ?? "unknown"} className="size-3 shrink-0" />
                                          <span className="truncate">{node.hostLabel}</span>
                                        </>
                                      ) : null}
                                      {node.pullRequest && !node.pullRequest.url ? (
                                        <>
                                          {node.hostLabel ? <span aria-hidden="true">·</span> : null}
                                          <span className="truncate">#{node.pullRequest.prNumber} {node.pullRequest.state}</span>
                                        </>
                                      ) : null}
                                    </span>
                                  ) : null}
                                </span>
                                {rowLive.outcome && !outcomeInSlot && !rowLive.supervisorTyping && !(busy || statusText) ? (
                                  <span
                                    data-testid="worktree-outcome-mark"
                                    data-outcome={rowLive.outcome}
                                    className={cn(
                                      "shrink-0 rounded-full bg-chat-surface-raised px-2 py-0.5 text-[11px] font-medium",
                                      rowLive.outcome === "error" ? "text-destructive" : "text-status-success",
                                    )}
                                  >
                                    {rowLive.outcome}
                                  </span>
                                ) : null}
                                {busy || statusText ? (
                                  <span
                                    data-testid="worktree-row-reason"
                                    className="inline-flex shrink-0 items-center gap-1 text-xs text-chat-foreground-secondary"
                                  >
                                    {busy ? <LoaderCircle aria-hidden="true" className="size-3.5 animate-spin motion-reduce:animate-none" /> : null}
                                    <span>{busy ? "Opening…" : statusText}</span>
                                  </span>
                                ) : rowLive.supervisorTyping ? (
                                  <span
                                    data-testid="worktree-supervisor-slot"
                                    className="inline-flex shrink-0 items-center gap-1 text-xs text-chat-foreground"
                                  >
                                    <Eye aria-hidden="true" className="size-3.5" />
                                    <span>Supervisor typing</span>
                                  </span>
                                ) : slot ? (
                                  <span
                                    data-testid="worktree-status-dot"
                                    data-slot-state={rowLive.slot ?? undefined}
                                    {...(outcomeInSlot ? { "data-outcome": rowLive.outcome } : {})}
                                    className={cn("shrink-0 rounded-full bg-chat-surface-raised px-2 py-0.5 text-[11px] font-medium", slot.tone)}
                                  >
                                    {slot.text}
                                  </span>
                                ) : null}
                              </GroupedTouchWorktreeButton>
                              {node.pullRequest?.url ? (
                                <a
                                  href={node.pullRequest.url}
                                  target="_blank"
                                  rel="noopener noreferrer"
                                  onClick={(event) => {
                                    event.stopPropagation();
                                    if (isTauri()) {
                                      event.preventDefault();
                                      void openExternalUrl(node.pullRequest!.url);
                                    }
                                  }}
                                  className="mr-1 inline-flex min-h-9 shrink-0 items-center rounded-md px-1.5 py-1 font-mono text-xs font-medium text-chat-link hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                                >
                                  #{node.pullRequest.prNumber}
                                </a>
                              ) : null}
                              {sidebar.onNewChat && !disabled ? (
                                <button
                                  type="button"
                                  data-testid="remote-sidebar-worktree-new-chat"
                                  aria-label={`New chat in ${node.label}`}
                                  title={`New chat in ${node.label}`}
                                  onClick={(event) => {
                                    event.stopPropagation();
                                    sidebar.onNewChat?.({ machineId: section.machineId, project, node });
                                  }}
                                  className="mr-1 flex size-9 shrink-0 items-center justify-center rounded-lg text-chat-foreground-tertiary transition-colors hover:bg-chat-row-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                                >
                                  <SquarePen aria-hidden="true" className="size-3.5" />
                                </button>
                              ) : null}
                            </div>

                            {childSessions.length > 0 && sidebar.onSelectSession ? (() => {
                              const isExpanded = expandedSessions.has(node.key);
                              const agentIndices: number[] = [];
                              const shellIndices: number[] = [];
                              childSessions.forEach((entry, idx) => {
                                if (entry.agentType && entry.agentType.trim()) agentIndices.push(idx);
                                else shellIndices.push(idx);
                              });
                              const visibleIndices = isExpanded
                                ? childSessions.map((_, idx) => idx)
                                : agentIndices.slice(0, 3);
                              const hiddenCount = childSessions.length - visibleIndices.length;
                              const hiddenOnlyShells = !isExpanded && agentIndices.length <= 3 && shellIndices.length > 0;
                              return (
                                <div className="ml-4 mt-0.5 mb-1 flex flex-col gap-0.5 border-l border-chat-border/40 pl-2">
                                  {visibleIndices.map((sIdx) => {
                                    const session = childSessions[sIdx]!;
                                    const logo = resolveAgentLogo(session.agentType);
                                    const monochrome = isMonochromeAgentLogo(session.agentType);
                                    const sessionStatus =
                                      session.activityState === "working"
                                        ? { text: "Working", tone: "text-status-working" }
                                        : session.activityState === "waiting"
                                          ? { text: "Waiting", tone: "text-status-warning" }
                                          : null;
                                    return (
                                      <button
                                        key={session.sessionId}
                                        type="button"
                                        data-testid="remote-sidebar-session-row"
                                        data-session-id={session.sessionId}
                                        disabled={disabled}
                                        onClick={() => {
                                          if (disabled) return;
                                          sidebar.onSelectSession?.({
                                            machineId: section.machineId,
                                            project,
                                            node,
                                            session,
                                          });
                                        }}
                                        className="flex min-h-9 w-full min-w-0 items-center gap-2 rounded-lg px-2 py-1.5 text-left text-[13px] text-chat-foreground-secondary transition-colors hover:bg-chat-row-hover hover:text-chat-foreground active:bg-chat-row-hover disabled:opacity-50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                                      >
                                        {logo ? (
                                          <img
                                            src={logo}
                                            alt=""
                                            data-agent-type={session.agentType ?? undefined}
                                            className={cn(
                                              "size-3.5 shrink-0",
                                              monochrome && "agent-tab-logo--monochrome opacity-80",
                                            )}
                                          />
                                        ) : (
                                          <Terminal aria-hidden="true" className="size-3.5 shrink-0 text-chat-foreground-tertiary" />
                                        )}
                                        <span className="min-w-0 flex-1 truncate">{childLabels[sIdx]}</span>
                                        {sessionStatus ? (
                                          <span className={cn("shrink-0 text-[11px] font-medium", sessionStatus.tone)}>
                                            {sessionStatus.text}
                                          </span>
                                        ) : null}
                                      </button>
                                    );
                                  })}
                                  {hiddenCount > 0 || (isExpanded && (agentIndices.length > 3 || shellIndices.length > 0)) ? (
                                    <button
                                      type="button"
                                      data-testid="remote-sidebar-sessions-expand"
                                      aria-expanded={isExpanded}
                                      onClick={() => toggleExpandedSessions(node.key)}
                                      className="flex min-h-8 w-full items-center gap-1.5 rounded-lg px-2 py-1 text-left text-xs text-chat-foreground-tertiary transition-colors hover:bg-chat-row-hover hover:text-chat-foreground-secondary focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                                    >
                                      {isExpanded ? (
                                        <>
                                          <ChevronDown aria-hidden="true" className="size-3 shrink-0" />
                                          <span>Show less</span>
                                        </>
                                      ) : (
                                        <>
                                          <ChevronRight aria-hidden="true" className="size-3 shrink-0" />
                                          <span>
                                            {hiddenOnlyShells
                                              ? `${hiddenCount} ${hiddenCount === 1 ? "terminal" : "terminals"}`
                                              : `Show ${hiddenCount} more ${hiddenCount === 1 ? "session" : "sessions"}`}
                                          </span>
                                        </>
                                      )}
                                    </button>
                                  ) : null}
                                </div>
                              );
                            })() : null}
                          </div>
                        );
                      })
                    )}
                  </div>
                  )}
                </div>
              );
            })}
          </div>
        )
      ) : null}
    </section>
  );
}

function MachineSection({ section, sidebar, first, heading, sharedQuery }: SectionProps) {
  const [collapsed, setCollapsed] = useState<string[] | null>(() => readCollapsed(section.machineId));
  const [ownQuery, setQuery] = useState("");
  const query = sharedQuery ?? ownQuery;
  const touch = sidebar.density === "touch";
  const model: SidebarModel | null = section.model
    ? { ...section.model, collapsedGroupIds: collapsed ?? section.model.collapsedGroupIds }
    : null;
  const toggleGroup = (groupId: string) => {
    const current = model?.collapsedGroupIds ?? [];
    const next = current.includes(groupId) ? current.filter((id) => id !== groupId) : [...current, groupId];
    setCollapsed(next);
    writeCollapsed(section.machineId, next);
  };
  const locked = sidebar.pending !== null;
  const select = (project: SidebarProjectNode, node: SidebarWorktreeNode) => {
    if (!locked) sidebar.onSelect({ machineId: section.machineId, project, node });
  };
  const notSynced = sidebarNotSynced(section.model);
  // The same derivation and filter the desktop Sidebar applies.
  const live = model && section.signals ? sidebarLiveState(model, section.signals, query) : null;
  // The project whose row the live state marks active is the active project, as on the desktop.
  const activeWorkspaceId = model?.projects
    .flatMap((project) => project.worktrees)
    .find((node) => live?.rows[node.key]?.active)?.workspaceId;
  return (
    <section
      data-sidebar-boundary="true"
      data-testid="remote-sidebar-section"
      data-machine-id={section.machineId}
      aria-label={section.label}
      className={cn(
        "flex flex-col",
        touch ? "flex-none" : cn("min-h-0", sectionFillsHeight(section) ? "flex-1" : "max-h-[40%] flex-none"),
      )}
    >
      {heading || notSynced ? (
        <div
          className={cn(
            "flex shrink-0 items-center gap-2 px-3",
            touch ? "sticky top-0 z-10 min-h-11 bg-chat-screen text-sm" : "min-h-6 pt-1.5 text-[11px]",
          )}
        >
          {heading ? (
            <h2 className={cn("min-w-0 flex-1 truncate", touch ? "font-semibold text-chat-foreground" : "font-medium text-worktree-sidebar-foreground/80")}>
              {section.label}
            </h2>
          ) : <span className="flex-1" />}
          {notSynced ? (
            <span data-testid="remote-sidebar-not-synced" className={cn("shrink-0 text-muted-foreground", touch && "text-xs")}>{NOT_SYNCED_CAPTION}</span>
          ) : null}
        </div>
      ) : null}
      {first ? sidebar.status : null}
      <SectionState section={section} sidebar={sidebar} />
      {model && live ? (
        <div className={cn(touch && "mx-3 mb-2 overflow-hidden rounded-xl bg-chat-surface-raised py-1")}>
        <SidebarView
          model={model}
          live={live}
          {...(activeWorkspaceId === undefined ? {} : { activeWorkspaceId })}
          density={sidebar.density}
          actions={{
            selectWorktree: select,
            toggleGroup,
            ...(first && sidebar.onViewChange ? { onViewChange: sidebar.onViewChange } : {}),
          }}
          filter={{ query, onChange: setQuery }}
          view={first ? sidebar.view : "worktrees"}
          {...(first && sidebar.supervisor ? { supervisor: sidebar.supervisor } : {})}
          renderRow={(project, node, live) => (
            <div
              role="listitem"
              data-testid="remote-sidebar-row"
              data-workspace-id={node.workspaceId}
              data-worktree-slug={node.worktreeSlug ?? ""}
              aria-busy={isPendingRow(sidebar.pending, section.machineId, node) || undefined}
            >
              <SidebarWorktreeRow
                node={node}
                live={live}
                density={sidebar.density}
                disabled={locked || node.stale}
                {...(touch
                  ? {
                      busy: isPendingRow(sidebar.pending, section.machineId, node),
                      ...(node.stale ? { statusText: "Out of date" } : {}),
                    }
                  : {})}
                hoverDetail={node.stale ? "Out of date: reconnect to open this worktree." : node.path}
                onSelect={() => { if (locked || node.stale) return; select(project, node); }}
              />
            </div>
          )}
        />
        </div>
      ) : null}
    </section>
  );
}

/**
 * One SidebarView per machine; the view tabs and the Supervisor panel ride on the first section.
 * Touch (the phone): one filter for the page and one scroller with sticky machine headings,
 * instead of a filter and a scroller per machine.
 */
export function RemoteSidebar(sidebar: RemoteSidebarProps) {
  const [ownQuery, setQuery] = useState("");
  const [ownSelectedMachineId, setSelectedMachineId] = useState<string>("all");
  const hasExternalFilter = sidebar.externalFilter !== undefined;
  const query = sidebar.externalFilter ? sidebar.externalFilter.query : ownQuery;
  const selectedMachineId = sidebar.externalFilter ? sidebar.externalFilter.selectedMachineId : ownSelectedMachineId;
  const allSections = sidebar.view === "worktrees" ? sidebar.sections : sidebar.sections.slice(0, 1);
  const touch = sidebar.density === "touch";
  const groupedTouch = touch && sidebar.groupedTouch === true;
  const onlineSectionCount = allSections.filter((section) => section.state !== "offline").length;
  const showInlineFilterControls = !groupedTouch && !hasExternalFilter;
  const showHostChips = showInlineFilterControls && touch && sidebar.view === "worktrees" && onlineSectionCount > 1;
  const showTouchSearch = showInlineFilterControls && sidebar.view === "worktrees";
  const activeMachineFilter =
    selectedMachineId !== "all" && allSections.some((s) => s.machineId === selectedMachineId)
      ? selectedMachineId
      : "all";
  useEffect(() => {
    sidebar.onSelectedMachineChange?.(activeMachineFilter);
  }, [activeMachineFilter, sidebar.onSelectedMachineChange]);
  if (allSections.length === 0) return <>{sidebar.status}</>;
  const visibleSections =
    activeMachineFilter === "all"
      ? allSections
      : allSections.filter((s) => s.machineId === activeMachineFilter);
  const heading = visibleSections.length > 1 || (showHostChips && activeMachineFilter !== "all");
  const list = visibleSections.map((section, index) =>
    groupedTouch ? (
      <TouchWorktreeSection
        key={section.machineId}
        section={section}
        sidebar={sidebar}
        first={index === 0}
        showMachineName={heading}
        query={query}
      />
    ) : (
      <MachineSection
        key={section.machineId}
        section={section}
        sidebar={sidebar}
        first={index === 0}
        heading={heading}
        {...(touch ? { sharedQuery: query } : {})}
      />
    ),
  );
  if (!touch) return <SidebarHoverCardProvider>{list}</SidebarHoverCardProvider>;
  return (
    <SidebarHoverCardProvider>
      {showTouchSearch ? <SidebarFilter value={query} onChange={setQuery} density="touch" /> : null}
      {showHostChips ? (
        <div
          data-testid="remote-worktrees-host-filter"
          role="tablist"
          aria-label="Filter computers"
          className="flex shrink-0 gap-1.5 overflow-x-auto px-4 pb-2.5 pt-0.5 scrollbar-sleek"
        >
          <button
            type="button"
            role="tab"
            aria-selected={activeMachineFilter === "all"}
            onClick={() => setSelectedMachineId("all")}
            className={cn(
              "inline-flex min-h-11 shrink-0 items-center rounded-full px-3 text-phone-label font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              activeMachineFilter === "all"
                ? "bg-primary/15 font-semibold text-status-working"
                : "bg-chat-surface-raised text-chat-foreground-secondary",
            )}
          >
            All · {allSections.length}
          </button>
          {allSections.map((section) => {
            const selected = activeMachineFilter === section.machineId;
            return (
              <button
                key={section.machineId}
                type="button"
                role="tab"
                aria-selected={selected}
                onClick={() => setSelectedMachineId(section.machineId)}
                className={cn(
                  "inline-flex min-h-11 shrink-0 items-center rounded-full px-3 text-phone-label font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                  selected
                    ? "bg-primary/15 font-semibold text-status-working"
                    : "bg-chat-surface-raised text-chat-foreground-secondary",
                )}
              >
                {section.label}
              </button>
            );
          })}
        </div>
      ) : null}
      <div data-testid="remote-sidebar-scroller" className="flex min-h-0 flex-1 flex-col overflow-y-auto overflow-x-hidden pb-4 scrollbar-sleek">
        {list}
      </div>
    </SidebarHoverCardProvider>
  );
}
