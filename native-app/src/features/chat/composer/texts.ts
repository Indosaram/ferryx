// What a person wrote and did not send, kept on the phone. Reads give the newest text at once;
// typing is written a moment later, everything that decides over a message right away.
import type { ChatTexts } from "../../../../modules/ferryx-migration";
import type { Clock } from "../../../connection/types";
import type { TextStorage } from "./shared";

/** Typing is stored this long after a key, and at once when the app leaves the screen. */
const TYPING_MS = 400;

/** The names whose older spellings the shared code looks for. */
const LISTED = ["ferryx.referenceChat.draft:", "ferryx.referenceChat.queue:"];

type Changes = Record<string, string | null>;

export type Texts = ReturnType<typeof createTexts>;

export function createTexts(store: ChatTexts, clock: Clock) {
  /** Newer than what the store holds for sure. */
  const ahead = new Map<string, string | null>();
  const waiting = new Set<string>();
  const listeners = new Set<() => void>();
  let collecting = false;
  let failed = false;
  let cancelTimer: (() => void) | null = null;
  let generation = 0;
  let inFlight: Promise<void> | null = null;
  let inFlightRun = 0;

  const setFailed = (next: boolean) => {
    if (failed === next) return;
    failed = next;
    for (const listener of [...listeners]) listener();
  };

  async function flush(): Promise<void> {
    cancelTimer?.();
    cancelTimer = null;
    const run = generation;
    while (inFlight) {
      if (waiting.size === 0) return inFlightRun === run ? inFlight : undefined;
      await inFlight.catch(() => undefined);
      if (run !== generation) return;
    }
    cancelTimer?.();
    cancelTimer = null;
    if (waiting.size === 0) return;
    const changes: Changes = Object.fromEntries([...waiting].map((key) => [key, ahead.get(key) ?? null]));
    waiting.clear();
    const step = (async () => {
      try {
        await store.set(changes);
      } catch (error) {
        if (run === generation) {
          // The next write tries them again.
          for (const key of Object.keys(changes)) if (ahead.has(key)) waiting.add(key);
          setFailed(true);
        }
        throw error;
      }
      if (run !== generation) return;
      for (const [key, value] of Object.entries(changes)) if (ahead.get(key) === value && !waiting.has(key)) ahead.delete(key);
      if (waiting.size === 0) setFailed(false);
    })();
    inFlight = step;
    inFlightRun = run;
    try {
      await step;
    } finally {
      if (inFlight === step) inFlight = null;
    }
  }

  const quietly = () => void flush().catch(() => console.warn("An unsent text could not be stored"));

  function write(key: string, value: string | null): void {
    ahead.set(key, value);
    waiting.add(key);
    if (!collecting) cancelTimer ??= clock.after(TYPING_MS, quietly);
  }

  const asked = new Set<string>();
  const read = (key: string) => (ahead.has(key) ? (ahead.get(key) ?? null) : store.get(key));
  const keysOf = (prefix: string) => [...new Set([...store.keys(prefix), ...ahead.keys()])].filter((key) => key.startsWith(prefix) && read(key) !== null);
  const keys = () => LISTED.flatMap(keysOf);

  const storage: TextStorage = {
    getItem(key) {
      asked.add(key);
      return read(key);
    },
    setItem: write,
    removeItem: (key) => write(key, null),
    key: (index) => keys()[index] ?? null,
    get length() {
      return keys().length;
    },
  };

  return {
    storage,
    keys: keysOf,
    /** Every name that was read so far: who keeps a copy reads these again when the account changed. */
    asked: () => [...asked],
    /** Everything `work` changes is stored together, all or none, before the promise resolves. */
    together(work: () => void): Promise<void> {
      collecting = true;
      try {
        work();
      } finally {
        collecting = false;
      }
      return flush();
    },
    flush: quietly,
    /** The phone refused the last write: what was typed lives only as long as the app. */
    unsaved: () => failed,
    subscribe(listener: () => void): () => void {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    /** The person signed out: nothing of theirs may be written again. */
    forget(): void {
      generation += 1;
      cancelTimer?.();
      cancelTimer = null;
      ahead.clear();
      waiting.clear();
      setFailed(false);
    },
  };
}
