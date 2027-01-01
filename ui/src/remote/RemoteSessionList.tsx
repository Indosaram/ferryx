import { FolderTree, GitBranch, LogOut, Mic, PanelLeft, Plus, Server, Terminal as TerminalIcon, X } from "lucide-react";
import React, { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { SessionPreviewLine } from "../components/SessionPreviewLine";
import type { SidebarViewId } from "../components/sidebar/SidebarViewTabs";
import type { SessionPreviewSource } from "../lib/sessionPreview";
import { MultiTargetVoiceSheet, type VoiceTargetSession } from "./chat/MultiTargetVoiceSheet";
import type { DictationSubmit, HostSttOption } from "./chat/useMultiDictation";
import { IconButton } from "../components/ui/IconButton";
import { buildRemoteInventory, declaresOwnProperty, type RemoteInventoryModel } from "./remoteInventoryView";
import { isPathWithinWorktree, normalizeRemotePath, isListedPane } from "./remoteSessionInventory";
import { RemoteSidebar, type RemoteSidebarPending, type RemoteSidebarSessionTarget, type RemoteSidebarTarget } from "./RemoteSidebar";
import type { RemoteWorktreeRowActions } from "./useRemoteWorktreeActions";
import { RemoteTerminalTabStrip, stripTabs, type RemoteStripTab } from "./RemoteTerminalTabStrip";
import { hasOwnName } from "./sessionLabel";
import type { SharedTabPane } from "./remoteSidebarSource";
import type { RemoteSidebarSection } from "./useRemoteSidebarModel";
import { useOverlayHistory } from "./home/usePhoneNavigation";
import { useDragDismiss } from "./useDragDismiss";
import { cn } from "../lib/cn";

export type RemoteTerminalTabInfo = {
  id: string;
  label: string;
  /** Set where `label` is only a fallback, so a split tab's shared name may take its place. */
  unnamed?: true;
  /** The name a person gave the tab: shown as it is, whatever the session calls itself. */
  givenName?: string;
  /** The automatic name of its tab in the shared layout, where the session has none of its own. */
  tabLabel?: string;
  activityState?: "working" | "waiting" | "done";
  /** True when the wire tab explicitly reported `activityState: "idle"` (distinct from omitted). */
  explicitIdle?: boolean;
  agentType?: string;
  worktreeSlug?: string | null;
  worktreeLabel?: string;
  worktreePath?: string | null;
  sessionId?: string;
  /** Declared only when the pane knows its workspace; an absent field falls back to the context. */
  workspaceId?: string | null;
  /** Epoch of the session this pane mirrors, when the machine declares one. */
  daemonEpoch?: string | number | null;
  /** Absent for a live published pane. False is an exited desktop pane. */
  running?: boolean;
  /** Provider session published for an exited agent pane. Same shape as a sessions-list row. */
  providerSession?: {
    key: "session_id" | "conversation_id";
    id: string;
    transcriptPath?: string;
    launcher?: "mhc";
  };
};

export type RemoteTerminalItem = {
  sessionId: string;
  running?: boolean;
  daemonEpoch?: string | number | null;
  title?: string | null;
  /** The name a person gave the session's tab. */
  givenName?: string;
  workspaceId?: string | null;
  worktreeLabel?: string | null;
};

export type RemoteContext = {
  workspaceId: string | null;
  worktreeSlug: string | null;
  worktreeLabel: string | null;
  worktreePath?: string | null;
  activeTerminal: RemoteTerminalItem | null;
  activeTabId?: string | null;
  terminalTabs?: RemoteTerminalTabInfo[];
  /** Epoch the context points at, when the desktop declares one without a terminal item. */
  daemonEpoch?: string | number | null;
};

export type RemoteContextOption = {
  unavailable?: boolean;
  workspaceId: string;
  worktreeSlug: string | null;
  worktreeLabel: string | null;
  /** Filesystem path for an unmanaged/external Git worktree (`worktreeSlug === null` outside the repo root). */
  worktreePath?: string | null;
  tabId?: string | null;
  sessionId?: string | null;
  sessionLabel?: string;
  /** The name a person gave the session's tab. */
  givenName?: string;
  /** Set where `sessionLabel` is only a fallback, as on a pane. */
  unnamed?: true;
  attention?: "working" | "waiting" | "done";
  /** Declared agent metadata for a session row; `running` alone is not an activity state. */
  activityState?: "working" | "waiting" | "done";
  running?: boolean;
  agentType?: string | null;
  daemonEpoch?: string | number | null;
  /** Human project name for the group header; the workspace id stays the row identity. */
  projectLabel?: string | null;
  workspaceLabel?: string | null;
  /**
   * Account inventory only: the hidden machine that owns this option, used for dispatch and
   * row identity. It is never rendered; the picker shows worktrees exactly like the desktop.
   */
  machineId?: string;
  /**
   * Open only what the machine already runs: never start a terminal for this choice. Set on a
   * desktop-published Inbox row, which names an existing pane, so a stale row cannot spawn a shell.
   */
  attachOnly?: boolean;
  /** Land on terminal view when opening this choice (e.g., picking a plain shell footer). */
  preferTerminal?: boolean;
};

export type RemoteWorkspaceModel = {
  context: RemoteContext;
  options: RemoteContextOption[];
  /** The host's waiting or unseen-done sessions across every project (`sessionAttention`). */
  sessionAttention?: RemoteSessionAttention[];
};

export type RemoteSessionAttention = {
  sessionId: string;
  workspaceId: string;
  worktreeSlug: string | null;
  state: "waiting" | "done";
  agentType: string | null;
};

type UnknownRecord = Record<string, unknown>;

/**
 * Wide enough now, on a device that is not a phone: a phone held sideways passes the width alone
 * and would leave a chat a line or two tall. Device sizes ignore the soft keyboard.
 */
export const REMOTE_DESKTOP_SIDEBAR_QUERY =
  "(min-width: 768px) and (min-device-width: 600px) and (min-device-height: 600px)";

/**
 * The remote shell follows the desktop layout: a persistent sidebar where there is room for
 * one, and the same inventory behind a drawer on phones. jsdom has no media-query engine, so
 * an absent or inert matchMedia leaves the drawer path in place.
 */
export function useRemoteDesktopSidebar(): boolean {
  const [desktop, setDesktop] = useState(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") return false;
    const query = window.matchMedia(REMOTE_DESKTOP_SIDEBAR_QUERY);
    return Boolean(query) && query.matches === true;
  });
  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") return;
    const query = window.matchMedia(REMOTE_DESKTOP_SIDEBAR_QUERY);
    if (!query || typeof query.addEventListener !== "function") return;
    setDesktop(query.matches === true);
    const onChange = (event: MediaQueryListEvent) => setDesktop(event.matches === true);
    query.addEventListener("change", onChange);
    return () => query.removeEventListener("change", onChange);
  }, []);
  return desktop;
}

function focusTerminalInput(): void {
  if (typeof document === "undefined") return;
  const sink = document.querySelector<HTMLTextAreaElement>(
    'textarea[data-testid="remote-terminal-input-sink"]'
  );
  sink?.focus({ preventScroll: true });
}

function record(value: unknown): UnknownRecord | null {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? (value as UnknownRecord)
    : null;
}

function records(value: unknown): UnknownRecord[] {
  return Array.isArray(value) ? value.map(record).filter((item): item is UnknownRecord => item !== null) : [];
}

