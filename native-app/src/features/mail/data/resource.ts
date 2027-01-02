// A value that is read from the engine, kept, and read again when something changed it.
import { type MailError, mailError } from "./errors";

export type Snapshot<T> = {
  /** Kept through a failed read, so the screen keeps what it showed. */
  value: T | null;
  error: MailError | null;
  reading: boolean;
};

export interface Resource<T> {
  get(): Snapshot<T>;
  /** The first reader starts the read. */
  subscribe(listener: () => void): () => void;
  /** Resolves when this read, or the newer one that replaced it, is over. Never rejects. */
  refresh(): Promise<void>;
}

export interface OwnedResource<T> extends Resource<T> {
  readonly watched: boolean;
  /** Something changed since the last read, and nobody has looked since. */
  readonly outdated: boolean;
  /** Reads again now when somebody looks, otherwise when somebody looks next. */
  stale(): void;
  /** Adds to the value, such as the next page. A read that starts meanwhile wins. */
  extend(more: (value: T) => Promise<T>): Promise<void>;
  /** Tells the readers that what `view` adds has changed. */
  changed(): void;
  clear(): void;
}

let moments = 0;
/** Orders reads and changes: a later moment is a higher number. */
export const moment = (): number => ++moments;

const EMPTY: Snapshot<never> = { value: null, error: null, reading: false };

/**
 * Reads may overlap; only the newest one is shown, so an older answer never replaces a newer one.
 * `view` lays changes over the value that are newer than the `moment` its read began.
 */
export function createResource<T>(read: () => Promise<T>, view: (value: T, began: number) => T = (value) => value): OwnedResource<T> {
  const listeners = new Set<() => void>();
  let base: Snapshot<T> = EMPTY;
  let shown: Snapshot<T> = EMPTY;
  let generation = 0;
  let began = 0;
  let outdated = true;
  let running: Promise<void> = Promise.resolve();

  const show = (next: Snapshot<T>) => {
    base = next;
    shown = next.value === null ? next : { ...next, value: view(next.value, began) };
    for (const listener of [...listeners]) listener();
  };

  const run = (work: () => Promise<T>, from = moment()) => {
    const mine = ++generation;
    show({ ...base, reading: true });
    const settle = async (): Promise<void> => {
      let next: Snapshot<T>;
      try {
        next = { value: await work(), error: null, reading: false };
      } catch (error) {
        next = { value: base.value, error: mailError(error), reading: false };
      }
      if (mine !== generation) return running;
      if (!next.error) began = from;
      show(next);
    };
    running = settle();
    return running;
  };
  const refresh = () => {
    outdated = false;
    return run(read);
  };

  return {
    get: () => shown,
    get outdated() {
      return outdated;
    },
    get watched() {
      return listeners.size > 0;
    },
    subscribe(listener) {
      listeners.add(listener);
      if (outdated || base.error) void refresh();
      return () => listeners.delete(listener);
    },
    refresh,
    extend: (more) => (base.value === null || base.reading ? running : run(() => more(base.value as T), began)),
    stale() {
      if (listeners.size > 0) void refresh();
      else outdated = true;
    },
    changed: () => show(base),
    clear() {
      generation += 1;
      outdated = true;
      running = Promise.resolve();
      show(EMPTY);
    },
  };
}
