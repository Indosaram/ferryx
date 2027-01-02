import type { Clock, TimerHandle } from "../clock";

interface ScheduledTimer {
  readonly handle: TimerHandle;
  readonly fireAt: number;
  readonly callback: () => void;
}

export class FakeClock implements Clock {
  private currentMs: number;
  private nextHandle: TimerHandle = 1;
  private timers: ScheduledTimer[] = [];

  constructor(initialMs = 1_000_000) {
    this.currentMs = initialMs;
  }

  now(): number {
    return this.currentMs;
  }

  setTimeout(callback: () => void, delayMs: number): TimerHandle {
    const handle = this.nextHandle++;
    const fireAt = this.currentMs + Math.max(0, delayMs);
    this.timers.push({ handle, fireAt, callback });
    this.timers.sort((a, b) => a.fireAt - b.fireAt || a.handle - b.handle);
    return handle;
  }

  clearTimeout(handle: TimerHandle): void {
    this.timers = this.timers.filter((t) => t.handle !== handle);
  }

  advanceBy(ms: number): void {
    const target = this.currentMs + ms;
    while (this.timers.length > 0 && this.timers[0]!.fireAt <= target) {
      const next = this.timers.shift()!;
      this.currentMs = next.fireAt;
      next.callback();
    }
    this.currentMs = target;
  }

  pendingCount(): number {
    return this.timers.length;
  }
}