function safeContextText(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const text = value.trim();
  if (!text) return null;
  if (/^(?:~[/\\]|[/\\]|[a-zA-Z]:[/\\]|file:)/.test(text)) return null;
  if (/(?:^|\s)(?:~[/\\]|[/\\](?:Users|Volumes|home|private|tmp|var|opt|etc)\b|[a-zA-Z]:[/\\])/.test(text)) {
    return null;
  }
  return text;
}

function publishableRemoteSessionId(id: string | null | undefined): string | null {
  if (!id || id.startsWith("standby:")) return null;
  return id;
}

function safeEpoch(value: unknown): string | number | null {
  if (typeof value === "number") return Number.isFinite(value) ? value : null;
  if (typeof value !== "string") return null;
  const text = value.trim();
  return text.length > 0 ? text : null;
}

function terminal(value: unknown): RemoteTerminalItem | null {
  const item = record(value);
  const sessionId = safeContextText(item?.sessionId);
  if (!item || !sessionId) return null;
  const givenName = safeContextText(item.tabName);
  return {
    sessionId,
    running: item.running !== false,
    daemonEpoch: safeEpoch(item.daemonEpoch ?? item.daemon_epoch),
    title: safeContextText(item.title ?? item.label),
    ...(givenName ? { givenName } : {}),
    workspaceId: safeContextText(item.workspaceId),
    worktreeLabel: safeContextText(item.worktreeLabel),
  };
}

function parseActivityState(value: unknown): "working" | "waiting" | "done" | undefined {
  if (value === "working" || value === "waiting" || value === "done") {
    return value;
  }
  return undefined;
}

function attentionRank(state?: "working" | "waiting" | "done"): number {
  if (state === "waiting") return 3;
  if (state === "done") return 2;
  if (state === "working") return 1;
  return 0;
}

function tabItem(value: unknown): RemoteTerminalTabInfo | null {
  const item = record(value);
  const id = safeContextText(item?.id ?? item?.tabId);
  const rawLabel = item?.label ?? item?.tabLabel ?? item?.title;
  const label = safeContextText(rawLabel) ?? "Terminal";
  if (!id) return null;
  const rawActivity = item?.activityState ?? item?.activity_state ?? item?.state;
  const activityState = parseActivityState(rawActivity);
  const explicitIdle = activityState === undefined && rawActivity === "idle";
  const agentType = safeContextText(item?.agentType ?? item?.agent_type) ?? undefined;
  const worktreeSlug = safeContextText(item?.worktreeSlug ?? item?.worktree_slug) ?? undefined;
  const worktreeLabel = safeContextText(item?.worktreeLabel ?? item?.worktree_label) ?? undefined;
  const sessionId = safeContextText(item?.sessionId ?? item?.session_id) ?? undefined;
  const daemonEpoch = safeEpoch(item?.daemonEpoch ?? item?.daemon_epoch);
  const providerSession = publishedTabProviderSession(item?.providerSession ?? item?.provider_session);
  const running = item?.running === false ? false : item?.running === true ? true : undefined;
  return {
    id,
    label,
    ...(activityState ? { activityState } : {}),
    ...(explicitIdle ? { explicitIdle: true } : {}),
    ...(agentType ? { agentType } : {}),
    ...(worktreeSlug ? { worktreeSlug } : {}),
    ...(worktreeLabel ? { worktreeLabel } : {}),
    ...(sessionId ? { sessionId } : {}),
    ...(daemonEpoch !== null ? { daemonEpoch } : {}),
    ...(running !== undefined ? { running } : {}),
    ...(providerSession ? { providerSession } : {}),
  };
}

function publishedTabProviderSession(value: unknown): RemoteTerminalTabInfo["providerSession"] {
  const item = record(value);
  if (!item) return undefined;
  const key = item.key === "session_id" || item.key === "conversation_id" ? item.key : null;
  if (typeof item.id !== "string") return undefined;
  const id = item.id.trim();
  if (!key || id.length === 0 || id.length > 128) return undefined;
  for (const char of id) {
    const code = char.charCodeAt(0);
    if (code <= 0x1f || code === 0x7f) return undefined;
  }
  const transcriptPath = typeof item.transcriptPath === "string"
    ? item.transcriptPath
    : typeof item.transcript_path === "string"
      ? item.transcript_path
      : undefined;
  const launcher = item.launcher === "mhc" ? "mhc" as const : undefined;
  return {
    key,
    id,
    ...(transcriptPath ? { transcriptPath } : {}),
    ...(launcher ? { launcher } : {}),
  };
}

function tabItems(value: unknown): RemoteTerminalTabInfo[] {
  return Array.isArray(value)
    ? value.map(tabItem).filter((item): item is RemoteTerminalTabInfo => item !== null)
    : [];
}

function contextOption(value: unknown, fallbackWorkspaceId: string | null): RemoteContextOption | null {
  const item = record(value);
  if (!item) return null;
  const workspaceId = safeContextText(item.workspaceId) ?? fallbackWorkspaceId;
  if (!workspaceId) return null;
  const worktreeSlug = safeContextText(item.worktreeSlug ?? item.slug);
  const worktreeLabel = safeContextText(item.worktreeLabel ?? item.label ?? item.branch);
  const tabId = safeContextText(item.tabId ?? item.tab_id);
  const sessionId = safeContextText(item.sessionId ?? item.session_id);
  const attention = parseActivityState(item.attention ?? item.activityState ?? item.activity_state);
  return {
    workspaceId,
    worktreeSlug,
    worktreeLabel: worktreeLabel ?? worktreeSlug,
    ...(tabId ? { tabId } : {}),
    ...(sessionId ? { sessionId } : {}),
    ...(attention ? { attention } : {}),
  };
}

function appendOption(options: RemoteContextOption[], option: RemoteContextOption | null) {
  if (!option) return;
  const key = `${option.workspaceId}\u0000${option.worktreeSlug ?? ""}\u0000${option.worktreeLabel ?? ""}`;
  const existing = options.find((candidate) =>
    `${candidate.workspaceId}\u0000${candidate.worktreeSlug ?? ""}\u0000${candidate.worktreeLabel ?? ""}` === key
  );
  if (!existing) {
    options.push(option);
  } else if (option.attention && (!existing.attention || attentionRank(option.attention) > attentionRank(existing.attention))) {
    existing.attention = option.attention;
  }
}

