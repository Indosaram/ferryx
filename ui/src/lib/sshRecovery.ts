import { getTerminalRemoteStatus, isStructuredIpcError, listTerminalSessions, onPairedHostPanesChanged, onTerminalRemoteStatus, retryTerminalRemoteSession } from "./tauri";
import { OWNER_ENDED_REASON } from "./paneContinuity";
import type { PairedSessionStatus, PaneContinuity, RemoteSessionStatusResponse, SshRecoveryStatus, TerminalRemoteStatus, TerminalSession } from "./types";
import type { WorkspaceAction } from "../state/workspaceStore";
import {
  RecoveryScheduler,
  type RecoveryClock,
  defaultRecoveryClock,
  type LocalOrSshRecoveryIdentity,
  type RecoveryReceiptProof,
  type RecoveryAttemptResult,
  type RecoveryOutcome,
} from "./sessionRecovery";
import { noteRecovery } from "./recoveryPerf";
import { isPendingSshSessionId } from "./remoteProject";

/** Whether the pane is over for good: closed on its target, or ended in a way its target never takes back. */
export function endedForGood(paired: PairedSessionStatus): boolean {
  return paired.endedOnTarget === "closed" || (paired.endedOnTarget === "ended" && paired.continuity?.mayReturn === false);
}

/** The status of a paired proxy pane, with why its owner could not restore it. */
export function pairedRecoveryStatus(sessionId: string, paired: PairedSessionStatus): SshRecoveryStatus {
  // Only an owner that restores its panes answers `expired` with a `disconnected` failure. Without
  // a recorded end the restore failed, and an older daemon does not say why.
  const restoreFailed = paired.state === "expired" && paired.failure?.kind === "disconnected" && !endedForGood(paired);
  // Shown as ended, but still listened to: the target's next start can offer it again.
  const crashed: PaneContinuity | null = paired.endedOnTarget
    ? { state: "interrupted", owned: true, reason: OWNER_ENDED_REASON, mayReturn: true }
    : null;
  return {
    sessionId, state: paired.state, generation: paired.generation, failure: paired.failure, replayGap: null,
    ...(restoreFailed ? { continuity: crashed ?? paired.continuity ?? { state: "failed", owned: true } } : {}),
  };
}

/**
 * Consecutive failed automatic attempts after which SSH recovery switches from fast backoff
 * to a capped low-frequency background probe (`SSH_PAUSED_PROBE_INTERVAL_MS`) that keeps
 * retrying indefinitely until the session reconnects, ends, or hits a blocked outcome.
 * A changed remote status or the browser coming back online/focused resumes fast retries.
 */
export const SSH_AUTO_RETRY_LIMIT = 12;

/**
 * Default low-frequency background probe cadence once fast SSH retries settle, so hosts
 * taking a long time to reboot or recover still reconnect automatically without manual action.
 */
export const SSH_PAUSED_PROBE_INTERVAL_MS = 30_000;

/**
 * Consecutive attempts that must each find the session `missing` before the pane is treated as
 * gone. `missing` is the daemon's answer after it checked its own runtime, its settled exits and
 * every handover route (serialized against retained-session drain), and each attempt already
 * re-probes after a retry. A daemon that forgot the session (closed elsewhere, lost record) can
 * never reattach it, so waiting on it only leaves the pane dead; once confirmed, the pane takes the
 * same standby path as a remote exit and its agent resumes on the same host. A pending pane has no
 * session here to miss: its document, not this daemon, says what became of it.
 */
export const SSH_MISSING_CONFIRMATIONS = 2;

export type LastSessionAnswer =
  | { kind: "running"; sessionId: string; replacement?: NonNullable<PairedSessionStatus["replacement"]> }
  | { kind: "ended" | "expired" | "legacyLost" | "unknown" };

/** What became of the session an SSH pane had before it was saved without one. */
export async function askAboutLastSession(
  sessionId: string, readStatus: (id: string) => Promise<RemoteSessionStatusResponse> = getTerminalRemoteStatus,
): Promise<LastSessionAnswer> {
  const { details, paired, legacyDirectSsh } = await readStatus(sessionId);
  if (paired?.replacement) return { kind: "running", sessionId: paired.replacement.sessionId, replacement: paired.replacement };
  if (paired?.endedOnTarget) return { kind: "ended" };
  const state = details?.state ?? paired?.state;
  if (state === "expired") return { kind: "expired" };
  // Not known to be over: ordinary recovery follows it from here.
  if (state) return { kind: "running", sessionId };
  return { kind: legacyDirectSsh ? "legacyLost" : "unknown" };
}

