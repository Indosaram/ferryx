import type { ClockPort } from "../src/ports";

/** A clock that moves only when a test calls `advance`; due callbacks run in time order. */
export function manualClock(): ClockPort & { advance(ms: number): void } {
  let time = 0;
  const timers = new Set<{ due: number; every: number | null; run: () => void }>();
  const add = (ms: number, every: number | null, run: () => void) => {
    const timer = { due: time + ms, every, run };
    timers.add(timer);
    return () => void timers.delete(timer);
  };
  return {
    now: () => time,
    after: (ms, callback) => add(ms, null, callback),
    every: (ms, callback) => add(ms, ms, callback),
    advance(ms) {
      const end = time + ms;
      for (;;) {
        const next = [...timers].filter((timer) => timer.due <= end).sort((a, b) => a.due - b.due)[0];
        if (!next) break;
        time = next.due;
        if (next.every === null) timers.delete(next);
        else next.due += next.every;
        next.run();
      }
      time = end;
    },
  };
}

/** A clock whose methods read their object, as a native module does: a detached method throws. */
export class StatefulClock implements ClockPort {
  private readonly clock = manualClock();
  constructor(private readonly startMs: number) {}
  now(): number {
    return this.startMs + this.clock.now();
  }
  after(ms: number, callback: () => void): () => void {
    return this.clock.after(ms, callback);
  }
  every(ms: number, callback: () => void): () => void {
    return this.clock.every(ms, callback);
  }
}
