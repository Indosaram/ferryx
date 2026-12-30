import { getAgentReconnectAffordance } from "./agentResumeAffordance";
import { loadGeneralSettings } from "./generalSettings";
import { isOwnerManagedPane } from "./paneContinuity";
import { isTransientRemoteReconnectError } from "./pairedRemoteWatcher";
import { isPairedWorkspaceId, isRemoteWorkspaceId } from "./remoteProject";
import { isStandbyBackendSessionId, REMOTE_SESSION_GONE_REASON } from "./sessionLifecycle";
import { isTerminalTab, type TerminalSession } from "./types";
import type { WorkspaceState } from "../state/workspaceStore";

export const MAX_AUTO_RESUME_CANDIDATES = 8;
export const AUTO_RESUME_STAGGER_INTERVAL_MS = 400;
export const TRANSIENT_AUTO_RESUME_RETRY_DELAYS_MS = [2_000, 5_000, 15_000, 30_000] as const;

const executedRestoreTokens = new Set<string>();
const pendingTimeouts = new Set<ReturnType<typeof setTimeout>>();

export function computeRestoreToken(workspaceId: string, state: WorkspaceState): string {
  const sessionSignatures = Object.entries(state.sessions)
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([id, s]) => `${id}:${s.agentType ?? ""}:${s.agentSessionId ?? ""}:${s.providerSession?.id ?? ""}:${s.backendSessionId ?? "null"}`)
    .join(";");
  return `${workspaceId}:${sessionSignatures}`;
}

export function hasExecutedRestoreToken(token: string): boolean {
  return executedRestoreTokens.has(token);
}

export function markRestoreTokenExecuted(token: string): void {
  executedRestoreTokens.add(token);
}

export function resetAgentAutoResumeGuard(workspaceId?: string): void {
  if (workspaceId) {
    for (const token of executedRestoreTokens) {
      if (token.startsWith(`${workspaceId}:`)) executedRestoreTokens.delete(token);
    }
  } else {
    executedRestoreTokens.clear();
  }
}

export function clearPendingAutoResumes(): void {
  for (const timeoutId of pendingTimeouts) clearTimeout(timeoutId);
  pendingTimeouts.clear();
}

function activeTabSessionIds(state: WorkspaceState): Set<string> {
  const result = new Set<string>();
  const focusedGroupId = state.layout.focusedGroupId;
  const activeTabId = focusedGroupId
    ? state.layout.tabGroups?.[focusedGroupId]?.activeTabId ?? state.layout.activeTabId
    : state.layout.activeTabId;
  if (!activeTabId) return result;
  const tab = state.layout.tabs.find((candidate) => candidate.id === activeTabId);
  if (!tab || !isTerminalTab(tab)) return result;
  result.add(tab.sessionId);
  const tabLayout = state.layout.layoutsByTabId?.[activeTabId];
  for (const sessionId of Object.values(tabLayout?.sessionIdsByLeafId ?? {})) {
    if (sessionId) result.add(sessionId);
  }
  return result;
}

