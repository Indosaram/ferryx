// Undo-send wall-clock countdown & idempotent offline send queue.
import { mailError } from "../data/errors";
import type { Clock, NetworkStatus, SendTransport } from "./sendPorts";

export type UndoSendPhase = "idle" | "counting" | "cancelled" | "completed";

export interface UndoSendState {
  readonly phase: UndoSendPhase;
  readonly delaySeconds: number;
  readonly remainingSeconds: number;
  /** Progress fraction in [0, 1] for rendering a countdown bar without division by zero. */
  readonly progress: number;
  readonly visible: boolean;
}

export interface UndoSendCallbacks {
  readonly onUndo: () => void;
  readonly onComplete: () => void;
}

export interface UndoSendController {
  get(): UndoSendState;
  subscribe(listener: () => void): () => void;
  /** Starts or restarts the countdown with `delaySeconds`. */
  start(delaySeconds: number): void;
  /** Idempotent cancel: invokes `onUndo` at most once and prevents `onComplete`. */
  undo(): boolean;
  /** Recomputes remaining time against wall clock (call on app foreground). */
  sync(): void;
  dispose(): void;
}

const TICK_MS = 1_000;

export function createUndoSendController(
  clock: Clock,
  callbacks: UndoSendCallbacks,
): UndoSendController {
  const listeners = new Set<() => void>();
  let state: UndoSendState = {
    phase: "idle",
    delaySeconds: 0,
    remainingSeconds: 0,
    progress: 0,
    visible: false,
  };
  let deadlineMs = 0;
  let cancelTimer: () => void = () => {};
  let disposed = false;

  const notify = () => {
    for (const listener of [...listeners]) listener();
  };

  const stopTimer = () => {
    cancelTimer();
    cancelTimer = () => {};
  };

  const computeProgress = (remainingMs: number, totalMs: number): number => {
    if (totalMs <= 0) return 0;
    return Math.max(0, Math.min(1, remainingMs / totalMs));
  };

  const scheduleNextTick = () => {
    stopTimer();
    if (disposed || state.phase !== "counting") return;
    const remainingMs = deadlineMs - clock.now();
    if (remainingMs <= 0) {
      finish();
      return;
    }
    const waitMs = Math.min(TICK_MS, remainingMs);
    cancelTimer = clock.after(waitMs, () => {
      sync();
    });
  };

  const finish = () => {
    if (state.phase !== "counting") return;
    stopTimer();
    state = {
      ...state,
      phase: "completed",
      remainingSeconds: 0,
      progress: 0,
      visible: false,
    };
    notify();
    callbacks.onComplete();
  };

  const sync = () => {
    if (disposed || state.phase !== "counting") return;
    const remainingMs = deadlineMs - clock.now();
    if (remainingMs <= 0) {
      finish();
      return;
    }
    const totalMs = state.delaySeconds * 1_000;
    const remainingSeconds = Math.ceil(remainingMs / 1_000);
    const progress = computeProgress(remainingMs, totalMs);
    if (remainingSeconds !== state.remainingSeconds || progress !== state.progress) {
      state = {
        ...state,
        remainingSeconds,
        progress,
        visible: remainingSeconds > 0,
      };
      notify();
    }
    scheduleNextTick();
  };

  return {
    get: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },

    start(delaySeconds: number) {
      if (disposed) return;
      stopTimer();

      const normalized = Number.isFinite(delaySeconds) ? Math.floor(delaySeconds) : 0;
      if (normalized <= 0) {
        state = {
          phase: "completed",
          delaySeconds: 0,
          remainingSeconds: 0,
          progress: 0,
          visible: false,
        };
        notify();
        callbacks.onComplete();
        return;
      }

      deadlineMs = clock.now() + normalized * 1_000;
      state = {
        phase: "counting",
        delaySeconds: normalized,
        remainingSeconds: normalized,
        progress: 1,
        visible: true,
      };
      notify();
      scheduleNextTick();
    },

    undo(): boolean {
      if (state.phase !== "counting") return false;
      stopTimer();
      state = {
        ...state,
        phase: "cancelled",
        remainingSeconds: 0,
        progress: 0,
        visible: false,
      };
      notify();
      callbacks.onUndo();
      return true;
    },

    sync,

    dispose() {
      disposed = true;
      stopTimer();
      listeners.clear();
    },
  };
}

// --- Idempotent Send & Offline Queue ---

export type QueuedSendStatus = "queued" | "sending" | "sent" | "failed";

export interface QueuedSendItem<TPayload> {
  readonly idempotencyKey: string;
  readonly payload: TPayload;
  readonly status: QueuedSendStatus;
  readonly attempts: number;
  readonly lastErrorCode: string | null;
  readonly enqueuedAt: number;
}

export interface SendQueueState<TPayload> {
  readonly items: readonly QueuedSendItem<TPayload>[];
  readonly flushing: boolean;
}

export interface SendQueuePorts<TPayload> {
  readonly transport: SendTransport<TPayload>;
  readonly clock: Clock;
  readonly network: NetworkStatus;
  /** Returns `true` when an error is permanent (e.g. auth/validation) and should not be retried. */
  readonly isPermanentError?: (code: string) => boolean;
}

