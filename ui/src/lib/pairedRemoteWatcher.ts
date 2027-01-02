import { isRemoteSessionGoneCode } from "./paneContinuity";
import {
  followUnattachedPanes,
  isAwaitingOwner,
  isHeldElsewhere,
  refusedPane,
  settleExitedPairedPane,
  settleLostPairedPane,
  showRefusal,
  type PairedPaneContext,
} from "./pairedPaneRebind";
import {
  getPairedHostReachability,
  subscribePairedHostReachability,
  type ReachabilityState,
} from "./pairedHostReachability";
import { noteMachineAnswered } from "./machineContact";
import { isPairedProxySessionId, isPairedWorkspaceId } from "./remoteProject";
import { LAUNCH_PROFILE_HUB_ONLY } from "./rolePanes";
import { isStandbyBackendSessionId } from "./sessionLifecycle";
import { getTerminalRemoteStatus, onPairedHostPanesChanged, onPairedSessionNotSent, onTerminalRemoteStatus, toIpcError } from "./tauri";
import type {
  PairedRuntimeStatusTarget,
  PairedSessionStatus,
  PairedTerminalStatusDescriptor,
  TerminalRemoteStatus,
  TerminalSession,
} from "./types";
import type {
  LocalRecoveryAdmissionResult,
  WorkspaceAction,
  WorkspaceState,
} from "../state/workspaceStore";

export const PAIRED_REMOTE_WATCHER_RETRY_INTERVAL_MS = 30_000;

const PAIRED_PERMANENT_BLOCK_CODES = new Set([
  "CONTROL_CONFLICT",
  "STALE_GENERATION",
  "PAIRED_HOST_STALE_GENERATION",
  "PAIRED_HOST_UNAUTHORIZED",
  "UNAUTHORIZED",
  "PERMISSION_DENIED",
  "PAIRED_HOST_WRONG_MACHINE",
  "PAIRED_HOST_MIGRATION_PENDING",
  "UNSUPPORTED_PROTOCOL",
]);

const NON_TRANSIENT_RECONNECT_CODES = new Set([
  "AGENT_RESUME_INVALID",
  LAUNCH_PROFILE_HUB_ONLY,
  "AGENT_RESUME_UNSUPPORTED",
  "AGENT_SESSION_CONFLICT",
  "DAEMON_PROTOCOL_MISMATCH",
  "UNSUPPORTED_PROTOCOL",
  "PAIRED_HOST_UNAUTHORIZED",
  "UNAUTHORIZED",
  "PERMISSION_DENIED",
  "PAIRED_HOST_WRONG_MACHINE",
  "PAIRED_HOST_STALE_GENERATION",
  "PAIRED_HOST_MIGRATION_PENDING",
  "STALE_GENERATION",
  "CONTROL_CONFLICT",
  "SSH_DAEMON_NOT_INSTALLED",
  "SSH_DAEMON_UPGRADE_REQUIRED",
  "INVALID_INPUT",
  "VALIDATION_ERROR",
  "NOT_FOUND",
]);

const TRANSIENT_RECONNECT_CODES = new Set([
  "HOST_UNAVAILABLE",
  "PAIRED_HOST_UNAVAILABLE",
  "REMOTE_UNAVAILABLE",
  "MACHINE_SERVICE_UNAVAILABLE",
  "TIMEOUT",
  "SPAWN_ATTEMPT_TIMEOUT",
  "OPERATION_OUTCOME_UNKNOWN",
  "IO_ERROR",
  "PTY_IO_ERROR",
  "DAEMON_UNAVAILABLE",
  "DAEMON_BUSY",
  "DAEMON_RETIRING",
  "RATE_LIMITED",
  "PAIRED_PROXY_UNAVAILABLE",
  "NETWORK_ERROR",
  "TRANSPORT_ERROR",
  "RECOVERY_CANCELLED",
  "SSH_DAEMON_NOT_RUNNING",
  "SSH_GRANT_FAILED",
  "PAIRED_HOST_INVALID_RESPONSE",
  "SSH_COMMAND_FAILED",
  "CONNECTION_REFUSED",
  "CONNECTION_RESET",
]);

const PERMANENT_DETAIL_KINDS = new Set(["authentication", "protocol", "staleGeneration"]);

const TRANSIENT_MESSAGE_RE =
  /\b(timed?\s*out|timeout|(host|daemon|remote|service|temporarily)\s+unavailable|unreachable|connection\s+(refused|reset|closed|lost|aborted)|network|offline|econnrefused|econnreset|broken pipe|eof|socket hang up|reboot|restarting)\b/i;

export { isRemoteSessionGoneCode };

