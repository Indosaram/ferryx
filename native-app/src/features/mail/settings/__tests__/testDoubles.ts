import type { ConnectivityPort, SettingsClock } from "../runtime";

export interface FakeClock extends SettingsClock {
  advance(ms: number): void;
  pendingCount(): number;
}

export function createFakeClock(startMs = 1_000_000): FakeClock {
  let current = startMs;
  let nextId = 1;
  const timers = new Map<number, { readonly dueAt: number; readonly fn: () => void }>();

  return {
    now: () => current,
    after(ms, fn) {
      const id = nextId++;
      timers.set(id, { dueAt: current + Math.max(0, ms), fn });
      return () => {
        timers.delete(id);
      };
    },
    advance(ms) {
      const target = current + ms;
      while (true) {
        let earliestId: number | null = null;
        let earliestDue = Infinity;
        for (const [id, entry] of timers) {
          if (entry.dueAt <= target && entry.dueAt < earliestDue) {
            earliestDue = entry.dueAt;
            earliestId = id;
          }
        }
        if (earliestId === null) break;
        const entry = timers.get(earliestId);
        timers.delete(earliestId);
        current = earliestDue;
        entry?.fn();
      }
      current = target;
    },
    pendingCount: () => timers.size,
  };
}

export interface FakeConnectivity extends ConnectivityPort {
  setOnline(online: boolean): void;
}

export function createFakeConnectivity(initial = true): FakeConnectivity {
  let online = initial;
  const listeners = new Set<(value: boolean) => void>();

  return {
    isOnline: () => online,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    setOnline(next) {
      if (next === online) return;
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

export async function flushMicrotasks(ticks = 6): Promise<void> {
  for (let i = 0; i < ticks; i += 1) {
    await Promise.resolve();
  }
}