function optionFromGitWorktree(value: unknown, workspaceId: string): RemoteContextOption | null {
  const item = record(value);
  if (!item) return null;

  const explicitSlug = safeContextText(item.worktreeSlug ?? item.slug);
  const explicitLabel = safeContextText(item.worktreeLabel ?? item.label);
  const attention = parseActivityState(item.attention ?? item.activityState ?? item.activity_state);
  if (explicitSlug || explicitLabel) {
    return {
      workspaceId,
      worktreeSlug: explicitSlug,
      worktreeLabel: explicitLabel ?? explicitSlug,
      ...(attention ? { attention } : {}),
    };
  }

  const branch = safeContextText(item.branch)?.replace(/^refs\/heads\//, "") ?? null;
  if (!branch) return { workspaceId, worktreeSlug: null, worktreeLabel: null, ...(attention ? { attention } : {}) };
  // Managed branches are `<prefix>/<workspace>/<slug>` with the Ferryx or legacy Orca prefix.
  const managed = ["ferryx", "orca"].map((root) => `${root}/${workspaceId}/`).find((prefix) => branch.startsWith(prefix));
  const slug = managed ? branch.slice(managed.length) : null;
  return {
    workspaceId,
    worktreeSlug: safeContextText(slug),
    worktreeLabel: safeContextText(slug ?? branch),
    ...(attention ? { attention } : {}),
  };
}

/**
 * Accepts the current typed contract plus older state shapes. Explicit active
 * terminal fields always win. A legacy sessions array is used only when it has
 * exactly one entry; ambiguous/malformed arrays never become a session switcher.
 */
export function normalizeRemoteWorkspaceState(value: unknown): RemoteWorkspaceModel {
  const state = record(value) ?? {};
  const declaredContext =
    record(state.activeContext) ??
    record(state.activeSelection) ??
    record(state.selection) ??
    {};

  const workspaceId = safeContextText(
    declaredContext.workspaceId ?? state.activeWorkspaceId ?? state.workspaceId,
  );
  const worktreeSlug = safeContextText(
    declaredContext.worktreeSlug ?? declaredContext.slug ?? state.activeWorktreeSlug,
  );
  const worktreeLabel = safeContextText(
    declaredContext.worktreeLabel ?? declaredContext.label ?? state.activeWorktreeLabel,
  );

  const sessionRows = records(state.sessions);
  const hasExplicitTerminalDeclaration =
    "activeTerminal" in declaredContext ||
    "terminal" in declaredContext ||
    "activeTerminal" in state ||
    "focusedTerminal" in state;
  const explicitTerminal =
    terminal(declaredContext.activeTerminal) ??
    terminal(declaredContext.terminal) ??
    terminal(state.activeTerminal) ??
    terminal(state.focusedTerminal);
  const declaredSessionId = safeContextText(
    declaredContext.sessionId ?? state.activeSessionId ?? state.focusedSessionId,
  );
  const selectableSessionId = publishableRemoteSessionId(declaredSessionId);
  const terminalTabs = tabItems(
    declaredContext.terminalTabs ?? declaredContext.tabs ?? state.terminalTabs ?? state.tabs,
  );
  const activeTabId = safeContextText(
    declaredContext.tabId ?? declaredContext.activeTabId ?? state.activeTabId ?? state.tabId,
  );
  const declaredTab = selectableSessionId
    ? terminalTabs.find((tab) => tab.sessionId === selectableSessionId)
    : undefined;
  const declaredSession: RemoteTerminalItem | null = selectableSessionId
    ? terminal(sessionRows.find((item) => item.sessionId === selectableSessionId)) ?? {
        sessionId: selectableSessionId,
        running: declaredTab?.running === false ? false : true,
      }
    : null;
  const focusedPublishedTab = !selectableSessionId && activeTabId
    ? terminalTabs.find((tab) => tab.id === activeTabId)
    : undefined;
  const focusedPublishedSessionId = publishableRemoteSessionId(focusedPublishedTab?.sessionId);
  const focusedPublishedTerminal: RemoteTerminalItem | null = focusedPublishedSessionId
    ? {
        sessionId: focusedPublishedSessionId,
        running: focusedPublishedTab?.running !== false,
      }
    : null;
  const legacySingleSession =
    !hasExplicitTerminalDeclaration && sessionRows.length === 1 ? terminal(sessionRows[0]) : null;
  const activeTerminal = explicitTerminal ?? declaredSession ?? focusedPublishedTerminal ?? legacySingleSession;
  const declaredEpoch =
    activeTerminal?.daemonEpoch ?? safeEpoch(declaredContext.daemonEpoch ?? state.daemonEpoch);
  const activeWorkspaceId = workspaceId ?? safeContextText(activeTerminal?.workspaceId);
  const activeWorktreeSlug = worktreeSlug;
  const activeWorktreeLabel =
    worktreeLabel ?? safeContextText(activeTerminal?.worktreeLabel) ?? activeWorktreeSlug;

  const options: RemoteContextOption[] = [];
  for (const item of records(state.contexts ?? state.contextOptions ?? state.selections)) {
    appendOption(options, contextOption(item, null));
  }

  const projectRows = records(state.projects ?? state.workspaces);
  for (const project of projectRows) {
    const projectId = safeContextText(project.workspaceId ?? project.id);
    if (!projectId) continue;
    const projectWorktrees = records(project.worktrees ?? project.contexts);
    if (projectWorktrees.length === 0) {
      appendOption(options, { workspaceId: projectId, worktreeSlug: null, worktreeLabel: null });
      continue;
    }
    for (const item of projectWorktrees) appendOption(options, contextOption(item, projectId));
  }

  if (activeWorkspaceId) {
    for (const item of records(state.worktrees)) {
      appendOption(options, optionFromGitWorktree(item, activeWorkspaceId));
    }
    appendOption(options, {
      workspaceId: activeWorkspaceId,
      worktreeSlug: activeWorktreeSlug,
      worktreeLabel: activeWorktreeLabel,
    });
  }

  for (const project of projectRows) {
    const projectId = safeContextText(project.workspaceId ?? project.id);
    if (!projectId?.startsWith("ssh:")) continue;
    const sessions = sessionRows.map(terminal)
      .filter((session) => session?.workspaceId === projectId);
    sessions.forEach((session, index) => {
      if (!session) return;
      options.push({
        workspaceId: projectId,
        worktreeSlug: null,
        worktreeLabel: session.worktreeLabel ?? null,
        sessionId: session.sessionId,
        sessionLabel: session.givenName ?? session.title ?? `Terminal ${index + 1}`,
        ...(session.givenName ? { givenName: session.givenName } : {}),
        ...(hasOwnName(session, session.worktreeLabel) ? {} : { unnamed: true as const }),
      });
    });
  }

  const sessionAttention: RemoteSessionAttention[] = [];
  for (const item of records(state.sessionAttention)) {
    const sessionId = safeContextText(item.backendSessionId);
    const entryWorkspaceId = safeContextText(item.workspaceId);
    const entryState = parseActivityState(item.state);
    if (!sessionId || !entryWorkspaceId || (entryState !== "waiting" && entryState !== "done")) continue;
    sessionAttention.push({
      sessionId,
      workspaceId: entryWorkspaceId,
      worktreeSlug: safeContextText(item.worktreeSlug),
      state: entryState,
      agentType: safeContextText(item.agentType),
    });
  }

  return {
    context: {
      workspaceId: activeWorkspaceId,
      worktreeSlug: activeWorktreeSlug,
      worktreeLabel: activeWorktreeLabel,
      activeTerminal,
      activeTabId,
      terminalTabs,
      daemonEpoch: declaredEpoch,
    },
    options,
    ...(sessionAttention.length > 0 ? { sessionAttention } : {}),
  };
}

export function contextName(context: Pick<RemoteContext, "workspaceId" | "worktreeLabel" | "worktreeSlug">) {
  const workspace = context.workspaceId ?? "No workspace selected";
  const worktree = context.worktreeLabel ?? context.worktreeSlug;
  // An SSH-host project id is an opaque hash; its root label is the project folder name.
  if (worktree && context.workspaceId?.startsWith("ssh:")) return worktree;
  return worktree ? `${workspace} / ${worktree}` : workspace;
}

/**
 * The workspace as a person reads it, or null when its id is an opaque handle (an SSH-host
 * project's `ssh:<hash>`, a paired daemon's `daemon:<id>`, a project registered over the gateway,
 * `project-<hash>`): those are named by their checkout.
 */
export function workspaceDisplayLabel(workspaceId: string | null | undefined): string | null {
  const id = workspaceId?.trim();
  if (!id || id.startsWith("ssh:") || id.startsWith("daemon:") || /^project-[0-9a-f]{32}$/.test(id)) return null;
  return id;
}

export function getRemoteDocumentTitle(model: RemoteWorkspaceModel): string {
  if (!model.context.activeTerminal && (!model.context.terminalTabs || model.context.terminalTabs.length === 0)) {
    return "Ferryx";
  }
  const activeTab = model.context.terminalTabs?.find(
    (tab) => tab.id === model.context.activeTabId,
  );
  const title =
    activeTab?.label ??
    model.context.activeTerminal?.title ??
    model.context.terminalTabs?.[0]?.label ??
    (model.context.activeTerminal ? "Terminal" : null);

  return title ? `${title} - Ferryx` : "Ferryx";
}


/** The remote supervisor view the sidebar's Supervisor tab shows: the shared panel. */
export type RemoteSidebarSupervisor = { readonly content: ReactNode };

/** A horizontal swipe at least this far to the right on a session row starts dictation to it. */
export const SWIPE_DICTATE_THRESHOLD_PX = 64;
/** Movement under this is still a tap; past it a mostly vertical gesture is a scroll. */
const SWIPE_SLOP_PX = 8;

export type SwipeDecision = "pending" | "dictate" | "scroll";

/** A mostly vertical drag is a scroll and never dictates; a rightward drag past 64 px does. */
export function classifySwipe(dx: number, dy: number): SwipeDecision {
  const across = Math.abs(dx);
  const along = Math.abs(dy);
  if (along > across) return along >= SWIPE_SLOP_PX ? "scroll" : "pending";
  return dx >= SWIPE_DICTATE_THRESHOLD_PX ? "dictate" : "pending";
}

type SwipeTrack = { pointerId: number; x: number; y: number; decided: boolean };

/** Pointer handlers for one row; `consumeClick` swallows the click that ends a swipe. */
export function useSwipeToDictate(onDictate: () => void) {
  const trackRef = useRef<SwipeTrack | null>(null);
  const swipedRef = useRef(false);
  const onDictateRef = useRef(onDictate);
  onDictateRef.current = onDictate;
  const reset = useCallback(() => {
    trackRef.current = null;
  }, []);
  const onPointerDown = useCallback((event: React.PointerEvent) => {
    if (event.button !== 0 && event.pointerType === "mouse") return;
    swipedRef.current = false;
    trackRef.current = { pointerId: event.pointerId, x: event.clientX, y: event.clientY, decided: false };
  }, []);
  const onPointerMove = useCallback((event: React.PointerEvent) => {
    const track = trackRef.current;
    if (!track || track.decided || track.pointerId !== event.pointerId) return;
    const decision = classifySwipe(event.clientX - track.x, event.clientY - track.y);
    if (decision === "pending") return;
    track.decided = true;
    if (decision === "dictate") {
      swipedRef.current = true;
      onDictateRef.current();
    }
  }, []);
  const consumeClick = useCallback(() => {
    const swiped = swipedRef.current;
    swipedRef.current = false;
    return swiped;
  }, []);
  return {
    handlers: { onPointerDown, onPointerMove, onPointerUp: reset, onPointerCancel: reset },
    consumeClick,
  };
}

export type RemoteSessionRowProps = {
  readonly sessionId: string;
  readonly title: string | null | undefined;
  readonly activity?: SessionPreviewSource | null;
  readonly summariesEnabled?: boolean;
  readonly active?: boolean;
  readonly onSelect?: () => void;
  readonly onDictate: () => void;
};

/**
 * One session row: its title, the shared preview line (which skips a preview that repeats the
 * title), and a microphone action. Swiping the row right dictates to that session as well.
 */
export function RemoteSessionRow({
  sessionId,
  title,
  activity = null,
  summariesEnabled = false,
  active = false,
  onSelect,
  onDictate,
}: RemoteSessionRowProps) {
  const label = safeContextText(title) ?? "Terminal";
  const swipe = useSwipeToDictate(onDictate);
  return (
    <div
      data-testid={`remote-session-row-${sessionId}`}
      data-active={active ? "true" : undefined}
      {...swipe.handlers}
      style={{ touchAction: "pan-y" }}
      className={cn(
        "flex min-h-11 items-center gap-1 rounded-lg px-1 transition-colors",
        active ? "bg-chat-surface-raised" : "hover:bg-chat-surface-hover",
      )}
    >
      <button
        type="button"
        onClick={() => {
          if (swipe.consumeClick()) return;
          onSelect?.();
        }}
        className="flex min-h-11 min-w-0 flex-1 flex-col justify-center rounded-md px-2 py-1 text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
      >
        <span className="truncate text-sm text-chat-foreground">{label}</span>
        <SessionPreviewLine title={label} activity={activity} summariesEnabled={summariesEnabled} />
      </button>
      <button
        type="button"
        data-testid={`remote-session-dictate-${sessionId}`}
        aria-label={`Dictate to ${label}`}
        title={`Dictate to ${label}`}
        onClick={onDictate}
        className="flex size-11 shrink-0 items-center justify-center rounded-full text-chat-foreground-secondary transition-colors hover:text-chat-foreground active:bg-chat-surface-raised focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
      >
        <Mic aria-hidden="true" className="size-5" />
      </button>
    </div>
  );
}

/** Swipe-to-dictate session rows and their voice sheet; absent leaves the list unchanged. */
export type RemoteSessionVoice = {
  /** Posts one scheduled send to `referenceChatRoute(sessionId, "submit")`. */
  readonly submit: DictationSubmit;
  readonly activityOf?: (sessionId: string) => SessionPreviewSource | null | undefined;
  readonly summariesEnabled?: boolean;
  readonly hostStt?: HostSttOption | null;
};

type RemoteWorkspaceMirrorProps = {
  model: RemoteWorkspaceModel;
  pending: RemoteContextOption | null;
  selectorOpen: boolean;
  onSelectorOpenChange: (open: boolean) => void;
  onOpenHosts?: () => void;
  /** Account mode: replaces the host (machine) action with a neutral account sign-out. Not shown
   * inline on the phone home, where the Account sheet owns sign-out. */
  onSignOut?: () => void;
  onSelect: (option: RemoteContextOption) => void;
  onCreateTerminal?: () => void;
  onCreateWorktree?: () => void;
  /** Phone home rows: Delete on managed worktrees; absent hides it. */
  onDeleteWorktree?: (target: RemoteSidebarTarget) => void;
  /** Phone home: lane lifecycle, agent state reset and project menu. */
  worktreeActions?: RemoteWorktreeRowActions;
  /** Phone: the no-terminal state offers a way back to the chat view. */
  onBackToChat?: () => void;
  creationError?: string | null;
  /** Machine that owns model.context; account options from other machines are never current. */
  activeMachineId?: string | null;
  /** Each machine's sidebar as its desktop publishes it, one section per machine. */
  sidebarSections?: readonly RemoteSidebarSection[];
  /** Re-probes one machine whose sidebar section is offline or errored; absent hides Retry. */
  onRetrySection?: (machineId: string) => void;
  /** Opens the connection details for a machine whose worktree read stalled. */
  onViewConnectionDetails?: (machineId: string) => void;
  /** Session rows with swipe-to-dictate and preview lines; absent hides them. */
  sessionVoice?: RemoteSessionVoice;
  /** Account mode: the Supervisor tab's content; absent hides the tab. */
  supervisor?: RemoteSidebarSupervisor;
  onSidebarViewChange?: (view: SidebarViewId) => void;
  /** Switches the sidebar view from outside (a decision deep link opens the Supervisor tab);
   * `nonce` lets the same view be requested again after the person left it. */
  requestedView?: { readonly view: SidebarViewId; readonly nonce: number } | null;
  /** Inventory loading/offline/error rows, rendered above the tree. */
  pickerStatus?: ReactNode;
  /** Override whether New terminal is enabled (e.g. when a filtered account computer is targeted). */
  canCreateTerminal?: boolean;
  /** Notified when the user switches the touch Worktrees host filter chip. */
  onSelectedMachineChange?: (machineId: string | "all") => void;
  /** Phone home: starts a new chat directly inside the chosen worktree. */
  onNewChatInWorktree?: (option: RemoteContextOption) => void;
  /** Phone home: search & machine filter owned by the top-right header popover. */
  externalFilter?: {
    readonly query: string;
    readonly selectedMachineId: string | "all";
  };
  /**
   * Phone home only: render the sidebar as a full-width page body instead of a drawer, without
   * the view tabs, terminal tab strip or close control. `children` is ignored.
   */
  inline?: boolean;
  /** The terminal tab strip above the body; a phone shows it only beside the terminal, where the
   * top bar's session switcher would otherwise be the only way between panes. */
  showTabStrip?: boolean;
  /** The shared layout's panes, for the strip's order and names. */
  sharedPanes?: readonly SharedTabPane[];
  children?: ReactNode;
};

/** The sidebar inventory exactly as RemoteWorkspaceMirror builds it, so callers outside
 * the component (swipe navigation) reason over the same rendered sequence. */
export function mirrorInventory(
  model: RemoteWorkspaceModel,
  activeMachineId: string | null,
): RemoteInventoryModel {
  return buildRemoteInventory({
    options: model.options,
    panes: model.context.terminalTabs ?? [],
    context: {
      workspaceId: model.context.workspaceId,
      worktreeSlug: model.context.worktreeSlug,
      worktreeLabel: model.context.worktreeLabel,
      activeTabId: model.context.activeTabId ?? null,
      activeSessionId: model.context.activeTerminal?.sessionId ?? null,
      daemonEpoch: model.context.activeTerminal?.daemonEpoch ?? model.context.daemonEpoch ?? null,
    },
    activeMachineId,
  });
}

/** Tab rows in the exact order the tablist renders them: grouped entries first, then
 * orphan panes. Ordinals, arrows, and swipes must all describe this sequence. */
export function renderedPaneOrder(inventory: RemoteInventoryModel): RemoteTerminalTabInfo[] {
  const order: RemoteTerminalTabInfo[] = [];
  for (const project of inventory.projects) {
    for (const worktree of project.worktrees) {
      for (const entry of worktree.entries) {
        if (entry.kind === "pane") order.push(entry.tab);
        else if (entry.kind === "session" && entry.pane) order.push(entry.pane);
      }
    }
  }
  order.push(...inventory.orphanPanes);
  return order;
}

/** Pure pane-to-option mapping behind the picker rows: a pane's own declared workspace and
 * slug win over the active context, undeclared fields inherit it, and daemonEpoch travels
 * only when the pane declares one. Extracted verbatim from the row click so the compact
 * session sheet can reuse it. */
export function paneSelectionOption(
  model: RemoteWorkspaceModel,
  tab: RemoteTerminalTabInfo,
): RemoteContextOption | null {
  const workspaceId = declaresOwnProperty(tab, "workspaceId")
    ? tab.workspaceId ?? null
    : model.context.workspaceId;
  if (!workspaceId) return null;
  const declaredSlug = declaresOwnProperty(tab, "worktreeSlug");
  const worktreeSlug = declaredSlug ? tab.worktreeSlug ?? null : model.context.worktreeSlug;
  const worktreeLabel = declaredSlug
    ? tab.worktreeLabel ?? worktreeSlug
    : tab.worktreeLabel ?? model.context.worktreeLabel;
  const worktreePath = declaresOwnProperty(tab, "worktreePath")
    ? tab.worktreePath ?? null
    : (!declaredSlug || worktreeSlug === model.context.worktreeSlug ? model.context.worktreePath ?? null : null);
  return {
    workspaceId,
    worktreeSlug,
    worktreeLabel,
    ...(worktreePath ? { worktreePath } : {}),
    tabId: tab.id,
    sessionId: tab.sessionId,
    ...(tab.daemonEpoch !== null && tab.daemonEpoch !== undefined
      ? { daemonEpoch: tab.daemonEpoch }
      : {}),
  };
}

/** The option a sidebar row selects: the inventory's own option for that worktree when one
 * exists (it carries the account machine), otherwise the row's identity. */
export function sidebarRowOption(model: RemoteWorkspaceModel, target: RemoteSidebarTarget): RemoteContextOption {
  const { node, project } = target;
  const accountMachines =
    model.options.some((option) => option.machineId !== undefined) ||
    (target.machineId !== "" && target.machineId !== "direct");
  const pairedOwner = node.workspaceId.startsWith("daemon:")
    ? project.members.find((m) => m.workspaceId === node.workspaceId && m.kind === "paired")?.machineId ?? null
    : null;
  const effectiveMachineId = pairedOwner ?? target.machineId;
  const nodePath = normalizeRemotePath(node.path);
  const rootNode = project.worktrees.find(
    (w) => w.workspaceId === node.workspaceId && w.worktreeSlug === null,
  );
  const rootPath = normalizeRemotePath(rootNode?.path);
  const isNonRootUnmanaged =
    node.worktreeSlug === null &&
    nodePath !== null &&
    rootPath !== null &&
    nodePath !== rootPath;

  const sameScope = (option: RemoteContextOption) =>
    !option.sessionId &&
    option.workspaceId === node.workspaceId &&
    option.worktreeSlug === node.worktreeSlug &&
    (!accountMachines || option.machineId === effectiveMachineId);

  if (node.worktreeSlug === null && nodePath) {
    const exactByPath = model.options.find(
      (option) => sameScope(option) && option.worktreePath && normalizeRemotePath(option.worktreePath) === nodePath,
    );
    if (exactByPath) return exactByPath;
    if (!isNonRootUnmanaged) {
      const rootKnown = model.options.find((option) => sameScope(option) && !option.worktreePath);
      if (rootKnown) return rootKnown;
    }
  } else {
    const known = model.options.find(sameScope);
    if (known) return known;
  }

  return {
    workspaceId: node.workspaceId,
    worktreeSlug: node.worktreeSlug,
    worktreeLabel: node.worktreeSlug ?? node.label,
    ...(isNonRootUnmanaged ? { worktreePath: node.path } : {}),
    ...(accountMachines ? { machineId: effectiveMachineId } : {}),
  };
}

/**
 * The same checkout under the paired machine that hosts it, for a row a machine lists through an
 * SSH project: that machine can start a terminal there, the one reaching it over SSH cannot. The
 * owner is the sidebar's `ownerMachineId` on the SSH member (never a hostname guess), and it is
 * used only while the owner's own section is loaded and online; the row is matched by its path.
 */
/**
 * The sidebar lists a session under the folder it moved to, but its machine still files it under
 * the workspace and worktree it started in, and opening it looks it up there.
 */
function sessionScopeOption(
  row: RemoteContextOption,
  session: RemoteSidebarSessionTarget["session"],
  machineId: string,
): RemoteContextOption {
  const worktreeSlug = session.worktreeSlug ?? null;
  if (row.workspaceId === session.workspaceId && (row.worktreeSlug ?? null) === worktreeSlug) return row;
  return {
    workspaceId: session.workspaceId,
    worktreeSlug,
    worktreeLabel: session.worktreeLabel ?? worktreeSlug,
    ...(row.machineId !== undefined ? { machineId } : {}),
  };
}

/** The option that opens one session a sidebar row lists; a plain shell opens in the terminal. */
export function sidebarSessionOption(
  model: RemoteWorkspaceModel,
  sections: Parameters<typeof sshOwnerTarget>[0],
  target: RemoteSidebarSessionTarget,
): RemoteContextOption {
  const { session, node } = target;
  const owned = sshOwnerTarget(sections, target.machineId, node.workspaceId, node.worktreeSlug, node.path);
  const baseOption = sidebarRowOption(model, owned ?? target);
  if (owned && owned.machineId !== target.machineId) {
    const ownerSection = sections.find((section) => section.machineId === owned.machineId);
    const ownerNodePath = normalizeRemotePath(owned.node.path);
    const ownerCandidates = (ownerSection?.sessions ?? []).filter((entry) => {
      if (!isListedPane(entry)) return false;
      if (
        entry.workspaceId === owned.node.workspaceId &&
        (entry.worktreeSlug ?? null) === (owned.node.worktreeSlug ?? null)
      ) {
        if (owned.node.worktreeSlug !== null || !ownerNodePath) return true;
        return !entry.cwd || isPathWithinWorktree(entry.cwd, ownerNodePath);
      }
      if (ownerNodePath && entry.cwd) {
        return isPathWithinWorktree(entry.cwd, ownerNodePath);
      }
      return false;
    });
    const wantAgent = session.agentType?.trim().toLowerCase() ?? "";
    const matched =
      (session.providerSessionId
        ? ownerCandidates.find((entry) => entry.providerSessionId === session.providerSessionId)
        : undefined) ??
      ownerCandidates.find((entry) => entry.sessionId === session.sessionId) ??
      (wantAgent
        ? (() => {
            const sameAgent = ownerCandidates.filter(
              (entry) => (entry.agentType ?? "").trim().toLowerCase() === wantAgent,
            );
            if (sameAgent.length === 1) return sameAgent[0];
            if (session.title) {
              const sameTitle = sameAgent.filter((entry) => entry.title === session.title);
              if (sameTitle.length === 1) return sameTitle[0];
            }
            return undefined;
          })()
        : ownerCandidates.length === 1 && !ownerCandidates[0]!.agentType?.trim()
          ? ownerCandidates[0]
          : undefined);
    const { sessionId: _dropSid, daemonEpoch: _dropEpoch, ...cleanBase } = baseOption;
    if (matched) {
      return {
        ...sessionScopeOption(cleanBase, matched, owned.machineId),
        sessionId: matched.sessionId,
        ...(matched.daemonEpoch ? { daemonEpoch: matched.daemonEpoch } : {}),
        ...(matched.agentType?.trim() ? { agentType: matched.agentType } : { preferTerminal: true }),
      };
    }
    return {
      ...cleanBase,
      ...(session.agentType?.trim() ? { agentType: session.agentType } : { preferTerminal: true }),
    };
  }
  return {
    ...sessionScopeOption(baseOption, session, target.machineId),
    sessionId: session.sessionId,
    ...(session.daemonEpoch ? { daemonEpoch: session.daemonEpoch } : {}),
    ...(session.agentType?.trim() ? { agentType: session.agentType } : { preferTerminal: true }),
  };
}

export function sshOwnerTarget(
  sections: readonly RemoteSidebarSection[],
  sectionMachineId: string,
  workspaceId: string,
  worktreeSlug: string | null,
  worktreePath?: string | null,
): RemoteSidebarTarget | null {
  const section = sections.find((candidate) => candidate.machineId === sectionMachineId);
  const project = section?.model?.projects.find((candidate) =>
    candidate.members.some((member) => member.workspaceId === workspaceId));
  const member = project?.members.find((candidate) => candidate.workspaceId === workspaceId);
  const ownerMachineId = member?.kind === "ssh" ? (member as { ownerMachineId?: unknown }).ownerMachineId : null;
  if (typeof ownerMachineId !== "string" || ownerMachineId === sectionMachineId) return null;
  const owner = sections.find((candidate) => candidate.machineId === ownerMachineId);
  if (!owner?.model || owner.state !== "ok") return null;
  const sourceNode = project?.worktrees.find((node) =>
    node.workspaceId === workspaceId && (node.worktreeSlug ?? null) === (worktreeSlug ?? null)
    && (!worktreePath || normalizeRemotePath(node.path) === normalizeRemotePath(worktreePath)));
  const path = normalizeRemotePath(worktreePath ?? sourceNode?.path);
  if (!path) return null;
  for (const ownerProject of owner.model.projects) {
    const node = ownerProject.worktrees.find((candidate) => normalizeRemotePath(candidate.path) === path);
    if (node) return { machineId: ownerMachineId, project: ownerProject, node };
  }
  return null;
}

const PHONE_ACTION =
  "flex h-11 shrink-0 items-center gap-1.5 rounded-lg bg-chat-surface-raised px-3 text-sm font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50";

export const RemoteWorkspaceMirror: React.FC<RemoteWorkspaceMirrorProps> = ({
  model,
  pending,
  selectorOpen,
  onSelectorOpenChange,
  onOpenHosts,
  onSignOut,
  onSelect,
  onCreateTerminal,
  onCreateWorktree,
  onDeleteWorktree,
  worktreeActions,
  onBackToChat,
  creationError,
  activeMachineId = null,
  sidebarSections = [],
  onRetrySection,
  onViewConnectionDetails,
  sessionVoice,
  onSelectedMachineChange,
  onNewChatInWorktree,
  externalFilter,
  canCreateTerminal,
  supervisor,
  onSidebarViewChange,
  requestedView = null,
  pickerStatus,
  inline = false,
  showTabStrip = true,
  sharedPanes,
  children,
}) => {
  const desktopSidebar = useRemoteDesktopSidebar();
  const paneTabs = model.context.terminalTabs ?? [];
  const inventory = useMemo(() => mirrorInventory(model, activeMachineId), [activeMachineId, model]);
  const tabs = useMemo(
    () => stripTabs(inventory, model.context.activeTabId ?? null, {
      sharedPanes,
      workspaceId: model.context.workspaceId,
      worktreeSlug: model.context.worktreeSlug,
      worktreeLabel: model.context.worktreeLabel,
      activeMachineId,
      activeSessionId: model.context.activeTerminal?.sessionId ?? null,
    }),
    [activeMachineId, inventory, model.context, sharedPanes],
  );

  // A session that moved folders opens in its own worktree, so its option does not name the row
  // that was tapped; "Opening…" belongs on that row.
  const [tappedSession, setTappedSession] = useState<{ sessionId: string; row: RemoteSidebarPending } | null>(null);
  const sidebarPending: RemoteSidebarPending | null = !pending
    ? null
    : pending.sessionId && pending.sessionId === tappedSession?.sessionId
      ? tappedSession.row
      : { machineId: pending.machineId ?? null, workspaceId: pending.workspaceId, worktreeSlug: pending.worktreeSlug };
  const selectOption = (option: RemoteContextOption) => {
    onSelect(option);
    focusTerminalInput();
  };
  const selectTab = (tab: RemoteStripTab) => {
    const option = tab.pane ? paneSelectionOption(model, tab.pane) : tab.option;
    if (option) selectOption(option);
  };

  // The Supervisor panel is the wide sidebar's default view whenever it is offered.
  const [chosenView, setView] = useState<SidebarViewId | null>(null);
  const view: SidebarViewId = chosenView ?? (supervisor ? "supervisor" : "worktrees");
  useEffect(() => {
    if (!selectorOpen && !desktopSidebar) setView(null);
  }, [desktopSidebar, selectorOpen]);
  const changeView = (next: SidebarViewId) => {
    setView(next);
    onSidebarViewChange?.(next);
  };
  const requestedNonce = requestedView?.nonce;
  useEffect(() => {
    if (!requestedView || !desktopSidebar) return;
    if (requestedView.view === "supervisor" && !supervisor) return;
    setView(requestedView.view);
    onSidebarViewChange?.(requestedView.view);
    // eslint-disable-next-line react-hooks/exhaustive-deps -- keyed by the request nonce; callback identity must not replay it
  }, [requestedNonce, desktopSidebar]);

  // The phone drawer is worktrees only: the phone home owns the one Supervisor panel.
  const phoneDrawer = !inline && !desktopSidebar;
  const drawerRef = useRef<HTMLDivElement | null>(null);
  const drawerBackdropRef = useRef<HTMLButtonElement | null>(null);
  const drawerOpen = phoneDrawer && selectorOpen;
  useOverlayHistory(drawerOpen, () => onSelectorOpenChange(false));
  // Swipe left to dismiss. The drawer unmounts on close with no exit animation, so the hook slides
  // it out from where the finger left it and closes once it is off screen.
  const { handlers: drawerDragHandlers } = useDragDismiss({
    axis: "x-left",
    panelRef: drawerRef,
    backdropRef: drawerBackdropRef,
    active: drawerOpen,
    deferDismiss: true,
    onDismiss: () => onSelectorOpenChange(false),
  });
  useEffect(() => {
    if (!drawerOpen) return;
    const previous = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    drawerRef.current?.querySelector<HTMLElement>("button, input, [tabindex]:not([tabindex='-1'])")?.focus();
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") onSelectorOpenChange(false);
    };
    window.addEventListener("keydown", onKey, true);
    return () => {
      window.removeEventListener("keydown", onKey, true);
      if (previous?.isConnected) previous.focus();
    };
  }, [drawerOpen, onSelectorOpenChange]);
  const trapTab = (event: React.KeyboardEvent<HTMLDivElement>) => {
    if (event.key !== "Tab") return;
    const focusables = Array.from(drawerRef.current?.querySelectorAll<HTMLElement>("button:not(:disabled), input:not(:disabled), [tabindex]:not([tabindex='-1'])") ?? []);
    if (focusables.length === 0) return;
    const first = focusables[0];
    const last = focusables[focusables.length - 1];
    if (event.shiftKey && document.activeElement === first) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first.focus();
    }
  };

  const voiceSessions = useMemo<VoiceTargetSession[]>(() => {
    if (!sessionVoice) return [];
    const seen = new Set<string>();
    const rows: VoiceTargetSession[] = [];
    for (const tab of paneTabs) {
      const sessionId = publishableRemoteSessionId(tab.sessionId);
      if (!sessionId || seen.has(sessionId) || tab.running === false) continue;
      seen.add(sessionId);
      rows.push({ sessionId, label: safeContextText(tab.label) ?? "Terminal" });
    }
    return rows;
  }, [paneTabs, sessionVoice]);
  const [dictateSessionId, setDictateSessionId] = useState<string | null>(null);
  const activeSessionId = model.context.activeTerminal?.sessionId ?? null;
  const sessionRows = sessionVoice && voiceSessions.length > 0 ? (
    <ul data-testid="remote-session-rows" aria-label="Sessions" className="m-0 flex shrink-0 list-none flex-col gap-0.5 border-b border-chat-border px-2 py-2">
      {voiceSessions.map((session) => {
        const tab = paneTabs.find((candidate) => candidate.sessionId === session.sessionId);
        return (
          <li key={session.sessionId}>
            <RemoteSessionRow
              sessionId={session.sessionId}
              title={session.label}
              activity={sessionVoice.activityOf?.(session.sessionId) ?? null}
              summariesEnabled={sessionVoice.summariesEnabled === true}
              active={session.sessionId === activeSessionId}
              onSelect={() => {
                const option = tab ? paneSelectionOption(model, tab) : null;
                if (option) selectOption(option);
              }}
              onDictate={() => setDictateSessionId(session.sessionId)}
            />
          </li>
        );
      })}
    </ul>
  ) : null;
  const voiceSheet = sessionVoice ? (
    <MultiTargetVoiceSheet
      key={dictateSessionId ?? "closed"}
      open={dictateSessionId !== null}
      onOpenChange={(open) => {
        if (!open) setDictateSessionId(null);
      }}
      sessions={voiceSessions}
      initialSessionIds={dictateSessionId ? [dictateSessionId] : []}
      submit={sessionVoice.submit}
      autoStart
      hostStt={sessionVoice.hostStt ?? null}
    />
  ) : null;

  const sidebarEmpty = sidebarSections.length === 0;
  const busyTab = pending?.sessionId ? tabs.find((tab) => tab.sessionId === pending.sessionId)?.key ?? null : null;
  const createDisabled = pending !== null || !(canCreateTerminal ?? Boolean(model.context.workspaceId));

  const sidebarBody = (
    <>
      {inline || desktopSidebar ? null : (
        <div className="flex h-12 shrink-0 items-center justify-end px-1">
          <IconButton label="Close worktree list" size="touch" onClick={() => onSelectorOpenChange(false)}>
            <X className="size-4" aria-hidden="true" />
          </IconButton>
        </div>
      )}
      {sessionRows}
      <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
        <RemoteSidebar
          sections={sidebarSections}
          density={desktopSidebar ? "compact" : "touch"}
          groupedTouch={inline && !desktopSidebar}
          pending={sidebarPending}
          onSelect={(target) => {
            onSelectorOpenChange(false);
            const owned = sidebarSections
              ? sshOwnerTarget(sidebarSections, target.machineId, target.node.workspaceId, target.node.worktreeSlug, target.node.path)
              : null;
            selectOption(sidebarRowOption(model, owned ?? target));
          }}
          onSelectSession={(target) => {
            onSelectorOpenChange(false);
            const option = sidebarSessionOption(model, sidebarSections ?? [], target);
            const { machineId, node } = target;
            setTappedSession(option.sessionId
              ? { sessionId: option.sessionId, row: { machineId, workspaceId: node.workspaceId, worktreeSlug: node.worktreeSlug, worktreePath: node.path } }
              : null);
            selectOption(option);
          }}
          {...(onNewChatInWorktree ? {
            onNewChat: (target) => {
              onSelectorOpenChange(false);
              const owned = sidebarSections
                ? sshOwnerTarget(sidebarSections, target.machineId, target.node.workspaceId, target.node.worktreeSlug, target.node.path)
                : null;
              onNewChatInWorktree(sidebarRowOption(model, owned ?? target));
            },
          } : {})}
          view={inline || phoneDrawer ? "worktrees" : view}
          {...(inline || phoneDrawer ? {} : { onViewChange: changeView })}
          {...(supervisor && !inline && !phoneDrawer ? { supervisor } : {})}
          {...(onRetrySection ? { onRetrySection } : {})}
          {...(inline && onDeleteWorktree ? { onDeleteWorktree } : {})}
          {...(inline && worktreeActions ? { worktreeActions } : {})}
          {...(onViewConnectionDetails ? { onViewConnectionDetails } : {})}
          {...(onSelectedMachineChange ? { onSelectedMachineChange } : {})}
          {...(externalFilter ? { externalFilter } : {})}
          status={pickerStatus}
        />
        {sidebarEmpty && !pickerStatus ? (
          desktopSidebar ? (
            <p className="px-2 py-6 text-center text-[11px] text-muted-foreground">No selectable desktop worktrees are available.</p>
          ) : (
            <div data-testid="remote-worktrees-empty" className="flex flex-col items-center gap-3 px-4 py-8 text-center">
              <p className="text-sm text-chat-foreground-secondary">No worktrees to open yet. Open Ferryx on your computer to list its projects.</p>
              {onCreateTerminal ? (
                <button type="button" disabled={createDisabled} onClick={onCreateTerminal} className={PHONE_ACTION}>
                  <TerminalIcon className="size-4" aria-hidden="true" />
                  New terminal
                </button>
              ) : null}
            </div>
          )
        ) : null}
      </div>

      {desktopSidebar || inline ? null : (
        <div className="flex shrink-0 items-center justify-end gap-2 border-t border-chat-border px-3 py-2">
          {onOpenHosts && !onSignOut ? (
            <button type="button" onClick={onOpenHosts} className={cn(PHONE_ACTION, "mr-auto")}>
              <Server className="size-4" aria-hidden="true" />
              Computers
            </button>
          ) : null}
          {onCreateWorktree ? (
            <button type="button" disabled={createDisabled} onClick={onCreateWorktree} className={PHONE_ACTION}>
              <GitBranch className="size-4" aria-hidden="true" />
              New worktree
            </button>
          ) : null}
        </div>
      )}
      {desktopSidebar ? (
      <div className="flex h-8 shrink-0 items-center justify-between gap-1 border-t border-worktree-sidebar-border px-1.5">
        {onSignOut ? (
          <IconButton label="Sign out" onClick={onSignOut}>
            <LogOut className="size-3.5" aria-hidden="true" />
          </IconButton>
        ) : onOpenHosts ? (
          <IconButton label="Machines" onClick={onOpenHosts}>
            <Server className="size-3.5" aria-hidden="true" />
          </IconButton>
        ) : (
          <span />
        )}
        <div className="flex items-center gap-1">
          {onCreateWorktree ? (
            <IconButton label="New worktree" disabled={createDisabled} onClick={onCreateWorktree}>
              <GitBranch className="size-3.5" aria-hidden="true" />
            </IconButton>
          ) : null}
        </div>
      </div>
      ) : null}
    </>
  );

  if (inline) {
    return (
      <div
        data-testid="remote-worktrees-inline"
        aria-label="Workspace context"
        role="region"
        className="flex min-h-0 min-w-0 flex-1 flex-col bg-chat-screen text-chat-foreground"
      >
        {sidebarBody}
        {creationError ? <p role="alert" className="shrink-0 px-3 py-2 text-sm text-chat-danger">{creationError}</p> : null}
        {voiceSheet}
      </div>
    );
  }

  return (
    <div className="relative flex min-h-0 min-w-0 flex-1 overflow-hidden bg-background">
      {voiceSheet}
      {desktopSidebar ? (
        <nav
          data-testid="remote-desktop-sidebar"
          aria-label="Workspace context"
          className="flex min-h-0 w-[236px] shrink-0 flex-col border-r border-worktree-sidebar-border bg-worktree-sidebar text-worktree-sidebar-foreground"
        >
          {sidebarBody}
        </nav>
      ) : selectorOpen ? (
        <>
          <button
            ref={drawerBackdropRef}
            type="button"
            aria-label="Dismiss worktree list"
            onClick={() => onSelectorOpenChange(false)}
            className="absolute inset-0 z-30 bg-chat-screen/70"
          />
          <div
            ref={drawerRef}
            data-testid="remote-sidebar-drawer"
            role="dialog"
            aria-modal="true"
            aria-label="Workspace context"
            onKeyDown={trapTab}
            {...drawerDragHandlers}
            // The shared sidebar body stops pointerdown from bubbling (desktop reorder), so a swipe
            // that starts on a row is only seen in the capture phase.
            onPointerDown={undefined}
            onPointerDownCapture={drawerDragHandlers.onPointerDown}
            style={{ touchAction: "pan-y" }}
            className="absolute inset-y-0 left-0 z-40 flex min-h-0 w-[88%] max-w-[340px] animate-drawer-in flex-col border-r border-chat-border bg-chat-screen text-chat-foreground motion-reduce:animate-none"
          >
            {sidebarBody}
          </div>
        </>
      ) : null}

      <div className="flex min-h-0 min-w-0 flex-1 flex-col">
        {showTabStrip ? (
          <RemoteTerminalTabStrip
            tabs={tabs}
            paneCount={paneTabs.length}
            locked={pending !== null}
            busyKey={busyTab}
            onSelect={selectTab}
            {...(onCreateTerminal ? { onCreateTerminal } : {})}
            createDisabled={createDisabled}
          />
        ) : null}
        {creationError ? <p role="alert" className="shrink-0 px-3 py-2 text-xs text-destructive">{creationError}</p> : null}

        <div className="flex min-h-0 flex-1 flex-col">
          {children ? (
            children
          ) : (
            <div className="flex flex-1 items-center justify-center p-6">
              {desktopSidebar ? (
                <div className="max-w-sm text-center">
                  <span className="mx-auto flex size-12 items-center justify-center rounded-lg border border-border bg-input text-muted-foreground">
                    <PanelLeft className="size-5" aria-hidden="true" />
                  </span>
                  <h2 className="mt-4 text-sm font-semibold text-foreground">No focused terminal</h2>
                  <p className="mt-2 text-xs leading-relaxed text-muted-foreground">
                    {paneTabs.length > 0
                      ? "Pick a terminal from the tabs to mirror it here. Browser tabs stay private."
                      : "Open a terminal in Ferryx Desktop to mirror it here. Browser tabs stay private."}
                  </p>
                </div>
              ) : (
                <div data-testid="remote-terminal-empty" className="flex max-w-sm flex-col items-center gap-3 text-center">
                  <h2 className="text-base font-semibold text-chat-foreground">No focused terminal</h2>
                  <p className="text-sm leading-relaxed text-chat-foreground-secondary">
                    {paneTabs.length > 0 ? "Pick a terminal from the tabs above." : "There's no terminal open in this worktree yet."}
                  </p>
                  <div className="flex flex-wrap justify-center gap-2">
                    <button type="button" onClick={() => onSelectorOpenChange(true)} className={PHONE_ACTION}>
                      <FolderTree className="size-4" aria-hidden="true" />
                      Open worktrees
                    </button>
                    {onCreateTerminal ? (
                      <button type="button" disabled={createDisabled} onClick={onCreateTerminal} className={PHONE_ACTION}>
                        <Plus className="size-4" aria-hidden="true" />
                        New terminal
                      </button>
                    ) : null}
                    {onBackToChat ? (
                      <button type="button" onClick={onBackToChat} className={PHONE_ACTION}>
                        Back to chat
                      </button>
                    ) : null}
                  </div>
                </div>
              )}
            </div>
          )}
        </div>
      </div>
    </div>
  );
};
