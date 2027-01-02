import {
  Clock,
  HOST_UNKNOWN,
  SUPERVISOR_OFFLINE,
  SupervisorError,
  SupervisorResult,
} from "./types";

// ---------------------------------------------------------------------------
// Idempotent In-Flight Double-Tap Guard
// ---------------------------------------------------------------------------

/**
 * Prevents double taps and duplicate concurrent sends for any keyed action
 * (pause/resume, triage, setup, undo [fixing Defect #13], stop, decision answer,
 * secret share/deny, held-draft clear).
 */
export class InFlightActionGuard {
  private readonly active = new Map<string, Promise<unknown>>();

  isPending(key: string): boolean {
    return this.active.has(key);
  }

  pendingKeys(): ReadonlySet<string> {
    return new Set(this.active.keys());
  }

  /**
   * Runs `task` if no operation with `key` is currently in flight.
   * If `key` is already in flight:
   * - `mode: "dedupe"` returns the existing in-flight promise.
   * - `mode: "ignore"` returns `{ skipped: true }` without invoking `task`.
   */
  run<T>(
    key: string,
    task: () => Promise<T>,
    mode: "dedupe" | "ignore" = "dedupe",
  ): Promise<{ readonly skipped: false; readonly value: T } | { readonly skipped: true }> {
    const existing = this.active.get(key);
    if (existing) {
      if (mode === "ignore") {
        return Promise.resolve({ skipped: true });
      }
      return (existing as Promise<T>).then((value) => ({
        skipped: false as const,
        value,
      }));
    }

    const promise = task().finally(() => {
      if (this.active.get(key) === promise) {
        this.active.delete(key);
      }
    });

    this.active.set(key, promise);
    return promise.then((value) => ({
      skipped: false as const,
      value,
    }));
  }
}

// ---------------------------------------------------------------------------
// Offline Mutation Queue (Idempotent FIFO with Coalescing)
// ---------------------------------------------------------------------------

/**
 * CHECK: Offline mutation queueing was NOT SHOWN in the web source contract.
 * This pure TypeScript queue supports native offline resilience for idempotent
 * supervisor mutations, flushing FIFO on reconnect.
 */
export type QueuedSupervisorMutation =
  | {
      readonly kind: "pauseLane";
      readonly idempotencyKey: string;
      readonly laneKey: string;
      readonly paused: boolean;
      readonly enqueuedAtMs: number;
    }
  | {
      readonly kind: "adoptArchived";
      readonly idempotencyKey: string;
      readonly goalIds: readonly string[];
      readonly enqueuedAtMs: number;
    }
  | {
      readonly kind: "undoLogEntry";
      readonly idempotencyKey: string;
      readonly entryId: string;
      readonly enqueuedAtMs: number;
    }
  | {
      readonly kind: "supervisorRequest";
      readonly idempotencyKey: string;
      readonly payload: Readonly<Record<string, unknown>>;
      readonly enqueuedAtMs: number;
    };

export interface OfflineQueueStorage {
  load(): readonly QueuedSupervisorMutation[];
  save(items: readonly QueuedSupervisorMutation[]): void;
}

export class InMemoryOfflineQueueStorage implements OfflineQueueStorage {
  private items: readonly QueuedSupervisorMutation[] = [];

  load(): readonly QueuedSupervisorMutation[] {
    return this.items;
  }

  save(items: readonly QueuedSupervisorMutation[]): void {
    this.items = [...items];
  }
}

export type MutationExecutor = (
  mutation: QueuedSupervisorMutation,
) => Promise<SupervisorResult<unknown>>;

export interface FlushReport {
  readonly succeeded: readonly QueuedSupervisorMutation[];
  readonly dropped: readonly {
    readonly mutation: QueuedSupervisorMutation;
    readonly error: SupervisorError;
  }[];
  readonly remaining: number;
  readonly stoppedOffline: boolean;
}

function isOfflineError(error: SupervisorError): boolean {
  return error.code === SUPERVISOR_OFFLINE || error.code === HOST_UNKNOWN;
}

