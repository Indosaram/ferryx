// The remote's sidebar: each machine's section drawn by the desktop's own SidebarView from the
// model that machine's desktop published. The remote adds only what the desktop cannot know:
// which groups this browser folded and which row is being attached right now.
import { isTauri } from "@tauri-apps/api/core";
import { ChevronDown, ChevronRight, Eye, GitBranch, LoaderCircle, MoreHorizontal, SquarePen, Terminal } from "lucide-react";
import { Fragment, useEffect, useId, useRef, useState, type ComponentProps, type MouseEvent, type ReactNode } from "react";
import { SidebarHoverCardProvider, sidebarActivityLabel, useSidebarHoverCardTrigger } from "../components/sidebar/SidebarHoverCard";

import { SIDEBAR_EMPTY_TEXT } from "../components/sidebar/sidebarLabels";
import { filterSidebarModel, sidebarLiveState } from "../components/sidebar/sidebarModel";
import type { SidebarModel, SidebarProjectNode, SidebarRowLive, SidebarWorktreeNode } from "../components/sidebar/sidebarModel";
import { SidebarFilter } from "../components/sidebar/SidebarFilter";
import { SidebarSupervisorRegion, SidebarView } from "../components/sidebar/SidebarView";
import { SidebarViewTabs, type SidebarViewId } from "../components/sidebar/SidebarViewTabs";
import { SidebarWorktreeRow, type SidebarDensity } from "../components/sidebar/SidebarWorktreeRow";
import { buildProjectRowActions } from "../components/sidebar/projectRowActions";
import { buildWorktreeRowActions, laneActionForRowActionId, type WorktreeRowActionId } from "../components/sidebar/worktreeRowActions";
import type { RemoteProjectAction, RemoteWorktreeRowActions } from "./useRemoteWorktreeActions";
import { MobileSheet } from "./chat/MobileSheet";
import { WorktreeActionsButton } from "../components/sidebar/WorktreeActionsButton";
import { copyTextToClipboard } from "../lib/clipboard";
import { cn } from "../lib/cn";
import { openContextMenu, type NativeMenuEntry, type NativeMenuPoint } from "../lib/contextMenu";
import { openExternalUrl } from "../lib/browserTauri";
import { isMonochromeAgentLogo, resolveAgentLogo } from "../lib/agentIcon";
import { appLanguage } from "../mail/app/i18n/language";
import { isListedPane, normalizeRemotePath, type RemoteSessionInventoryEntry } from "./remoteSessionInventory";
import { sessionLabels } from "./sessionLabel";
import { HOST_UNKNOWN, userFacingError } from "../lib/userFacingError";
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
  /** Phone home rows: lane lifecycle, agent state reset and the project menu, per computer. */
  readonly worktreeActions?: RemoteWorktreeRowActions;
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

