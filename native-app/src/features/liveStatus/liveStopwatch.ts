import type { MonotonicClock, TimerHandle, TimerScheduler } from "../shared/clock";

export const STOPWATCH_TICK_MS = 100;

/**
 * Formats an elapsed duration compactly.
 * Fixes contract defect: `999.5 <= ms < 1000` with `live = false` formats as `"1.0s"`
 * rather than `"1000ms"`.
 */
export function formatDurationCompact(ms: number, live: boolean): string {
  if (!Number.isFinite(ms)) {
    return live ? "0.0s" : "0ms";
  }
  const safe = Math.max(0, ms);
  if (!live && safe < 1000) {
    const rounded = Math.round(safe);
    if (rounded < 1000) {
      return `${rounded}ms`;
    }
    return "1.0s";
  }
  if (safe < 60_000) {
    return `${(Math.floor(safe / 100) / 10).toFixed(1)}s`;
  }
  // CHECK: Contract floors seconds for durations >= 60_000ms (no rounding to next minute).
  const totalSeconds = Math.floor(safe / 1000);
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  return `${minutes}m ${String(seconds).padStart(2, "0")}s`;
}

export interface LiveStopwatchSnapshot {
  readonly startedAt: number | null;
  readonly running: boolean;
  readonly tick: number | null;
  readonly elapsedMs: number | null;
}

export interface LiveStopwatchControllerOptions {
  readonly clock: MonotonicClock;
  readonly scheduler: TimerScheduler;
  readonly tickMs?: number;
  readonly onUpdate?: (snapshot: LiveStopwatchSnapshot) => void;
}

export interface LiveStopwatchController {
  setParams(startedAt: number | null, running: boolean): void;
  getSnapshot(): LiveStopwatchSnapshot;
  dispose(): void;
}

/**
 * Pure TypeScript live stopwatch controller using an injected monotonic clock and scheduler.
 * Does not reset its 100ms interval unless `(startedAt, running)` actually changes.
 */
export function createLiveStopwatchController(
  options: LiveStopwatchControllerOptions,
): LiveStopwatchController {
  const tickMs = options.tickMs ?? STOPWATCH_TICK_MS;
  let startedAt: number | null = null;
  let running = false;
  let tick: number | null = null;
  let intervalHandle: TimerHandle | null = null;
  let disposed = false;

  const clearTimer = (): void => {
    if (intervalHandle !== null) {
      options.scheduler.clearInterval(intervalHandle);
      intervalHandle = null;
    }
  };

  const buildSnapshot = (): LiveStopwatchSnapshot => ({
    startedAt,
    running,
    tick,
    elapsedMs:
      startedAt === null || tick === null ? null : Math.max(0, tick - startedAt),
  });

  const emit = (): void => {
    options.onUpdate?.(buildSnapshot());
  };

  return {
    setParams(nextStartedAt: number | null, nextRunning: boolean): void {
      if (disposed) {
        return;
      }
      if (nextStartedAt === startedAt && nextRunning === running) {
        return;
      }

      startedAt = nextStartedAt;
      running = nextRunning;
      clearTimer();

      if (startedAt === null) {
        tick = null;
        emit();
        return;
      }

      tick = options.clock.now();
      emit();

      if (running) {
        intervalHandle = options.scheduler.setInterval(() => {
          if (disposed) {
            return;
          }
          tick = options.clock.now();
          emit();
        }, tickMs);
      }
    },

    getSnapshot(): LiveStopwatchSnapshot {
      return buildSnapshot();
    },

    dispose(): void {
      if (disposed) {
        return;
      }
      disposed = true;
      clearTimer();
    },
  };
}
