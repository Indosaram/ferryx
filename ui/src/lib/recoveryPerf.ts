import { switchDebug } from "./switchDebug";

/** Event name of the periodic SSH recovery and agent-ack summary in `ferryx-switch-debug.jsonl`. */
export const RECOVERY_PERF_EVENT = "app.perf.recovery";
export const RECOVERY_PERF_INTERVAL_MS = 30_000;
/** Sessions listed per kind; a record stays small however many sessions are recovering. */
const SUMMARY_TOP = 16;
/**
 * The desktop sink drops an entry over 4096 bytes (`MAX_ENTRY_BYTES` in `ipc/debug.rs`); 16 + 16 rows
 * keyed by UUIDs serialize to about 5 KB, so tail rows are dropped until the details fit this budget,
 * which leaves room for the entry envelope.
 */
const DETAILS_BUDGET_BYTES = 3_200;

export type RecoveryEvent = "attempt" | "rearm" | "probe" | "paused" | "resumed";
export type AckResult = "sent" | "skipped" | "ok" | "error";

type RecoveryCounts = Record<RecoveryEvent, number> & {
  lastState: string | null;
  lastFailureKind: string | null;
};
type AckCounts = Record<AckResult, number> & { codes: Map<string, number> };

let windowStart = 0;
let recoveries = new Map<string, RecoveryCounts>();
let acks = new Map<string, AckCounts>();
let timer: ReturnType<typeof setInterval> | null = null;

function ensureTimer(): void {
  if (timer !== null) return;
  windowStart = Date.now();
  timer = setInterval(flush, RECOVERY_PERF_INTERVAL_MS);
}

function topByTotal<T>(map: Map<string, T>, total: (value: T) => number): Array<[string, T]> {
  return [...map.entries()]
    .sort((a, b) => total(b[1]) - total(a[1]) || a[0].localeCompare(b[0]))
    .slice(0, SUMMARY_TOP);
}

function fitToBudget(details: { sessions: unknown[]; acks: unknown[] }): void {
  while (JSON.stringify(details).length > DETAILS_BUDGET_BYTES && details.sessions.length + details.acks.length > 0) {
    (details.sessions.length >= details.acks.length ? details.sessions : details.acks).pop();
  }
}

/** Writes one summary when the window counted something; an empty window stops the timer. */
function flush(): void {
  const at = Date.now();
  if (recoveries.size === 0 && acks.size === 0) {
    if (timer !== null) clearInterval(timer);
    timer = null;
    return;
  }
  const sessions = topByTotal(recoveries, (c) => c.attempt + c.rearm + c.probe + c.paused + c.resumed).map(
    ([backendSessionId, c]) => ({
      backendSessionId,
      attempt: c.attempt,
      rearm: c.rearm,
      probe: c.probe,
      paused: c.paused,
      resumed: c.resumed,
      lastState: c.lastState,
      lastFailureKind: c.lastFailureKind,
    }),
  );
  const ackRows = topByTotal(acks, (c) => c.sent + c.skipped + c.ok + c.error).map(([backendSessionId, c]) => ({
    backendSessionId,
    sent: c.sent,
    skipped: c.skipped,
    ok: c.ok,
    error: c.error,
    codes: [...c.codes.entries()].map(([code, count]) => ({ code, count })),
  }));
  const details = { intervalMs: at - windowStart, sessions, acks: ackRows, truncated: false };
  fitToBudget(details);
  details.truncated = details.sessions.length < recoveries.size || details.acks.length < acks.size;
  windowStart = at;
  recoveries = new Map();
  acks = new Map();
  switchDebug(RECOVERY_PERF_EVENT, details);
}

export function noteRecovery(
  backendSessionId: string,
  event: RecoveryEvent,
  detail?: { state?: string; failureKind?: string; blockedReason?: string },
): void {
  let counts = recoveries.get(backendSessionId);
  if (!counts) {
    counts = { attempt: 0, rearm: 0, probe: 0, paused: 0, resumed: 0, lastState: null, lastFailureKind: null };
    recoveries.set(backendSessionId, counts);
  }
  counts[event] += 1;
  if (detail?.state !== undefined) counts.lastState = detail.state;
  if (detail?.failureKind !== undefined) counts.lastFailureKind = detail.failureKind;
  ensureTimer();
}

export function noteAck(backendSessionId: string, result: AckResult, code?: string): void {
  let counts = acks.get(backendSessionId);
  if (!counts) {
    counts = { sent: 0, skipped: 0, ok: 0, error: 0, codes: new Map() };
    acks.set(backendSessionId, counts);
  }
  counts[result] += 1;
  if (code !== undefined) counts.codes.set(code, (counts.codes.get(code) ?? 0) + 1);
  ensureTimer();
}

export function resetRecoveryPerfForTest(): void {
  if (timer !== null) clearInterval(timer);
  timer = null;
  windowStart = 0;
  recoveries = new Map();
  acks = new Map();
}