export function collectAutoResumeCandidates(
  state: WorkspaceState,
  allSessions?: Readonly<Record<string, TerminalSession>>,
  limit?: number,
  allowedSessionIds?: ReadonlySet<string>,
): string[] {
  const sessions = allSessions ?? state.sessions;
  const rawCandidates = Object.values(sessions).filter((session) =>
    (allowedSessionIds === undefined || allowedSessionIds.has(session.id)) &&
    !isOwnerManagedPane(session) &&
    (session.backendSessionId === null || isStandbyBackendSessionId(session.backendSessionId)) &&
    typeof session.agentType === "string" &&
    session.agentType.trim().length > 0,
  );

  const validCandidates: TerminalSession[] = [];
  for (const session of rawCandidates) {
    const affordance = getAgentReconnectAffordance(session, sessions);
    if (affordance.canReconnect) validCandidates.push(session);
  }
  if (validCandidates.length === 0) return [];

  const candidateIdSet = new Set(validCandidates.map((s) => s.id));
  const orderedIds: string[] = [];
  const seen = new Set<string>();
  const activeTabId = state.layout.focusedGroupId
    ? state.layout.tabGroups?.[state.layout.focusedGroupId]?.activeTabId ?? state.layout.activeTabId
    : state.layout.activeTabId ?? state.layout.tabs[0]?.id;
  const activeCandidate = activeTabId
    ? state.layout.tabs.find((t) => t.id === activeTabId)
    : null;
  const activeTab = activeCandidate && isTerminalTab(activeCandidate) ? activeCandidate : null;

  if (activeTab) {
    const tabLayout = state.layout.layoutsByTabId?.[activeTab.id];
    const activeLeafId = tabLayout?.activeLeafId;
    if (activeLeafId && tabLayout?.sessionIdsByLeafId?.[activeLeafId]) {
      const activeLeafSessionId = tabLayout.sessionIdsByLeafId[activeLeafId];
      if (candidateIdSet.has(activeLeafSessionId) && !seen.has(activeLeafSessionId)) {
        orderedIds.push(activeLeafSessionId);
        seen.add(activeLeafSessionId);
      }
    }
    if (tabLayout?.sessionIdsByLeafId) {
      for (const sessionId of Object.values(tabLayout.sessionIdsByLeafId)) {
        if (candidateIdSet.has(sessionId) && !seen.has(sessionId)) {
          orderedIds.push(sessionId);
          seen.add(sessionId);
        }
      }
    }
    if (activeTab.sessionId && candidateIdSet.has(activeTab.sessionId) && !seen.has(activeTab.sessionId)) {
      orderedIds.push(activeTab.sessionId);
      seen.add(activeTab.sessionId);
    }
  }

  for (const tab of state.layout.tabs) {
    if (!isTerminalTab(tab)) continue;
    const terminalTab = tab;
    const tabLayout = state.layout.layoutsByTabId?.[terminalTab.id];
    if (tabLayout?.sessionIdsByLeafId) {
      for (const sessionId of Object.values(tabLayout.sessionIdsByLeafId)) {
        if (candidateIdSet.has(sessionId) && !seen.has(sessionId)) {
          orderedIds.push(sessionId);
          seen.add(sessionId);
        }
      }
    }
    if (terminalTab.sessionId && candidateIdSet.has(terminalTab.sessionId) && !seen.has(terminalTab.sessionId)) {
      orderedIds.push(terminalTab.sessionId);
      seen.add(terminalTab.sessionId);
    }
  }

  for (const session of validCandidates) {
    if (!seen.has(session.id)) {
      orderedIds.push(session.id);
      seen.add(session.id);
    }
  }
  return typeof limit === "number" ? orderedIds.slice(0, limit) : orderedIds;
}

export type ScheduleAgentAutoResumeOptions = {
  workspaceId: string;
  state: WorkspaceState;
  /** Optional live state reader so delayed/retried attempts skip sessions already resumed elsewhere. */
  getState?: () => WorkspaceState | null;
  recoveredFromHmr: boolean;
  reconnect: (sessionId: string) => Promise<unknown>;
  staggerIntervalMs?: number;
  maxCandidates?: number;
  allowedSessionIds?: ReadonlySet<string>;
  ignorePolicy?: boolean;
};

function isStillAutoResumeCandidate(
  state: WorkspaceState,
  sessionId: string,
  expectedBackendSessionId: string | null,
): boolean {
  const session = state.sessions[sessionId];
  if (!session || (session.backendSessionId ?? null) !== expectedBackendSessionId) return false;
  return collectAutoResumeCandidates(state).includes(sessionId);
}

