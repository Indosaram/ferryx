import type { TerminalActivity } from "./activity";
import { backendSessionIdOf, groupOf, hostIdOf, isPairedSessionStale, sessionLeaseExpiresAtMs, withAttention, type SessionAttention } from "./attentionGroup";
import { isPairedProxySessionId } from "./remoteProject";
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
const canonicalMachineId = (hostId: string | null | undefined): string | null => {
  if (!hostId) return null;
  const marker = hostId.lastIndexOf("/host/");
  return marker >= 0 ? hostId.slice(marker + "/host/".length) : hostId;
};

export function selectUnifiedInboxItems(input: UnifiedInboxInput): UnifiedInboxItem[] {
  const { snapshot, workspaces = [], peerWindowItems = [], nowMs = Date.now(),
    isAcknowledged = isEpisodeOptimisticallyAcked } = input;
  const rows = new Map<string, UnifiedInboxItem>();
  const fleet = new Map<string, PanelSnapshot["sessions"][number]>();
  const liveFleetMachines = new Set<string>();
  for (const session of snapshot.sessions) {
    const previous = fleet.get(session.sessionRef);
    if (!previous || session.updatedAtMs > previous.updatedAtMs) fleet.set(session.sessionRef, session);
  }
  for (const session of fleet.values()) {
    if (!isPairedSessionStale(session)) {
      const machine = canonicalMachineId(session.hostId);
      if (machine) liveFleetMachines.add(machine);
    }
  }
  const decisions = buildPanelView(snapshot, { nowMs }).decisions;
  const decisionByRef = new Map(decisions.map((decision) => [decision.sessionRef, decision]));
  const put = (item: UnifiedInboxItem) => {
    const key = item.sessionRef ?? (item.workspaceId && item.sessionId ? `${item.workspaceId}:${item.sessionId}` : item.key);
    if (isAcknowledged(item.sessionRef ?? key, item.promptId ? undefined : item.episodeId, item.promptId)) return;
    if (item.workspaceId && item.tabId) {
      if (item.kind === "bell") {
        for (const existing of rows.values()) {
          if (existing.workspaceId === item.workspaceId && existing.tabId === item.tabId && existing.kind !== "bell") return;
        }
      } else {
        for (const [existingKey, existing] of rows) {
          if (existingKey !== key && existing.workspaceId === item.workspaceId && existing.tabId === item.tabId && existing.kind === "bell") {
            rows.delete(existingKey);
          }
        }
      }
    }
    let targetKey = key;
    let previous = rows.get(key);
    if (!previous && item.backendSessionId && !isPairedProxySessionId(item.backendSessionId)) {
      const incomingMachine = canonicalMachineId(item.sessionRef ? hostIdOf(item.sessionRef) : null);
      for (const [existingKey, existing] of rows) {
        if (existing.backendSessionId !== item.backendSessionId) continue;
        const existingMachine = canonicalMachineId(existing.sessionRef ? hostIdOf(existing.sessionRef) : null);
        if (incomingMachine && existingMachine && incomingMachine !== existingMachine) continue;
        previous = existing;
        // Prefer a canonical sessionRef key; when both carry refs (e.g. retired vs current relay
        // origin for the same machine), prefer the fleet-backed ref.
        if (item.sessionRef && (!existing.sessionRef || (!item.sessionId && existing.sessionRef !== item.sessionRef))) {
          rows.delete(existingKey);
          targetKey = item.sessionRef;
        } else {
          targetKey = existingKey;
        }
        break;
      }
    }
    if (!previous) rows.set(targetKey, { ...item, key: targetKey });
    else {
      const preferIncoming = previous.kind === "bell" && item.kind !== "bell"
        ? true
        : previous.kind !== "bell" && item.kind === "bell"
          ? false
          : item.returnAtMs > previous.returnAtMs;
      const newer = preferIncoming ? item : previous;
      const sessionRef = targetKey === item.sessionRef ? item.sessionRef : (previous.sessionRef ?? item.sessionRef);
      rows.set(targetKey, { ...newer, key: targetKey,
        sessionRef,
        backendSessionId: previous.backendSessionId ?? item.backendSessionId,
        workspaceId: previous.workspaceId ?? item.workspaceId,
        sessionId: previous.sessionId ?? item.sessionId,
        tabId: previous.tabId ?? item.tabId,
        worktreePath: previous.worktreePath ?? item.worktreePath,
        decision: item.decision ?? previous.decision,
        promptId: item.promptId ?? previous.promptId,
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
      const refBackend = ref ? backendSessionIdOf(ref) : (session.backendSessionId ?? null);
      // A local paired proxy id (`daemon-session:*`) cannot match the owning host's real session id
      // in `fleet`. While that host's fleet is live, its own rows are authoritative; emitting a
      // second row keyed by the proxy id would list every finished turn twice.
      if (isPairedProxySessionId(refBackend)) {
        const machine = canonicalMachineId(workspace.hostId ?? (ref ? hostIdOf(ref) : null));
        if (machine && liveFleetMachines.has(machine)) continue;
      }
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
  for (const workspace of workspaces) {
    for (const tab of workspace.tabs ?? []) {
      if (!tab.unread || !tab.bellEpisodeId) continue;
      const tabSessions = workspace.sessions.filter((session) => session.sessionId === tab.sessionId || session.tabId === tab.id);
      const primary = tabSessions.find((session) => session.sessionId === tab.sessionId) ?? tabSessions[0];
      const ref = primary ? (primary.sessionRef ?? (workspace.hostId && primary.backendSessionId ? `${workspace.hostId}:${primary.backendSessionId}` : null)) : null;
      const daemon = ref ? fleet.get(ref) : undefined;
      const activity = primary ? workspace.activityBySessionId?.[primary.sessionId] : undefined;
      if ((daemon && effectiveSessionAttentionGroup(daemon, nowMs) === "working") || (activity && groupOf(activity) === "working")) continue;
      const key = ref ?? `${workspace.workspaceId}:${primary?.sessionId ?? tab.id}`;
      if (rows.has(key)) continue;
      // Check every pane in a split tab (and any row already bound to this tab) before adding a
      // Bell row, so a second pane's Done/Question never pairs with a duplicate Bell entry.
      let tabCovered = false;
      for (const row of rows.values()) {
        if (row.workspaceId === workspace.workspaceId && row.tabId === tab.id) {
          tabCovered = true;
          break;
        }
      }
      if (!tabCovered) {
        for (const session of tabSessions) {
          const sRef = session.sessionRef ?? (workspace.hostId && session.backendSessionId ? `${workspace.hostId}:${session.backendSessionId}` : null);
          const sKey = sRef ?? `${workspace.workspaceId}:${session.sessionId}`;
          if (rows.has(sKey)) { tabCovered = true; break; }
          if (session.backendSessionId && !isPairedProxySessionId(session.backendSessionId)) {
            const sMachine = canonicalMachineId(sRef ? hostIdOf(sRef) : (workspace.hostId ?? null));
            for (const row of rows.values()) {
              if (row.backendSessionId !== session.backendSessionId) continue;
              const rMachine = canonicalMachineId(row.sessionRef ? hostIdOf(row.sessionRef) : null);
              if (!sMachine || !rMachine || sMachine === rMachine) { tabCovered = true; break; }
            }
            if (tabCovered) break;
          }
        }
      }
      if (tabCovered) continue;
      put({ ...base(key), sessionRef: ref, workspaceId: workspace.workspaceId,
        backendSessionId: primary?.backendSessionId ?? null, sessionId: primary?.sessionId ?? null,
        tabId: tab.id, title: tab.title ?? primary?.title ?? "Terminal bell",
        locationLabel: workspace.locationLabel ?? workspace.workspaceId, hostLabel: workspace.hostLabel ?? null,
        worktreePath: tab.worktreePath ?? primary?.worktreePath ?? null,
        episodeId: tab.bellEpisodeId, returnAtMs: tab.bellAtMs ?? 0 });
    }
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
