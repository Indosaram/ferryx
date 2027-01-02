// Deterministic fake clock, network status, and deferred helper for Jest tests (no sleeps).
import type { Clock, NetworkStatus } from "../sendPorts";

interface ScheduledTask {
  readonly id: number;
  readonly runAt: number;
  readonly callback: () => void;
  cancelled: boolean;
}

export interface FakeClock extends Clock {
  advance(ms: number): void;
  setNow(ms: number): void;
  pendingCount(): number;
}

export function createFakeClock(initialNowMs = 1_700_000_000_000): FakeClock {
  let currentMs = initialNowMs;
  let nextId = 1;
  const tasks: ScheduledTask[] = [];

  const runDue = () => {
    while (true) {
      let earliestIndex = -1;
      for (let i = 0; i < tasks.length; i += 1) {
        const task = tasks[i]!;
        if (task.cancelled || task.runAt > currentMs) continue;
        if (earliestIndex === -1 || task.runAt < tasks[earliestIndex]!.runAt) {
          earliestIndex = i;
        }
      }
      if (earliestIndex === -1) break;
      const [due] = tasks.splice(earliestIndex, 1);
      if (due && !due.cancelled) {
        due.callback();
      }
    }
  };

  return {
    now: () => currentMs,
    after(ms, callback) {
      const task: ScheduledTask = {
        id: nextId++,
        runAt: currentMs + Math.max(0, ms),
        callback,
        cancelled: false,
      };
      tasks.push(task);
      return () => {
        task.cancelled = true;
      };
    },
    every(ms, callback) {
      const interval = Math.max(1, ms);
      let cancelled = false;
      let cancelCurrent: (() => void) | null = null;
      const schedule = () => {
        if (cancelled) return;
        const task: ScheduledTask = {
          id: nextId++,
          runAt: currentMs + interval,
          callback: () => {
            if (cancelled) return;
            callback();
            schedule();
          },
          cancelled: false,
        };
        tasks.push(task);
        cancelCurrent = () => {
          task.cancelled = true;
        };
      };
      schedule();
      return () => {
        cancelled = true;
        cancelCurrent?.();
      };
    },
    advance(ms) {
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

export interface FakeNetwork extends NetworkStatus {
  setOnline(online: boolean): void;
}

export function createFakeNetwork(initialOnline = true): FakeNetwork {
  let online = initialOnline;
  const listeners = new Set<(status: boolean) => void>();
  return {
    isOnline: () => online,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    setOnline(next) {
      if (online === next) return;
      online = next;
      for (const listener of [...listeners]) listener(online);
    },
  };
}

export interface Deferred<T> {
  readonly promise: Promise<T>;
  resolve(value: T): void;
  reject(error: unknown): void;
}

export function createDeferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

export const flushMicrotasks = async (turns = 10): Promise<void> => {
  for (let i = 0; i < turns; i += 1) {
    await Promise.resolve();
  }
};
