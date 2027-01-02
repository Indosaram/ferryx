import { useEffect, useMemo, useSyncExternalStore } from "react";
import { backendSessionIdOf, groupOf, isSessionLeaseStale, sessionLeaseExpiresAtMs } from "./supervisorPanel/sessionAttention";
import { subscribePairedHostReachability } from "./pairedHostReachability";
import * as tauri from "./tauri";
import type { AttentionGroup, Escalation, FleetSession, PanelEvent, PanelSnapshot } from "./supervisorPanel/contract";
import { emptyPanelSnapshot } from "./supervisorPanel/emptySnapshot";
import { applyPanelEvent } from "./supervisorPanel/model";

export type SessionStatusSource = {
  load?: () => Promise<PanelSnapshot>;
  subscribe?: (handler: (event: PanelEvent) => void) => Promise<() => void>;
  subscribeReachability?: (handler: () => void) => () => void;
};

export interface SessionStatusSnapshot extends PanelSnapshot {
  sessionsByRef: ReadonlyMap<string, FleetSession>;
  sessionsByBackendId: ReadonlyMap<string, FleetSession>;
  decisionsBySessionRef: ReadonlyMap<string, Escalation>;
  version: number;
  baseline: boolean;
}

export function effectiveSessionAttentionGroup(session: FleetSession, nowMs = Date.now()): AttentionGroup {
  const group = groupOf(session);
  return isSessionLeaseStale(session, nowMs) && (group === "working" || group === "needsYou")
    ? "seen" : group;
}

type Ack = { episodeId: string | null; promptId: string | null; ackedAtMs: number };

/** Spacing of the full-panel refetches a device keeps doing while its hub reports setupRequired. */
const SETUP_REQUIRED_REFRESH_MS = 5000;