export function scheduleAgentAutoResume({
  workspaceId,
  state,
  getState,
  recoveredFromHmr,
  reconnect,
  staggerIntervalMs = AUTO_RESUME_STAGGER_INTERVAL_MS,
  maxCandidates,
  allowedSessionIds,
  ignorePolicy = false,
}: ScheduleAgentAutoResumeOptions): () => void {
  if (recoveredFromHmr) return () => {};

  const policy = loadGeneralSettings().sessionRestorePolicy;
  if (!ignorePolicy && policy === "lazy") return () => {};

  let effectiveAllowed = allowedSessionIds;
  if (!ignorePolicy && policy === "activeOnly") {
    const activeIds = activeTabSessionIds(state);
    effectiveAllowed = allowedSessionIds
      ? new Set([...activeIds].filter((sessionId) => allowedSessionIds.has(sessionId)))
      : activeIds;
  }

  const token = computeRestoreToken(workspaceId, state);
  if (hasExecutedRestoreToken(token)) return () => {};
  markRestoreTokenExecuted(token);

  const candidates = collectAutoResumeCandidates(state, undefined, maxCandidates, effectiveAllowed);
  if (candidates.length === 0) return () => {};

  const isRemoteTarget = isPairedWorkspaceId(workspaceId) || isRemoteWorkspaceId(workspaceId);
  const localTimeouts = new Set<ReturnType<typeof setTimeout>>();
  let cancelled = false;

  const attemptSession = (
    sessionId: string,
    expectedBackendSessionId: string | null,
    retryIndex: number,
  ) => {
    if (cancelled) return;
    if (getState) {
      const current = getState();
      if (!current || !isStillAutoResumeCandidate(current, sessionId, expectedBackendSessionId)) {
        return;
      }
    }
    void reconnect(sessionId).catch((error) => {
      if (cancelled || !isRemoteTarget || !isTransientRemoteReconnectError(error)) return;
      const delay = TRANSIENT_AUTO_RESUME_RETRY_DELAYS_MS[
        Math.min(retryIndex, TRANSIENT_AUTO_RESUME_RETRY_DELAYS_MS.length - 1)
      ];
      const retryTimer = setTimeout(() => {
        localTimeouts.delete(retryTimer);
        pendingTimeouts.delete(retryTimer);
        attemptSession(sessionId, expectedBackendSessionId, retryIndex + 1);
      }, delay);
      localTimeouts.add(retryTimer);
      pendingTimeouts.add(retryTimer);
    });
  };

  for (let index = 0; index < candidates.length; index++) {
    const sessionId = candidates[index];
    const expectedBackendSessionId = state.sessions[sessionId]?.backendSessionId ?? null;
    const delay = index * staggerIntervalMs;
    const timeoutId = setTimeout(() => {
      localTimeouts.delete(timeoutId);
      pendingTimeouts.delete(timeoutId);
      attemptSession(sessionId, expectedBackendSessionId, 0);
    }, delay);
    pendingTimeouts.add(timeoutId);
    localTimeouts.add(timeoutId);
  }

  return () => {
    cancelled = true;
    for (const timeoutId of localTimeouts) {
      clearTimeout(timeoutId);
      pendingTimeouts.delete(timeoutId);
    }
    localTimeouts.clear();
  };
}

export type AgentAutoResumeWatcherOptions = {
  /** Every project the window knows about, local, SSH and paired alike. */
  listWorkspaceIds: () => readonly string[];
  getState: (workspaceId: string) => WorkspaceState | null;
  /** The mounted project's boot restore is resumed by `scheduleAgentAutoResume`. */
  mountedWorkspaceId: () => string;
  subscribe: (listener: () => void) => () => void;
  reconnect: (workspaceId: string, sessionId: string) => Promise<unknown>;
  staggerIntervalMs?: number;
  /** Optional hook that fires when a remote host transitions online so transient retries wake immediately. */
  subscribeHostOnline?: (listener: () => void) => () => void;
  transientRetryDelaysMs?: readonly number[];
};

/**
 * Keeps every project's agent panes resumed, not only the project on screen: at startup it resumes
 * the agents of projects that are not mounted, and afterwards any agent whose backend is confirmed
 * gone (for example a remote session the host reports expired) as soon as that state lands.
 * Transient failures while a remote host is rebooting or unreachable are retried with bounded
 * exponential backoff and wake immediately when the host comes back online; permanent failures are
 * tried once. All resumes share one stagger timeline so a reboot does not start every agent at once.
 */
