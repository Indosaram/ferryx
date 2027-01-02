// Undo-send wall-clock countdown & idempotent offline send queue (Contract §7a + §8 fixes).
// CHECK: Contract §7a does not specify server calls, user undo-delay setting key, or offline
// queueing for Undo Send (only countdown + `onUndo`/`onComplete`). The idempotent send queue
// below handles post-countdown dispatch and offline retries cleanly for native Expo.
import { mailError } from "../data/errors";
import type { Clock, NetworkStatus, SendTransport } from "./ports";

export type UndoSendPhase = "idle" | "counting" | "cancelled" | "completed";

export interface UndoSendState {
  readonly phase: UndoSendPhase;
  readonly delaySeconds: number;
  readonly remainingSeconds: number;
  /** Progress fraction in [0, 1] for rendering a countdown ring without division by zero. */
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
      // Fixes Contract §8 defect: delaySeconds <= 0 completes immediately without division by zero.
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
      // Fixes Contract §8 defect: double-tapping Undo never invokes `onUndo` twice.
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
  /**
   * Enqueues a send with an explicit `idempotencyKey`. Duplicate keys already queued,
   * sending, or sent are ignored (idempotent). Triggers a flush immediately if online.
   */
  enqueue(idempotencyKey: string, payload: TPayload): boolean;
  /** Cancels a still-queued (not yet sending/sent) item. */
  cancel(idempotencyKey: string): boolean;
  /** Re-queues a permanently failed item for another attempt. */
  retry(idempotencyKey: string): boolean;
  /** Flushes queued items in FIFO order (serialized; safe to call concurrently). */
  flush(): Promise<void>;
  dispose(): void;
}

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
  let disposed = false;

  const notify = () => {
    for (const listener of [...listeners]) listener();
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
    flushing = true;
    notify();
    try {
      while (!disposed && ports.network.isOnline()) {
        const next = items.find((item) => item.status === "queued");
        if (!next) break;

        updateItem(next.idempotencyKey, (item) => ({
          ...item,
          status: "sending",
          attempts: item.attempts + 1,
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
            // Transient/offline error: keep queued in FIFO order and stop flushing until reconnect/manual flush.
            updateItem(next.idempotencyKey, (item) => ({
              ...item,
              status: "queued",
              lastErrorCode: code,
            }));
            break;
          }
        }
      }
    } finally {
      flushing = false;
      flushPromise = null;
      notify();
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
    if (online && !disposed) {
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
      // Idempotency: ignore duplicate keys unless previously failed and explicitly retried.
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
      if (!target || target.status !== "failed") return false;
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
      stopNetwork();
      listeners.clear();
    },
  };
}
