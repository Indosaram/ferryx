import {
  type Clock,
  type ComposeSendRequest,
  parseCancelScheduledSendAnswer,
  parseSendLaterItem,
  parseSendLaterList,
  type SendLaterRequest,
  type UndoSendApi,
} from "./ports";

/**
 * Outcome of attempting to cancel a queued delayed send.
 * CHECK: Contract defines `UndoOutcome = "cancelled" | "tooLate"`, but notes a defect where
 * older backends returning `{}` caused false `"cancelled"` when `listScheduledSends` failed
 * or omitted an already-sent row. Added `"uncertain"` so callers do not falsely tell the user
 * the email was unsent.
 */
export type UndoOutcome = "cancelled" | "tooLate" | "uncertain";

export const UNDO_TOAST_BASE_BOTTOM_PX = 24;
export const UNDO_TOAST_STACK_STEP_PX = 60;
export const UNDO_COUNTDOWN_TICK_MS = 1000;

export function computeUndoToastBottomPx(offsetIndex: number): number {
  return UNDO_TOAST_BASE_BOTTOM_PX + Math.max(0, offsetIndex) * UNDO_TOAST_STACK_STEP_PX;
}

export function clampUndoDelayMs(delaySeconds: number): number {
  const safeSeconds = Number.isFinite(delaySeconds) ? Math.round(delaySeconds) : 1;
  return Math.max(1, safeSeconds) * 1000;
}

export function undoSendRequest(
  request: ComposeSendRequest,
  delaySeconds: number,
  nowMs: number,
): SendLaterRequest {
  const delayMs = clampUndoDelayMs(delaySeconds);
  return {
    ...request,
    scheduled_at: new Date(nowMs + delayMs).toISOString(),
  };
}

export interface UndoSendService {
  /**
   * Idempotent delayed send keyed by `idempotencyKey`. Concurrent or repeated calls
   * with the same key return the same scheduled item ID without double-sending.
   */
  queueDelayedSend(
    idempotencyKey: string,
    request: ComposeSendRequest,
    delaySeconds: number,
  ): Promise<string>;
  /**
   * Cancels a scheduled send. Repeated calls for the same `id` deduplicate in-flight work.
   */
  undoQueuedSend(id: string, accountId?: string): Promise<UndoOutcome>;
}

export function createUndoSendService(api: UndoSendApi, clock: Clock): UndoSendService {
  const queuedByKey = new Map<string, Promise<string>>();
  const cancelById = new Map<string, Promise<UndoOutcome>>();

  return {
    queueDelayedSend(idempotencyKey, request, delaySeconds) {
      const existing = queuedByKey.get(idempotencyKey);
      if (existing) return existing;

      const promise = (async () => {
        const body = undoSendRequest(request, delaySeconds, clock.now());
        const raw = await api.scheduleSend(body);
        const item = parseSendLaterItem(raw);
        return item.id;
      })().catch((error: unknown) => {
        // Allow retry on failure by clearing failed idempotency entry.
        queuedByKey.delete(idempotencyKey);
        throw error;
      });

      queuedByKey.set(idempotencyKey, promise);
      return promise;
    },

    undoQueuedSend(id, accountId) {
      const existing = cancelById.get(id);
      if (existing) return existing;

      const promise = (async (): Promise<UndoOutcome> => {
        const rawAnswer = await api.cancelScheduledSend(id);
        const parsed = parseCancelScheduledSendAnswer(rawAnswer);
        if (parsed.kind === "explicit") {
          return parsed.cancelled ? "cancelled" : "tooLate";
        }

        // Legacy backend fallback: verify via listScheduledSends without falsely claiming "cancelled".
        try {
          const rows = parseSendLaterList(await api.listScheduledSends(accountId));
          const row = rows.find((item) => item.id === id);
          if (!row) {
            // Fixes contract defect: missing row may have already been sent & purged.
            return "uncertain";
          }
          if (row.status === "cancelled") {
            return "cancelled";
          }
          if (row.status === "pending") {
            // CHECK: Row still marked pending after legacy cancel; report uncertain rather than cancelled.
            return "uncertain";
          }
          return "tooLate";
        } catch {
          // Fixes contract defect: do not swallow errors and falsely return "cancelled".
          return "uncertain";
        }
      })().catch((error: unknown) => {
        cancelById.delete(id);
        throw error;
      });

      cancelById.set(id, promise);
      return promise;
    },
  };
}

