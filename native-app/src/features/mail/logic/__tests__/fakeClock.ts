import type { Clock } from "../ports";

interface ScheduledTask {
  readonly id: number;
  readonly runAt: number;
  readonly fn: () => void;
  cancelled: boolean;
}

export interface FakeClock extends Clock {
  advanceBy(ms: number): void;
  setNow(ms: number): void;
  pendingCount(): number;
}

export function createFakeClock(initialNowMs: number): FakeClock {
  let currentMs = initialNowMs;
  let nextId = 1;
  let tasks: ScheduledTask[] = [];

  function runDue(): void {
    while (true) {
      const due = tasks
        .filter((task) => !task.cancelled && task.runAt <= currentMs)
        .sort((a, b) => a.runAt - b.runAt || a.id - b.id);
      const next = due[0];
      if (!next) break;
      next.cancelled = true;
      tasks = tasks.filter((task) => !task.cancelled);
      next.fn();
    }
  }

  return {
    now: () => currentMs,
    after(ms, fn) {
      const task: ScheduledTask = {
        id: nextId++,
        runAt: currentMs + Math.max(0, ms),
        fn,
        cancelled: false,
      };
      tasks.push(task);
      return () => {
        task.cancelled = true;
        tasks = tasks.filter((t) => !t.cancelled);
      };
    },
    advanceBy(ms) {
      if (ms < 0) throw new Error("Cannot advance clock backwards");
      currentMs += ms;
      runDue();
    },
    setNow(ms) {
      currentMs = ms;
      runDue();
    },
    pendingCount: () => tasks.filter((t) => !t.cancelled).length,
  };
}