function createStore(source: SessionStatusSource = {}) {
  let raw = emptyPanelSnapshot();
  let version = 0;
  const listeners = new Set<() => void>();
  const removedTombstones = new Map<string, number>();
  const optimisticAcksByRef = new Map<string, Ack>();
  // Retain dismissed identities after a new episode arrives: a delayed old frame is not new.
  const dismissedByRef = new Map<string, Ack[]>();
  let sequence = 0;
  let generation = 0;
  let started: Promise<void> | null = null;
  let inFlight: Promise<void> | null = null;
  let journal: PanelEvent[] | null = null;
  let unlisten: (() => void) | undefined;
  let stopReachability: (() => void) | undefined;
  let leaseTimer: ReturnType<typeof setTimeout> | undefined;
  let reloadTimer: ReturnType<typeof setTimeout> | undefined;
  let failures = 0;
  let nextReloadAt = 0;
  let setupRefreshNotBefore = 0;
  let loaded = false;
  let resyncPending = false;

  function isAcked(ref: string, episodeId?: string | null, promptId?: string | null): boolean {
    return (dismissedByRef.get(ref) ?? []).some((ack) => {
      if (ack.episodeId !== null && episodeId != null && ack.episodeId !== episodeId) return false;
      if (ack.promptId !== null && promptId != null && ack.promptId !== promptId) return false;
      return (ack.episodeId !== null && ack.episodeId === episodeId)
        || (ack.promptId !== null && ack.promptId === promptId)
        || (ack.episodeId === null && ack.promptId === null);
    });
  }

  function derive(baseline: boolean): SessionStatusSnapshot {
    const sessions = raw.sessions.map((session) => {
      const effectiveGroup = effectiveSessionAttentionGroup(session);
      const acked = effectiveGroup !== "working"
        && isAcked(session.sessionRef, session.episodeId, session.pendingPrompt?.promptId);
      const group = acked ? "seen" : effectiveGroup;
      // An acknowledged completion is marked seen even when the group was already seen (the
      // supervisor handles it), so a later turn on the pane cannot draw it as unread again.
      const ackedCompletion = acked && session.completedAtMs != null
        && (session.lastSeenAtMs ?? 0) < session.completedAtMs;
      // The one derivation: every reader takes the row's group as it is written here.
      if (group === (session.attention?.group ?? groupOf(session)) && !ackedCompletion) return session;
      return {
        ...session,
        ...(acked && session.completedAtMs != null
          ? { lastSeenAtMs: Math.max(session.lastSeenAtMs ?? 0, session.completedAtMs) }
          : {}),
        attention: {
          axes: {
            ...(session.attention?.axes ?? {
              demand: "none" as const, activity: "stopped" as const, completion: "none" as const,
              ownership: "owner" as const,
            }),
            read: acked || group === "seen" ? "read" as const : (session.attention?.axes?.read ?? ("unread" as const)),
          },
          group,
        },
      };
    });
    const decisions = raw.decisions.filter((decision) => {
      const session = raw.sessions.find((row) => row.sessionRef === decision.sessionRef);
      return !isAcked(decision.sessionRef, session?.episodeId, decision.prompt.promptId)
        && !(session && isSessionLeaseStale(session) && groupOf(session) === "needsYou");
    });
    return {
      ...raw, sessions, decisions, version: version++, baseline,
      sessionsByRef: new Map(sessions.map((session) => [session.sessionRef, session])),
      sessionsByBackendId: new Map(sessions.map((session) => [backendSessionIdOf(session.sessionRef), session])),
      decisionsBySessionRef: new Map(decisions.map((decision) => [decision.sessionRef, decision])),
    };
  }
  let snapshot = derive(true);

  function publish(baseline = false) {
    if (leaseTimer !== undefined) clearTimeout(leaseTimer);
    leaseTimer = undefined;
    snapshot = derive(baseline);
    const now = Date.now();
    let soonest = Infinity;
    for (const session of raw.sessions) {
      const group = groupOf(session);
      const leaseExpiresAtMs = sessionLeaseExpiresAtMs(session);
      if ((group === "working" || group === "needsYou") && leaseExpiresAtMs != null
        && leaseExpiresAtMs >= now) soonest = Math.min(soonest, leaseExpiresAtMs);
    }
    if (Number.isFinite(soonest)) leaseTimer = setTimeout(() => publish(), Math.min(soonest - now + 1, 2_147_483_647));
    for (const listener of [...listeners]) listener();
  }

  function clearNullAck(ref: string) {
    const currentAck = optimisticAcksByRef.get(ref);
    if (currentAck && currentAck.episodeId === null && currentAck.promptId === null) {
      optimisticAcksByRef.delete(ref);
    }
    const remaining = (dismissedByRef.get(ref) ?? []).filter((item) => item.episodeId !== null || item.promptId !== null);
    if (remaining.length > 0) dismissedByRef.set(ref, remaining);
    else dismissedByRef.delete(ref);
  }

  function observeIdentity(
    ref: string,
    episodeId: string | null | undefined,
    promptId: string | null | undefined,
    liveWorking = false,
  ) {
    if (liveWorking && episodeId == null && promptId == null) {
      clearNullAck(ref);
    }
    const ack = optimisticAcksByRef.get(ref);
    if (!ack) return;
    if ((episodeId != null && episodeId !== ack.episodeId) || (promptId != null && promptId !== ack.promptId)) {
      optimisticAcksByRef.delete(ref);
      // A ref-only ack ends at the first explicit new identity.
      const remaining = (dismissedByRef.get(ref) ?? []).filter((item) => item.episodeId !== null || item.promptId !== null);
      if (remaining.length > 0) dismissedByRef.set(ref, remaining);
      else dismissedByRef.delete(ref);
    }
  }

  function scheduleReload() {
    if (inFlight) { resyncPending = true; return; }
    if (reloadTimer !== undefined) return;
    reloadTimer = setTimeout(() => {
      reloadTimer = undefined;
      if (raw.setupRequired) setupRefreshNotBefore = Date.now() + SETUP_REQUIRED_REFRESH_MS;
      void reload();
    }, Math.max(250, nextReloadAt - Date.now()));
  }

  function apply(event: PanelEvent) {
    sequence++;
    if (event.type === "panel.resync") { scheduleReload(); return; }
    if (event.type === "panel.sessionRemoved") removedTombstones.set(event.sessionRef, sequence);
    if (event.type === "panel.session") {
      // A holder announces a paired machine's pane with only its ref (`session` is omitted):
      // that frame is a presence hint for this fleet, not a snapshot row to upsert.
      const session = event.session;
      if (!session) return;
      const current = raw.sessions.find((row) => row.sessionRef === session.sessionRef);
      if (current && current.updatedAtMs > session.updatedAtMs) return;
      const liveWorking = effectiveSessionAttentionGroup(session) === "working";
      if (!liveWorking
        && isAcked(session.sessionRef, session.episodeId, session.pendingPrompt?.promptId)
        && !optimisticAcksByRef.has(session.sessionRef)) return;
      removedTombstones.delete(session.sessionRef);
      observeIdentity(session.sessionRef, session.episodeId, session.pendingPrompt?.promptId, liveWorking);
    }
    if (event.type === "panel.decision" && event.decision) {
      if (removedTombstones.has(event.sessionRef)) return;
      if (isAcked(event.sessionRef, undefined, event.decision.prompt.promptId)
        && !optimisticAcksByRef.has(event.sessionRef)) return;
      const current = raw.decisions.find((row) => row.sessionRef === event.sessionRef);
      if (!current || current.createdAtMs <= event.decision.createdAtMs) {
        observeIdentity(event.sessionRef, undefined, event.decision.prompt.promptId);
      }
    }
    journal?.push(event);
    raw = applyPanelEvent(raw, event);
    publish();
    if (started && !inFlight) {
      if (!loaded) void reload();
      // A standby device reports setupRequired for as long as its hub is down; refetching the
      // whole panel per event there is a hot loop, so those refreshes are spaced by the throttle:
      // the first event reads at once (the owner may just have enabled the supervisor), and
      // events inside the following window share one deferred read.
      else if (raw.setupRequired) {
        if (Date.now() >= setupRefreshNotBefore) {
          setupRefreshNotBefore = Date.now() + SETUP_REQUIRED_REFRESH_MS;
          void reload();
        } else {
          nextReloadAt = Math.max(nextReloadAt, setupRefreshNotBefore);
          scheduleReload();
        }
      }
    }
  }

  function reload(): Promise<void> {
    if (inFlight) return inFlight;
    const epoch = generation;
    journal = [];
    const load = source.load ?? (() => tauri.getSupervisorPanel());
    // Invoke synchronously so callers can await the exact source request.
    let request: Promise<PanelSnapshot>;
    try { request = load(); } catch (error) { request = Promise.reject(error); }
    inFlight = request.then((initial) => {
      if (epoch !== generation) return;
      let next = { ...emptyPanelSnapshot(), ...initial };
      // Preserve newer reports without making omitted rows immortal across authoritative loads.
      for (const session of raw.sessions) {
        // At an equal stamp the loaded row is the authoritative one.
        if (next.sessions.some((row) => row.sessionRef === session.sessionRef && row.updatedAtMs < session.updatedAtMs)) {
          next = applyPanelEvent(next, { type: "panel.session", session });
        }
      }
      for (const decision of raw.decisions) {
        if (next.decisions.some((row) => row.sessionRef === decision.sessionRef)) {
          next = applyPanelEvent(next, { type: "panel.decision", sessionRef: decision.sessionRef, decision });
        }
      }
      for (const event of journal ?? []) next = applyPanelEvent(next, event);
      next.sessions = next.sessions.filter((row) => !removedTombstones.has(row.sessionRef));
      next.decisions = next.decisions.filter((row) => !removedTombstones.has(row.sessionRef));
      for (const session of next.sessions) {
        observeIdentity(
          session.sessionRef,
          session.episodeId,
          session.pendingPrompt?.promptId,
          effectiveSessionAttentionGroup(session) === "working",
        );
      }
      for (const decision of next.decisions) observeIdentity(decision.sessionRef, undefined, decision.prompt.promptId);
      raw = next;
      const baseline = !loaded && sequence === 0;
      loaded = true;
      failures = 0;
      nextReloadAt = Date.now() + 1000;
      publish(baseline);
    }, (error: unknown) => {
      if (epoch !== generation) return;
      failures++;
      nextReloadAt = Date.now() + Math.min(30_000, 1000 * 2 ** Math.min(failures - 1, 5));
      console.warn("session status refresh failed", error);
    }).finally(() => {
      if (epoch !== generation) return;
      inFlight = null;
      journal = null;
      if (failures || resyncPending) {
        resyncPending = false;
        scheduleReload();
      }
    });
    return inFlight;
  }

  function start(): Promise<void> {
    if (started) return started;
    const epoch = generation;
    let subscription: Promise<() => void>;
    try { subscription = (source.subscribe ?? ((handler) => tauri.onSupervisorPanelEvent(handler)))(apply); }
    catch (error) { subscription = Promise.reject(error); }
    // Register first, but do not let an unavailable event transport prevent the baseline read.
    void subscription.then((stop) => { if (epoch !== generation) stop(); else unlisten = stop; },
      (error: unknown) => { console.warn("session status subscription failed", error); });
    stopReachability = (source.subscribeReachability ?? subscribePairedHostReachability)(scheduleReload);
    started = reload();
    return started;
  }

  return {
    start, reload, apply,
    getSnapshot: () => snapshot,
    subscribe: (listener: () => void) => { listeners.add(listener); return () => { listeners.delete(listener); }; },
    isAcked,
    ack(ref: string, episodeId?: string | null, promptId?: string | null) {
      const session = raw.sessions.find((row) => row.sessionRef === ref);
      const decision = raw.decisions.find((row) => row.sessionRef === ref);
      const ack = { episodeId: episodeId ?? session?.episodeId ?? null,
        promptId: promptId ?? decision?.prompt.promptId ?? session?.pendingPrompt?.promptId ?? null,
        ackedAtMs: Date.now() };
      optimisticAcksByRef.set(ref, ack);
      dismissedByRef.set(ref, [...(dismissedByRef.get(ref) ?? []), ack]);
      publish();
    },
    stop() {
      generation++;
      unlisten?.();
      stopReachability?.();
      if (leaseTimer !== undefined) clearTimeout(leaseTimer);
      if (reloadTimer !== undefined) clearTimeout(reloadTimer);
      listeners.clear();
    },
  };
}