/**
 * True when an error from reconnecting/respawning a remote session indicates a temporary outage
 * (host rebooting, network down, tunnel re-establishing) rather than a permanent failure such as
 * an invalid resume token, authentication refusal, or missing agent binary.
 */
export function isTransientRemoteReconnectError(error: unknown): boolean {
  if (!error) return false;
  const parsed = (typeof toIpcError === "function" ? toIpcError(error) : error) as
    | { code?: unknown; message?: unknown; details?: unknown }
    | null
    | undefined;
  const code = typeof parsed?.code === "string" ? parsed.code.trim().toUpperCase() : "";
  if (code && NON_TRANSIENT_RECONNECT_CODES.has(code)) return false;

  const details =
    parsed?.details && typeof parsed.details === "object"
      ? (parsed.details as Record<string, unknown>)
      : null;
  if (details) {
    const stage = typeof details.stage === "string" ? details.stage : "";
    const kind = typeof details.kind === "string" ? details.kind : "";
    if (stage === "authentication" || PERMANENT_DETAIL_KINDS.has(kind)) {
      return false;
    }
    if (stage === "execution") {
      // OpenSSH exits 255 on transport/network failure; any other exit code (e.g. 127 missing
      // binary or non-zero agent refusal) is a permanent command failure.
      return details.exitCode === 255;
    }
    const machineError =
      details.machineError && typeof details.machineError === "object"
        ? (details.machineError as Record<string, unknown>)
        : null;
    if (machineError && typeof machineError.retryable === "boolean") {
      return machineError.retryable;
    }
    if (details.ambiguous === true) {
      return true;
    }
  }

  if (code && TRANSIENT_RECONNECT_CODES.has(code)) return true;
  const message =
    typeof parsed?.message === "string"
      ? parsed.message
      : error instanceof Error
        ? error.message
        : typeof error === "string"
          ? error
          : "";
  if (
    (!code || code === "UNKNOWN" || code === "INTERNAL" || code === "INTERNAL_ERROR" || code === "IPC_ERROR") &&
    TRANSIENT_MESSAGE_RE.test(message)
  ) {
    return true;
  }
  return false;
}

/** A paired host key is `<relay origin>/host/<machineId>`; a descriptor's target names the bare machine id. */
export function pairedHostMachineId(hostId: string): string {
  const marker = hostId.lastIndexOf("/host/");
  return marker < 0 ? hostId : decodeURIComponent(hostId.slice(marker + "/host/".length));
}

const PAIRED_STATUS_VERIFY_MAX_ATTEMPTS = 3;
const pairedNotSentListeners = new Set<(backendSessionId: string) => void>();

export function isPairedNotSentError(error: unknown): boolean {
  if (!error) return false;
  const parsed = (typeof toIpcError === "function" ? toIpcError(error) : error) as
    | { code?: unknown; message?: unknown; details?: unknown }
    | null
    | undefined;
  if (typeof parsed?.code === "string" && parsed.code.trim().toUpperCase() === "PAIRED_NOT_SENT") return true;
  const details = parsed?.details && typeof parsed.details === "object"
    ? (parsed.details as Record<string, unknown>)
    : null;
  if (typeof details?.message === "string" && details.message.trim() === "PAIRED_NOT_SENT") return true;
  return typeof parsed?.message === "string" && parsed.message.trim() === "PAIRED_NOT_SENT";
}

export function notifyPairedNotSent(backendSessionId: string): void {
  for (const listener of pairedNotSentListeners) listener(backendSessionId);
}

/**
 * A "connected" whose generation is below the highest seen, or not above it while the pane is
 * refused or disconnected, is a doubt: ask the daemon instead of deciding from the number alone.
 */
export function isDoubtfulPairedConnected(
  generation: number,
  highWater: number,
  session: Pick<TerminalSession, "recoveryState" | "remoteConnectionState">,
): boolean {
  if (generation < highWater) return true;
  const refusedOrDisconnected =
    session.recoveryState?.phase === "blocked" || session.remoteConnectionState === "disconnected";
  return refusedOrDisconnected && generation <= highWater;
}

export type PairedStatusDecision =
  | { kind: "connected"; generation: number }
  | { kind: "refused"; reason: string; failure: NonNullable<PairedSessionStatus["failure"]> }
  | { kind: "not_connected"; state: PairedSessionStatus["state"]; generation: number; failure: PairedSessionStatus["failure"] }
  | { kind: "legacy" };

