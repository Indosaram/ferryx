import type { TerminalActivity } from "./activity";
import { backendSessionIdOf, groupOf, isPairedSessionStale, sessionLeaseExpiresAtMs, withAttention, type SessionAttention } from "./attentionGroup";
import type { TriageState } from "./scopedContracts";
import { effectiveSessionAttentionGroup, isEpisodeOptimisticallyAcked, isSessionLeaseStale } from "./sessionStatusStore";
import type { PanelSnapshot } from "./supervisorPanel/contract";
import { buildPanelView, type DecisionView } from "./supervisorPanel/model";

/** Structured interactive prompt metadata mirroring Rust `agent_control::events::PromptAction`. */
export type PromptAction =
  | { readonly type: "toolApproval"; readonly toolName: string; readonly summary: string }
  | { readonly type: "permissionOverlay"; readonly scope: string }
  | { readonly type: "askOverlay"; readonly question: string; readonly options: readonly string[] }
  | { readonly type: "questions"; readonly count: number }
  | { readonly type: "planReview"; readonly planTitle: string };

/** Request to respond to a structured `PromptAction` on a specific attention episode. */
export interface RespondPromptAction {
  readonly episodeId: string;
  readonly actionChoice: string;
}

/** Outcome returned when a `RespondPromptAction` is accepted. */
export interface PromptActionOutcome {
  readonly sessionId: string;
  readonly episodeId: string;
  readonly actionChoice: string;
  readonly action?: PromptAction | null;
}

/** Refusal reason mirroring Rust `agent_control::events::PromptActionError`. */
export type PromptActionError =
  | { readonly reason: "episodeSettled" }
  | { readonly reason: "invalidChoice"; readonly choice: string };

/** Signal mirroring Rust `notification::model::ChattyPrompt`. */
export interface ChattyPrompt {
  readonly sessionId: string;
  readonly count: number;
  readonly muted: boolean;
}

export type UnifiedAttentionKind = "approval" | "question" | "failed" | "completed" | "bell";
export type UnifiedInboxItem = {
  readonly key: string;
  readonly kind: UnifiedAttentionKind;
  readonly sessionRef: string | null;
  readonly backendSessionId: string | null;
  readonly workspaceId: string | null;
  readonly sessionId: string | null;
  readonly tabId: string | null;
  readonly worktreePath: string | null;
  readonly title: string;
  readonly locationLabel: string;
  readonly hostLabel: string | null;
  readonly reason: string | null;
  readonly returnAtMs: number;
  readonly episodeId: string | null;
  readonly promptId: string | null;
  readonly decision: DecisionView | null;
  readonly promptAction?: PromptAction | null;
  readonly triageState?: TriageState;
  readonly snoozeUntilMs?: number | null;
  readonly muted?: boolean;
  readonly chatty?: boolean;
};

export interface AttentionShelves<T extends UnifiedInboxItem = UnifiedInboxItem> {
  readonly stage: T[];
  readonly center: T[];
}

export interface PartitionAttentionShelvesOptions {
  readonly nowMs?: number;
  readonly mutedSessionIds?: ReadonlySet<string>;
}

/**
 * Pure dual-shelf projection for the Attention UI.
 * - **Stage**: active, un-snoozed, un-muted urgent items (`decision`, `promptAction`,
 *   `approval`, `question`, `failed`) requiring immediate operator action.
 * - **Center**: informational completions (`completed`, `bell`), snoozed items
 *   (`triageState === "snoozed"` or active `snoozeUntilMs`), and muted/chatty background items.
 */
export function partitionAttentionShelves<T extends UnifiedInboxItem>(
  items: readonly T[],
  options: PartitionAttentionShelvesOptions = {},
): AttentionShelves<T> {
  const { nowMs = Date.now(), mutedSessionIds } = options;
  const stage: T[] = [];
  const center: T[] = [];

  for (const item of items) {
    const isSnoozed =
      item.triageState === "snoozed" ||
      (typeof item.snoozeUntilMs === "number" && item.snoozeUntilMs > nowMs);
    const isMuted = Boolean(
      item.muted ||
      item.chatty ||
      (mutedSessionIds && (
        (item.sessionId && mutedSessionIds.has(item.sessionId)) ||
        (item.backendSessionId && mutedSessionIds.has(item.backendSessionId)) ||
        (item.sessionRef && mutedSessionIds.has(item.sessionRef))
      )),
    );
    const isInformational = item.kind === "completed" || item.kind === "bell";
    const isUrgent = Boolean(
      item.decision ||
      item.promptAction ||
      item.kind === "approval" ||
      item.kind === "question" ||
      item.kind === "failed",
    );

    if (!isSnoozed && !isMuted && !isInformational && isUrgent) {
      stage.push(item);
    } else {
      center.push(item);
    }
  }

  return { stage, center };
}

