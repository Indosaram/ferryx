// New mail arrives in bursts. One burst becomes one reload and at most one sound.
import type { Clock } from "../../../connection/types";
import type { MailEvent } from "./events";

export type Arrival = Pick<Extract<MailEvent, { kind: "newMail" }>, "accountId" | "emailId" | "messageId">;
export type ArrivalBatch = { arrivals: readonly Arrival[] };

/** Mail this close together is one burst. */
const QUIET_MS = 400;
/** A stream that does not pause is shown this often. */
const LONGEST_MS = 2_000;
const THREADS_AT_ONCE = 4;

export type ArrivalPorts = {
  clock: Clock;
  /** Those of `messageIds` that are muted. */
  muted(accountId: string, messageIds: readonly string[]): Promise<string[]>;
  /** The message ids of the thread of one message. */
  thread(accountId: string, messageId: string): Promise<string[]>;
  flush(): Promise<void>;
};

export function createArrivals({ clock, muted, thread, flush }: ArrivalPorts) {
  const listeners = new Set<(batch: ArrivalBatch) => void>();
  let waiting: Arrival[] = [];
  let firstAt = 0;
  let cancel: () => void = () => {};
  let disposed = false;

  /** A whole thread is muted by any of its messages. What cannot be checked counts as not muted. */
  async function isMuted({ accountId, messageId }: Arrival): Promise<boolean> {
    if (!messageId) return false;
    const ids = await thread(accountId, messageId);
    return (await muted(accountId, [...new Set([messageId, ...ids])])).length > 0;
  }

  async function deservesSound(batch: readonly Arrival[]): Promise<boolean> {
    for (let from = 0; from < batch.length; from += THREADS_AT_ONCE) {
      const checks = await Promise.all(batch.slice(from, from + THREADS_AT_ONCE).map((arrival) => isMuted(arrival).catch(() => false)));
      if (checks.includes(false)) return true;
    }
    return false;
  }

  async function end(): Promise<void> {
    const arrivals = waiting;
    waiting = [];
    await Promise.all([
      flush(),
      (async () => {
        if (listeners.size === 0 || !(await deservesSound(arrivals)) || disposed) return;
        for (const listener of [...listeners]) listener({ arrivals });
      })(),
    ]);
  }

  return {
    add(arrival: Arrival) {
      if (waiting.length === 0) firstAt = clock.now();
      waiting.push(arrival);
      cancel();
      cancel = clock.after(Math.max(0, Math.min(QUIET_MS, firstAt + LONGEST_MS - clock.now())), () => {
        end().catch((error: unknown) => console.warn("[mail] new mail was not handled", error));
      });
    },
    subscribe(listener: (batch: ArrivalBatch) => void) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    dispose() {
      disposed = true;
      cancel();
      waiting = [];
    },
  };
}