export function startAgentAutoResumeWatcher({
  listWorkspaceIds,
  getState,
  mountedWorkspaceId,
  subscribe,
  reconnect,
  staggerIntervalMs = AUTO_RESUME_STAGGER_INTERVAL_MS,
  subscribeHostOnline,
  transientRetryDelaysMs = TRANSIENT_AUTO_RESUME_RETRY_DELAYS_MS,
}: AgentAutoResumeWatcherOptions): () => void {
  const attempted = new Set<string>();
  const retryableStartupKeys = new Set<string>();
  const transientAttempts = new Map<string, number>();
  const retryTimers = new Map<string, ReturnType<typeof setTimeout>>();
  const localTimeouts = new Set<ReturnType<typeof setTimeout>>();
  let nextSlotAt = 0;
  let stopped = false;
  let firstScan = true;

  const scheduleTransientRetry = (key: string, keepStartupEligible: boolean) => {
    if (stopped) return;
    attempted.delete(key);
    if (keepStartupEligible) retryableStartupKeys.add(key);
    const existing = retryTimers.get(key);
    if (existing) {
      clearTimeout(existing);
      pendingTimeouts.delete(existing);
    }
    const attemptIndex = transientAttempts.get(key) ?? 0;
    transientAttempts.set(key, attemptIndex + 1);
    const delay = transientRetryDelaysMs[
      Math.min(attemptIndex, Math.max(0, transientRetryDelaysMs.length - 1))
    ] ?? 2_000;
    const retryTimer = setTimeout(() => {
      retryTimers.delete(key);
      pendingTimeouts.delete(retryTimer);
      scan(true);
    }, delay);
    retryTimers.set(key, retryTimer);
    pendingTimeouts.add(retryTimer);
  };

  const scan = (immediateIfZero = false) => {
    if (stopped) return;
    const mounted = mountedWorkspaceId();
    for (const workspaceId of listWorkspaceIds()) {
      const state = getState(workspaceId);
      if (!state) continue;
      for (const sessionId of collectAutoResumeCandidates(state)) {
        const expectedBackendSessionId = state.sessions[sessionId]?.backendSessionId ?? null;
        const key = `${workspaceId}\u0000${sessionId}\u0000${expectedBackendSessionId ?? ""}`;
        const isStartupCandidate = firstScan || retryableStartupKeys.has(key);
        // After startup only a confirmed remote loss (or a startup candidate still retrying a
        // transient outage) is resumed: an agent the user quit locally must stay quit.
        if (
          !isStartupCandidate &&
          state.sessions[sessionId]?.backendUnavailableReason !== REMOTE_SESSION_GONE_REASON
        ) {
          continue;
        }
        // Let the mounted workspace's `scheduleAgentAutoResume` own boot restore on firstScan,
        // without marking `attempted` so switching away mid-reboot lets the watcher take over.
        if (firstScan && workspaceId === mounted) {
          if (isPairedWorkspaceId(workspaceId) || isRemoteWorkspaceId(workspaceId)) {
            retryableStartupKeys.add(key);
          }
          continue;
        }
        if (attempted.has(key) || retryTimers.has(key)) continue;
        attempted.add(key);
        const now = Date.now();
        const delay = Math.max(0, nextSlotAt - now);
        nextSlotAt = now + delay + staggerIntervalMs;
        const runAttempt = () => {
          if (stopped) return;
          const latestState = getState(workspaceId);
          if (!latestState || !isStillAutoResumeCandidate(latestState, sessionId, expectedBackendSessionId)) {
            transientAttempts.delete(key);
            retryableStartupKeys.delete(key);
            return;
          }
          void reconnect(workspaceId, sessionId).then(
            () => {
              transientAttempts.delete(key);
              retryableStartupKeys.delete(key);
            },
            (error) => {
              if (!stopped && isTransientRemoteReconnectError(error)) {
                scheduleTransientRetry(key, isStartupCandidate);
              } else {
                retryableStartupKeys.delete(key);
              }
            },
          );
        };
        if (immediateIfZero && delay === 0) {
          runAttempt();
          continue;
        }
        const timeoutId = setTimeout(() => {
          localTimeouts.delete(timeoutId);
          pendingTimeouts.delete(timeoutId);
          runAttempt();
        }, delay);
        localTimeouts.add(timeoutId);
        pendingTimeouts.add(timeoutId);
      }
    }
    firstScan = false;
  };

  const wakeTransientRetries = () => {
    if (stopped) return;
    if (retryTimers.size > 0) {
      for (const [key, timer] of retryTimers) {
        clearTimeout(timer);
        pendingTimeouts.delete(timer);
        retryTimers.delete(key);
        attempted.delete(key);
        transientAttempts.delete(key);
      }
    }
    scan(true);
  };

  const unsubscribe = subscribe(() => scan(false));
  const unsubscribeHostOnline = subscribeHostOnline?.(wakeTransientRetries);
  const onlineTarget = typeof window === "undefined" ? null : window;
  onlineTarget?.addEventListener("online", wakeTransientRetries);
  scan(false);
  return () => {
    stopped = true;
    unsubscribe();
    unsubscribeHostOnline?.();
    onlineTarget?.removeEventListener("online", wakeTransientRetries);
    for (const timeoutId of localTimeouts) {
      clearTimeout(timeoutId);
      pendingTimeouts.delete(timeoutId);
    }
    localTimeouts.clear();
    for (const timer of retryTimers.values()) {
      clearTimeout(timer);
      pendingTimeouts.delete(timer);
    }
    retryTimers.clear();
    transientAttempts.clear();
  };
}