/** Mounted and parked workspaces use the same boundary shape. Bell identities belong to the
 * producer: never synthesize an occurrence from render time or an unread boolean. */
export type UnifiedWorkspaceAttention = {
  readonly workspaceId: string;
  readonly locationLabel?: string;
  readonly hostId?: string;
  readonly hostLabel?: string;
  readonly sessions: readonly {
    readonly sessionId: string;
    readonly sessionRef?: string | null;
    readonly backendSessionId?: string | null;
    readonly tabId?: string | null;
    readonly worktreePath?: string | null;
    readonly title?: string;
    readonly promptId?: string | null;
  }[];
  readonly activityBySessionId?: Readonly<Record<string, TerminalActivity | undefined>>;
  readonly attentionBySessionId?: Readonly<Record<string, SessionAttention | undefined>>;
  readonly tabs?: readonly {
    readonly id: string;
    readonly sessionId?: string;
    readonly title?: string;
    readonly worktreePath?: string;
    readonly unread: boolean;
    readonly bellEpisodeId?: string | null;
    readonly bellAtMs?: number;
  }[];
};

export type UnifiedInboxInput = {
  readonly snapshot: PanelSnapshot;
  readonly workspaces?: readonly UnifiedWorkspaceAttention[];
  readonly peerWindowItems?: readonly UnifiedInboxItem[];
  readonly nowMs?: number;
  /** Injectable identity lookup keeps the projection deterministic for callers and tests. */
  readonly isAcknowledged?: typeof isEpisodeOptimisticallyAcked;
};

const tier = (kind: UnifiedAttentionKind) => kind === "completed" || kind === "bell" ? 1 : 0;
const compareKey = (a: string, b: string) => a < b ? -1 : a > b ? 1 : 0;

