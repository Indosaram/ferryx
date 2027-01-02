export interface TimerHandle {
  readonly id: number;
}

/**
 * Monotonic clock for elapsed durations (never wall-clock Date.now, which can jump).
 */
export interface MonotonicClock {
  now(): number;
}

/**
 * Injected timer scheduler so timeouts and intervals are deterministic and testable without sleeps.
 */
export interface TimerScheduler {
  setTimeout(callback: () => void, delayMs: number): TimerHandle;
  clearTimeout(handle: TimerHandle): void;
  setInterval(callback: () => void, intervalMs: number): TimerHandle;
  clearInterval(handle: TimerHandle): void;
}
