// Coalesces new-mail events. A sync that brings N messages emits N events; reacting to each one
// played N sounds and reloaded every folder N times. Arrivals that land within `quietMs` of each
// other are handled as one batch: one mute check pass, at most one sound, one folder reload.

export interface ArrivalBatch {
  /** Message-IDs per account (accounts whose arrivals all lacked one map to an empty list). */
  readonly byAccount: ReadonlyMap<string, readonly string[]>;
  /** Some arrival had no Message-ID, so it cannot be matched against mutes (fails open). */
  readonly hasUnmatchable: boolean;
}

export interface ArrivalBatcher {
  /** Adds arrivals; the promise settles once the batch they joined has been flushed. */
  add(accountId: string, messageIds: readonly string[]): Promise<void>;
  dispose(): void;
}

export function createArrivalBatcher(
  flush: (batch: ArrivalBatch) => Promise<void> | void,
  quietMs = 400,
  maxWaitMs = 2_000,
): ArrivalBatcher {
  let firstAt: number | null = null;
  let byAccount = new Map<string, Set<string>>();
  let hasUnmatchable = false;
  let timer: ReturnType<typeof setTimeout> | null = null;
  let waiters: Array<() => void> = [];
  let disposed = false;

  const run = async () => {
    timer = null;
    const batch: ArrivalBatch = {
      byAccount: new Map([...byAccount].map(([account, ids]) => [account, [...ids]])),
      hasUnmatchable,
    };
    const settle = waiters;
    byAccount = new Map();
    hasUnmatchable = false;
    firstAt = null;
    waiters = [];
    try {
      if (!disposed) await flush(batch);
    } catch (error) {
      console.warn("[mail] new-mail batch failed", error);
    } finally {
      for (const resolve of settle) resolve();
    }
  };

  return {
    add(accountId, messageIds) {
      const ids = byAccount.get(accountId) ?? new Set<string>();
      for (const id of messageIds) if (id) ids.add(id);
      byAccount.set(accountId, ids);
      if (messageIds.filter(Boolean).length === 0) hasUnmatchable = true;
      const now = Date.now();
      if (firstAt === null) firstAt = now;
      if (timer) clearTimeout(timer);
      // A steady trickle must not postpone the batch forever.
      const wait = Math.max(0, Math.min(quietMs, firstAt + maxWaitMs - now));
      timer = setTimeout(() => void run(), wait);
      return new Promise<void>((resolve) => waiters.push(resolve));
    },
    dispose() {
      disposed = true;
      if (timer) clearTimeout(timer);
      timer = null;
      const settle = waiters;
      waiters = [];
      for (const resolve of settle) resolve();
    },
  };
}