export interface IdempotentSendQueue<TPayload> {
  get(): SendQueueState<TPayload>;
  subscribe(listener: () => void): () => void;
  enqueue(idempotencyKey: string, payload: TPayload): boolean;
  cancel(idempotencyKey: string): boolean;
  retry(idempotencyKey: string): boolean;
  flush(): Promise<void>;
  dispose(): void;
}

const RETRY_BASE_MS = 1_000;
const RETRY_MAX_MS = 30_000;

const DEFAULT_PERMANENT_CODES: ReadonlySet<string> = new Set([
  "MAIL_AUTH_REQUIRED",
  "MAIL_OWNER_ONLY",
  "MAIL_UNSUPPORTED",
  "INVALID_ARGUMENT",
]);

export function createIdempotentSendQueue<TPayload>(
  ports: SendQueuePorts<TPayload>,
): IdempotentSendQueue<TPayload> {
  const listeners = new Set<() => void>();
  const isPermanent =
    ports.isPermanentError ?? ((code: string) => DEFAULT_PERMANENT_CODES.has(code));

  let items: QueuedSendItem<TPayload>[] = [];
  let flushing = false;
  let flushPromise: Promise<void> | null = null;
  let cancelRetry: (() => void) | null = null;
  let disposed = false;

  const notify = () => {
    for (const listener of [...listeners]) listener();
  };

  const stopRetry = () => {
    if (cancelRetry !== null) {
      cancelRetry();
      cancelRetry = null;
    }
  };

  const scheduleRetry = (attempts: number) => {
    stopRetry();
    if (disposed || !ports.network.isOnline()) return;
    const delay = Math.min(RETRY_BASE_MS * 2 ** Math.max(0, attempts - 1), RETRY_MAX_MS);
    cancelRetry = ports.clock.after(delay, () => {
      cancelRetry = null;
      void flush();
    });
  };

  const updateItem = (
    key: string,
    updater: (item: QueuedSendItem<TPayload>) => QueuedSendItem<TPayload>,
  ) => {
    items = items.map((item) => (item.idempotencyKey === key ? updater(item) : item));
    notify();
  };

  const runFlush = async (): Promise<void> => {
    if (disposed || !ports.network.isOnline()) return;
    stopRetry();
    flushing = true;
    notify();
    let retryAttempts: number | null = null;
    try {
      while (!disposed && ports.network.isOnline()) {
        const next = items.find((item) => item.status === "queued");
        if (!next) break;

        const attemptCount = next.attempts + 1;
        updateItem(next.idempotencyKey, (item) => ({
          ...item,
          status: "sending",
          attempts: attemptCount,
        }));

        try {
          await ports.transport.send(next.idempotencyKey, next.payload);
          if (disposed) return;
          updateItem(next.idempotencyKey, (item) => ({
            ...item,
            status: "sent",
            lastErrorCode: null,
          }));
        } catch (error) {
          if (disposed) return;
          const { code } = mailError(error);
          if (isPermanent(code)) {
            updateItem(next.idempotencyKey, (item) => ({
              ...item,
              status: "failed",
              lastErrorCode: code,
            }));
          } else {
            updateItem(next.idempotencyKey, (item) => ({
              ...item,
              status: "queued",
              lastErrorCode: code,
            }));
            retryAttempts = attemptCount;
            break;
          }
        }
      }
    } finally {
      flushing = false;
      flushPromise = null;
      notify();
      if (retryAttempts !== null && !disposed && ports.network.isOnline()) {
        scheduleRetry(retryAttempts);
      }
    }
  };

  const flush = (): Promise<void> => {
    if (disposed || !ports.network.isOnline()) return Promise.resolve();
    if (!flushPromise) {
      flushPromise = runFlush();
    }
    return flushPromise;
  };

  const stopNetwork = ports.network.subscribe((online) => {
    if (!online) {
      stopRetry();
      return;
    }
    if (!disposed) {
      void flush();
    }
  });

  return {
    get: () => ({ items, flushing }),
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },

    enqueue(idempotencyKey, payload) {
      if (disposed) return false;
      if (items.some((item) => item.idempotencyKey === idempotencyKey)) {
        return false;
      }
      items = [
        ...items,
        {
          idempotencyKey,
          payload,
          status: "queued",
          attempts: 0,
          lastErrorCode: null,
          enqueuedAt: ports.clock.now(),
        },
      ];
      notify();
      if (ports.network.isOnline()) {
        void flush();
      }
      return true;
    },

    cancel(idempotencyKey) {
      const target = items.find((item) => item.idempotencyKey === idempotencyKey);
      if (!target || target.status !== "queued") return false;
      items = items.filter((item) => item.idempotencyKey !== idempotencyKey);
      notify();
      return true;
    },

    retry(idempotencyKey) {
      const target = items.find((item) => item.idempotencyKey === idempotencyKey);
      if (
        !target ||
        (target.status !== "failed" && !(target.status === "queued" && target.lastErrorCode !== null))
      ) {
        return false;
      }
      stopRetry();
      updateItem(idempotencyKey, (item) => ({
        ...item,
        status: "queued",
        lastErrorCode: null,
      }));
      if (ports.network.isOnline()) {
        void flush();
      }
      return true;
    },

    flush,

    dispose() {
      disposed = true;
      stopRetry();
      stopNetwork();
      listeners.clear();
    },
  };
}
