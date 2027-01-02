import { MailError, mailError } from "../data/errors";

/**
 * Injected clock matching the shape used in mail/data (`arrivals.ts`, `dueMail.ts`).
 * Declared here because `../../../connection/types` source was not shown.
 */
export interface SettingsClock {
  now(): number;
  after(ms: number, fn: () => void): () => void;
}

/**
 * Injected connectivity monitor.
 * CHECK: The contract marks offline detection and online reconnect as `NOT SHOWN`;
 * this port lets the native app plug in NetInfo / engine connection state.
 */
export interface ConnectivityPort {
  isOnline(): boolean;
  subscribe(listener: (online: boolean) => void): () => void;
}

/**
 * CHECK: The contract marks network timeouts as `NOT SHOWN`.
 * 15s matches `CONNECT_MS` in `computer.ts`; adjust per transport SLA.
 */
export const DEFAULT_REQUEST_TIMEOUT_MS = 15_000;

/** Races an async operation against an injected clock timeout without using global timers. */
export function withTimeout<T>(
  clock: SettingsClock,
  ms: number,
  operation: () => Promise<T>,
  timeoutCode = "MAIL_TIMEOUT",
): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    let settled = false;
    const cancel = clock.after(ms, () => {
      if (settled) return;
      settled = true;
      reject(new MailError(timeoutCode, `Operation timed out after ${ms}ms`));
    });

    operation().then(
      (value) => {
        if (settled) return;
        settled = true;
        cancel();
        resolve(value);
      },
      (error: unknown) => {
        if (settled) return;
        settled = true;
        cancel();
        reject(error);
      },
    );
  });
}

export type LockResult<T> =
  | { readonly skipped: true }
  | { readonly skipped: false; readonly value: T };

/**
 * Guards async actions against double-taps by semantic lock key and issues
 * deterministic/injected idempotency keys for writes.
 */
export class IdempotentExecutor {
  private readonly inFlight = new Set<string>();
  private keyCounter = 0;

  constructor(private readonly clock: SettingsClock, private readonly prefix = "mail-settings") {}

  isBusy(lockKey: string): boolean {
    return this.inFlight.has(lockKey);
  }

  hasAnyBusy(): boolean {
    return this.inFlight.size > 0;
  }

  nextIdempotencyKey(operation: string): string {
    this.keyCounter += 1;
    return `${this.prefix}:${operation}:${this.clock.now()}:${this.keyCounter}`;
  }

  async runExclusive<T>(lockKey: string, task: () => Promise<T>): Promise<LockResult<T>> {
    if (this.inFlight.has(lockKey)) {
      return { skipped: true };
    }
    this.inFlight.add(lockKey);
    try {
      const value = await task();
      return { skipped: false, value };
    } finally {
      this.inFlight.delete(lockKey);
    }
  }
}

export interface QueuedMutation<TPayload> {
  readonly idempotencyKey: string;
  readonly dedupeKey?: string;
  readonly payload: TPayload;
  readonly enqueuedAtMs: number;
  readonly attempts: number;
}

export type EnqueueOutcome =
  | { readonly status: "sent"; readonly idempotencyKey: string }
  | { readonly status: "queued"; readonly idempotencyKey: string }
  | { readonly status: "failed"; readonly idempotencyKey: string; readonly error: MailError };

export interface OfflineQueueOptions<TPayload> {
  readonly clock: SettingsClock;
  readonly connectivity: ConnectivityPort;
  readonly maxAttempts?: number;
  readonly send: (payload: TPayload, idempotencyKey: string) => Promise<void>;
  readonly isRetryable?: (error: MailError) => boolean;
  readonly onPermanentFailure?: (item: QueuedMutation<TPayload>, error: MailError) => void;
  readonly onChange?: (pendingCount: number) => void;
}

const DEFAULT_RETRYABLE_CODES = new Set([
  "MAIL_UNAVAILABLE",
  "MAIL_UNREACHABLE",
  "MAIL_TIMEOUT",
  "NETWORK_ERROR",
]);

export function defaultIsRetryable(error: MailError): boolean {
  return DEFAULT_RETRYABLE_CODES.has(error.code);
}

