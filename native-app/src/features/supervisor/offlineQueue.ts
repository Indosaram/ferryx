import {
  DEFAULT_OFFLINE_QUEUE_POLL_MS,
  SUPERVISOR_OFFLINE,
  type Clock,
  type HeldChatMessage,
  type HeldMessageStorage,
  type PanelActionResult,
  type TimerHandle,
  type UuidGenerator,
} from "./types";

export interface OfflineQueueOptions {
  readonly clock: Clock;
  readonly uuid: UuidGenerator;
  readonly send: (
    text: string,
    mentions: readonly string[],
    requestId: string,
  ) => Promise<PanelActionResult>;
  readonly storage?: HeldMessageStorage;
  readonly pollIntervalMs?: number;
}

export interface OfflineQueueState {
  readonly items: readonly HeldChatMessage[];
  readonly flushing: boolean;
  readonly reachable: boolean;
}

/**
 * Pure TypeScript offline chat queue & delivery scheduler.
 * Keeps chat writable when the lease holder is unreachable and delivers FIFO
 * with a stable `requestId` per message so retries remain idempotent.
 *
 * CHECK: Exact storage key/format and delivery timer cadence of `useHeldMessageDelivery`
 * were NOT SHOWN in the contract; both are injected here.
 */
export class HeldMessageQueue {
  private items: HeldChatMessage[] = [];
  private flushing = false;
  private reachable = false;
  private pollTimer: TimerHandle | null = null;
  private readonly listeners = new Set<(state: OfflineQueueState) => void>();

  constructor(private readonly options: OfflineQueueOptions) {
    if (options.storage) {
      this.items = [...options.storage.load()];
    }
  }

  getState(): OfflineQueueState {
    return {
      items: this.items,
      flushing: this.flushing,
      reachable: this.reachable,
    };
  }

  subscribe(listener: (state: OfflineQueueState) => void): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  setReachable(reachable: boolean): void {
    if (this.reachable === reachable) {
      return;
    }
    this.reachable = reachable;
    this.emit();

    if (reachable) {
      this.syncPollTimer();
      void this.flush();
    } else {
      this.clearPollTimer();
    }
  }

  /**
   * Enqueue a message idempotently. Passing a client-generated `dedupeId`
   * prevents double-taps from queueing duplicate messages.
   */
  enqueue(
    text: string,
    mentions: readonly string[],
    dedupeId?: string,
  ): HeldChatMessage {
    const id = dedupeId ?? this.options.uuid.next();
    const existing = this.items.find((item) => item.id === id);
    if (existing) {
      return existing;
    }

    const message: HeldChatMessage = {
      id,
      requestId: this.options.uuid.next(),
      text,
      mentions: [...mentions],
      createdAtMs: this.options.clock.now(),
    };
    this.items = [...this.items, message];
    this.persist();
    this.emit();
    this.syncPollTimer();

    if (this.reachable) {
      void this.flush();
    }
    return message;
  }

  async flush(): Promise<void> {
    if (this.flushing || !this.reachable || this.items.length === 0) {
      return;
    }
    this.flushing = true;
    this.emit();

    try {
      while (this.reachable && this.items.length > 0) {
        const head = this.items[0];
        if (!head) {
          break;
        }
        const res = await this.options.send(head.text, head.mentions, head.requestId);
        if (res.ok) {
          this.items = this.items.slice(1);
          this.persist();
          this.emit();
        } else if (res.code === SUPERVISOR_OFFLINE) {
          // Holder dropped mid-flush; stop and wait for poll/reconnect.
          break;
        } else {
          // Terminal failure (e.g., 403/404): drop head so it does not block the queue forever.
          // CHECK: Verify whether terminal failures should drop or surface a failed state in UI.
          this.items = this.items.slice(1);
          this.persist();
          this.emit();
        }
      }
    } finally {
      this.flushing = false;
      this.syncPollTimer();
      this.emit();
    }
  }

  dispose(): void {
    this.clearPollTimer();
    this.listeners.clear();
  }

  private syncPollTimer(): void {
    if (this.reachable && this.items.length > 0) {
      if (this.pollTimer === null) {
        const ms = this.options.pollIntervalMs ?? DEFAULT_OFFLINE_QUEUE_POLL_MS;
        this.pollTimer = this.options.clock.setInterval(() => {
          void this.flush();
        }, ms);
      }
    } else {
      this.clearPollTimer();
    }
  }

  private clearPollTimer(): void {
    if (this.pollTimer !== null) {
      this.options.clock.clearInterval(this.pollTimer);
      this.pollTimer = null;
    }
  }

  private persist(): void {
    this.options.storage?.save(this.items);
  }

  private emit(): void {
    const snapshot = this.getState();
    for (const listener of this.listeners) {
      listener(snapshot);
    }
  }
}
