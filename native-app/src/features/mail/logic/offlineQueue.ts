import { mailError, needsSignIn } from "../data/errors";
import type { MailEvent } from "../data/events";
import type { Clock, OfflineQueueStorage } from "./ports";

/**
 * CHECK: Section 9 of the contract states that an offline queue is NOT SHOWN in the web source,
 * while `native-app/src/features/mail/data/events.ts` shows that `ferryx-mail` already emits
 * `connection`, `pendingMutations`, `mutationFailed`, and `outbox` events.
 * This module provides:
 * 1. A pure reducer tracking engine-reported offline/outbox state from `MailEvent`.
 * 2. A generic idempotent client-side offline command queue with injected clock/backoff
 *    for mutations that must be queued before reaching the engine or remote computer.
 */

/* ---------- 1. Engine-reported offline & outbox state ---------- */

export interface AccountOfflineStatus {
  readonly connected: boolean;
  readonly hasPendingMutations: boolean;
  readonly outboxState: "idle" | "queued" | "flushed" | "failed";
  readonly outboxCount: number;
  readonly outboxError: string | null;
}

export interface FailedOfflineMutation {
  readonly accountId: string;
  readonly emailIds: readonly string[];
  readonly op: string;
  readonly error: string;
}

export interface EngineOfflineState {
  readonly byAccount: Readonly<Record<string, AccountOfflineStatus>>;
  readonly failedMutations: readonly FailedOfflineMutation[];
}

const DEFAULT_ACCOUNT_STATUS: AccountOfflineStatus = {
  connected: true,
  hasPendingMutations: false,
  outboxState: "idle",
  outboxCount: 0,
  outboxError: null,
};

export function createInitialEngineOfflineState(): EngineOfflineState {
  return { byAccount: {}, failedMutations: [] };
}

export function engineOfflineReducer(
  state: EngineOfflineState,
  event: MailEvent,
): EngineOfflineState {
  switch (event.kind) {
    case "connection": {
      const prev = state.byAccount[event.accountId] ?? DEFAULT_ACCOUNT_STATUS;
      return {
        ...state,
        byAccount: {
          ...state.byAccount,
          [event.accountId]: { ...prev, connected: event.connected },
        },
      };
    }
    case "pendingMutations": {
      const prev = state.byAccount[event.accountId] ?? DEFAULT_ACCOUNT_STATUS;
      return {
        ...state,
        byAccount: {
          ...state.byAccount,
          [event.accountId]: { ...prev, hasPendingMutations: event.state === "queued" },
        },
      };
    }
    case "outbox": {
      const prev = state.byAccount[event.accountId] ?? DEFAULT_ACCOUNT_STATUS;
      return {
        ...state,
        byAccount: {
          ...state.byAccount,
          [event.accountId]: {
            ...prev,
            outboxState: event.state,
            outboxCount: event.count,
            outboxError: event.error ?? null,
          },
        },
      };
    }
    case "mutationFailed": {
      return {
        ...state,
        failedMutations: [
          ...state.failedMutations,
          {
            accountId: event.accountId,
            emailIds: [...event.emailIds],
            op: event.op,
            error: event.error,
          },
        ],
      };
    }
    default:
      return state;
  }
}

/* ---------- 2. Idempotent client-side offline command queue ---------- */

export interface OfflineQueueEntry<TCommand> {
  readonly idempotencyKey: string;
  readonly command: TCommand;
  readonly enqueuedAtMs: number;
  readonly attempts: number;
  readonly nextAttemptAtMs: number;
  readonly lastErrorCode: string | null;
}

export interface OfflineQueueFailure<TCommand> {
  readonly idempotencyKey: string;
  readonly command: TCommand;
  readonly attempts: number;
  readonly errorCode: string;
  readonly errorMessage: string;
  readonly permanent: boolean;
}

export interface OfflineQueueSnapshot<TCommand> {
  readonly online: boolean;
  readonly flushing: boolean;
  readonly pending: readonly OfflineQueueEntry<TCommand>[];
  readonly failed: readonly OfflineQueueFailure<TCommand>[];
}

export interface OfflineQueuePorts<TCommand> {
  readonly clock: Clock;
  readonly execute: (command: TCommand, idempotencyKey: string) => Promise<void>;
  readonly initialOnline?: boolean;
  readonly maxAttempts?: number;
  readonly baseDelayMs?: number;
  readonly maxDelayMs?: number;
  readonly isPermanentError?: (error: unknown) => boolean;
  readonly storage?: OfflineQueueStorage<readonly OfflineQueueEntry<TCommand>[]>;
}

const DEFAULT_MAX_ATTEMPTS = 5;
const DEFAULT_BASE_DELAY_MS = 1_000;
const DEFAULT_MAX_DELAY_MS = 30_000;

function defaultIsPermanentError(error: unknown): boolean {
  if (needsSignIn(error)) return true;
  const { code, details } = mailError(error);
  if (code === "INVALID_ARGUMENT" || code === "MAIL_OWNER_ONLY" || code === "MAIL_UNSUPPORTED") {
    return true;
  }
  const status = details.status;
  return typeof status === "number" && status >= 400 && status < 500 && status !== 408 && status !== 429;
}

export interface OfflineQueue<TCommand> {
  getState(): OfflineQueueSnapshot<TCommand>;
  subscribe(listener: () => void): () => void;
  hydrate(): Promise<void>;
  /** Enqueues a command; returns `false` if an entry with `idempotencyKey` is already pending. */
  enqueue(idempotencyKey: string, command: TCommand): boolean;
  setOnline(online: boolean): void;
  flush(): Promise<void>;
  dismissFailed(idempotencyKey: string): void;
  dispose(): void;
}

