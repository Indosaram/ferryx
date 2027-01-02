import type { MonotonicClock, TimerHandle, TimerScheduler } from "./clock";

interface ScheduledTask {
  readonly id: number;
  readonly callback: () => void;
  readonly intervalMs: number | null;
  nextRunAt: number;
  active: boolean;
}

/**
 * Deterministic test double implementing both MonotonicClock and TimerScheduler.
 */
export class FakeClock implements MonotonicClock, TimerScheduler {
  private currentMs: number;
  private nextId = 1;
  private readonly tasks = new Map<number, ScheduledTask>();

  constructor(initialMs = 0) {
    this.currentMs = initialMs;
  }

  now(): number {
    return this.currentMs;
  }

  setTimeout(callback: () => void, delayMs: number): TimerHandle {
    const id = this.nextId;
    this.nextId += 1;
    const safeDelay = Math.max(0, delayMs);
    this.tasks.set(id, {
      id,
      callback,
      intervalMs: null,
      nextRunAt: this.currentMs + safeDelay,
      active: true,
    });
    return { id };
  }

  clearTimeout(handle: TimerHandle): void {
    const task = this.tasks.get(handle.id);
    if (task) {
      task.active = false;
      this.tasks.delete(handle.id);
    }
  }

  setInterval(callback: () => void, intervalMs: number): TimerHandle {
    const id = this.nextId;
    this.nextId += 1;
    const safeInterval = Math.max(1, intervalMs);
    this.tasks.set(id, {
      id,
      callback,
      intervalMs: safeInterval,
      nextRunAt: this.currentMs + safeInterval,
      active: true,
    });
    return { id };
  }

  clearInterval(handle: TimerHandle): void {
    this.clearTimeout(handle);
  }

  advanceBy(deltaMs: number): void {
    if (deltaMs < 0) {
      throw new RangeError("FakeClock.advanceBy requires a non-negative deltaMs");
    }
    const targetMs = this.currentMs + deltaMs;

    while (true) {
      const next = this.findNextDueTask(targetMs);
      if (!next) {
        break;
      }
      this.currentMs = next.nextRunAt;
      if (next.intervalMs === null) {
        next.active = false;
        this.tasks.delete(next.id);
      } else {
        next.nextRunAt += next.intervalMs;
      }
      next.callback();
    }

    this.currentMs = targetMs;
  }

  activeTimerCount(): number {
    return this.tasks.size;
  }

  private findNextDueTask(upToMs: number): ScheduledTask | null {
    let earliest: ScheduledTask | null = null;
    for (const task of this.tasks.values()) {
      if (!task.active || task.nextRunAt > upToMs) {
        continue;
      }
      if (
        earliest === null ||
        task.nextRunAt < earliest.nextRunAt ||
        (task.nextRunAt === earliest.nextRunAt && task.id < earliest.id)
      ) {
        earliest = task;
      }
    }
    return earliest;
  }
}