/** Subscribe first; status snapshots may never overwrite a newer stream observation. */
export function startSshRecovery(options: {
  sessions: TerminalSession[];
  dispatch: (action: WorkspaceAction) => void;
  onError: (error: unknown) => void;
  subscribe?: typeof onTerminalRemoteStatus;
  /** Announces, by paired host id, that a host's panes changed. */
  subscribePanesChanged?: typeof onPairedHostPanesChanged;
  status?: (id: string) => Promise<RemoteSessionStatusResponse>;
  retry?: (id: string) => Promise<unknown>;
  list?: () => Promise<Array<{ sessionId: string; daemonEpoch?: string | null }>>;
  rearms?: Map<string, number>;
  clock?: RecoveryClock;
  initialDelayMs?: number;
  maxDelayMs?: number;
  backoffFactor?: number;
  attemptDeadlineMs?: number;
  /** Low-frequency probe interval once fast retries settle; defaults to `SSH_PAUSED_PROBE_INTERVAL_MS`. */
  slowProbeIntervalMs?: number;
  onOutcome?: (outcome: RecoveryOutcome & { readonly backendSessionId?: string }) => void;
  /** Observes completion of the actual session attempt, including cancelled continuations. */
  onAttemptSettled?: (attempt: RecoveryReceiptProof & {
    readonly backendSessionId: string;
    readonly attemptNumber: number;
  }) => void;
}) {
  let stopped = false;
  let unlisten: (() => void) | undefined;
  const latest = new Map<string, SshRecoveryStatus>();
  const latestVersions = new Map<string, number>();
  const maxObservedGenerations = new Map<string, number>();
  const terminalFences = new Set<string>();
  const missingStreaks = new Map<string, number>();

  const setLatest = (sessionId: string, status: SshRecoveryStatus) => {
    latest.set(sessionId, status);
    latestVersions.set(sessionId, (latestVersions.get(sessionId) ?? 0) + 1);
    maxObservedGenerations.set(
      sessionId,
      Math.max(maxObservedGenerations.get(sessionId) ?? 0, status.generation)
    );
  };

  const sessionMap = new Map<string, TerminalSession>();
  for (const s of options.sessions) {
    if (s.backendSessionId) {
      sessionMap.set(s.backendSessionId, s);
    }
  }
  const ids = new Set(sessionMap.keys());
  // This instance dials every session again, so a pause recorded by a previous one no longer holds.
  for (const [backendId, s] of sessionMap) {
    if (s.remoteAutoRetryPaused) {
      options.dispatch({ type: "SESSION_REMOTE_RECOVERY_PAUSED", backendSessionId: backendId, paused: false });
    }
  }

  const list = coalesceListCalls(options.list ?? listTerminalSessions);
  const readStatus = options.status ?? getTerminalRemoteStatus;
  const probe = async (sessionId: string) => {
    const result = await readStatus(sessionId);
    const replacement = result.paired?.replacement;
    if (replacement && !stopped && ids.has(sessionId) && !terminalFences.has(sessionId)) {
      followReplacement(sessionId, replacement);
    }
    const session = sessionMap.get(sessionId);
    if (result.paired && endedForGood(result.paired) && session && !stopped && ids.has(sessionId) && !terminalFences.has(sessionId)) {
      // Fenced first: the expired state that carries this must not reach the resume path.
      terminalFences.add(sessionId);
      clearSlowProbe(sessionId);
      paused.delete(sessionId);
      options.dispatch({ type: "REMOTE_SESSION_GONE", sessionId: session.id, backendSessionId: sessionId, endRecorded: true });
    }
    return result;
  };
  // The target daemon restored the pane under a new session. The old id is finished; the rebound
  // session gets its own recovery, and every continuation for the old one stops at the fence.
  const followReplacement = (
    backendId: string,
    replacement: NonNullable<NonNullable<RemoteSessionStatusResponse["paired"]>["replacement"]>,
  ) => {
    const session = sessionMap.get(backendId);
    if (!session) return;
    terminalFences.add(backendId);
    clearSlowProbe(backendId);
    paused.delete(backendId);
    const state = replacement.continuity?.state;
    options.dispatch({
      type: "REBIND_SESSION_BACKEND",
      sessionId: session.id,
      backendSessionId: replacement.sessionId,
      daemonEpoch: replacement.daemonEpoch,
      incarnation: replacement.incarnation,
      recoveryKey: null,
      continuity: replacement.continuity ?? null,
      // A restored agent keeps its identity; a pane reopened as a shell does not.
      clearAgent: state === "interrupted" || state === "failed",
    });
  };
  const retry = options.retry ?? retryTerminalRemoteSession;
  const clock = options.clock ?? defaultRecoveryClock;
  const subscribeFn = options.subscribe ?? onTerminalRemoteStatus;

  const toStatus = (sessionId: string, result: RemoteSessionStatusResponse): SshRecoveryStatus =>
    result.details
      ? { sessionId, state: result.details.state, generation: result.details.generation, failure: result.details.failure, replayGap: result.details.replayGap }
      : result.paired
        ? pairedRecoveryStatus(sessionId, result.paired)
        : { sessionId, state: result.legacyDirectSsh ? "legacyLost" : "missing", generation: 0, failure: null, replayGap: null };
  const noteProbe = (sessionId: string, result: RemoteSessionStatusResponse) =>
    noteRecovery(sessionId, "probe", { state: toStatus(sessionId, result).state, failureKind: toStatus(sessionId, result).failure?.kind });

  const rearms = options.rearms ?? new Map<string, number>();
  const pendingMutationGenerations = new Map<string, number>();

  const rearm = async (sessionId: string, generation?: number): Promise<{ ok: boolean; blockedReason?: "auth_revoked" | "protocol_error" | "identity_conflict" }> => {
    if (stopped || terminalFences.has(sessionId)) return { ok: false };
    noteRecovery(sessionId, "rearm");
    const used = rearms.get(sessionId) ?? 0;
    rearms.set(sessionId, used + 1);
    if (generation !== undefined) {
      pendingMutationGenerations.set(sessionId, generation);
    }
    try {
      await retry(sessionId);
      return { ok: true };
    } catch (error) {
      if (isStructuredIpcError(error)) {
        const detailsKind = typeof error.details?.kind === "string" ? error.details.kind : "";
        if (detailsKind === "authentication" || error.code === "AUTHENTICATION_FAILED") {
          return { ok: false, blockedReason: "auth_revoked" };
        }
        if (detailsKind === "protocol" || error.code === "PROTOCOL_ERROR") {
          return { ok: false, blockedReason: "protocol_error" };
        }
        if (detailsKind === "staleGeneration") {
          return { ok: false, blockedReason: "identity_conflict" };
        }
        return { ok: false };
      }
      throw error;
    } finally {
      if (generation !== undefined && pendingMutationGenerations.get(sessionId) === generation) {
        pendingMutationGenerations.delete(sessionId);
      }
    }
  };

  const apply = (status: SshRecoveryStatus, daemonEpoch?: string | null) => {
    if (stopped) return;
    if (status.state === "connected") {
      rearms.delete(status.sessionId);
    } else if (isOver(status)) {
      terminalFences.add(status.sessionId);
    }
    options.dispatch({ type: "SESSION_REMOTE_STATUS", status, daemonEpoch });
  };

  const reconcile = async (
    status: SshRecoveryStatus,
    isCancelled?: () => boolean,
    capturedLatest?: SshRecoveryStatus
  ) => {
    try {
      const sessions = await list();
      if (stopped || (isCancelled && isCancelled())) return;
      if (capturedLatest !== undefined && latest.get(status.sessionId) !== capturedLatest) return;
      if (latest.get(status.sessionId) === status) {
        apply(status, sessions.find(s => s.sessionId === status.sessionId)?.daemonEpoch);
      }
    } catch (error) {
      if (!stopped && (!isCancelled || !isCancelled())) options.onError(error);
    }
  };

  const schedulers = new Map<string, RecoveryScheduler<RemoteSessionStatusResponse>>();
  const paused = new Set<string>();
  const slowProbing = new Set<string>();
  const slowProbeTimers = new Map<string, unknown>();
  /** Panes another device controls or that ended on their target, with their paired host once an event named it. */
  const held = new Map<string, string | null>();
  /** Checks of held panes in flight; true asks for one more. */
  const heldChecks = new Map<string, boolean>();
  let unlistenPanes: (() => void) | undefined;
  let watchingPanes = false;

  const clearSlowProbe = (backendId: string) => {
    const timer = slowProbeTimers.get(backendId);
    if (timer !== undefined) {
      slowProbeTimers.delete(backendId);
      clock.clearTimeout(timer);
    }
  };

  const runSlowProbe = async (backendId: string) => {
    if (stopped || !paused.has(backendId) || !ids.has(backendId) || terminalFences.has(backendId)) {
      return;
    }
    const observationBefore = latest.get(backendId);
    try {
      let result = await probe(backendId);
      noteProbe(backendId, result);
      if (stopped || !paused.has(backendId) || terminalFences.has(backendId)) return;
      if (latest.get(backendId) !== observationBefore) {
        scheduleSlowProbe(backendId);
        return;
      }
      let probedStatus = toStatus(backendId, result);
      if (isOver(probedStatus)) {
        terminalFences.add(backendId);
        paused.delete(backendId);
        clearSlowProbe(backendId);
        setLatest(backendId, probedStatus);
        apply(probedStatus);
        await reconcile(probedStatus, undefined, probedStatus);
        return;
      }
      if (isOnlyAsked(probedStatus)) {
        applyHeld(probedStatus);
        scheduleSlowProbe(backendId);
        return;
      }
      const fKind = result.details?.failure?.kind;
      if (fKind === "authentication" || fKind === "protocol" || fKind === "staleGeneration") {
        paused.delete(backendId);
        clearSlowProbe(backendId);
        setLatest(backendId, probedStatus);
        apply(probedStatus);
        return;
      }
      if (probedStatus.state === "connected") {
        resume(backendId);
        setLatest(backendId, probedStatus);
        apply(probedStatus);
        await reconcile(probedStatus, undefined, probedStatus);
        return;
      }
      if (probedStatus.state === "disconnected" || probedStatus.state === "missing") {
        slowProbing.add(backendId);
        let rearmRes: Awaited<ReturnType<typeof rearm>>;
        try {
          rearmRes = await rearm(backendId, probedStatus.generation);
        } finally {
          slowProbing.delete(backendId);
        }
        if (!rearmRes.ok && rearmRes.blockedReason) {
          paused.delete(backendId);
          clearSlowProbe(backendId);
          return;
        }
        if (stopped || !paused.has(backendId) || terminalFences.has(backendId)) return;
        if (latest.get(backendId) !== observationBefore) {
          scheduleSlowProbe(backendId);
          return;
        }
        result = await probe(backendId);
        noteProbe(backendId, result);
        if (stopped || !paused.has(backendId) || terminalFences.has(backendId)) return;
        if (latest.get(backendId) !== observationBefore) {
          scheduleSlowProbe(backendId);
          return;
        }
        probedStatus = toStatus(backendId, result);
        if (isOnlyAsked(probedStatus)) {
          applyHeld(probedStatus);
          scheduleSlowProbe(backendId);
          return;
        }
        const postRearmKind = result.details?.failure?.kind;
        if (
          postRearmKind === "authentication" ||
          postRearmKind === "protocol" ||
          postRearmKind === "staleGeneration"
        ) {
          paused.delete(backendId);
          clearSlowProbe(backendId);
          setLatest(backendId, probedStatus);
          apply(probedStatus);
          return;
        }
      }
      if (probedStatus.state === "connected") {
        resume(backendId);
        setLatest(backendId, probedStatus);
        apply(probedStatus);
        await reconcile(probedStatus, undefined, probedStatus);
        return;
      }
      if (isOver(probedStatus)) {
        terminalFences.add(backendId);
        paused.delete(backendId);
        clearSlowProbe(backendId);
        setLatest(backendId, probedStatus);
        apply(probedStatus);
        await reconcile(probedStatus, undefined, probedStatus);
        return;
      }
      if (probedStatus.state === "missing" && !isPendingSshSessionId(backendId)) {
        const streak = (missingStreaks.get(backendId) ?? 0) + 1;
        missingStreaks.set(backendId, streak);
        if (streak >= SSH_MISSING_CONFIRMATIONS) {
          missingStreaks.delete(backendId);
          const gone: SshRecoveryStatus = {
            sessionId: backendId,
            state: "expired",
            generation: probedStatus.generation,
            failure: { kind: "missing", message: "This machine no longer has the session" },
            replayGap: null,
          };
          terminalFences.add(backendId);
          paused.delete(backendId);
          clearSlowProbe(backendId);
          setLatest(backendId, gone);
          apply(gone);
          return;
        }
      } else {
        missingStreaks.delete(backendId);
      }
    } catch {
      // Keep waiting across host reboots or prolonged outages without surfacing noise.
    }
    if (!stopped && paused.has(backendId) && ids.has(backendId) && !terminalFences.has(backendId)) {
      scheduleSlowProbe(backendId);
    }
  };

  const scheduleSlowProbe = (backendId: string) => {
    const interval =
      options.slowProbeIntervalMs && options.slowProbeIntervalMs > 0
        ? options.slowProbeIntervalMs
        : SSH_PAUSED_PROBE_INTERVAL_MS;
    if (stopped || !paused.has(backendId) || !ids.has(backendId) || terminalFences.has(backendId)) return;
    if (slowProbeTimers.has(backendId)) return;
    const timer = clock.setTimeout(() => {
      slowProbeTimers.delete(backendId);
      if (!held.has(backendId)) {
        void runSlowProbe(backendId);
        return;
      }
      // Held panes are checked in one round, which the daemon answers from one list per host.
      for (const id of [...held.keys()]) {
        if (heldChecks.has(id)) continue;
        clearSlowProbe(id);
        void checkHeld(id);
      }
    }, interval);
    slowProbeTimers.set(backendId, timer);
  };

  const pause = (backendId: string) => {
    paused.add(backendId);
    noteRecovery(backendId, "paused");
    options.dispatch({ type: "SESSION_REMOTE_RECOVERY_PAUSED", backendSessionId: backendId, paused: true });
    scheduleSlowProbe(backendId);
  };

  /**
   * Another device controls the pane, or it ended and may be offered again: nothing here dials it
   * until the user does. It stays paused, and each check only reads whether it ended, was replaced or changed holder.
   */
  const applyHeld = (status: SshRecoveryStatus, hostId?: string) => {
    const backendId = status.sessionId;
    setLatest(backendId, status);
    apply(status);
    held.set(backendId, hostId ?? held.get(backendId) ?? null);
    schedulers.get(backendId)?.cancel();
    if (!paused.has(backendId)) pause(backendId);
    if (watchingPanes) return;
    watchingPanes = true;
    void (options.subscribePanesChanged ?? onPairedHostPanesChanged)((changedHostId) => {
      for (const [id, host] of held) {
        if (host === null || host === changedHostId) void checkHeld(id);
      }
    }).then((unsubscribe) => {
      if (stopped) unsubscribe();
      else unlistenPanes = unsubscribe;
    }).catch((error: unknown) => {
      watchingPanes = false;
      if (!stopped) options.onError(error);
    });
  };

  const checkHeld = async (backendId: string) => {
    if (heldChecks.has(backendId)) {
      heldChecks.set(backendId, true);
      return;
    }
    do {
      heldChecks.set(backendId, false);
      await runSlowProbe(backendId);
    } while (heldChecks.get(backendId) && held.has(backendId));
    heldChecks.delete(backendId);
  };

  const resume = (backendId: string) => {
    clearSlowProbe(backendId);
    paused.delete(backendId);
    held.delete(backendId);
    options.dispatch({ type: "SESSION_REMOTE_RECOVERY_PAUSED", backendSessionId: backendId, paused: false });
    noteRecovery(backendId, "resumed");
  };

  const getOrCreateScheduler = (backendId: string): RecoveryScheduler<RemoteSessionStatusResponse> => {
    let existing = schedulers.get(backendId);
    if (existing && !existing.getPhase().startsWith("cancel") && existing.getPhase() !== "exited") {
      return existing;
    }

    const sessionObj = sessionMap.get(backendId);
    const identity: LocalOrSshRecoveryIdentity = {
      kind: "ssh",
      frontendSessionId: sessionObj?.id ?? backendId,
      backendSessionId: backendId,
      expectedIncarnation: sessionObj?.incarnation ?? null,
    };

    const scheduler = new RecoveryScheduler<RemoteSessionStatusResponse>({
      identity,
      clock,
      initialDelayMs: options.initialDelayMs ?? 250,
      maxDelayMs: options.maxDelayMs ?? 4000,
      backoffFactor: options.backoffFactor ?? 2,
      attemptDeadlineMs: options.attemptDeadlineMs ?? 5000,
      attemptAction: async (attemptSignal): Promise<RecoveryAttemptResult<RemoteSessionStatusResponse>> => {
        noteRecovery(backendId, "attempt");
        const identityKey = scheduler.getIdentityKey();
        try {
          if (stopped || attemptSignal.isCancelled()) {
            return { kind: "cancelled" };
          }
          if (terminalFences.has(backendId)) {
            return { kind: "exited" };
          }

          const observationBefore = latest.get(backendId);
          if (observationBefore && isOver(observationBefore)) {
            terminalFences.add(backendId);
            return { kind: "exited" };
          }

          // Check if prior observation is already blocked; never dial on blocked failure
          const failureKindBefore = observationBefore?.failure?.kind;
          if (observationBefore?.state === "disconnected") {
            if (failureKindBefore === "authentication") {
              return { kind: "blocked", reason: "auth_revoked", error: observationBefore.failure };
            }
            if (failureKindBefore === "protocol") {
              return { kind: "blocked", reason: "protocol_error", error: observationBefore.failure };
            }
            if (failureKindBefore === "staleGeneration") {
              return { kind: "blocked", reason: "identity_conflict", error: observationBefore.failure };
            }
          }

          if (stopped || attemptSignal.isCancelled() || terminalFences.has(backendId)) {
            return { kind: "cancelled" };
          }

          // Initial PROBE first: query actual daemon state
          let result = await probe(backendId);
          noteProbe(backendId, result);
          if (stopped || attemptSignal.isCancelled() || terminalFences.has(backendId)) {
            return { kind: "cancelled" };
          }

          // EXACT FRESHNESS GUARD IMMEDIATELY AFTER FIRST PROBE:
          // A snapshot probe may NEVER overwrite or act upon intermediate stream events!
          const observationAfterFirstProbe = latest.get(backendId);
          if (terminalFences.has(backendId) || observationAfterFirstProbe !== observationBefore) {
            // Intermediate event arrived while probe was pending: probe is stale. Discard immediately without rearm!
            return { kind: "retryable", reason: "transport" };
          }

          let probedStatus = toStatus(backendId, result);

          // If a rearm mutation for this exact generation is still pending from an earlier attempt,
          // do not dial again or await uncertain mutation; return retryable boundedly.
          if (
            probedStatus.state === "disconnected" &&
            pendingMutationGenerations.get(backendId) === probedStatus.generation
          ) {
            return { kind: "retryable", reason: "transport" };
          }

          // Classify probed failures BEFORE any rearm decision
          if (isOver(probedStatus)) {
            terminalFences.add(backendId);
            setLatest(backendId, probedStatus);
            apply(probedStatus);
            await reconcile(probedStatus, () => attemptSignal.isCancelled(), probedStatus);
            return { kind: "exited" };
          }

          if (isOnlyAsked(probedStatus)) {
            applyHeld(probedStatus);
            return { kind: "cancelled" };
          }

          if (result.details?.failure) {
            const fKind = result.details.failure.kind;
            if (fKind === "authentication") {
              setLatest(backendId, probedStatus);
              apply(probedStatus);
              return { kind: "blocked", reason: "auth_revoked", error: result.details.failure };
            }
            if (fKind === "protocol") {
              setLatest(backendId, probedStatus);
              apply(probedStatus);
              return { kind: "blocked", reason: "protocol_error", error: result.details.failure };
            }
            if (fKind === "staleGeneration") {
              setLatest(backendId, probedStatus);
              apply(probedStatus);
              return { kind: "blocked", reason: "identity_conflict", error: result.details.failure };
            }
          }

          // If first probe shows disconnected or unknown to this daemon without details, rearm within same bounded attempt
          const needsRearm =
            probedStatus.state === "missing" ||
            probedStatus.state === "disconnected";

          if (needsRearm) {
            const rearmRes = await rearm(backendId, probedStatus.generation);
            if (!rearmRes.ok && rearmRes.blockedReason) {
              return { kind: "blocked", reason: rearmRes.blockedReason };
            }
            if (stopped || attemptSignal.isCancelled() || terminalFences.has(backendId)) {
              return { kind: "cancelled" };
            }

            // Freshness check after rearm before second probe:
            const observationAfterRearm = latest.get(backendId);
            if (terminalFences.has(backendId) || observationAfterRearm !== observationBefore) {
              return { kind: "retryable", reason: "transport" };
            }

            result = await probe(backendId);
            noteProbe(backendId, result);
            if (stopped || attemptSignal.isCancelled() || terminalFences.has(backendId)) {
              return { kind: "cancelled" };
            }

            // Freshness check after second probe:
            const observationAfterSecondProbe = latest.get(backendId);
            if (terminalFences.has(backendId) || observationAfterSecondProbe !== observationBefore) {
              return { kind: "retryable", reason: "transport" };
            }

            probedStatus = toStatus(backendId, result);
          }

          // All freshness checks passed; apply probed status safely
          if (isOnlyAsked(probedStatus)) {
            applyHeld(probedStatus);
            return { kind: "cancelled" };
          }
          setLatest(backendId, probedStatus);
          apply(probedStatus);
          await reconcile(probedStatus, () => attemptSignal.isCancelled(), probedStatus);

          if (stopped || attemptSignal.isCancelled()) {
            return { kind: "cancelled" };
          }

          if (probedStatus.state === "connected") {
            return { kind: "ready", value: result };
          }

          if (isOver(probedStatus)) {
            terminalFences.add(backendId);
            return { kind: "exited" };
          }

          if (result.details?.failure) {
            const fKind = result.details.failure.kind;
            if (fKind === "authentication") {
              return { kind: "blocked", reason: "auth_revoked", error: result.details.failure };
            }
            if (fKind === "protocol") {
              return { kind: "blocked", reason: "protocol_error", error: result.details.failure };
            }
            if (fKind === "staleGeneration") {
              return { kind: "blocked", reason: "identity_conflict", error: result.details.failure };
            }
          }

          if (probedStatus.state === "reconnecting") {
            return { kind: "retryable", reason: "transport" };
          }

          if (probedStatus.state !== "missing" || isPendingSshSessionId(backendId)) {
            missingStreaks.delete(backendId);
            return { kind: "retryable", reason: "transport" };
          }
          const streak = (missingStreaks.get(backendId) ?? 0) + 1;
          missingStreaks.set(backendId, streak);
          if (streak < SSH_MISSING_CONFIRMATIONS) {
            return { kind: "retryable", reason: "owner_unknown" };
          }
          missingStreaks.delete(backendId);
          const gone: SshRecoveryStatus = {
            sessionId: backendId,
            state: "expired",
            generation: probedStatus.generation,
            failure: { kind: "missing", message: "This machine no longer has the session" },
            replayGap: null,
          };
          terminalFences.add(backendId);
          setLatest(backendId, gone);
          apply(gone);
          return { kind: "exited" };
        } catch (error) {
          if (!stopped && !attemptSignal.isCancelled()) {
            options.onError(error);
          }
          return { kind: "retryable", reason: "transport", error };
        } finally {
          options.onAttemptSettled?.({
            backendSessionId: backendId,
            token: attemptSignal.token,
            identityKey,
            attemptNumber: attemptSignal.attemptNumber,
          });
        }
      },
    });

    if (options.onOutcome) {
      scheduler.subscribe((outcome) => {
        options.onOutcome?.({ ...outcome, backendSessionId: backendId });
      });
    }

    // Subscribed after `onOutcome` so observers see the last retryable outcome before the cancel.
    scheduler.subscribe((outcome) => {
      if (
        outcome.phase !== "retryable" ||
        outcome.attempt < SSH_AUTO_RETRY_LIMIT ||
        stopped ||
        paused.has(backendId) ||
        schedulers.get(backendId) !== scheduler
      ) return;
      // Cancelling drops the pending backoff timer; the cancelled scheduler is replaced on resume.
      scheduler.cancel();
      pause(backendId);
    });

    schedulers.set(backendId, scheduler);
    return scheduler;
  };

  const handleStreamEvent = async (status: TerminalRemoteStatus) => {
    if (stopped || !ids.has(status.sessionId) || terminalFences.has(status.sessionId)) return;

    // 1. Monotonic authority fence: reject stale generation against max observed probe or stream BEFORE publication
    // A paired proxy between controllers reports generation 0; that is its current state, not an older one.
    const maxObserved = maxObservedGenerations.get(status.sessionId);
    const pairedWithoutController = status.generation === 0 && status.descriptor != null && "incarnation" in status.descriptor;
    if (maxObserved !== undefined && status.generation < maxObserved && !pairedWithoutController) {
      return;
    }
    maxObservedGenerations.set(status.sessionId, Math.max(maxObserved ?? 0, status.generation));
    // A stream event proves the daemon still knows the session.
    missingStreaks.delete(status.sessionId);

    const previousStatus = latest.get(status.sessionId);
    const previous = previousStatus?.state;
    // A repeat of the status already published changes nothing: re-dispatching it and re-listing
    // every session per repeat is what saturated the WebView main thread.
    const unchanged = previousStatus !== undefined && sameRemoteStatus(previousStatus, status);
    if (isControlConflict(status)) {
      const host = status.descriptor && "hostId" in status.descriptor ? status.descriptor.hostId : undefined;
      const known = held.get(status.sessionId);
      if (!unchanged || known === undefined || known !== (host ?? known)) applyHeld(status, host);
      return;
    }
    // Paused recovery stays paused through repeats and through the `reconnecting` echo triggered
    // by our own slow-probe `rearm`; an external status change or `connected` resumes it.
    let resumed = false;
    if (paused.has(status.sessionId)) {
      if (slowProbing.has(status.sessionId) && status.state === "reconnecting") return;
      if (status.state !== "connected" && (unchanged || sameParkedObservation(previousStatus, status))) return;
      resume(status.sessionId);
      resumed = true;
    }
    const scheduler = getOrCreateScheduler(status.sessionId);

    if (status.state === "connected") {
      if (!unchanged) {
        setLatest(status.sessionId, status);
        apply(status);
        void reconcile(status, undefined, status);
      }

      if (scheduler.getPhase() !== "ready") {
        const proof: RecoveryReceiptProof = {
          token: scheduler.getToken(),
          identityKey: scheduler.getIdentityKey(),
        };
        scheduler.reportReady(status, proof);
      }
      return;
    }

    if (status.state === "reconnecting") {
      if (!unchanged) {
        setLatest(status.sessionId, status);
        apply(status);
        void reconcile(status, undefined, status);
      }

      if (scheduler.getPhase() === "ready" || resumed) {
        scheduler.start(false);
      }
      return;
    }

    if (status.state === "expired") {
      // Stream contract: TerminalRemoteStatus is produced by src-tauri/src/terminal/remote.rs (emit_remote_status)
      // on target EOF/exit. Because TerminalRemoteStatus lacks an incarnation field, we must not mint a local scheduler
      // token as liveness proof alone. Validate against fresh matching describe owner authority before terminal fence:
      const capturedIdentityKey = scheduler.getIdentityKey();
      const capturedLatest = latest.get(status.sessionId);
      const capturedVersion = latestVersions.get(status.sessionId) ?? 0;
      const capturedEventGen = status.generation;

      let probeRes: RemoteSessionStatusResponse;
      try {
        probeRes = await probe(status.sessionId);
      } catch {
        // Ambiguous probe failure: maintain pending retry, do not fence
        if (!stopped && ids.has(status.sessionId) && !terminalFences.has(status.sessionId)) {
          scheduler.wake();
        }
        return;
      }
      noteProbe(status.sessionId, probeRes);

      // Check unchanged current owner and no newer event after await (incl same-gen connected, rebind, or close):
      if (
        stopped ||
        !ids.has(status.sessionId) ||
        terminalFences.has(status.sessionId) ||
        schedulers.get(status.sessionId) !== scheduler ||
        scheduler.getIdentityKey() !== capturedIdentityKey ||
        latest.get(status.sessionId) !== capturedLatest ||
        (latestVersions.get(status.sessionId) ?? 0) !== capturedVersion
      ) {
        return; // Intervening event (e.g. newer connected, rebind, close) invalidated this held probe
      }

      const probed = toStatus(status.sessionId, probeRes);

      // Match probed authority identity + generation, not state alone:
      // For remote details, descriptor backendSessionId must match and generation must match the expired event.
      const authorityMatches =
        probed.sessionId === status.sessionId &&
        (probeRes.details
          ? probeRes.details.descriptor.backendSessionId === status.sessionId &&
            probeRes.details.generation === capturedEventGen
          : probeRes.paired
            ? probeRes.paired.generation === capturedEventGen
            : probeRes.legacyDirectSsh === true);

      // Verify that describe authority confirms affirmative exit for this exact identity and generation
      if (authorityMatches && isOnlyAsked(probed)) {
        applyHeld(probed);
      } else if (authorityMatches && isOver(probed)) {
        terminalFences.add(status.sessionId);
        setLatest(status.sessionId, probed);
        apply(probed);
        await reconcile(probed, undefined, probed);
        const proof: RecoveryReceiptProof = {
          token: scheduler.getToken(),
          identityKey: capturedIdentityKey,
        };
        scheduler.reportExit(undefined, proof);
      } else {
        // Target is not confirmed exited (e.g. newer connected, different generation, or ambiguous):
        // maintain pending retry on ambiguity; do not fence.
        if (probed.generation >= capturedEventGen) {
          setLatest(status.sessionId, probed);
          apply(probed);
          void reconcile(probed, undefined, probed);
          if (probed.state === "connected") {
            const proof: RecoveryReceiptProof = {
              token: scheduler.getToken(),
              identityKey: capturedIdentityKey,
            };
            scheduler.reportReady(probed, proof);
          } else if (probed.state === "disconnected") {
            scheduler.wake();
          }
        } else {
          scheduler.wake();
        }
      }
      return;
    }

    if (status.state === "disconnected") {
      if (unchanged) return;
      setLatest(status.sessionId, status);
      apply(status);
      void reconcile(status, undefined, status);

      if (previous !== "disconnected" || resumed) {
        scheduler.wake();
      }
      return;
    }
  };

  const resumeAllPaused = () => {
    if (stopped) return;
    for (const backendId of [...paused]) {
      if (!ids.has(backendId) || terminalFences.has(backendId)) {
        paused.delete(backendId);
        continue;
      }
      if (held.has(backendId)) {
        void checkHeld(backendId);
        continue;
      }
      resume(backendId);
      getOrCreateScheduler(backendId).start(true);
    }
  };
  const onlineTarget = typeof window === "undefined" ? null : window;
  onlineTarget?.addEventListener("online", resumeAllPaused);
  onlineTarget?.addEventListener("focus", resumeAllPaused);

  const subscriptionIdentity: LocalOrSshRecoveryIdentity = {
    kind: "ssh",
    frontendSessionId: "stream_subscription",
    backendSessionId: "stream_subscription",
    expectedIncarnation: null,
  };

  const subscriptionScheduler = new RecoveryScheduler<() => void>({
    identity: subscriptionIdentity,
    clock,
    initialDelayMs: options.initialDelayMs ?? 250,
    maxDelayMs: options.maxDelayMs ?? 4000,
    backoffFactor: options.backoffFactor ?? 2,
    attemptDeadlineMs: options.attemptDeadlineMs ?? 5000,
    attemptAction: async (attemptSignal): Promise<RecoveryAttemptResult<() => void>> => {
      if (stopped || attemptSignal.isCancelled()) {
        return { kind: "cancelled" };
      }
      try {
        const dispose = await subscribeFn(handleStreamEvent);
        if (stopped || attemptSignal.isCancelled()) {
          dispose();
          return { kind: "cancelled" };
        }
        unlisten = dispose;
        return { kind: "ready", value: dispose };
      } catch (error) {
        if (!stopped && !attemptSignal.isCancelled()) {
          options.onError(error);
        }
        return { kind: "retryable", reason: "transport", error };
      }
    },
  });

  if (options.onOutcome) {
    subscriptionScheduler.subscribe((outcome) => {
      options.onOutcome?.({ ...outcome, backendSessionId: "stream_subscription" });
    });
  }

  const subscribed = new Promise<void>((resolve) => {
    if (subscriptionScheduler.getPhase() === "ready") {
      resolve();
      return;
    }
    const unsub = subscriptionScheduler.subscribe((outcome) => {
      if (outcome.phase === "ready") {
        unsub();
        resolve();
      }
    });
    subscriptionScheduler.start(true);
  });

  const ready = subscribed.then(async () => {
    if (stopped) return;
    await Promise.all([...ids].map(async sessionId => {
      if (stopped || terminalFences.has(sessionId)) return;
      const scheduler = getOrCreateScheduler(sessionId);
      await new Promise<void>((resolve) => {
        let settled = false;
        const finish = () => {
          if (!settled) {
            settled = true;
            unsub();
            resolve();
          }
        };
        const unsub = scheduler.subscribe((outcome) => {
          if (outcome.phase === "ready" || outcome.phase === "exited" || outcome.phase === "blocked" ||
              outcome.phase === "retryable" || outcome.phase === "cancelled") {
            finish();
          }
        });
        scheduler.start(true);
        if (!scheduler.isInFlight() && !scheduler.isTimerPending()) {
          finish();
        }
      });
    }));
  });

  return {
    subscribed,
    ready,
    /** Ignores the session's events while its close is pending; call the result if it is refused. */
    suspendSession: (backendId: string): (() => void) => {
      if (terminalFences.has(backendId)) return () => {};
      terminalFences.add(backendId);
      return () => {
        terminalFences.delete(backendId);
      };
    },
    closeSession: (backendId: string) => {
      ids.delete(backendId);
      clearSlowProbe(backendId);
      const scheduler = schedulers.get(backendId);
      if (scheduler) {
        scheduler.dispose();
        schedulers.delete(backendId);
      }
      latest.delete(backendId);
      maxObservedGenerations.delete(backendId);
      latestVersions.set(backendId, (latestVersions.get(backendId) ?? 0) + 1);
      terminalFences.add(backendId);
      paused.delete(backendId);
      held.delete(backendId);
    },
    stop: () => {
      stopped = true;
      onlineTarget?.removeEventListener("online", resumeAllPaused);
      onlineTarget?.removeEventListener("focus", resumeAllPaused);
      for (const timer of slowProbeTimers.values()) {
        clock.clearTimeout(timer);
      }
      slowProbeTimers.clear();
      paused.clear();
      held.clear();
      unlistenPanes?.();
      unlisten?.();
      unlisten = undefined;
      subscriptionScheduler.dispose();
      for (const scheduler of schedulers.values()) {
        scheduler.dispose();
      }
      schedulers.clear();
    },
  };
}

