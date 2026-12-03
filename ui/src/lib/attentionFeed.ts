// The daemon's attention group per backend session, read from the same supervisor panel snapshot
// and `panel.session` frames the panel renders. The badge and the desktop notifications count
// from it; a session the daemon reports no attention for (an older peer) is absent here.
import {
  applySessionStatusEvent, getSessionStatusSnapshot, refreshSessionStatusStore,
  resetSessionStatusStoreForTests, startSessionStatusStore, subscribeSessionStatusStore,
} from "./sessionStatusStore";
import type { AttentionGroup, FleetSession, PanelEvent } from "./supervisorPanel/contract";

export type DaemonAttention = {
  group: AttentionGroup;
  reason: string | null;
  updatedAtMs: number;
};

export type AttentionChange = {
  backendSessionId: string;
  previous: DaemonAttention | undefined;
  next: DaemonAttention | undefined;
};

const byBackendSessionId = new Map<string, DaemonAttention>();
/** `baseline` is true for the snapshot load: what was already there is state, not news. */
type AttentionListener = (changes: readonly AttentionChange[], baseline: boolean) => void;
const listeners = new Set<AttentionListener>();
let started: Promise<void> | null = null;
let stopStoreWatch: (() => void) | null = null;
let baselineOverride: boolean | undefined;

/** `<hostId>:<backendSessionId>` -> backend id; a relay host id (`https://.../host/<id>`) keeps its colons. */
export function backendSessionIdOfRef(sessionRef: string): string | null {
  const first = sessionRef.indexOf(":");
  if (first < 0) return null;
  let at = first;
  if (sessionRef.startsWith("://", first)) {
    const marker = sessionRef.indexOf("/host/", first + 3);
    if (marker < 0) return null;
    at = sessionRef.indexOf(":", marker + "/host/".length);
    if (at < 0) return null;
  }
  return sessionRef.slice(at + 1) || null;
}

export function getDaemonAttention(backendSessionId: string | undefined | null): DaemonAttention | undefined {
  return backendSessionId ? byBackendSessionId.get(backendSessionId) : undefined;
}

/** Snapshot of all backend sessions currently judged by the daemon (local and paired hosts). */
export function listDaemonAttentions(): readonly (readonly [string, DaemonAttention])[] {
  return [...byBackendSessionId.entries()];
}

export function subscribeDaemonAttention(listener: AttentionListener): () => void {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}

function entryOf(session: FleetSession): DaemonAttention | undefined {
  const group = session.attention?.group;
  if (!group) return undefined;
  return { group, reason: session.reason ?? null, updatedAtMs: session.updatedAtMs };
}

/** The feed is only a projection; transport and session ordering belong to the store. */
function syncAttention(): AttentionChange[] {
  const snapshot = getSessionStatusSnapshot();
  const nextById = new Map<string, DaemonAttention>();
  for (const session of snapshot.sessions) {
    const id = backendSessionIdOfRef(session.sessionRef);
    const entry = entryOf(session);
    if (id && entry) nextById.set(id, entry);
  }
  const changes: AttentionChange[] = [];
  for (const id of new Set([...byBackendSessionId.keys(), ...nextById.keys()])) {
    const previous = byBackendSessionId.get(id);
    const next = nextById.get(id);
    if (previous?.group !== next?.group || previous?.reason !== next?.reason) {
      changes.push({ backendSessionId: id, previous, next });
    }
  }
  byBackendSessionId.clear();
  for (const [id, entry] of nextById) byBackendSessionId.set(id, entry);
  if (changes.length) {
    for (const listener of [...listeners]) listener(changes, baselineOverride ?? snapshot.baseline);
  }
  return changes;
}

function watchStore(): void {
  stopStoreWatch ??= subscribeSessionStatusStore(() => { syncAttention(); });
}

export function applyDaemonSessions(sessions: readonly FleetSession[], baseline = false): AttentionChange[] {
  // Compatibility entry point for callers supplying daemon reports directly.
  const before = new Map(byBackendSessionId);
  baselineOverride = baseline;
  try {
    watchStore();
    for (const session of sessions) applySessionStatusEvent({ type: "panel.session", session });
  } finally { baselineOverride = undefined; }
  return [...new Set([...before.keys(), ...byBackendSessionId.keys()])].flatMap((backendSessionId) => {
    const previous = before.get(backendSessionId);
    const next = byBackendSessionId.get(backendSessionId);
    return previous?.group === next?.group && previous?.reason === next?.reason
      ? [] : [{ backendSessionId, previous, next }];
  });
}

export function applyAttentionEvent(event: PanelEvent): AttentionChange[] {
  watchStore();
  let changes: AttentionChange[] = [];
  const stop = subscribeDaemonAttention((next) => { changes = [...next]; });
  try { applySessionStatusEvent(event); } finally { stop(); }
  return changes;
}

export async function refreshDaemonAttentionFeed(baseline = false): Promise<void> {
  watchStore();
  baselineOverride = baseline;
  try { await refreshSessionStatusStore(); } finally { baselineOverride = undefined; }
}

export function startDaemonAttentionFeed(): Promise<void> {
  if (started) return started;
  watchStore();
  baselineOverride = true;
  try { syncAttention(); } finally { baselineOverride = undefined; }
  started = startSessionStatusStore();
  return started;
}

export function resetDaemonAttentionForTest(): void {
  stopStoreWatch?.();
  stopStoreWatch = null;
  byBackendSessionId.clear();
  listeners.clear();
  started = null;
  baselineOverride = undefined;
  resetSessionStatusStoreForTests();
}