export function selectUnifiedInboxItems(input: UnifiedInboxInput): UnifiedInboxItem[] {
  const { snapshot, workspaces = [], peerWindowItems = [], nowMs = Date.now(),
    isAcknowledged = isEpisodeOptimisticallyAcked } = input;
  const rows = new Map<string, UnifiedInboxItem>();
  const fleet = new Map<string, PanelSnapshot["sessions"][number]>();
  for (const session of snapshot.sessions) {
    const previous = fleet.get(session.sessionRef);
    if (!previous || session.updatedAtMs > previous.updatedAtMs) fleet.set(session.sessionRef, session);
  }
  const decisions = buildPanelView(snapshot, { nowMs }).decisions;
  const decisionByRef = new Map(decisions.map((decision) => [decision.sessionRef, decision]));
  const put = (item: UnifiedInboxItem) => {
    const key = item.sessionRef ?? (item.workspaceId && item.sessionId ? `${item.workspaceId}:${item.sessionId}` : item.key);
    if (isAcknowledged(item.sessionRef ?? key, item.promptId ? undefined : item.episodeId, item.promptId)) return;
    const previous = rows.get(key);
    if (!previous) rows.set(key, { ...item, key });
    else {
      const newer = item.returnAtMs > previous.returnAtMs ? item : previous;
      rows.set(key, { ...newer, key,
        workspaceId: previous.workspaceId ?? item.workspaceId,
        sessionId: previous.sessionId ?? item.sessionId,
        tabId: previous.tabId ?? item.tabId,
        decision: item.decision ?? previous.decision,
        locationLabel: previous.sessionId ? previous.locationLabel : item.locationLabel,
        // The pane's own workspace names its machine (an SSH host), not the daemon running it.
        hostLabel: (previous.sessionId ? previous.hostLabel : item.sessionId ? item.hostLabel : null) ?? newer.hostLabel,
      });
    }
  };
  const base = (key: string): UnifiedInboxItem => ({ key, kind: "bell", sessionRef: null,
    backendSessionId: null, workspaceId: null, sessionId: null, tabId: null,
    worktreePath: null, title: key, locationLabel: "", hostLabel: null, reason: null,
    returnAtMs: 0, episodeId: null, promptId: null, decision: null });

  for (const workspace of workspaces) {
    for (const session of workspace.sessions) {
      const ref = session.sessionRef ?? (workspace.hostId && session.backendSessionId ? `${workspace.hostId}:${session.backendSessionId}` : null);
      const daemon = ref ? fleet.get(ref) : undefined;
      const judged = daemon?.attention ? { ...daemon.attention, episodeId: daemon.episodeId,
        completedAtMs: daemon.completedAtMs, lastSeenAtMs: daemon.lastSeenAtMs,
        leaseExpiresAtMs: sessionLeaseExpiresAtMs(daemon), read: daemon.attention.axes?.read === "read" } : undefined;
      // An unreachable paired host can't be answered: its demand counts nowhere, like the sidebar.
      if (daemon && (isSessionLeaseStale(daemon, nowMs) || isPairedSessionStale(daemon))
        && (groupOf(daemon) === "working" || groupOf(daemon) === "needsYou")) continue;
      const activity = withAttention(workspace.activityBySessionId?.[session.sessionId],
        judged ?? workspace.attentionBySessionId?.[session.sessionId]);
      if (!activity) continue;
      const group = groupOf(activity);
      if (group !== "needsYou" && group !== "unread") continue;
      const decision = ref ? decisionByRef.get(ref) ?? null : null;
      const key = ref ?? `${workspace.workspaceId}:${session.sessionId}`;
      put({ ...base(key), sessionRef: ref, backendSessionId: session.backendSessionId ?? null,
        workspaceId: workspace.workspaceId, sessionId: session.sessionId, tabId: session.tabId ?? null,
        worktreePath: session.worktreePath ?? null, locationLabel: workspace.locationLabel ?? workspace.workspaceId,
        hostLabel: workspace.hostLabel ?? null, title: session.title ?? activity.title,
        kind: activity.failed || activity.outcome === "error" ? "failed" : group === "unread" ? "completed" : activity.kind === "permission" ? "approval" : "question",
        reason: activity.detail ?? null, returnAtMs: activity.completedAtMs ?? daemon?.stateSinceMs ?? activity.episodeAtMs ?? daemon?.updatedAtMs ?? 0,
        episodeId: daemon?.episodeId ?? activity.episodeId ?? null, promptId: decision?.promptId ?? session.promptId ?? null, decision });
    }
    for (const tab of workspace.tabs ?? []) {
      if (!tab.unread || !tab.bellEpisodeId) continue;
      const session = workspace.sessions.find((session) => session.sessionId === tab.sessionId || session.tabId === tab.id);
      const ref = session?.sessionRef ?? (workspace.hostId && session?.backendSessionId ? `${workspace.hostId}:${session.backendSessionId}` : null);
      const daemon = ref ? fleet.get(ref) : undefined;
      const activity = session ? workspace.activityBySessionId?.[session.sessionId] : undefined;
      if ((daemon && effectiveSessionAttentionGroup(daemon, nowMs) === "working") || (activity && groupOf(activity) === "working")) continue;
      const key = ref ?? `${workspace.workspaceId}:${session?.sessionId ?? tab.id}`;
      if (rows.has(key)) continue;
      put({ ...base(key), sessionRef: ref, workspaceId: workspace.workspaceId,
        backendSessionId: session?.backendSessionId ?? null, sessionId: session?.sessionId ?? null,
        tabId: tab.id, title: tab.title ?? session?.title ?? "Terminal bell",
        locationLabel: workspace.locationLabel ?? workspace.workspaceId, hostLabel: workspace.hostLabel ?? null,
        worktreePath: tab.worktreePath ?? session?.worktreePath ?? null,
        episodeId: tab.bellEpisodeId, returnAtMs: tab.bellAtMs ?? 0 });
    }
  }
  for (const session of fleet.values()) {
    const group = effectiveSessionAttentionGroup(session, nowMs);
    if (group !== "needsYou" && group !== "unread") continue;
    if (group === "needsYou" && isPairedSessionStale(session)) continue;
    const decision = decisionByRef.get(session.sessionRef) ?? null;
    put({ ...base(session.sessionRef), sessionRef: session.sessionRef,
      backendSessionId: backendSessionIdOf(session.sessionRef), workspaceId: session.workspaceId ?? null,
      worktreePath: session.cwd, title: session.title, locationLabel: session.cwd, hostLabel: session.hostLabel,
      kind: session.health?.type === "failed" || session.outcome === "error" ? "failed"
        : group === "unread" ? "completed" : session.pendingPrompt?.kind === "question" ? "question" : "approval",
      reason: session.pendingPrompt?.question ?? session.reason ?? session.lastAssistantLine,
      returnAtMs: session.completedAtMs ?? session.stateSinceMs ?? session.updatedAtMs,
      episodeId: session.episodeId ?? null, promptId: decision?.promptId ?? session.pendingPrompt?.promptId ?? null, decision });
  }
  for (const item of peerWindowItems) put(item);
  for (const decision of decisions) {
    const session = fleet.get(decision.sessionRef);
    if (session && (isSessionLeaseStale(session, nowMs) || isPairedSessionStale(session) || effectiveSessionAttentionGroup(session, nowMs) === "working")) continue;
    if (isAcknowledged(decision.sessionRef, undefined, decision.promptId)) continue;
    const previous = rows.get(decision.sessionRef);
    const escalation = snapshot.decisions.find((entry) => entry.sessionRef === decision.sessionRef && entry.prompt.promptId === decision.promptId);
    rows.set(decision.sessionRef, { ...(previous ?? base(decision.sessionRef)), sessionRef: decision.sessionRef,
      backendSessionId: backendSessionIdOf(decision.sessionRef),
      title: previous?.title ?? decision.sessionTitle, hostLabel: previous?.hostLabel ?? decision.hostLabel,
      kind: escalation?.prompt.kind === "question" ? "question" : "approval",
      reason: decision.question, promptId: decision.promptId, decision,
      returnAtMs: previous?.returnAtMs ?? decision.createdAtMs });
  }
  return [...rows.values()].sort((a, b) => tier(a.kind) - tier(b.kind) || b.returnAtMs - a.returnAtMs || compareKey(a.key, b.key));
}