export async function readPairedStatusDecision(
  backendSessionId: string,
  readStatus: typeof getTerminalRemoteStatus = getTerminalRemoteStatus,
): Promise<PairedStatusDecision> {
  const response = await readStatus(backendSessionId);
  const paired = response?.paired;
  if (!paired) return { kind: "legacy" };
  if (paired.state === "connected" && Number.isSafeInteger(paired.generation) && paired.generation > 0) {
    return { kind: "connected", generation: paired.generation };
  }
  const reason = paired.state === "disconnected" && paired.failure?.kind === "disconnected"
    ? paired.failure.message
    : null;
  if (reason && PAIRED_PERMANENT_BLOCK_CODES.has(reason) && paired.failure) {
    return { kind: "refused", reason, failure: paired.failure };
  }
  return { kind: "not_connected", state: paired.state, generation: paired.generation, failure: paired.failure };
}

export type PairedRemoteWatcherProject = {
  workspaceId: string;
  target?: { kind: string; hostId?: string } | null;
  remoteWorkspaceId?: string;
};

export type PairedRemoteWatcherOptions = {
  /** The owner a lost pane asks for its replacement; defaults to the paired host's daemon. */
  ownerFor?: PairedPaneContext["ownerFor"];
  listProjects: () => readonly PairedRemoteWatcherProject[];
  getState: (workspaceId: string) => WorkspaceState | null;
  dispatch: (workspaceId: string, action: WorkspaceAction) => void;
  refreshPaired: (
    workspaceId: string,
    sessionId: string,
    onResult: (result: LocalRecoveryAdmissionResult) => void,
  ) => () => void;
  subscribeStatus?: typeof onTerminalRemoteStatus;
  subscribeReachability?: typeof subscribePairedHostReachability;
  getReachability?: typeof getPairedHostReachability;
  /** Optional subscription invoked when workspace snapshots / project lists change. */
  subscribeSnapshots?: (listener: () => void) => () => void;
  onHostOnline?: (hostId: string | null) => void;
  /** A paired host announced that its panes changed. */
  subscribePanesChanged?: (listener: (hostId: string) => void) => Promise<() => void>;
  retryIntervalMs?: number;
};

function isPairedProject(project: PairedRemoteWatcherProject): boolean {
  return project.target?.kind === "pairedDaemon" || isPairedWorkspaceId(project.workspaceId);
}

function pairedProjectHostId(project: PairedRemoteWatcherProject): string | null {
  return project.target?.kind === "pairedDaemon" && typeof project.target.hostId === "string"
    ? project.target.hostId
    : null;
}

function asPairedDescriptor(
  descriptor: TerminalRemoteStatus["descriptor"],
): PairedTerminalStatusDescriptor | null {
  return descriptor && "hostId" in descriptor ? descriptor : null;
}

function descriptorMatchesSession(
  status: TerminalRemoteStatus,
  project: PairedRemoteWatcherProject,
  session: TerminalSession,
  requirePairedDescriptor: boolean,
): boolean {
  const pairedDescriptor = asPairedDescriptor(status.descriptor);
  const expectedHostId = pairedProjectHostId(project);
  if (!pairedDescriptor) {
    if (requirePairedDescriptor) return false;
    if (status.daemonEpoch && session.daemonEpoch && status.daemonEpoch !== session.daemonEpoch) {
      return false;
    }
    if (status.incarnation && session.incarnation && status.incarnation !== session.incarnation) {
      return false;
    }
    return true;
  }
  const target = pairedDescriptor.target;
  if (!target || !("machineId" in target) || !target.sessionId) return false;
  if (pairedDescriptor.backendSessionId !== session.backendSessionId) return false;
  if (requirePairedDescriptor && (!session.daemonEpoch || !session.incarnation)) return false;
  if (expectedHostId) {
    if (pairedDescriptor.hostId !== expectedHostId) return false;
    if (target.machineId !== pairedHostMachineId(expectedHostId)) return false;
  }
  if (session.daemonEpoch) {
    if (pairedDescriptor.daemonEpoch !== session.daemonEpoch) return false;
    if (target.daemonEpoch !== session.daemonEpoch) return false;
  }
  if (session.incarnation && pairedDescriptor.incarnation !== session.incarnation) {
    return false;
  }
  return true;
}

/** Shown as connected since it was given its proxy, which has reported nothing that is still shown. */
function isUnreported(session: TerminalSession): boolean {
  return session.remoteConnectionState === "connected" && session.remoteGeneration == null && !session.recoveryState;
}

function findMatchingPairedSession(
  projects: readonly PairedRemoteWatcherProject[],
  getState: (workspaceId: string) => WorkspaceState | null,
  backendSessionId: string,
): { project: PairedRemoteWatcherProject; state: WorkspaceState; session: TerminalSession } | null {
  for (const project of projects) {
    if (!isPairedProject(project)) continue;
    const state = getState(project.workspaceId);
    if (!state) continue;
    for (const session of Object.values(state.sessions)) {
      if (
        session.backendSessionId === backendSessionId &&
        !isStandbyBackendSessionId(session.backendSessionId)
      ) {
        return { project, state, session };
      }
    }
  }
  return null;
}