export function createOfflineQueue<TCommand>(
  ports: OfflineQueuePorts<TCommand>,
): OfflineQueue<TCommand> {
  const maxAttempts = ports.maxAttempts ?? DEFAULT_MAX_ATTEMPTS;
  const baseDelayMs = ports.baseDelayMs ?? DEFAULT_BASE_DELAY_MS;
  const maxDelayMs = ports.maxDelayMs ?? DEFAULT_MAX_DELAY_MS;
  const isPermanent = ports.isPermanentError ?? defaultIsPermanentError;

  const listeners = new Set<() => void>();
  let pending: OfflineQueueEntry<TCommand>[] = [];
  let failed: OfflineQueueFailure<TCommand>[] = [];
  let online = ports.initialOnline ?? true;
  let flushing = false;
  let disposed = false;
  let cancelRetryTimer: () => void = () => {};
  let activeFlush: Promise<void> | null = null;

  function emit(): void {
    for (const listener of [...listeners]) listener();
  }

  function persist(): void {
    if (!ports.storage) return;
    void ports.storage.save([...pending]).catch(() => {
      // Persistence errors should not crash in-memory queue processing.
    });
  }

  function scheduleNextRetry(): void {
    cancelRetryTimer();
    if (disposed || !online || flushing || pending.length === 0) return;

    const head = pending[0];
    if (!head) return;
    const waitMs = Math.max(0, head.nextAttemptAtMs - ports.clock.now());
    cancelRetryTimer = ports.clock.after(waitMs, () => {
      if (!disposed) void flush();
    });
  }

  function computeBackoffMs(attempts: number): number {
    return Math.min(baseDelayMs * 2 ** Math.max(0, attempts - 1), maxDelayMs);
  }

  async function runFlush(): Promise<void> {
    if (disposed || !online || flushing) return;
    cancelRetryTimer();
    flushing = true;
    emit();

    try {
      while (!disposed && online && pending.length > 0) {
        const head = pending[0];
        if (!head) break;

        if (head.nextAttemptAtMs > ports.clock.now()) {
          break;
        }

        try {
          await ports.execute(head.command, head.idempotencyKey);
          pending = pending.slice(1);
          persist();
          emit();
        } catch (error) {
          const parsed = mailError(error);
          const nextAttempts = head.attempts + 1;
          const permanent = isPermanent(error);

          if (permanent || nextAttempts >= maxAttempts) {
            pending = pending.slice(1);
            failed = [
              ...failed,
              {
                idempotencyKey: head.idempotencyKey,
                command: head.command,
                attempts: nextAttempts,
                errorCode: parsed.code,
                errorMessage: parsed.message,
                permanent,
              },
            ];
            persist();
            emit();
            continue;
          }

          const delayMs = computeBackoffMs(nextAttempts);
          pending = [
            {
              ...head,
              attempts: nextAttempts,
              nextAttemptAtMs: ports.clock.now() + delayMs,
              lastErrorCode: parsed.code,
            },
            ...pending.slice(1),
          ];
          persist();
          emit();
          break;
        }
      }
    } finally {
      flushing = false;
      emit();
      scheduleNextRetry();
    }
  }

  function flush(): Promise<void> {
    if (activeFlush) return activeFlush;
    activeFlush = runFlush().finally(() => {
      activeFlush = null;
    });
    return activeFlush;
  }

  return {
    getState: () => ({
      online,
      flushing,
      pending: [...pending],
      failed: [...failed],
    }),
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    async hydrate() {
      if (!ports.storage || disposed) return;
      const stored = await ports.storage.load();
      if (!stored || disposed) return;
      const existingKeys = new Set(pending.map((entry) => entry.idempotencyKey));
      const merged = [
        ...stored.filter((entry) => !existingKeys.has(entry.idempotencyKey)),
        ...pending,
      ];
      pending = merged;
      emit();
      if (online && pending.length > 0) {
        void flush();
      }
    },
    enqueue(idempotencyKey, command) {
      if (disposed) return false;
      if (pending.some((entry) => entry.idempotencyKey === idempotencyKey)) {
        return false;
      }
      const now = ports.clock.now();
      pending = [
        ...pending,
        {
          idempotencyKey,
          command,
          enqueuedAtMs: now,
          attempts: 0,
          nextAttemptAtMs: now,
          lastErrorCode: null,
        },
      ];
      persist();
      emit();
      if (online && !flushing) {
        scheduleNextRetry();
      }
      return true;
    },
    setOnline(nextOnline) {
      if (disposed || online === nextOnline) return;
      online = nextOnline;
      emit();
      if (online) {
        // Reset backoff window on reconnect so queued items flush immediately.
        const now = ports.clock.now();
        pending = pending.map((entry) => ({
          ...entry,
          nextAttemptAtMs: Math.min(entry.nextAttemptAtMs, now),
        }));
        void flush();
      } else {
        cancelRetryTimer();
      }
    },
    flush,
    dismissFailed(idempotencyKey) {
      const next = failed.filter((item) => item.idempotencyKey !== idempotencyKey);
      if (next.length === failed.length) return;
      failed = next;
      emit();
    },
    dispose() {
      disposed = true;
      cancelRetryTimer();
      cancelRetryTimer = () => {};
      listeners.clear();
    },
  };
}