/**
 * FIFO offline mutation queue with idempotency key preservation on retry
 * and last-write-wins coalescing for mutations sharing a `dedupeKey`.
 *
 * CHECK: The contract marks offline caching and mutation queueing as `NOT SHOWN`.
 * This queue is used for idempotent settings writes (display prefs, ordering,
 * gatekeeper toggle/actions) while leaving interactive flows (OAuth, IMAP test/add)
 * online-only.
 */
export class OfflineMutationQueue<TPayload> {
  private items: QueuedMutation<TPayload>[] = [];
  private flushing = false;
  private disposed = false;
  private readonly maxAttempts: number;
  private readonly isRetryable: (error: MailError) => boolean;
  private readonly unsubscribeConnectivity: () => void;

  constructor(private readonly options: OfflineQueueOptions<TPayload>) {
    this.maxAttempts = options.maxAttempts ?? 3;
    this.isRetryable = options.isRetryable ?? defaultIsRetryable;
    this.unsubscribeConnectivity = options.connectivity.subscribe((online) => {
      if (online && !this.disposed) {
        void this.flush();
      }
    });
  }

  pending(): readonly QueuedMutation<TPayload>[] {
    return this.items;
  }

  size(): number {
    return this.items.length;
  }

  async enqueue(
    payload: TPayload,
    idempotencyKey: string,
    dedupeKey?: string,
  ): Promise<EnqueueOutcome> {
    if (this.disposed) {
      return {
        status: "failed",
        idempotencyKey,
        error: new MailError("DISPOSED", "Queue has been disposed"),
      };
    }

    const canSendNow = this.options.connectivity.isOnline() && this.items.length === 0 && !this.flushing;
    if (canSendNow) {
      try {
        await this.options.send(payload, idempotencyKey);
        return { status: "sent", idempotencyKey };
      } catch (rawError) {
        const err = mailError(rawError);
        if (!this.options.connectivity.isOnline() || this.isRetryable(err)) {
          this.pushOrCoalesce({
            idempotencyKey,
            dedupeKey,
            payload,
            enqueuedAtMs: this.options.clock.now(),
            attempts: 1,
          });
          return { status: "queued", idempotencyKey };
        }
        return { status: "failed", idempotencyKey, error: err };
      }
    }

    this.pushOrCoalesce({
      idempotencyKey,
      dedupeKey,
      payload,
      enqueuedAtMs: this.options.clock.now(),
      attempts: 0,
    });

    if (this.options.connectivity.isOnline() && !this.flushing) {
      void this.flush();
    }

    return { status: "queued", idempotencyKey };
  }

  async flush(): Promise<void> {
    if (this.disposed || this.flushing || !this.options.connectivity.isOnline()) {
      return;
    }
    this.flushing = true;
    try {
      while (!this.disposed && this.options.connectivity.isOnline() && this.items.length > 0) {
        const head = this.items[0];
        if (!head) break;
        try {
          await this.options.send(head.payload, head.idempotencyKey);
          this.items = this.items.slice(1);
          this.notify();
        } catch (rawError) {
          const err = mailError(rawError);
          const nextAttempts = head.attempts + 1;
          const retryable = !this.options.connectivity.isOnline() || this.isRetryable(err);

          if (!retryable || nextAttempts >= this.maxAttempts) {
            this.items = this.items.slice(1);
            this.notify();
            this.options.onPermanentFailure?.({ ...head, attempts: nextAttempts }, err);
          } else {
            this.items = [{ ...head, attempts: nextAttempts }, ...this.items.slice(1)];
            this.notify();
            // Stop flushing until the next connectivity event or explicit flush call.
            break;
          }
        }
      }
    } finally {
      this.flushing = false;
    }
  }

  dispose(): void {
    this.disposed = true;
    this.unsubscribeConnectivity();
    this.items = [];
  }

  private pushOrCoalesce(item: QueuedMutation<TPayload>): void {
    if (item.dedupeKey !== undefined) {
      const idx = this.items.findIndex((existing) => existing.dedupeKey === item.dedupeKey);
      if (idx !== -1) {
        // Newer intent for the same resource replaces the queued payload and uses the new idempotencyKey.
        this.items = [
          ...this.items.slice(0, idx),
          item,
          ...this.items.slice(idx + 1),
        ];
        this.notify();
        return;
      }
    }
    this.items = [...this.items, item];
    this.notify();
  }

  private notify(): void {
    this.options.onChange?.(this.items.length);
  }
}
