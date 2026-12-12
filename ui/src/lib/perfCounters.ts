import { switchDebug } from "./switchDebug";

/** Event name of the periodic frontend summary in `ferryx-switch-debug.jsonl`. */
export const FRONTEND_PERF_EVENT = "app.perf.frontend";
/** A summary is written on the first record once this much time has passed, so an idle page writes nothing. */
export const PERF_SUMMARY_INTERVAL_MS = 30_000;
export const LONG_TASK_THRESHOLD_MS = 50;
/** Action types listed per summary; the rest only count in `dispatchCount`, keeping a record small. */
const SUMMARY_TOP = 16;

export type PerfSummaryDetails = {
  intervalMs: number;
  longTaskCount: number;
  longTaskTotalMs: number;
  longTaskMaxMs: number;
  dispatchCount: number;
  dispatches: Array<{ name: string; count: number }>;
  truncated: boolean;
};

type PerfCounterOptions = {
  now: () => number;
  emit: (event: string, details: PerfSummaryDetails) => void;
  intervalMs?: number;
};

export type PerfCounters = {
  recordDispatch: (type: string) => void;
  recordLongTask: (durationMs: number) => void;
};

/**
 * Counts workspace dispatches by action type and main-thread long tasks, and hands one summary to
 * `emit` per interval, on the first record after the interval has passed and only when something was
 * counted.
 */
export function createPerfCounters({ now, emit, intervalMs = PERF_SUMMARY_INTERVAL_MS }: PerfCounterOptions): PerfCounters {
  let windowStart = now();
  let dispatches = new Map<string, number>();
  let dispatchCount = 0;
  let longTaskCount = 0;
  let longTaskTotalMs = 0;
  let longTaskMaxMs = 0;

  const flushIfDue = () => {
    const at = now();
    const elapsed = at - windowStart;
    if (elapsed < intervalMs) return;
    if (dispatchCount === 0 && longTaskCount === 0) {
      windowStart = at;
      return;
    }
    const sorted = [...dispatches.entries()].sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]));
    const details: PerfSummaryDetails = {
      intervalMs: Math.round(elapsed),
      longTaskCount,
      longTaskTotalMs: Math.round(longTaskTotalMs),
      longTaskMaxMs: Math.round(longTaskMaxMs),
      dispatchCount,
      dispatches: sorted.slice(0, SUMMARY_TOP).map(([name, count]) => ({ name, count })),
      truncated: sorted.length > SUMMARY_TOP,
    };
    windowStart = at;
    dispatches = new Map();
    dispatchCount = 0;
    longTaskCount = 0;
    longTaskTotalMs = 0;
    longTaskMaxMs = 0;
    emit(FRONTEND_PERF_EVENT, details);
  };

  return {
    recordDispatch(type) {
      dispatchCount += 1;
      dispatches.set(type, (dispatches.get(type) ?? 0) + 1);
      flushIfDue();
    },
    recordLongTask(durationMs) {
      if (!(durationMs > LONG_TASK_THRESHOLD_MS)) return;
      longTaskCount += 1;
      longTaskTotalMs += durationMs;
      longTaskMaxMs = Math.max(longTaskMaxMs, durationMs);
      flushIfDue();
    },
  };
}

const counters = createPerfCounters({
  now: () => Date.now(),
  emit: (event, details) => {
    switchDebug(event, details);
  },
});

export function recordDispatch(type: string): void {
  counters.recordDispatch(type);
}

type LongTaskObserverHost = {
  PerformanceObserver?: {
    new (callback: (list: { getEntries(): Array<{ duration: number }> }) => void): {
      observe(options: { type: string; buffered?: boolean }): void;
      disconnect(): void;
    };
    supportedEntryTypes?: readonly string[];
  };
};

let stopObserver: (() => void) | null = null;

/**
 * Starts recording long tasks once per page. A WebView without the Long Tasks API (WebKit) records
 * dispatches only. Returns a stop function for HMR disposal.
 */
export function startPerfCounters(
  host: LongTaskObserverHost = globalThis as unknown as LongTaskObserverHost,
  sink: PerfCounters = counters,
): () => void {
  if (stopObserver) return stopObserver;
  const Observer = host.PerformanceObserver;
  if (!Observer || !Observer.supportedEntryTypes?.includes("longtask")) return () => {};
  try {
    const observer = new Observer((list) => {
      for (const entry of list.getEntries()) sink.recordLongTask(entry.duration);
    });
    observer.observe({ type: "longtask", buffered: true });
    const stop = () => {
      observer.disconnect();
      if (stopObserver === stop) stopObserver = null;
    };
    stopObserver = stop;
    return stop;
  } catch {
    return () => {};
  }
}