/**
 * Pure FIFO offline queue with:
 * - Deduplication by `idempotencyKey`
 * - Coalescing of repeated `pauseLane` toggles for the same `laneKey` (latest state wins)
 * - Injected Clock for `enqueuedAtMs`
 * - Safe flush that halts on OFFLINE/HOST_UNKNOWN and drops permanent errors
 */
export class OfflineMutationQueue {
  private items: QueuedSupervisorMutation[];
  private flushing: Promise<FlushReport> | null = null;

  constructor(
    private readonly clock: Clock,
    private readonly storage: OfflineQueueStorage = new InMemoryOfflineQueueStorage(),
  ) {
    this.items = [...storage.load()];
  }

  size(): number {
    return this.items.length;
  }

  peekAll(): readonly QueuedSupervisorMutation[] {
    return [...this.items];
  }

  enqueue(
    mutation: Omit<QueuedSupervisorMutation, "enqueuedAtMs"> & {
      readonly enqueuedAtMs?: number;
    },
  ): QueuedSupervisorMutation {
    const stamped = {
      ...mutation,
      enqueuedAtMs: mutation.enqueuedAtMs ?? this.clock.now(),
    } as QueuedSupervisorMutation;

    // Deduplicate identical idempotencyKey
    const existingByKey = this.items.findIndex(
      (m) => m.idempotencyKey === stamped.idempotencyKey,
    );
    if (existingByKey >= 0) {
      return this.items[existingByKey];
    }

    // Coalesce pauseLane toggles for the same laneKey (keep latest desired state)
    if (stamped.kind === "pauseLane") {
      const existingLaneIdx = this.items.findIndex(
        (m) => m.kind === "pauseLane" && m.laneKey === stamped.laneKey,
      );
      if (existingLaneIdx >= 0) {
        this.items = [
          ...this.items.slice(0, existingLaneIdx),
          ...this.items.slice(existingLaneIdx + 1),
          stamped,
        ];
        this.storage.save(this.items);
        return stamped;
      }
    }

    this.items = [...this.items, stamped];
    this.storage.save(this.items);
    return stamped;
  }

  /**
   * Executes a mutation immediately; if it fails with OFFLINE/HOST_UNKNOWN,
   * enqueues it for later flush.
   */
  async sendOrEnqueue(
    mutation: Omit<QueuedSupervisorMutation, "enqueuedAtMs">,
    executor: MutationExecutor,
  ): Promise<
    | { readonly status: "sent"; readonly result: SupervisorResult<unknown> }
    | { readonly status: "queued"; readonly mutation: QueuedSupervisorMutation }
  > {
    const stamped = {
      ...mutation,
      enqueuedAtMs: this.clock.now(),
    } as QueuedSupervisorMutation;

    const result = await executor(stamped);
    if (result.kind === "error" && isOfflineError(result.error)) {
      const queued = this.enqueue(stamped);
      return { status: "queued", mutation: queued };
    }
    return { status: "sent", result };
  }

  /**
   * Flushes queued mutations in FIFO order. Concurrent calls share the active flush.
   */
  flush(executor: MutationExecutor): Promise<FlushReport> {
    if (this.flushing) {
      return this.flushing;
    }
    this.flushing = this.runFlush(executor).finally(() => {
      this.flushing = null;
    });
    return this.flushing;
  }

  private async runFlush(executor: MutationExecutor): Promise<FlushReport> {
    const succeeded: QueuedSupervisorMutation[] = [];
    const dropped: {
      readonly mutation: QueuedSupervisorMutation;
      readonly error: SupervisorError;
    }[] = [];
    let stoppedOffline = false;

    while (this.items.length > 0) {
      const head = this.items[0];
      const result = await executor(head);

      if (result.kind === "ok") {
        this.items = this.items.slice(1);
        this.storage.save(this.items);
        succeeded.push(head);
        continue;
      }

      if (isOfflineError(result.error)) {
        stoppedOffline = true;
        break;
      }

      // Permanent server error (e.g., 400/403/404/409): drop and report
      this.items = this.items.slice(1);
      this.storage.save(this.items);
      dropped.push({ mutation: head, error: result.error });
    }

    return {
      succeeded,
      dropped,
      remaining: this.items.length,
      stoppedOffline,
    };
  }
}