let store = createStore();
export const getSessionStatusSnapshot = () => store.getSnapshot();
export const subscribeSessionStatusStore = (listener: () => void) => store.subscribe(listener);
export const startSessionStatusStore = () => store.start();
export const refreshSessionStatusStore = () => store.reload();
export const applySessionStatusEvent = (event: PanelEvent) => store.apply(event);
export const recordOptimisticAck = (sessionRef: string, episodeId?: string | null, promptId?: string | null) => store.ack(sessionRef, episodeId, promptId);
export const isEpisodeOptimisticallyAcked = (sessionRef: string, episodeId?: string | null, promptId?: string | null) => store.isAcked(sessionRef, episodeId, promptId);
export function configureSessionStatusStoreSourceForTests(source: SessionStatusSource): void {
  store.stop();
  store = createStore(source);
}
export function resetSessionStatusStoreForTests(): void { configureSessionStatusStoreSourceForTests({}); }

/** Overrides are isolated test stores; all default consumers share the singleton. */
export function useSessionStatusSnapshot(source: SessionStatusSource = {}): SessionStatusSnapshot {
  const { load, subscribe } = source;
  const isolated = useMemo(() => load || subscribe ? createStore({ load, subscribe }) : null, [load, subscribe]);
  useEffect(() => {
    void (isolated ?? store).start();
    return () => isolated?.stop();
  }, [isolated]);
  return useSyncExternalStore(isolated?.subscribe ?? subscribeSessionStatusStore,
    isolated?.getSnapshot ?? getSessionStatusSnapshot, isolated?.getSnapshot ?? getSessionStatusSnapshot);
}