export function selectUnifiedAttentionCounts(items: readonly UnifiedInboxItem[], decisions?: readonly DecisionView[]) {
  const identities = new Set(items.flatMap((item) => item.decision ? [`${item.decision.sessionRef}\0${item.decision.promptId}`] : []));
  const supervisorDecisionCount = decisions
    ? new Set(decisions.filter((decision) => identities.has(`${decision.sessionRef}\0${decision.promptId}`)).map((decision) => `${decision.sessionRef}\0${decision.promptId}`)).size
    : identities.size;
  // The Supervisor rail's badge says what the Supervisor screen's "Needs you" says: every
  // question, approval and failure waiting on the owner, not only the escalated decisions.
  const supervisorNeedsYouCount = items.filter((item) => item.kind === "question" || item.kind === "approval" || item.kind === "failed").length;
  return { inboxCount: items.length, worktreesBadge: items.length, dockBadge: items.length, supervisorDecisionCount, supervisorNeedsYouCount };
}

/**
 * Runs the badge leader's Dock writes one at a time, keeping only the newest waiting write.
 * Each `cmd_notification_set_badge_count` invoke runs on its own blocking thread, so two writes in
 * flight can finish in either order and an older count could be applied last and stay on the
 * Dock. A waiting write is dropped once `isLeader` turns false: the new leader writes its own
 * count. Checked by specs/BadgeConsistency.tla.
 */
export function createBadgeWriteQueue(
  isLeader: () => boolean,
  onError: (error: unknown) => void,
): (write: () => Promise<unknown>) => void {
  let inFlight = false;
  let waiting: (() => Promise<unknown>) | null = null;
  const run = (write: () => Promise<unknown>) => {
    inFlight = true;
    void write().catch(onError).finally(() => {
      const next = waiting;
      waiting = null;
      if (next && isLeader()) run(next);
      else inFlight = false;
    });
  };
  return (write) => {
    if (inFlight) waiting = write;
    else run(write);
  };
}