/**
 * Persistent app-wide observer for paired-daemon (`daemon:...`) panes across both mounted and
 * parked workspaces:
 *
 * 1. Subscribes to `terminal_remote_status` so live paired panes observe mid-session disconnects,
 *    reconnections (`remoteGeneration` updates), and remote reboots (`expired` / `SESSION_NOT_FOUND`
 *    / `STALE_EPOCH` -> `REMOTE_SESSION_GONE`) without needing a one-shot refresh in flight.
 * 2. Listens to paired-host reachability transitions to `"online"` as well as browser `"online"`
 *    and `"focus"` events, plus a low-frequency 30 s safety tick, to unconditionally re-trigger
 *    paired recovery for any paired pane still disconnected/reconnecting after an outage.
 */
export function startPairedRemoteWatcher(options: PairedRemoteWatcherOptions): () => void {
  const subscribeStatus = options.subscribeStatus ?? onTerminalRemoteStatus;
  const subscribeReachability = options.subscribeReachability ?? subscribePairedHostReachability;
  const getReachability = options.getReachability ?? getPairedHostReachability;
  const retryIntervalMs = options.retryIntervalMs ?? PAIRED_REMOTE_WATCHER_RETRY_INTERVAL_MS;

  let stopped = false;
  let unlistenStatus: (() => void) | null = null;
  let statusSubscriptionRequested = false;
  const inFlight = new Map<string, () => void>();
  const lastReachability = new Map<string, ReachabilityState>();
  const hostsSeenOffline = new Set<string>();
  const maxObservedGeneration = new Map<string, number>();
  /** What the local daemon last reported of a proxy: its first "connected" can be left from an earlier link. */
  const lastReport = new Map<string, Pick<TerminalRemoteStatus, "state" | "generation">>();
  const pushSeq = new Map<string, number>();
  const verifying = new Set<string>();
  const retryDoubt = new Set<string>();
  const notSentChecked = new Set<string>();

  const clearSessionTracking = (backendSessionId: string) => {
    maxObservedGeneration.delete(backendSessionId);
    lastReport.delete(backendSessionId);
    pushSeq.delete(backendSessionId);
    verifying.delete(backendSessionId);
    retryDoubt.delete(backendSessionId);
    notSentChecked.delete(backendSessionId);
  };

  const disposeInFlight = (workspaceId: string, sessionId: string) => {
    const key = `${workspaceId}\u0000${sessionId}`;
    const dispose = inFlight.get(key);
    if (dispose) {
      inFlight.delete(key);
      dispose();
    }
  };

  // Proxies being asked who controls them, and those whose answer told nothing, until the next check.
  const asked = new Set<string>();
  const told = new Set<string>();
  /**
   * Asks about each pane that has a proxy and shows nothing its proxy reported: the daemon announces
   * a refusal once, which the window misses while it does not listen, does not list the project, or
   * when an older copy of the panes is written after it.
   */
  const askUnreportedPanes = () => {
    if (stopped) return;
    for (const { workspaceId } of options.listProjects().filter(isPairedProject)) {
      for (const session of Object.values(options.getState(workspaceId)?.sessions ?? {})) {
        const proxy = session.backendSessionId;
        if (!proxy || isStandbyBackendSessionId(proxy)) continue;
        if (isPairedProxySessionId(proxy) && !asked.has(proxy) && !told.has(proxy) && isUnreported(session)) {
          asked.add(proxy);
          void showRefusal(
            { ...options, getState: (id) => (stopped ? null : options.getState(id)) }, workspaceId, session.id,
          ).finally(() => {
            asked.delete(proxy);
            const latest = options.getState(workspaceId)?.sessions[session.id];
            if (latest?.backendSessionId === proxy && isUnreported(latest)) told.add(proxy);
          });
          continue;
        }
        // A stale RESTORE_WORKSPACE snapshot may write "connected" over a refused/disconnected pane.
        if (session.remoteConnectionState === "connected" && !session.recoveryState && !retryDoubt.has(proxy)) {
          const reported = lastReport.get(proxy);
          const highWater = maxObservedGeneration.get(proxy) ?? 0;
          const gen = typeof session.remoteGeneration === "number" ? session.remoteGeneration : 0;
          if (reported && reported.state !== "connected" && gen <= highWater) {
            verifyPairedStatus(workspaceId, session.id, proxy, { applyRefusal: true });
          }
        }
      }
    }
  };

  const ensureStatusSubscription = () => {
    if (stopped || statusSubscriptionRequested || typeof subscribeStatus !== "function") return;
    if (!options.listProjects().some(isPairedProject)) return;
    statusSubscriptionRequested = true;
    void Promise.resolve(subscribeStatus(handleStatus))
      .then((unlisten) => {
        if (stopped) {
          unlisten?.();
          return;
        }
        unlistenStatus = typeof unlisten === "function" ? unlisten : null;
        askUnreportedPanes();
      })
      .catch(() => {
        statusSubscriptionRequested = false;
      });
  };

  const seedReachability = () => {
    for (const project of options.listProjects()) {
      const hostId = pairedProjectHostId(project);
      if (!hostId || lastReachability.has(hostId)) continue;
      const entry = getReachability(hostId).entry;
      if (entry) {
        lastReachability.set(hostId, entry.state);
        if (entry.state === "offline") hostsSeenOffline.add(hostId);
      }
    }
  };

  const applySessionPatch = (
    workspaceId: string,
    sessionId: string,
    expectedBackendId: string,
    updater: (current: TerminalSession) => TerminalSession | null,
  ) => {
    if (stopped) return;
    const currentState = options.getState(workspaceId);
    const current = currentState?.sessions[sessionId];
    if (!currentState || !current || current.backendSessionId !== expectedBackendId) return;
    const next = updater(current);
    if (!next) return;
    options.dispatch(workspaceId, {
      type: "RESTORE_WORKSPACE",
      state: {
        ...currentState,
        sessions: { ...currentState.sessions, [sessionId]: next },
      },
    });
  };

  const applyConnected = (
    workspaceId: string,
    sessionId: string,
    backendSessionId: string,
    generation: number,
    owner: PairedRuntimeStatusTarget | null,
  ) => {
    const reported = lastReport.get(backendSessionId);
    lastReport.set(backendSessionId, { state: "connected", generation });
    if (reported && (reported.state !== "connected" || generation > reported.generation)) {
      noteMachineAnswered(workspaceId);
    }
    maxObservedGeneration.set(backendSessionId, generation);
    retryDoubt.delete(backendSessionId);
    disposeInFlight(workspaceId, sessionId);
    applySessionPatch(workspaceId, sessionId, backendSessionId, (current) => {
      if (
        current.remoteConnectionState === "connected" &&
        current.remoteGeneration === generation &&
        current.lifecycle === "running" &&
        current.recoveryState == null &&
        current.backendUnavailableReason == null &&
        current.remoteFailure == null &&
        (!owner || current.ownerSessionId === owner.sessionId)
      ) {
        return null;
      }
      return {
        ...current,
        ...(owner ? { ownerSessionId: owner.sessionId, daemonEpoch: owner.daemonEpoch } : {}),
        lifecycle: "running",
        remoteConnectionState: "connected",
        remoteGeneration: generation,
        remoteFailure: null,
        remoteReplayGap: null,
        recoveryState: null,
        backendUnavailableReason: null,
        reconnectLifecycle: "idle",
        reconnectError: null,
      };
    });
  };

  const verifyPairedStatus = (
    workspaceId: string,
    sessionId: string,
    backendSessionId: string,
    opts: {
      candidateGeneration?: number;
      highWater?: number;
      owner?: PairedRuntimeStatusTarget | null;
      applyRefusal?: boolean;
      attempt?: number;
    },
  ) => {
    if (stopped || verifying.has(backendSessionId)) return;
    const attempt = opts.attempt ?? 0;
    const before = options.getState(workspaceId)?.sessions[sessionId];
    if (!before || before.backendSessionId !== backendSessionId) return;
    const seqBefore = pushSeq.get(backendSessionId) ?? 0;
    const genBefore = before.remoteGeneration ?? null;
    const stateBefore = before.remoteConnectionState ?? null;
    verifying.add(backendSessionId);
    void readPairedStatusDecision(backendSessionId)
      .then((decision) => {
        verifying.delete(backendSessionId);
        if (stopped) return;
        const latest = options.getState(workspaceId)?.sessions[sessionId];
        if (!latest || latest.backendSessionId !== backendSessionId) return;
        const pushArrived = (pushSeq.get(backendSessionId) ?? 0) !== seqBefore;
        const paneChanged =
          (latest.remoteGeneration ?? null) !== genBefore ||
          (latest.remoteConnectionState ?? null) !== stateBefore;
        if (pushArrived || paneChanged) {
          if (attempt + 1 < PAIRED_STATUS_VERIFY_MAX_ATTEMPTS) {
            verifyPairedStatus(workspaceId, sessionId, backendSessionId, {
              ...opts,
              attempt: attempt + 1,
            });
          } else {
            retryDoubt.add(backendSessionId);
          }
          return;
        }
        retryDoubt.delete(backendSessionId);
        if (decision.kind === "connected") {
          applyConnected(workspaceId, sessionId, backendSessionId, decision.generation, opts.owner ?? null);
          return;
        }
        if (decision.kind === "legacy") {
          if (
            opts.candidateGeneration != null &&
            opts.candidateGeneration > 0 &&
            opts.candidateGeneration >= (opts.highWater ?? 0)
          ) {
            applyConnected(workspaceId, sessionId, backendSessionId, opts.candidateGeneration, opts.owner ?? null);
          } else {
            retryDoubt.add(backendSessionId);
          }
          return;
        }
        if (decision.kind === "refused" && opts.applyRefusal) {
          lastReport.set(backendSessionId, { state: "disconnected", generation: 0 });
          applySessionPatch(workspaceId, sessionId, backendSessionId, (current) => {
            if ((current.remoteGeneration ?? null) !== genBefore) return null;
            return {
              ...refusedPane(current, decision.reason, decision.failure),
              ...(opts.owner ? { ownerSessionId: opts.owner.sessionId, daemonEpoch: opts.owner.daemonEpoch } : {}),
            };
          });
          return;
        }
        if (decision.kind === "not_connected" && opts.applyRefusal) {
          lastReport.set(backendSessionId, { state: decision.state, generation: decision.generation });
          applySessionPatch(workspaceId, sessionId, backendSessionId, (current) => {
            if ((current.remoteGeneration ?? null) !== genBefore || current.recoveryState?.phase === "blocked") {
              return null;
            }
            return {
              ...current,
              remoteConnectionState: decision.state,
              remoteGeneration: decision.generation,
              remoteFailure: decision.failure ?? null,
            };
          });
        }
      })
      .catch(() => {
        verifying.delete(backendSessionId);
        notSentChecked.delete(backendSessionId);
        if (!stopped) retryDoubt.add(backendSessionId);
      });
  };

  const handleStatus = (status: TerminalRemoteStatus) => {
    if (stopped) return;
    if (!Number.isSafeInteger(status.generation) || status.generation < 0) return;

    const match = findMatchingPairedSession(options.listProjects(), options.getState, status.sessionId);
    if (!match) return;
    const { project, session } = match;
    const backendSessionId = session.backendSessionId!;

    const failureMessage = status.failure?.message ?? null;
    // True post-reboot/expiry loss always carries a gone wire code (SESSION_NOT_FOUND, STALE_EPOCH,
    // SESSION_EXPIRED). A clean user `exit` / Ctrl+D emits `state: "expired"` with `failure: null`
    // (`affirmative_exit`), which must keep the pane exited instead of auto-respawning it.
    const isGone = isRemoteSessionGoneCode(failureMessage);
    const isCleanExit = status.state === "expired" && !failureMessage;
    const isPermanentBlock =
      status.state === "disconnected" &&
      status.failure?.kind === "disconnected" &&
      Boolean(failureMessage && PAIRED_PERMANENT_BLOCK_CODES.has(failureMessage));
    const requirePairedDescriptor =
      isGone || isCleanExit || status.state === "connected" || isPermanentBlock;
    if (!descriptorMatchesSession(status, project, session, requirePairedDescriptor)) return;

    const ownerTarget = asPairedDescriptor(status.descriptor)?.target;
    const owner = ownerTarget && "machineId" in ownerTarget ? ownerTarget : null;
    pushSeq.set(backendSessionId, (pushSeq.get(backendSessionId) ?? 0) + 1);
    notSentChecked.delete(backendSessionId);

    if (isGone) {
      disposeInFlight(project.workspaceId, session.id);
      clearSessionTracking(backendSessionId);
      void settleLostPairedPane(options, project, {
        sessionId: session.id,
        backendSessionId,
        owner,
      });
      return;
    }

    if (isCleanExit) {
      disposeInFlight(project.workspaceId, session.id);
      clearSessionTracking(backendSessionId);
      void settleExitedPairedPane(options, project, { sessionId: session.id, backendSessionId, owner });
      return;
    }

    const highWater = Math.max(
      maxObservedGeneration.get(backendSessionId) ?? 0,
      typeof session.remoteGeneration === "number" ? session.remoteGeneration : 0,
    );
    if (highWater > 0) {
      maxObservedGeneration.set(backendSessionId, highWater);
    }

    if (status.state === "connected") {
      if (status.generation <= 0) return;
      if (isDoubtfulPairedConnected(status.generation, highWater, session)) {
        verifyPairedStatus(project.workspaceId, session.id, backendSessionId, {
          candidateGeneration: status.generation,
          highWater,
          owner,
        });
        return;
      }
      applyConnected(project.workspaceId, session.id, backendSessionId, status.generation, owner);
      return;
    }

    lastReport.set(backendSessionId, status);
    retryDoubt.delete(backendSessionId);
    // Paired proxies report generation 0 whenever they hold no active controller (e.g. disconnected
    // or reconnecting mid-session). Reject lower non-zero generations as stale without erasing the
    // observed high-water mark.
    if (status.generation > 0) {
      if (status.generation < highWater) return;
      maxObservedGeneration.set(backendSessionId, status.generation);
    }

    if (isPermanentBlock && failureMessage) {
      disposeInFlight(project.workspaceId, session.id);
      applySessionPatch(project.workspaceId, session.id, backendSessionId, (current) => {
        if (
          current.recoveryState?.phase === "blocked" &&
          current.recoveryState.reason === failureMessage &&
          current.remoteConnectionState === "disconnected" &&
          (current.remoteFailure?.holder ?? null) === (status.failure?.holder ?? null) &&
          (current.remoteFailure?.takeover ?? false) === (status.failure?.takeover ?? false) &&
          (current.remoteFailure?.takenGeneration ?? null) === (status.failure?.takenGeneration ?? null) &&
          (!owner || current.ownerSessionId === owner.sessionId)
        ) {
          return null;
        }
        return {
          ...refusedPane(current, failureMessage, status.failure),
          ...(owner ? { ownerSessionId: owner.sessionId, daemonEpoch: owner.daemonEpoch } : {}),
        };
      });
      return;
    }

    applySessionPatch(project.workspaceId, session.id, backendSessionId, (current) => {
      if (current.recoveryState?.phase === "blocked" && status.state === "disconnected") {
        return null;
      }
      if (
        current.remoteConnectionState === status.state &&
        current.remoteGeneration === status.generation &&
        (current.remoteFailure?.message ?? null) === (status.failure?.message ?? null) &&
        (current.remoteFailure?.kind ?? null) === (status.failure?.kind ?? null)
      ) {
        return null;
      }
      return {
        ...current,
        remoteConnectionState: status.state,
        remoteGeneration: status.generation,
        remoteFailure: status.failure ?? null,
      };
    });
  };

  const followChangedPanes = (hostId: string) => {
    if (stopped) return;
    void followUnattachedPanes(options, hostId, () => (stopped ? [] : options.listProjects()))
      .catch((error: unknown) => console.warn("Panes this computer is not attached to are not readable yet:", error));
  };

  let unsubscribePanesChanged: (() => void) | null = null;
  void (options.subscribePanesChanged ?? onPairedHostPanesChanged)(followChangedPanes)
    .then((unsubscribe) => {
      if (stopped) unsubscribe();
      else unsubscribePanesChanged = unsubscribe;
    })
    .catch((error: unknown) => console.warn("Paired pane changes are not observed:", error));

  const nudgePairedSessions = (
    targetHostId: string | null,
    nudgeOptions?: { includeConnected?: boolean },
  ) => {
    if (stopped) return;
    const includeConnected = nudgeOptions?.includeConnected === true;
    const unattachedHosts = new Set<string>();
    for (const project of options.listProjects()) {
      if (!isPairedProject(project)) continue;
      const hostId = pairedProjectHostId(project);
      if (targetHostId && hostId !== targetHostId) continue;
      const state = options.getState(project.workspaceId);
      if (!state) continue;
      for (const session of Object.values(state.sessions)) {
        if (!session.backendSessionId || isStandbyBackendSessionId(session.backendSessionId)) continue;
        if (retryDoubt.has(session.backendSessionId)) {
          retryDoubt.delete(session.backendSessionId);
          verifyPairedStatus(project.workspaceId, session.id, session.backendSessionId, {
            applyRefusal: session.remoteConnectionState === "connected",
          });
          continue;
        }
        // Nothing to retry for a pane another device controls or one waiting for its owner: the
        // owner's rows say what became of it.
        if (isHeldElsewhere(session) || isAwaitingOwner(session)) {
          if (hostId) unattachedHosts.add(hostId);
          continue;
        }
        if (session.lifecycle === "exited") continue;
        if (session.recoveryState?.phase === "blocked") {
          if (isRemoteSessionGoneCode(session.recoveryState.reason)) {
            void settleLostPairedPane(options, project, {
              sessionId: session.id,
              backendSessionId: session.backendSessionId,
            });
          }
          continue;
        }
        const stateNeedsNudge =
          session.remoteConnectionState === "reconnecting" ||
          session.remoteConnectionState === "disconnected" ||
          (includeConnected && session.remoteConnectionState === "connected");
        if (!stateNeedsNudge) {
          continue;
        }
        const key = `${project.workspaceId}\u0000${session.id}`;
        if (inFlight.has(key)) continue;
        const expectedBackendId = session.backendSessionId;
        let settled = false;
        let dispose: (() => void) | null = null;
        const clearFlight = () => {
          if (dispose && inFlight.get(key) === dispose) {
            inFlight.delete(key);
          } else if (!dispose) {
            inFlight.delete(key);
          }
        };
        dispose = options.refreshPaired(project.workspaceId, session.id, (result) => {
          if (result.kind === "pending") return;
          settled = true;
          clearFlight();
          if (stopped) return;
          if (result.kind === "ready") {
            const current = options.getState(project.workspaceId)?.sessions[session.id];
            if (!current || current.backendSessionId !== expectedBackendId) return;
            const readyGen = typeof result.session.remoteGeneration === "number" ? result.session.remoteGeneration : 0;
            const highWater = Math.max(
              maxObservedGeneration.get(expectedBackendId) ?? 0,
              typeof current.remoteGeneration === "number" ? current.remoteGeneration : 0,
            );
            if (
              result.session.remoteConnectionState === "connected" &&
              isDoubtfulPairedConnected(readyGen, highWater, current)
            ) {
              verifyPairedStatus(project.workspaceId, session.id, expectedBackendId, {
                candidateGeneration: readyGen,
                highWater,
              });
              return;
            }
            applySessionPatch(project.workspaceId, session.id, expectedBackendId, () => result.session);
          }
        });
        if (!settled) {
          inFlight.set(key, dispose);
        }
      }
    }
    unattachedHosts.forEach(followChangedPanes);
    told.clear();
    askUnreportedPanes();
  };

  seedReachability();
  ensureStatusSubscription();

  const unsubscribeSnapshots = options.subscribeSnapshots?.(() => {
    if (stopped) return;
    seedReachability();
    ensureStatusSubscription();
    askUnreportedPanes();
  });

  const unsubscribeReachability = subscribeReachability(() => {
    if (stopped) return;
    ensureStatusSubscription();
    const seenHosts = new Set<string>();
    for (const project of options.listProjects()) {
      const hostId = pairedProjectHostId(project);
      if (!hostId || seenHosts.has(hostId)) continue;
      seenHosts.add(hostId);
      const entry = getReachability(hostId).entry;
      if (!entry) continue;
      const previous = lastReachability.get(hostId);
      lastReachability.set(hostId, entry.state);
      if (entry.state === "offline") {
        hostsSeenOffline.add(hostId);
      } else if (entry.state === "online" && previous !== "online") {
        const recoveredFromOffline = hostsSeenOffline.delete(hostId);
        options.onHostOnline?.(hostId);
        nudgePairedSessions(hostId, { includeConnected: recoveredFromOffline });
      }
    }
  });

  const handleWindowOnline = () => {
    if (stopped) return;
    ensureStatusSubscription();
    options.onHostOnline?.(null);
    nudgePairedSessions(null, { includeConnected: true });
  };
  const handleWindowFocus = () => {
    if (stopped) return;
    ensureStatusSubscription();
    nudgePairedSessions(null);
  };
  const eventTarget = typeof window === "undefined" ? null : window;
  eventTarget?.addEventListener("online", handleWindowOnline);
  eventTarget?.addEventListener("focus", handleWindowFocus);

  const handlePairedNotSent = (backendSessionId: string) => {
    if (stopped || notSentChecked.has(backendSessionId)) return;
    const match = findMatchingPairedSession(options.listProjects(), options.getState, backendSessionId);
    if (!match || match.session.remoteConnectionState !== "connected" || match.session.recoveryState) return;
    notSentChecked.add(backendSessionId);
    verifyPairedStatus(match.project.workspaceId, match.session.id, backendSessionId, { applyRefusal: true });
  };
  pairedNotSentListeners.add(handlePairedNotSent);
  let unlistenNotSent: (() => void) | null = null;
  void onPairedSessionNotSent(({ sessionId }) => handlePairedNotSent(sessionId))
    .then((unlisten) => {
      if (stopped) unlisten();
      else unlistenNotSent = unlisten;
    })
    .catch(() => undefined);

  const retryTimer = retryIntervalMs > 0
    ? setInterval(() => {
      ensureStatusSubscription();
      nudgePairedSessions(null);
    }, retryIntervalMs)
    : null;

  return () => {
    if (stopped) return;
    stopped = true;
    if (retryTimer !== null) clearInterval(retryTimer);
    eventTarget?.removeEventListener("online", handleWindowOnline);
    eventTarget?.removeEventListener("focus", handleWindowFocus);
    pairedNotSentListeners.delete(handlePairedNotSent);
    unlistenNotSent?.();
    unlistenNotSent = null;
    unsubscribeSnapshots?.();
    unsubscribeReachability();
    unsubscribePanesChanged?.();
    unlistenStatus?.();
    unlistenStatus = null;
    for (const dispose of inFlight.values()) dispose();
    inFlight.clear();
    maxObservedGeneration.clear();
    lastReport.clear();
    pushSeq.clear();
    verifying.clear();
    retryDoubt.clear();
    notSentChecked.clear();
  };
}