export interface UndoSendToastState {
  readonly delaySeconds: number;
  readonly deadlineMs: number;
  readonly remainingSeconds: number;
  readonly progress: number;
  readonly cancelled: boolean;
  readonly completed: boolean;
  readonly visible: boolean;
}

export interface UndoSendToastController {
  getState(): UndoSendToastState;
  subscribe(listener: () => void): () => void;
  /** Idempotent: fires `onUndo` at most once. */
  undo(): boolean;
  /** Recomputes deadline and remaining time when `delaySeconds` changes. */
  updateDelay(delaySeconds: number): void;
  /** Recomputes remaining time against `clock.now()` (e.g., after app foreground resume). */
  syncNow(): void;
  dispose(): void;
}

export function createUndoSendToast(options: {
  readonly delaySeconds: number;
  readonly clock: Clock;
  readonly onUndo: () => void;
  readonly onComplete: () => void;
}): UndoSendToastController {
  const { clock, onUndo, onComplete } = options;
  const listeners = new Set<() => void>();
  let cancelTimer: () => void = () => {};
  let disposed = false;

  let totalDelayMs = clampUndoDelayMs(options.delaySeconds);
  let deadlineMs = clock.now() + totalDelayMs;
  let cancelled = false;
  let completed = false;

  function computeState(): UndoSendToastState {
    const remainingMs = Math.max(0, deadlineMs - clock.now());
    const remainingSeconds = Math.ceil(remainingMs / 1000);
    const totalSeconds = totalDelayMs / 1000;
    const progress = totalSeconds > 0 ? Math.min(1, Math.max(0, remainingMs / totalDelayMs)) : 0;
    return {
      delaySeconds: totalSeconds,
      deadlineMs,
      remainingSeconds,
      progress,
      cancelled,
      completed,
      visible: !cancelled && remainingSeconds > 0,
    };
  }

  let state = computeState();

  function emit(): void {
    state = computeState();
    for (const listener of [...listeners]) listener();
  }

  function scheduleNextTick(): void {
    cancelTimer();
    if (disposed || cancelled || completed) return;

    const remainingMs = deadlineMs - clock.now();
    if (remainingMs <= 0) {
      completed = true;
      emit();
      onComplete();
      return;
    }

    // Align next tick to the next whole-second boundary (max 1000ms) using wall clock
    // deadline, fixing contract defect where setInterval drifted during OS backgrounding.
    const msUntilNextBoundary = remainingMs % UNDO_COUNTDOWN_TICK_MS || UNDO_COUNTDOWN_TICK_MS;
    cancelTimer = clock.after(msUntilNextBoundary, () => {
      if (disposed || cancelled || completed) return;
      const left = deadlineMs - clock.now();
      if (left <= 0) {
        completed = true;
        cancelTimer = () => {};
        emit();
        onComplete();
        return;
      }
      emit();
      scheduleNextTick();
    });
  }

  scheduleNextTick();

  return {
    getState: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    undo() {
      // Fixes contract defect: double-tap guard prevents calling onUndo() twice.
      if (disposed || cancelled || completed) return false;
      cancelled = true;
      cancelTimer();
      cancelTimer = () => {};
      emit();
      onUndo();
      return true;
    },
    updateDelay(nextDelaySeconds) {
      if (disposed || cancelled || completed) return;
      // Fixes contract defect: resyncs remaining time and deadline when delaySeconds changes.
      totalDelayMs = clampUndoDelayMs(nextDelaySeconds);
      deadlineMs = clock.now() + totalDelayMs;
      emit();
      scheduleNextTick();
    },
    syncNow() {
      if (disposed || cancelled || completed) return;
      scheduleNextTick();
      if (!completed) emit();
    },
    dispose() {
      disposed = true;
      cancelTimer();
      cancelTimer = () => {};
      listeners.clear();
    },
  };
}