function SectionState({ section, sidebar }: {
  readonly section: RemoteSidebarSection;
  readonly sidebar: RemoteSidebarProps;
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
    : userFacingError(section.error, { lead: "Couldn't load the worktrees." });
  const shown = section.model
    ? `${text} Showing the last list.`
    : text;
  if (touch) {
    return (
      <div className="mx-4 my-2 flex items-center justify-between gap-3 rounded-xl border border-chat-border/60 bg-chat-surface-raised px-3.5 py-2.5">
        <div className="min-w-0 flex-1">
          <p role="status" className="text-xs leading-snug text-chat-foreground-secondary">
            {shown}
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
      <p role="status">{shown}</p>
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

/**
 * Gives every running session of a machine to exactly one worktree row: the row of its own
 * worktree when the session names one, else the deepest row whose folder holds the session's cwd
 * (a project rooted at the home folder must not claim every session under it), else the row of its
 * workspace. A host reports a pane's cwd relative to its worktree, which only the workspace places.
 * Within a row, sessions that need the person come first, then agents.
 */
export function assignSessionsToWorktrees(
  sessions: readonly RemoteSessionInventoryEntry[] | undefined,
  nodes: readonly SidebarWorktreeNode[],
): Map<string, RemoteSessionInventoryEntry[]> {
  const owned = new Map<string, RemoteSessionInventoryEntry[]>();
  if (!sessions || sessions.length === 0 || nodes.length === 0) return owned;

  type IndexedRow = { readonly node: SidebarWorktreeNode; readonly path: string | null };
  const byWsSlug = new Map<string, IndexedRow>();
  const byPath = new Map<string, IndexedRow>();
  const wsSlugKey = (workspaceId: string, worktreeSlug: string | null) =>
    worktreeSlug === null ? `${workspaceId}\u0000` : `${workspaceId}\u0001${worktreeSlug}`;

  for (const node of nodes) {
    const path = normalizeRemotePath(node.path);
    const row: IndexedRow = { node, path };
    const slugKey = wsSlugKey(node.workspaceId, node.worktreeSlug);
    if (!byWsSlug.has(slugKey)) byWsSlug.set(slugKey, row);
    if (path && !byPath.has(path)) byPath.set(path, row);
  }

  const findDeepestAncestor = (normCwd: string): IndexedRow | undefined => {
    let candidate: string | null = normCwd;
    while (candidate !== null) {
      const hit = byPath.get(candidate);
      if (hit) return hit;
      if (candidate === "/" || /^[a-z]:\/$/.test(candidate)) break;
      const slash = candidate.lastIndexOf("/");
      if (slash < 0) break;
      if (slash === 0) {
        candidate = "/";
      } else if (slash === 2 && candidate[1] === ":") {
        candidate = candidate.slice(0, 3);
      } else if (candidate.startsWith("//") && slash === 1) {
        candidate = "/";
      } else {
        const parent = candidate.slice(0, slash);
        if (parent.startsWith("//")) {
          const shareSlash = parent.indexOf("/", 2);
          if (shareSlash > 2 && parent.lastIndexOf("/") === shareSlash) {
            const uncRoot = byPath.get(`${parent}/`);
            if (uncRoot) return uncRoot;
          }
        }
        candidate = parent;
      }
    }
    return undefined;
  };

  for (const entry of sessions) {
    if (!isListedPane(entry)) continue;
    let owner =
      entry.worktreeSlug !== null
        ? byWsSlug.get(wsSlugKey(entry.workspaceId, entry.worktreeSlug))
        : undefined;
    if (!owner && byPath.size > 0 && entry.cwd) {
      const normCwd = normalizeRemotePath(entry.cwd);
      if (normCwd !== null && (normCwd.startsWith("/") || /^[a-z]:\//.test(normCwd))) {
        owner = findDeepestAncestor(normCwd);
      }
    }
    owner ??= byWsSlug.get(wsSlugKey(entry.workspaceId, entry.worktreeSlug ?? null));
    if (!owner) continue;
    let list = owned.get(owner.node.key);
    if (!list) {
      list = [];
      owned.set(owner.node.key, list);
    }
    list.push(entry);
  }
  const rank = (entry: RemoteSessionInventoryEntry) => {
    if (entry.activityState === "waiting") return 0;
    if (entry.activityState === "working") return 1;
    if (isAgentSession(entry)) return 2;
    return 3;
  };
  for (const list of owned.values()) {
    if (list.length > 1) list.sort((a, b) => rank(a) - rank(b));
  }
  return owned;
}

/**
 * The open worktree as the home lists it: its row and the sessions that row counts, plus the ids
 * the home places under another worktree. Null while no list names the worktree.
 */
export function listedWorktreeSessions(
  section: RemoteSidebarSection | undefined,
  open: { readonly workspaceId: string | null; readonly worktreeSlug: string | null; readonly worktreePath?: string | null },
): {
  readonly targetOf: (session: RemoteSessionInventoryEntry) => RemoteSidebarTarget;
  readonly sessions: readonly RemoteSessionInventoryEntry[];
  readonly elsewhere: ReadonlySet<string>;
  /** Where a session sits, for a list that spans worktrees; null when one worktree is open. */
  readonly placeOf: (sessionId: string) => string | null;
} | null {
  if (!section?.model || !section.sessions) return null;
  const targets = section.model.projects.flatMap((project) => project.worktrees.map((node) => ({ machineId: section.machineId, project, node })));
  const rows = targets.filter(({ node }) => node.workspaceId === open.workspaceId && node.worktreeSlug === (open.worktreeSlug ?? null));
  const path = normalizeRemotePath(open.worktreePath ?? null);
  // With no path the main checkout is meant: an external worktree has no slug either.
  const target = rows.find(({ node }) => path === null ? node.root : normalizeRemotePath(node.path) === path) ?? rows[0];
  const owned = assignSessionsToWorktrees(section.sessions, targets.map(({ node }) => node));
  if (!target) {
    if (open.workspaceId !== null) return null;
    // No worktree is open: every session is listed, each opening in its own worktree.
    const places = new Map(targets.flatMap((place) =>
      (owned.get(place.node.key) ?? []).map((session) => [session.sessionId, place] as const)));
    return {
      targetOf: (session) => places.get(session.sessionId)!,
      sessions: [...owned.values()].flat(),
      elsewhere: new Set(),
      placeOf: (sessionId) => {
        const place = places.get(sessionId);
        if (!place) return null;
        return place.node.worktreeSlug ? `${place.project.label} / ${phoneWorktreeLabel(place.node)}` : place.project.label;
      },
    };
  }
  const elsewhere = new Set<string>();
  for (const [key, sessions] of owned) {
    if (key !== target.node.key) for (const session of sessions) elsewhere.add(session.sessionId);
  }
  return { targetOf: () => target, sessions: owned.get(target.node.key) ?? [], elsewhere, placeOf: () => null };
}

type PhoneStatus = { readonly dot: string; readonly text: string; readonly ko: string; readonly tone: string };

const PHONE_STATUS = {
  working: { dot: "bg-status-working animate-pulse motion-reduce:animate-none", text: "Working", ko: "작업 중", tone: "text-status-working" },
  waiting: { dot: "bg-status-warning", text: "Needs you", ko: "확인 필요", tone: "text-status-warning" },
  done: { dot: "bg-status-success", text: "Done", ko: "완료", tone: "text-status-success" },
  failed: { dot: "bg-destructive", text: "Failed", ko: "실패", tone: "text-destructive" },
} as const satisfies Record<string, PhoneStatus>;

function statusLabel(status: PhoneStatus): string {
  return appLanguage() === "ko" ? status.ko : status.text;
}

function slotStatus(slot: SidebarRowLive["slot"]): PhoneStatus | null {
  switch (slot) {
    case "working":
    case "waiting":
    case "done":
    case "failed":
      return PHONE_STATUS[slot];
    default:
      return null;
  }
}

function sessionStatus(session: RemoteSessionInventoryEntry): PhoneStatus | null {
  switch (session.activityState) {
    case "working":
      return PHONE_STATUS.working;
    case "waiting":
      return PHONE_STATUS.waiting;
    case "done":
      return session.activityOutcome === "error" ? PHONE_STATUS.failed : PHONE_STATUS.done;
    default:
      return null;
  }
}

/** A thread row's age: "now", "5m", "3h", "2d". */
function compactAge(atMs: number, now: number): string {
  const minutes = Math.floor(Math.max(0, now - atMs) / 60_000);
  if (minutes < 1) return "now";
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  return hours < 24 ? `${hours}h` : `${Math.floor(hours / 24)}d`;
}

function isAgentSession(entry: RemoteSessionInventoryEntry): boolean {
  return Boolean(entry.agentType && entry.agentType.trim());
}

function pathBasename(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? "";
}

/**
 * The project heading a phone shows: a generated `project-<hash>` name becomes its checkout's
 * folder name, and a desktop's trailing " (<host>)" splits off as a quiet suffix. A long or URL
 * suffix (a relay address) is dropped; filtering still matches the full label.
 */
const GENERATED_PROJECT_LABEL = /^project-[0-9a-f]{12,}/i;

export function phoneProjectLabel(project: SidebarProjectNode): { readonly name: string; readonly host: string | null } {
  if (GENERATED_PROJECT_LABEL.test(project.label)) {
    const node = project.worktrees.find((row) => row.worktreeSlug === null) ?? project.worktrees[0];
    const folder = node ? pathBasename(node.path) : "";
    if (folder) return { name: folder, host: null };
  }
  const suffixed = /^(.*?\S)\s+\(([^()]+)\)$/.exec(project.label);
  if (!suffixed) return { name: project.label, host: null };
  const host = suffixed[2]!.trim();
  return { name: suffixed[1]!, host: host.includes("://") || host.length > 24 ? null : host };
}

/** A root worktree named after its generated project id reads as its checkout folder instead. */
function phoneWorktreeLabel(node: SidebarWorktreeNode): string {
  return GENERATED_PROJECT_LABEL.test(node.label) ? pathBasename(node.path) || node.label : node.label;
}

function hasProjects(section: RemoteSidebarSection): boolean {
  return section.model !== null && section.model.emptyState !== "noProjects" && section.model.projects.length > 0;
}

/** Offline, or failed with no projects to show: listed only in the bottom Offline group. */
function isOfflineSection(section: RemoteSidebarSection): boolean {
  return section.state === "offline" || (section.state === "error" && !hasProjects(section));
}

function offlineReason(section: RemoteSidebarSection): string {
  if (section.state === "error") {
    return userFacingError(section.error, { lead: "Couldn't load the worktrees." });
  }
  return section.error?.code === HOST_UNKNOWN
    ? "No longer on this account"
    : "Offline";
}

const THREAD_ROW_CLASS =
  "flex min-h-12 w-full min-w-0 flex-1 items-center gap-3 px-5 py-2.5 text-left transition-colors hover:bg-chat-row-hover active:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-inset focus-visible:ring-ring aria-disabled:cursor-not-allowed";

function Hairline() {
  return <div aria-hidden="true" className="ml-5 h-px bg-chat-border/60" />;
}

function ThreadRowBody({ leading, title, subtitle, trailing, active }: {
  readonly leading: ReactNode;
  readonly title: string;
  /** Empty draws a single-line row. */
  readonly subtitle: string;
  readonly trailing: ReactNode;
  readonly active: boolean;
}) {
  return (
    <>
      <span className="grid size-4 shrink-0 place-items-center">{leading}</span>
      <span className="min-w-0 flex-1">
        <span className={cn("block truncate text-[15px] leading-5 text-chat-foreground", active ? "font-semibold" : "font-medium")}>
          {title}
        </span>
        {subtitle ? <span className="mt-0.5 block truncate text-[13px] leading-[18px] text-chat-foreground-tertiary">{subtitle}</span> : null}
      </span>
      {trailing}
    </>
  );
}

function StatusText({ status, ...props }: ComponentProps<"span"> & { readonly status: PhoneStatus }) {
  return <span {...props} className={cn("shrink-0 text-xs font-medium", status.tone)}>{statusLabel(status)}</span>;
}

function PullRequestLink({ url, prNumber }: { readonly url: string; readonly prNumber: number }) {
  return (
    <a
      href={url}
      target="_blank"
      rel="noopener noreferrer"
      onClick={(event) => {
        event.stopPropagation();
        if (isTauri()) {
          event.preventDefault();
          void openExternalUrl(url);
        }
      }}
      className="mr-3 inline-flex min-h-9 shrink-0 items-center rounded-md px-1.5 py-1 font-mono text-xs font-medium text-chat-link hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
    >
      #{prNumber}
    </a>
  );
}

function RetryButton({ machineId, sidebar }: { readonly machineId: string; readonly sidebar: RemoteSidebarProps }) {
  if (!sidebar.onRetrySection) return null;
  return (
    <button
      type="button"
      onClick={() => sidebar.onRetrySection?.(machineId)}
      className="inline-flex min-h-9 shrink-0 items-center rounded-md px-2 text-[13px] font-medium text-chat-link transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
    >
      Retry
    </button>
  );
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

/**
 * One worktree on the phone: a row per agent session in it, or one worktree row when no agent
 * runs there. The `remote-sidebar-row` element wraps either, and owns the long-press Delete.
 */
/** One row's actions, for both the touch sheet and the desktop-width context menu. */
function worktreeRowActions(
  sidebar: RemoteSidebarProps,
  target: RemoteSidebarTarget,
  sessionIds: readonly string[],
  { locked, includeOpen }: { readonly locked: boolean; readonly includeOpen?: boolean },
) {
  const { machineId, project, node } = target;
  const disabled = locked || node.stale;
  const actions = sidebar.worktreeActions;
  const capabilities = actions?.capabilitiesOf(machineId) ?? [];
  const laneState = node.lifecycle;
  const ssh = project.members.some((member) => member.workspaceId === node.workspaceId && member.kind === "ssh");
  const entries = buildWorktreeRowActions({
    isRemote: true,
    isPaired: project.members.some((member) => member.workspaceId === node.workspaceId && member.kind === "paired"),
    isDisabled: disabled,
    hasBranch: Boolean(node.branch),
    canResetAgentState: capabilities.includes("agentStateResetV1"),
    canLaneAction: capabilities.includes("worktreeLaneActionsV1"),
    laneState,
    // An SSH checkout is deleted through its own route, which older computers do not have.
    canDelete: Boolean(sidebar.onDeleteWorktree && node.worktreeSlug && node.worktreeSlug !== "main" && !node.stale)
      && (!ssh || capabilities.includes("sshWorktreeDeleteV1")),
    deleteLabel: "Delete Worktree",
    includeOpen,
    includeReveal: false,
    omitDeleteWhenDisabled: true,
  });
  /** Everything but "open", which the caller owns. */
  const run = (id: WorktreeRowActionId) => {
    if (id === "copy-path") void copyTextToClipboard(node.path);
    else if (id === "copy-branch") {
      if (node.branch) void copyTextToClipboard(node.branch.replace(/^refs\/heads\//, ""));
    } else if (disabled) return;
    else if (id === "reset-agent-state") actions?.onResetAgentState(target, sessionIds);
    else if (id === "delete") sidebar.onDeleteWorktree?.(target);
    else {
      const laneAction = laneActionForRowActionId(id, laneState);
      if (laneAction) actions?.onLaneAction(target, laneAction);
    }
  };
  return { entries, run };
}

function PhoneWorktreeRows({ section, sidebar, project, projectLabel, node, running, live, locked, now, projectChatKey }: {
  readonly section: RemoteSidebarSection;
  readonly sidebar: RemoteSidebarProps;
  readonly project: SidebarProjectNode;
  readonly projectLabel: string;
  readonly node: SidebarWorktreeNode;
  /** The running sessions this row owns (`assignSessionsToWorktrees`). */
  readonly running: readonly RemoteSessionInventoryEntry[];
  readonly live: SidebarRowLive;
  readonly locked: boolean;
  readonly now: number;
  /** The worktree the project heading's pencil already starts chats in; its row needs no second pencil. */
  readonly projectChatKey: string | undefined;
}) {
  const [actionsOpen, setActionsOpen] = useState(false);
  const target: RemoteSidebarTarget = { machineId: section.machineId, project, node };
  const busy = isPendingRow(sidebar.pending, section.machineId, node);
  const disabled = locked || node.stale;
  const { entries: touchActions, run: runTouchAction } = worktreeRowActions(sidebar, target, running.map((session) => session.sessionId), { locked });
  const agents = sidebar.onSelectSession ? running.filter(isAgentSession) : [];
  const shells = sidebar.onSelectSession ? running.filter((session) => !isAgentSession(session)) : [];
  const nodeLabel = phoneWorktreeLabel(node);
  const labels = sessionLabels(agents, nodeLabel);
  const pullRequest = node.pullRequest;
  const prText = pullRequest && !pullRequest.url ? `#${pullRequest.prNumber} ${pullRequest.state}` : null;
  const prLink = pullRequest?.url ? <PullRequestLink url={pullRequest.url} prNumber={pullRequest.prNumber} /> : null;
  const reason = busy || node.stale ? (
    <span data-testid="worktree-row-reason" className="inline-flex shrink-0 items-center gap-1 text-xs text-chat-foreground-secondary">
      {busy ? <LoaderCircle aria-hidden="true" className="size-3.5 animate-spin motion-reduce:animate-none" /> : null}
      <span>{busy ? "Opening…" : "Out of date"}</span>
    </span>
  ) : null;
  const terminals = running.length - agents.length;
  const terminalsText = terminals > 0 ? `${terminals} ${terminals === 1 ? "terminal" : "terminals"}` : null;
  const slot = slotStatus(live.slot);
  const select = () => {
    if (disabled) return;
    // A row whose shells are all ended or restoring opens one of them, never another shell.
    if (shells.length > 0 && !running.some((session) => session.running) && sidebar.onSelectSession) {
      sidebar.onSelectSession({ ...target, session: shells[0]! });
    } else sidebar.onSelect(target);
  };
  const selectFooter = () => {
    if (disabled) return;
    if (shells.length > 0 && sidebar.onSelectSession) {
      sidebar.onSelectSession({ ...target, session: shells[0]! });
    } else {
      sidebar.onSelect(target);
    }
  };
  const newChat = sidebar.onNewChat && !disabled && node.key !== projectChatKey ? (
    <button
      type="button"
      data-testid="remote-sidebar-worktree-new-chat"
      aria-label={`New chat in ${nodeLabel}`}
      title={`New chat in ${nodeLabel}`}
      onClick={(event) => {
        event.stopPropagation();
        sidebar.onNewChat?.(target);
      }}
      className="mr-2.5 flex size-11 shrink-0 items-center justify-center rounded-full text-chat-foreground-tertiary transition-colors hover:bg-chat-row-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
    >
      <SquarePen aria-hidden="true" className="size-4" />
    </button>
  ) : null;
  // A worktree listed by its agent threads still opens itself (and its shells) from a footer row.
  const footer = agents.length > 0 && (terminals > 0 || node.worktreeSlug !== null);

  return (
    <div
      role="listitem"
      data-testid="remote-sidebar-row"
      data-workspace-id={node.workspaceId}
      data-worktree-slug={node.worktreeSlug ?? ""}
      data-stale={node.stale ? "true" : undefined}
      data-disabled={disabled ? "true" : undefined}
      aria-busy={busy || undefined}
      aria-current={live.active && agents.length > 0 ? "true" : undefined}
      onContextMenu={(event) => {
        event.preventDefault();
        setActionsOpen(true);
      }}
      className={cn("flex flex-col", live.active && "bg-chat-surface-raised", disabled && !reason && "opacity-60")}
    >
      {agents.length === 0 ? (
        <div className="flex items-center">
          <GroupedTouchWorktreeButton
            node={node}
            live={live}
            unavailable={disabled}
            type="button"
            onClick={select}
            data-shortcut-worktree-path={node.path}
            aria-current={live.active ? "true" : undefined}
            aria-disabled={disabled ? "true" : undefined}
            className={THREAD_ROW_CLASS}
          >
            <ThreadRowBody
              leading={<GitBranch aria-hidden="true" className="size-4 text-chat-foreground-tertiary" />}
              title={nodeLabel}
              // An idle worktree is just its branch name; "No agent running" on every row was noise.
              subtitle={[terminalsText, prText].filter(Boolean).join(" · ")}
              active={live.active}
              trailing={reason ?? (live.supervisorTyping ? (
                <span data-testid="worktree-supervisor-slot" className="inline-flex shrink-0 items-center gap-1 text-xs text-chat-foreground">
                  <Eye aria-hidden="true" className="size-3.5" />
                  <span>Supervisor typing</span>
                </span>
              ) : slot ? (
                <StatusText status={slot} data-testid="worktree-status-dot" data-slot-state={live.slot ?? undefined} />
              ) : null)}
            />
          </GroupedTouchWorktreeButton>
          {prLink}
          {newChat}
        </div>
      ) : (
        <>
          {agents.map((session, index) => {
            const status = sessionStatus(session);
            const logo = resolveAgentLogo(session.agentType);
            const rowTitle = labels[index]!;
            // Its threads are listed together: the first one names the worktree for all of them.
            const showNodeLabel = index === 0 && Boolean(nodeLabel) && nodeLabel !== projectLabel && nodeLabel !== rowTitle;
            return (
              <Fragment key={session.sessionId}>
                {index > 0 ? <Hairline /> : null}
                <div className="flex items-center">
                  <button
                    type="button"
                    data-testid="remote-sidebar-session-row"
                    data-session-id={session.sessionId}
                    aria-disabled={disabled ? "true" : undefined}
                    onClick={() => { if (!disabled) sidebar.onSelectSession?.({ ...target, session }); }}
                    className={THREAD_ROW_CLASS}
                  >
                    <ThreadRowBody
                      leading={status ? (
                        <span aria-hidden="true" className={cn("size-2 rounded-full", status.dot)} />
                      ) : logo ? (
                        <img
                          src={logo}
                          alt=""
                          data-agent-type={session.agentType ?? undefined}
                          className={cn("size-4", isMonochromeAgentLogo(session.agentType) && "agent-tab-logo--monochrome opacity-80")}
                        />
                      ) : (
                        <Terminal aria-hidden="true" className="size-4 text-chat-foreground-tertiary" />
                      )}
                      title={rowTitle}
                      subtitle={[showNodeLabel ? nodeLabel : null, index === 0 ? prText : null].filter(Boolean).join(" · ")}
                      active={live.active}
                      trailing={(index === 0 ? reason : null) ?? (status ? (
                        <StatusText status={status} />
                      ) : session.activityObservedAt !== undefined ? (
                        <span className="shrink-0 text-xs tabular-nums text-chat-foreground-tertiary">{compactAge(session.activityObservedAt, now)}</span>
                      ) : null)}
                    />
                  </button>
                  {index === 0 ? prLink : null}
                </div>
              </Fragment>
            );
          })}
          {footer ? (
            <div className="flex items-center">
              <GroupedTouchWorktreeButton
                node={node}
                live={live}
                unavailable={disabled}
                type="button"
                data-testid="remote-sidebar-worktree-footer"
                onClick={selectFooter}
                data-shortcut-worktree-path={node.path}
                aria-disabled={disabled ? "true" : undefined}
                className={cn(THREAD_ROW_CLASS, "text-[13px] text-chat-foreground-tertiary")}
              >
                {terminalsText ? (
                  <Terminal aria-hidden="true" className="size-4 shrink-0" />
                ) : (
                  <GitBranch aria-hidden="true" className="size-4 shrink-0" />
                )}
                <span className="min-w-0 flex-1 truncate">{[terminalsText && nodeLabel === projectLabel ? null : nodeLabel, terminalsText].filter(Boolean).join(" · ")}</span>
              </GroupedTouchWorktreeButton>
              {newChat}
            </div>
          ) : null}
        </>
      )}
      <MobileSheet
        open={actionsOpen}
        onOpenChange={setActionsOpen}
        title={nodeLabel}
        ariaLabel={`Worktree actions for ${nodeLabel}`}
        testId="remote-worktree-actions-sheet"
      >
        <div className="flex flex-col gap-1 px-2 pb-3">
          {touchActions.map((entry) => (
            <button
              key={entry.id}
              type="button"
              data-testid={`remote-worktree-action-${entry.id}`}
              disabled={!entry.enabled}
              onClick={() => {
                setActionsOpen(false);
                runTouchAction(entry.id);
              }}
              className={cn(
                "flex min-h-11 w-full items-center rounded-lg px-3 text-left text-sm font-medium transition-colors hover:bg-chat-row-hover disabled:pointer-events-none disabled:opacity-50",
                entry.destructive ? "text-chat-danger" : "text-chat-foreground",
              )}
            >
              {entry.label}
            </button>
          ))}
        </div>
      </MobileSheet>
    </div>
  );
}

/** One project's menu, shared by the phone sheet and the desktop-width context menu. */
function projectMenu(section: RemoteSidebarSection, project: SidebarProjectNode, label: string, actions: RemoteWorktreeRowActions) {
  const workspaceId = project.primaryWorkspaceId;
  const own = project.worktrees.filter((node) => node.workspaceId === workspaceId);
  const path = (own.find((node) => node.root) ?? own.find((node) => node.worktreeSlug === null))?.path ?? null;
  // Another computer's project (SSH or paired) is changed where it lives.
  const local = project.members.some((member) => member.workspaceId === workspaceId && member.kind === "local");
  const shared = buildProjectRowActions({
    copyPath: path !== null,
    addWorktree: local,
    remove: local && actions.capabilitiesOf(section.machineId).includes("machineWorkspaceV1"),
  });
  return {
    items: [shared["copy-path"], shared["add-worktree"], shared.remove],
    run: (id: RemoteProjectAction) =>
      actions.onProjectMenuAction({ machineId: section.machineId, machineLabel: section.label, workspaceId, label, path }, id),
  };
}

function PhoneProjectMenu({ section, project, label, actions }: {
  readonly section: RemoteSidebarSection;
  readonly project: SidebarProjectNode;
  readonly label: string;
  readonly actions: RemoteWorktreeRowActions;
}) {
  const [open, setOpen] = useState(false);
  const { items, run } = projectMenu(section, project, label, actions);
  return (
    <>
      <button
        type="button"
        aria-label={`Project actions for ${label}`}
        onClick={() => setOpen(true)}
        className="flex size-11 shrink-0 items-center justify-center rounded-full text-chat-foreground-tertiary transition-colors hover:bg-chat-row-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
      >
        <MoreHorizontal aria-hidden="true" className="size-4" />
      </button>
      <MobileSheet open={open} onOpenChange={setOpen} title={label} ariaLabel={`Project actions for ${label}`} testId="remote-project-actions-sheet">
        <div className="flex flex-col gap-1 px-2 pb-3">
          {items.map((item) => (
            <button
              key={item.id}
              type="button"
              data-testid={`remote-project-action-${item.id}`}
              disabled={!item.enabled}
              onClick={() => {
                setOpen(false);
                run(item.id);
              }}
              className={cn(
                "flex min-h-11 w-full items-center rounded-lg px-3 text-left text-sm font-medium transition-colors hover:bg-chat-row-hover disabled:pointer-events-none disabled:opacity-50",
                item.destructive ? "text-chat-danger" : "text-chat-foreground",
              )}
            >
              {item.label}
            </button>
          ))}
        </div>
      </MobileSheet>
    </>
  );
}

/** One machine's projects as folder headings over flat thread rows; folds are this browser's. */
function PhoneMachineProjects({ section, model, sidebar, query, dimmed }: {
  readonly section: RemoteSidebarSection;
  readonly model: SidebarModel;
  readonly sidebar: RemoteSidebarProps;
  readonly query: string;
  /** An offline machine's last list: shown for reference, nothing opens. */
  readonly dimmed: boolean;
}) {
  const [collapsed, setCollapsed] = useState<string[] | null>(() => readCollapsed(section.machineId));
  const effectiveModel: SidebarModel = { ...model, collapsedGroupIds: collapsed ?? model.collapsedGroupIds };
  const collapsedSet = new Set(effectiveModel.collapsedGroupIds);
  const toggleGroup = (groupId: string) => {
    const current = effectiveModel.collapsedGroupIds;
    const next = current.includes(groupId) ? current.filter((id) => id !== groupId) : [...current, groupId];
    setCollapsed(next);
    writeCollapsed(section.machineId, next);
  };
  const live = section.signals ? sidebarLiveState(effectiveModel, section.signals, query) : null;
  if (!live) return null;
  const locked = sidebar.pending !== null || dimmed;
  const now = Date.now();
  const owned = assignSessionsToWorktrees(section.sessions, effectiveModel.projects.flatMap((project) => project.worktrees));

  return (
    <>
      {filterSidebarModel(effectiveModel, query).map(({ group: project, rows }) => {
        const isCollapsed = query.trim().length === 0 && collapsedSet.has(project.groupId);
        const { name: label, host } = phoneProjectLabel(project);
        const openable = project.worktrees.filter((row) => !row.stale);
        const chatNode = openable.find((row) => row.worktreeSlug === null) ?? openable[0];
        return (
          <div key={project.groupId} className={cn("flex flex-col pb-2", dimmed && "opacity-60")}>
            <div className="flex items-center pr-2.5">
              <button
                type="button"
                aria-expanded={!isCollapsed}
                data-testid="remote-sidebar-group-toggle"
                onClick={() => toggleGroup(project.groupId)}
                className="flex min-h-11 min-w-0 flex-1 items-center gap-1.5 pl-5 text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-inset focus-visible:ring-ring"
              >
                <span className="flex min-w-0 items-baseline gap-1.5 leading-5">
                  <span className="truncate text-[13px] font-semibold text-chat-foreground-secondary">{label}</span>
                  {host ? <span className="shrink-0 text-xs text-chat-foreground-tertiary">{host}</span> : null}
                </span>
                {isCollapsed ? (
                  <ChevronRight aria-hidden="true" className="size-3.5 shrink-0 text-chat-foreground-tertiary" />
                ) : null}
              </button>
              {sidebar.onNewChat && chatNode && !locked ? (
                <button
                  type="button"
                  aria-label={`New chat in ${label}`}
                  title={`New chat in ${label}`}
                  onClick={() => sidebar.onNewChat?.({ machineId: section.machineId, project, node: chatNode })}
                  className="flex size-11 shrink-0 items-center justify-center rounded-full text-chat-foreground-tertiary transition-colors hover:bg-chat-row-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  <SquarePen aria-hidden="true" className="size-4" />
                </button>
              ) : null}
              {sidebar.worktreeActions && !locked ? (
                <PhoneProjectMenu section={section} project={project} label={label} actions={sidebar.worktreeActions} />
              ) : null}
            </div>
            {isCollapsed ? null : rows.length === 0 ? (
              <p role="status" className="px-5 py-2.5 text-[13px] text-chat-foreground-tertiary">
                {project.worktreesEmptyHint ?? SIDEBAR_EMPTY_TEXT.noWorktrees}
              </p>
            ) : (
              <div role="list" aria-label={`${project.groupId} worktrees`} className="flex flex-col">
                {rows.map((node, index) => (
                  <Fragment key={node.key}>
                    {index > 0 ? <Hairline /> : null}
                    <PhoneWorktreeRows
                      section={section}
                      sidebar={sidebar}
                      project={project}
                      projectLabel={label}
                      node={node}
                      running={owned.get(node.key) ?? []}
                      live={live.rows[node.key] ?? IDLE_TOUCH_ROW}
                      locked={locked}
                      projectChatKey={sidebar.onNewChat && !locked ? chatNode?.key : undefined}
                      now={now}
                    />
                  </Fragment>
                ))}
              </div>
            )}
          </div>
        );
      })}
    </>
  );
}

/**
 * One spinner for every computer still loading: centered while nothing is listed yet, a slim row
 * under the list after that. Past the grace period it says so once and offers one Retry for all.
 */
function PhoneListLoading({ machineIds, fill, sidebar }: {
  readonly machineIds: readonly string[];
  readonly fill: boolean;
  readonly sidebar: RemoteSidebarProps;
}) {
  const [attempt, setAttempt] = useState(0);
  const stalled = useBoundedRead(`sidebar.sections:${attempt}`, false) === "stalled";
  const actionClasses = "min-h-11 rounded-lg px-3 text-sm font-medium text-chat-foreground hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";
  return (
    <div
      data-testid="remote-sidebar-loading"
      className={cn("flex flex-col items-center justify-center gap-2 px-8 text-center", fill ? "flex-1 py-16" : "py-5")}
    >
      <div role="status" aria-label="Loading worktrees" className="flex flex-col items-center gap-3">
        <LoaderCircle aria-hidden="true" className={cn("animate-spin text-chat-foreground-tertiary motion-reduce:animate-none", fill ? "size-6" : "size-4")} />
        {stalled ? <p className="text-sm text-chat-foreground-secondary">Loading worktrees is taking longer than expected.</p> : null}
      </div>
      {stalled ? (
        <div className="flex flex-wrap justify-center gap-2">
          {sidebar.onRetrySection ? (
            <button
              type="button"
              className={actionClasses}
              onClick={() => {
                setAttempt((count) => count + 1);
                for (const machineId of machineIds) sidebar.onRetrySection?.(machineId);
              }}
            >
              Retry
            </button>
          ) : null}
          {sidebar.onViewConnectionDetails && machineIds[0] !== undefined ? (
            <button type="button" className={actionClasses} onClick={() => sidebar.onViewConnectionDetails?.(machineIds[0]!)}>
              View connection details
            </button>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

/**
 * The phone Worktrees home: one flat scroller of thread rows under project headings. Machines
 * that cannot be reached collapse into one Offline row at the bottom instead of inline cards.
 */
function PhoneThreadList({ sections, sidebar, query }: {
  readonly sections: readonly RemoteSidebarSection[];
  readonly sidebar: RemoteSidebarProps;
  readonly query: string;
}) {
  const [offlineOpen, setOfflineOpen] = useState(false);
  const offline = sections.filter(isOfflineSection);
  const reachable = sections.filter((section) => section.state !== "loading" && !isOfflineSection(section));
  const listed = reachable.filter(hasProjects);
  const loadingIds = sections.filter((section) => section.state === "loading").map((section) => section.machineId);
  const empty = reachable.length > 0 && listed.length === 0 && loadingIds.length === 0;

  return (
    <>
      {sidebar.status}
      {sections.map((section) => {
        if (!listed.includes(section) || !section.model) return null;
        return (
          <section key={section.machineId} data-sidebar-boundary="true" data-testid="remote-sidebar-section" data-machine-id={section.machineId} aria-label={section.label} className="flex flex-col">
            {/* One computer needs no heading; the filter names it. */}
            {listed.length > 1 ? (
              <h2 className="truncate px-5 pt-5 text-[11px] font-medium uppercase tracking-wider text-chat-foreground-tertiary">{section.label}</h2>
            ) : null}
            {section.state === "error" ? (
              <div className="flex items-center gap-2 pl-5 pr-3 pt-2">
                <p role="status" className="min-w-0 flex-1 text-xs text-chat-foreground-tertiary">
                  {userFacingError(section.error, { lead: "Couldn't load the worktrees." })}{" "}
                  Showing the last list.
                </p>
                <RetryButton machineId={section.machineId} sidebar={sidebar} />
              </div>
            ) : null}
            <PhoneMachineProjects
              section={section}
              model={section.model}
              sidebar={sidebar}
              query={query}
              dimmed={false}
            />
          </section>
        );
      })}
      {loadingIds.length > 0 ? <PhoneListLoading machineIds={loadingIds} fill={listed.length === 0} sidebar={sidebar} /> : null}
      {empty ? (
        <div data-testid="remote-sidebar-empty" className="flex flex-1 flex-col items-center justify-center gap-1 px-8 py-16 text-center">
          <p className="text-[15px] font-medium text-chat-foreground">No projects yet</p>
          <p className="text-[13px] text-chat-foreground-secondary">Add a project on your computer to see it here.</p>
        </div>
      ) : null}
      {offline.length > 0 ? (
        <div className="mt-4 flex flex-col">
          <button
            type="button"
            data-testid="remote-sidebar-offline-group"
            aria-expanded={offlineOpen}
            onClick={() => setOfflineOpen((open) => !open)}
            className={THREAD_ROW_CLASS}
          >
            <span className="min-w-0 flex-1 truncate text-[13px] font-medium text-chat-foreground-secondary">
              {`Offline · ${offline.length} ${offline.length === 1 ? "computer" : "computers"}`}
            </span>
            {offlineOpen ? (
              <ChevronDown aria-hidden="true" className="size-4 shrink-0 text-chat-foreground-tertiary" />
            ) : (
              <ChevronRight aria-hidden="true" className="size-4 shrink-0 text-chat-foreground-tertiary" />
            )}
          </button>
          {offlineOpen
            ? offline.map((section) => (
                <section key={section.machineId} data-sidebar-boundary="true" data-testid="remote-sidebar-section" data-machine-id={section.machineId} aria-label={section.label} className="flex flex-col">
                  <Hairline />
                  <div className="flex min-h-12 items-center gap-3 py-2 pl-5 pr-3">
                    <span className="min-w-0 flex-1">
                      <span className="block truncate text-[15px] font-medium leading-5 text-chat-foreground">{section.label}</span>
                      <span role="status" className="mt-0.5 block text-[13px] leading-[18px] text-chat-foreground-tertiary">{offlineReason(section)}</span>
                    </span>
                    <RetryButton machineId={section.machineId} sidebar={sidebar} />
                  </div>
                  {section.model && hasProjects(section) ? (
                    <PhoneMachineProjects
                      section={section}
                      model={section.model}
                      sidebar={sidebar}
                      query={query}
                              dimmed
                    />
                  ) : null}
                </section>
              ))
            : null}
        </div>
      ) : null}
    </>
  );
}

/** A project of one SSH member, which the desktop draws as one root row (`isStandaloneRemoteGroup`). */
function isLoneSshProject(project: SidebarProjectNode): boolean {
  return project.members.length === 1 && project.members[0]?.kind === "ssh";
}

function MachineSection({ section, sidebar, first, heading, sharedQuery }: SectionProps) {
  const [collapsed, setCollapsed] = useState<string[] | null>(() => readCollapsed(section.machineId));
  const [ownQuery, setQuery] = useState("");
  const menuAbortRef = useRef<AbortController | null>(null);
  useEffect(() => () => menuAbortRef.current?.abort(), []);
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
  const openRowMenu = (project: SidebarProjectNode, node: SidebarWorktreeNode, position: NativeMenuPoint) => {
    menuAbortRef.current?.abort();
    const controller = new AbortController();
    menuAbortRef.current = controller;
    const owned = assignSessionsToWorktrees(section.sessions, section.model?.projects.flatMap((candidate) => candidate.worktrees) ?? []);
    const { entries: actionEntries, run } = worktreeRowActions(
      sidebar,
      { machineId: section.machineId, project, node },
      (owned.get(node.key) ?? []).map((session) => session.sessionId),
      { locked, includeOpen: true },
    );
    const items: NativeMenuEntry[] = [];
    for (const entry of actionEntries) {
      if (entry.separatorBefore && items.length > 0) items.push({ kind: "separator" });
      items.push({
        kind: "item",
        id: entry.id,
        label: entry.label,
        enabled: entry.enabled,
        ...(entry.destructive ? { destructive: true } : {}),
      });
    }
    void openContextMenu(
      "cmd_native_sidebar_context_menu",
      items,
      position,
      (id) => {
        if (id === "open") {
          if (!node.stale) select(project, node);
        } else run(id as WorktreeRowActionId);
      },
      { signal: controller.signal, ariaLabel: `Worktree actions for ${node.label}` },
    ).catch(() => undefined);
  };
  const openProjectActions = (project: SidebarProjectNode, actions: RemoteWorktreeRowActions, position: NativeMenuPoint) => {
    menuAbortRef.current?.abort();
    const controller = new AbortController();
    menuAbortRef.current = controller;
    const { items, run } = projectMenu(section, project, project.label, actions);
    void openContextMenu(
      "cmd_native_sidebar_context_menu",
      items.map((item) => ({ kind: "item" as const, ...item })),
      position,
      (id) => run(id as RemoteProjectAction),
      { signal: controller.signal, ariaLabel: `Project actions for ${project.label}` },
    ).catch((reason: unknown) => console.warn("Could not open the project menu", reason));
  };
  const projectChrome = (project: SidebarProjectNode) => {
    const actions = sidebar.worktreeActions;
    if (!actions || locked) return {};
    const open = (event: MouseEvent) => {
      event.preventDefault();
      event.stopPropagation();
      openProjectActions(project, actions, { x: event.clientX, y: event.clientY });
    };
    return { onMoreActions: open, onContextMenu: open };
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
          projectChrome={projectChrome}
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
                {...(touch
                  ? {}
                  : {
                      onContextMenu: (event: MouseEvent) => {
                        event.preventDefault();
                        event.stopPropagation();
                        openRowMenu(project, node, { x: event.clientX, y: event.clientY });
                      },
                      // The desktop draws a lone SSH project as one plain row without actions.
                      ...(isLoneSshProject(project)
                        ? {}
                        : { trailing: <WorktreeActionsButton onOpen={(position) => openRowMenu(project, node, position)} /> }),
                    })}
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
 * One SidebarView per machine. At desktop width the view tabs and the Supervisor panel stand above
 * the machines; on touch they ride on the first section.
 * Touch (the phone): one filter for the page and one scroller with sticky machine headings,
 * instead of a filter and a scroller per machine.
 */
export function RemoteSidebar(sidebar: RemoteSidebarProps) {
  const [ownQuery, setQuery] = useState("");
  const [ownSelectedMachineId, setSelectedMachineId] = useState<string>("all");
  const hasExternalFilter = sidebar.externalFilter !== undefined;
  const query = sidebar.externalFilter ? sidebar.externalFilter.query : ownQuery;
  const selectedMachineId = sidebar.externalFilter ? sidebar.externalFilter.selectedMachineId : ownSelectedMachineId;
  const touch = sidebar.density === "touch";
  // At desktop width the tabs and the panel belong to no computer: the panel already reads whichever
  // host serves the supervisor, so one computer going off or coming back must not take it away or
  // remount an open chat. With no list at all, the first computer's message shows instead.
  const sharedPanel = !touch && sidebar.supervisor && sidebar.onViewChange && sidebar.sections.some((section) => section.model && section.signals)
    ? { content: sidebar.supervisor.content, onViewChange: sidebar.onViewChange }
    : null;
  const allSections = sidebar.view === "worktrees" || sharedPanel ? sidebar.sections : sidebar.sections.slice(0, 1);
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
  if (groupedTouch) {
    return (
      <SidebarHoverCardProvider>
        <div data-testid="remote-sidebar-scroller" className="flex min-h-0 flex-1 flex-col overflow-y-auto overflow-x-hidden pb-4 scrollbar-none">
          <PhoneThreadList sections={visibleSections} sidebar={sidebar} query={query} />
        </div>
      </SidebarHoverCardProvider>
    );
  }
  const list = visibleSections.map((section, index) => (
    <MachineSection
      key={section.machineId}
      section={section}
      sidebar={sidebar}
      first={index === 0 && !sharedPanel}
      heading={heading}
      {...(touch ? { sharedQuery: query } : {})}
    />
  ));
  if (sharedPanel) {
    const supervising = sidebar.view === "supervisor";
    return (
      <SidebarHoverCardProvider>
        {sidebar.status}
        <SidebarViewTabs view={sidebar.view} onViewChange={sharedPanel.onViewChange} padTop />
        <SidebarSupervisorRegion active={supervising}>{sharedPanel.content}</SidebarSupervisorRegion>
        {/* Hidden, not unmounted: each computer's filter survives a look at the panel. */}
        <div hidden={supervising || undefined} className={supervising ? "hidden" : "contents"}>{list}</div>
      </SidebarHoverCardProvider>
    );
  }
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