/** A pane that ended on its target but may be offered again there: read, never dialed. */
function isCrashed(status: SshRecoveryStatus): boolean {
  return status.state === "expired" && status.continuity?.mayReturn === true;
}

function isOver(status: SshRecoveryStatus): boolean {
  return (status.state === "expired" || status.state === "legacyLost") && !isCrashed(status);
}

function isOnlyAsked(status: SshRecoveryStatus): boolean {
  return isControlConflict(status) || isCrashed(status);
}

/** Another device controls the pane, so its machine refused this attach. */
function isControlConflict(status: SshRecoveryStatus): boolean {
  return status.state === "disconnected" && status.failure?.message === "CONTROL_CONFLICT";
}

function sameRemoteStatus(a: SshRecoveryStatus, b: SshRecoveryStatus): boolean {
  return a.state === b.state
    && a.generation === b.generation
    && (a.daemonEpoch ?? null) === (b.daemonEpoch ?? null)
    && (a.incarnation ?? null) === (b.incarnation ?? null)
    && a.failure?.kind === b.failure?.kind
    && a.failure?.message === b.failure?.message
    && (a.failure?.holder ?? null) === (b.failure?.holder ?? null)
    && (a.failure?.takeover ?? false) === (b.failure?.takeover ?? false)
    && a.replayGap?.requestedAfterCursor === b.replayGap?.requestedAfterCursor
    && a.replayGap?.availableFromCursor === b.replayGap?.availableFromCursor;
}

/**
 * The probe that precedes a pause publishes a status without the stream's `daemonEpoch` and
 * `incarnation`, so a stream repeat of that same park is matched on what the daemon observed.
 */
function sameParkedObservation(previous: SshRecoveryStatus | undefined, status: SshRecoveryStatus): boolean {
  return previous !== undefined
    && !isControlConflict(previous)
    && previous.state === status.state
    && previous.generation === status.generation
    && previous.failure?.kind === status.failure?.kind;
}

/**
 * One list call in flight at a time. Callers that arrive while it runs share a single follow-up
 * call, so each still sees a result issued after it asked, but a burst of remote status events
 * cannot queue one list per event behind the shared daemon connection.
 */
export function coalesceListCalls<T>(list: () => Promise<T>): () => Promise<T> {
  let inFlight: Promise<T> | null = null;
  let queued: Promise<T> | null = null;
  const run = (): Promise<T> => {
    const current = list().finally(() => {
      if (inFlight === current) inFlight = null;
    });
    inFlight = current;
    return current;
  };
  return () => {
    if (!inFlight) return run();
    if (!queued) {
      const next = inFlight.catch(() => undefined).then(() => {
        queued = null;
        return run();
      });
      queued = next;
    }
    return queued;
  };
}
