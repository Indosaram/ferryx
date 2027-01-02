import type { ComposeClock } from "../ports";

interface ScheduledTask {
  readonly id: number;
  readonly dueAt: number;
  readonly callback: () => void;
  cancelled: boolean;
}

/** Deterministic fake clock for Jest tests (no real timers or sleeps). */
export class FakeClock implements ComposeClock {
  private currentMs: number;
  private nextId = 1;
  private tasks: ScheduledTask[] = [];

  constructor(initialMs = 1_700_000_000_000) {
    this.currentMs = initialMs;
  }

  now(): number {
    return this.currentMs;
  }

  after(ms: number, callback: () => void): () => void {
    const task: ScheduledTask = {
      id: this.nextId++,
      dueAt: this.currentMs + Math.max(0, ms),
      callback,
      cancelled: false,
    };
    this.tasks.push(task);
    return () => {
      task.cancelled = true;
    };
  }

  advance(ms: number): void {
    const target = this.currentMs + Math.max(0, ms);
    while (true) {
      this.tasks = this.tasks.filter((t) => !t.cancelled);
      let nextTask: ScheduledTask | null = null;
      for (const task of this.tasks) {
        if (task.dueAt <= target) {
          if (nextTask === null || task.dueAt < nextTask.dueAt || (task.dueAt === nextTask.dueAt && task.id < nextTask.id)) {
            nextTask = task;
          }
        }
      }
      if (nextTask === null) break;
      nextTask.cancelled = true;
      this.currentMs = nextTask.dueAt;
      nextTask.callback();
    }
    this.currentMs = target;
  }

  pendingCount(): number {
    return this.tasks.filter((t) => !t.cancelled).length;
  }
}

export async function flushMicrotasks(turns = 4): Promise<void> {
  for (let i = 0; i < turns; i++) {
    await Promise.resolve();
  }
}
