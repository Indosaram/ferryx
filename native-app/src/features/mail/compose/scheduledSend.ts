// Parsing/validation of scheduled-send server answers, Phone Due-Time Confirmation controller
// (Contract §6b), and Schedule Handoff Panel controller (Contract §6c + §8 fixes).
import type { DueMail } from "../data/dueMail";
import { mailError } from "../data/errors";
import type { HandoffOutcome } from "../data/handoff";
import type {
  CancelScheduledSendResult,
  Clock,
  HandoffOperations,
  HandoffState,
  HandoffStateName,
  HandoffTarget,
  ScheduledSendTransport,
  SendLaterChange,
  SendLaterItem,
} from "./sendPorts";

// --- Server Answer Parsers & Validators ---

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);

const VALID_HANDOFF_STATES: ReadonlySet<string> = new Set<HandoffStateName>([
  "not_found",
  "pending",
  "sending",
  "sent",
  "cancelled",
  "failed",
  "uncertain",
]);

/** Parses `SendScheduledNow` / `RescheduleScheduledSend` server answers without unsafe casts. */
export function parseSendLaterChange(raw: unknown): SendLaterChange {
  if (!isRecord(raw)) return { changed: false };
  return {
    changed: raw.changed === true,
    status: typeof raw.status === "string" ? raw.status : undefined,
  };
}

/**
 * Parses `CancelScheduledSend` answer safely (fixes Contract §8 unsafe cast defect).
 * CHECK: Contract §6b checks `answer?.cancelled === false` while other methods use `changed`.
 * Accepts both `{ cancelled }` and `{ changed }` until the native wire schema is confirmed.
 */
export function parseCancelScheduledSendAnswer(raw: unknown): CancelScheduledSendResult {
  if (!isRecord(raw)) return { cancelled: false, changed: false };
  const status = typeof raw.status === "string" ? raw.status : undefined;
  const cancelled =
    typeof raw.cancelled === "boolean"
      ? raw.cancelled
      : typeof raw.changed === "boolean"
        ? raw.changed
        : false;
  const changed = typeof raw.changed === "boolean" ? raw.changed : cancelled;
  return { cancelled, changed, status };
}

/** Parses `HandoffState` from remote computer RPCs, defaulting unknown states to `"uncertain"`. */
export function parseHandoffState(raw: unknown): HandoffState {
  if (!isRecord(raw)) return { state: "uncertain", scheduled_at: null, error: null };
  const state: HandoffStateName =
    typeof raw.state === "string" && VALID_HANDOFF_STATES.has(raw.state)
      ? (raw.state as HandoffStateName)
      : "uncertain";
  return {
    state,
    scheduled_at: typeof raw.scheduled_at === "string" ? raw.scheduled_at : null,
    error: typeof raw.error === "string" ? raw.error : null,
  };
}

/** Formats `to_addresses` JSON array into a comma-separated string, falling back to raw text. */
export function formatRecipientsDisplay(toAddresses: string): string {
  try {
    const parsed: unknown = JSON.parse(toAddresses);
    if (Array.isArray(parsed) && parsed.every((item): item is string => typeof item === "string")) {
      return parsed.join(", ");
    }
  } catch {
    // Fall back to raw string per Contract §6b.
  }
  return toAddresses;
}

// --- 6b. Phone Due-Time Confirmation Controller ---
// CHECK: `native-app/src/features/mail/data/dueMail.ts` already manages `ListScheduledSends`,
// `MAX_TIMER_MS = 2_147_483_647`, `showDueNotices`, `setOutboxText`, and serialized `refresh()`.
// This controller composes with `DueMail` instead of duplicating timer/notification logic.

export type PromptNotice =
  | { readonly kind: "undoTooLate" }
  | { readonly kind: "notSent" }
  | { readonly kind: "permissionDenied" }
  | { readonly kind: "handoffOutcome"; readonly outcome: HandoffOutcome }
  | { readonly kind: "error"; readonly code: string; readonly message: string };

export interface ScheduledSendPromptState {
  readonly current: SendLaterItem | null;
  readonly recipientsDisplay: string;
  readonly hasLastError: boolean;
  readonly canHandOff: boolean;
  readonly busy: boolean;
  readonly pickerOpen: boolean;
  readonly dismissedIds: ReadonlySet<string>;
  readonly tappedId: string | null;
}

export interface ScheduledSendPromptPorts {
  readonly due: DueMail;
  readonly transport: ScheduledSendTransport;
  readonly handoff: HandoffOperations;
  readonly onNotice?: (notice: PromptNotice) => void;
}

export interface ScheduledSendPromptController {
  get(): ScheduledSendPromptState;
  subscribe(listener: () => void): () => void;
  setVisible(visible: boolean): void;
  setComputer(computer: HandoffTarget | null, eligibleAccountIds: ReadonlySet<string>): void;
  openPicker(): void;
  closePicker(): void;
  sendNow(): Promise<void>;
  handOff(): Promise<HandoffOutcome | null>;
  reschedule(scheduledAtIso: string): Promise<void>;
  cancel(): Promise<void>;
  dismiss(): void;
  onForeground(): Promise<void>;
  onNotificationTap(itemId: string): Promise<void>;
  dispose(): void;
}

export function createScheduledSendPromptController(
  ports: ScheduledSendPromptPorts,
): ScheduledSendPromptController {
  const listeners = new Set<() => void>();
  let visible = true;
  let computer: HandoffTarget | null = null;
  let eligibleAccounts: ReadonlySet<string> = new Set();
  let dismissedIds = new Set<string>();
  let tappedId: string | null = null;
  let busy = false;
  let pickerTargetId: string | null = null;
  let permissionWarned = false;
  let disposed = false;

  const selectCurrent = (): SendLaterItem | null => {
    if (!visible) return null;
    const { waiting, due } = ports.due.get();

    // Tapped notification item takes priority even if tapped slightly ahead of `due` (Contract §6b).
    if (tappedId !== null && !dismissedIds.has(tappedId)) {
      const tappedItem = waiting.find((item) => item.id === tappedId);
      if (tappedItem) return tappedItem;
    }

    const candidates = due.filter((item) => !dismissedIds.has(item.id));
    return candidates[0] ?? null;
  };

  const findPickerTarget = (): SendLaterItem | null => {
    if (!visible || pickerTargetId === null || dismissedIds.has(pickerTargetId)) return null;
    const { waiting, due } = ports.due.get();
    if (tappedId === pickerTargetId) {
      return waiting.find((item) => item.id === pickerTargetId) ?? null;
    }
    return due.find((item) => item.id === pickerTargetId) ?? null;
  };

  const buildSnapshot = (): ScheduledSendPromptState => {
    const current = selectCurrent();
    return {
      current,
      recipientsDisplay: current ? formatRecipientsDisplay(current.to_addresses) : "",
      hasLastError: Boolean(current?.last_error),
      canHandOff: Boolean(current && computer && eligibleAccounts.has(current.account_id)),
      busy,
      pickerOpen: pickerTargetId !== null,
      dismissedIds: new Set(dismissedIds),
      tappedId,
    };
  };

  let state: ScheduledSendPromptState = buildSnapshot();

  const recompute = () => {
    if (disposed) return;
    if (!busy && pickerTargetId !== null && !findPickerTarget()) {
      pickerTargetId = null;
    }
    const { allowed } = ports.due.get();
    if (!allowed && !permissionWarned) {
      permissionWarned = true;
      ports.onNotice?.({ kind: "permissionDenied" });
    }
    state = buildSnapshot();
    for (const listener of [...listeners]) listener();
  };

  const stopDue = ports.due.subscribe(recompute);

  const runAction = async <T>(
    work: (current: SendLaterItem) => Promise<T>,
    target: SendLaterItem | null = selectCurrent(),
  ): Promise<T | null> => {
    // Synchronous double-tap guard (Contract §6b).
    if (disposed || busy) return null;
    if (!target) return null;

    busy = true;
    recompute();
    try {
      return await work(target);
    } catch (error) {
      const err = mailError(error);
      ports.onNotice?.({ kind: "error", code: err.code, message: err.message });
      return null;
    } finally {
      permissionWarned = false; // Mirrors resetting `warnedRef` on `SCHEDULE_CHANGED_EVENT`.
      await ports.due.refresh().catch(() => undefined);
      busy = false;
      recompute();
    }
  };

  return {
    get: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },

    setVisible(nextVisible) {
      if (visible === nextVisible) return;
      visible = nextVisible;
      recompute();
    },

    setComputer(nextComputer, nextEligible) {
      computer = nextComputer;
      eligibleAccounts = new Set(nextEligible);
      recompute();
    },

    openPicker() {
      if (busy) return;
      const current = selectCurrent();
      if (!current) return;
      pickerTargetId = current.id;
      recompute();
    },

    closePicker() {
      if (busy) return;
      pickerTargetId = null;
      recompute();
    },

    async sendNow() {
      await runAction(async (current) => {
        const answer = parseSendLaterChange(await ports.transport.sendScheduledNow(current.id));
        if (!answer.changed && answer.status !== "sending") {
          ports.onNotice?.({ kind: "undoTooLate" });
        } else if (answer.changed && answer.status === "pending") {
          dismissedIds.add(current.id);
          ports.onNotice?.({ kind: "notSent" });
        }
      });
    },

    async handOff() {
      return runAction(async (current) => {
        if (!computer || !eligibleAccounts.has(current.account_id)) return null;
        // CHECK: Contract §6c calls `announceScheduleChanged()` between Begin and Accept.
        // `handoff.ts` (`handOffSchedule`) does not emit a local event mid-transfer; `due.refresh()`
        // runs in `finally` here. Verify whether the Rust engine emits a scheduler event on Begin.
        const outcome = await ports.handoff.handOffSchedule(current.id, computer);
        ports.onNotice?.({ kind: "handoffOutcome", outcome });
        return outcome;
      });
    },

    async reschedule(scheduledAtIso) {
      const target = pickerTargetId !== null ? findPickerTarget() : selectCurrent();
      if (!target) {
        if (pickerTargetId !== null) {
          pickerTargetId = null;
          recompute();
        }
        return;
      }
      await runAction(async (current) => {
        const answer = parseSendLaterChange(
          await ports.transport.rescheduleScheduledSend(current.id, scheduledAtIso),
        );
        pickerTargetId = null;
        if (!answer.changed) {
          ports.onNotice?.({ kind: "undoTooLate" });
        }
      }, target);
    },

    async cancel() {
      await runAction(async (current) => {
        const answer = parseCancelScheduledSendAnswer(
          await ports.transport.cancelScheduledSend(current.id),
        );
        if (!answer.cancelled) {
          ports.onNotice?.({ kind: "undoTooLate" });
        }
      });
    },

    dismiss() {
      // Blocked while busy (Contract §6b).
      if (busy) return;
      const current = selectCurrent();
      if (!current) return;
      dismissedIds.add(current.id);
      if (tappedId === current.id) tappedId = null;
      pickerTargetId = null;
      recompute();
    },

    async onForeground() {
      dismissedIds = new Set();
      recompute();
      await ports.due.refresh();
    },

    async onNotificationTap(itemId) {
      tappedId = itemId;
      dismissedIds.delete(itemId);
      recompute();
      await ports.due.refresh();
    },

    dispose() {
      disposed = true;
      stopDue();
      listeners.clear();
    },
  };
}

// --- 6c. Schedule Handoff Panel Controller ---

export const HANDOFF_REFRESH_MS = 15_000;

export type HandoffRowStatusKind = "checking" | "uncertain" | "computerFailed" | "waiting";

export function getHandoffRowStatus(row: SendLaterItem): HandoffRowStatusKind {
  if (row.status === "handing_off") return "checking";
  if (row.last_error === "uncertain") return "uncertain";
  if (row.last_error === "failed") return "computerFailed";
  return "waiting";
}

export interface HandoffRowActions {
  readonly canTakeBack: boolean;
  readonly canReschedule: boolean;
  readonly canCancel: boolean;
  readonly canRemove: boolean;
  readonly canCopy: boolean;
}

export function getHandoffRowActions(
  row: SendLaterItem,
  computer: HandoffTarget | null,
): HandoffRowActions {
  const owner = Boolean(computer && computer.id === row.handoff_host);
  const unsure = row.last_error === "uncertain";
  return {
    canTakeBack: owner && !unsure,
    canReschedule: owner && !unsure && row.status === "handed_off" && !row.last_error,
    canCancel: owner && !unsure,
    canRemove: unsure,
    canCopy: true,
  };
}

export type HandoffPanelNotice =
  | { readonly kind: "handoffOutcome"; readonly outcome: HandoffOutcome }
  | { readonly kind: "undoTooLate" }
  | { readonly kind: "copied" }
  | { readonly kind: "copySkipped"; readonly reason: "sent" | "sending" }
  | { readonly kind: "error"; readonly code: string; readonly message: string };

export interface ScheduleHandoffPanelState {
  readonly offers: readonly SendLaterItem[];
  readonly handed: readonly SendLaterItem[];
  readonly eligibleAccountIds: ReadonlySet<string>;
  readonly eligibilityError: string | null;
  readonly busy: boolean;
  readonly pendingCopyRowId: string | null;
  readonly visible: boolean;
}

export interface ScheduleHandoffPanelPorts {
  readonly clock: Clock;
  readonly transport: ScheduledSendTransport;
  readonly handoff: HandoffOperations;
  readonly onScheduleChanged?: () => Promise<void> | void;
  readonly onNotice?: (notice: HandoffPanelNotice) => void;
}

export interface ScheduleHandoffPanelController {
  get(): ScheduleHandoffPanelState;
  subscribe(listener: () => void): () => void;
  setComputer(computer: HandoffTarget | null): Promise<void>;
  refresh(): Promise<void>;
  handOff(id: string): Promise<HandoffOutcome | null>;
  takeBack(rowId: string): Promise<HandoffOutcome | null>;
  cancel(rowId: string): Promise<HandoffOutcome | null>;
  reschedule(rowId: string, scheduledAtIso: string): Promise<boolean>;
  remove(rowId: string): Promise<boolean>;
  requestCopy(rowId: string): boolean;
  cancelCopyRequest(): void;
  confirmCopy(): Promise<"copied" | "sent" | "sending" | null>;
  dispose(): void;
}

export function createScheduleHandoffController(
  ports: ScheduleHandoffPanelPorts,
): ScheduleHandoffPanelController {
  const listeners = new Set<() => void>();
  let computer: HandoffTarget | null = null;
  let rows: readonly SendLaterItem[] = [];
  let eligibleAccountIds = new Set<string>();
  let eligibilityError: string | null = null;
  let pendingCopyRowId: string | null = null;
  let busy = false;
  let activeActions = 0;
  let queue: Promise<void> = Promise.resolve();
  let cancelPoll: () => void = () => {};
  let disposed = false;

  const buildSnapshot = (): ScheduleHandoffPanelState => {
    const offers = computer
      ? rows.filter(
          (row) =>
            row.mode === "confirm" &&
            row.status === "pending" &&
            eligibleAccountIds.has(row.account_id),
        )
      : [];
    const handed = rows.filter(
      (row) => row.status === "handing_off" || row.status === "handed_off",
    );
    return {
      offers,
      handed,
      eligibleAccountIds: new Set(eligibleAccountIds),
      eligibilityError,
      busy,
      pendingCopyRowId,
      visible: offers.length > 0 || handed.length > 0,
    };
  };

  let state: ScheduleHandoffPanelState = buildSnapshot();

  const notify = () => {
    if (disposed) return;
    state = buildSnapshot();
    for (const listener of [...listeners]) listener();
  };

  const stopPoll = () => {
    cancelPoll();
    cancelPoll = () => {};
  };

  const schedulePoll = () => {
    stopPoll();
    if (disposed || !computer) return;
    cancelPoll = ports.clock.after(HANDOFF_REFRESH_MS, () => {
      void refresh();
    });
  };

  const enqueue = <T>(work: () => Promise<T>): Promise<T> => {
    const run = queue.then(work);
    queue = run.then(
      () => undefined,
      () => undefined,
    );
    return run;
  };

  const loadEligibility = async (target: HandoffTarget | null): Promise<void> => {
    if (!target) {
      eligibleAccountIds = new Set();
      eligibilityError = null;
      return;
    }
    try {
      const ids = await ports.handoff.handoffAccounts(target);
      if (disposed || computer?.id !== target.id) return;
      eligibleAccountIds = new Set(ids);
      eligibilityError = null;
    } catch (error) {
      // Fixes Contract §8 defect: clear stale eligible IDs on failure and record error for retry.
      if (disposed || computer?.id !== target.id) return;
      eligibleAccountIds = new Set();
      eligibilityError = mailError(error).code;
    }
  };

  const loadRows = async (): Promise<void> => {
    rows = await ports.transport.listScheduledSends();
  };

  const refresh = (): Promise<void> =>
    enqueue(async () => {
      if (disposed) return;
      try {
        // Retry eligibility if it previously failed (fixes Contract §8 defect).
        if (computer && eligibilityError !== null) {
          await loadEligibility(computer);
        }
        await loadRows();
        if (disposed) return;

        // Poll active handed rows owned by current computer, skipping rows with `last_error` (Contract §6c).
        if (computer) {
          const activeTarget = computer;
          const toRefresh = rows.filter(
            (row) =>
              (row.status === "handing_off" || row.status === "handed_off") &&
              row.handoff_host === activeTarget.id &&
              !row.last_error,
          );
          for (const row of toRefresh) {
            if (disposed || computer?.id !== activeTarget.id) break;
            try {
              await ports.handoff.refreshHandoff(row, activeTarget);
            } catch {
              // Individual poll failure leaves row untouched until next 15s poll.
            }
          }
          if (toRefresh.length > 0 && !disposed) {
            await loadRows();
          }
        }
      } catch (error) {
        const err = mailError(error);
        ports.onNotice?.({ kind: "error", code: err.code, message: err.message });
      } finally {
        notify();
        schedulePoll();
      }
    });

  /**
   * Synchronous double-tap guard + reference-counted `busy` state (fixes Contract §8 defect
   * where rapid taps could enqueue duplicate actions or clear `busy` prematurely).
   */
  const runUserAction = <T>(work: () => Promise<T>, fallback: T): Promise<T> => {
    if (disposed || busy) return Promise.resolve(fallback);
    busy = true;
    activeActions += 1;
    notify();

    return enqueue(async () => {
      try {
        return await work();
      } catch (error) {
        const err = mailError(error);
        ports.onNotice?.({ kind: "error", code: err.code, message: err.message });
        return fallback;
      } finally {
        await loadRows().catch(() => undefined);
        await ports.onScheduleChanged?.();
        activeActions = Math.max(0, activeActions - 1);
        busy = activeActions > 0;
        notify();
      }
    });
  };

  const findRow = (rowId: string): SendLaterItem | undefined =>
    rows.find((row) => row.id === rowId);

  return {
    get: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },

    async setComputer(nextComputer) {
      computer = nextComputer;
      pendingCopyRowId = null;
      stopPoll();
      await enqueue(async () => {
        await loadEligibility(nextComputer);
        await loadRows().catch(() => undefined);
        notify();
        schedulePoll();
      });
    },

    refresh,

    handOff(id) {
      return runUserAction<HandoffOutcome | null>(async () => {
        if (!computer) return null;
        const outcome = await ports.handoff.handOffSchedule(id, computer);
        ports.onNotice?.({ kind: "handoffOutcome", outcome });
        return outcome;
      }, null);
    },

    takeBack(rowId) {
      return runUserAction<HandoffOutcome | null>(async () => {
        const row = findRow(rowId);
        if (!row || !computer || !getHandoffRowActions(row, computer).canTakeBack) return null;
        const outcome = await ports.handoff.cancelHandoff(row, computer, "released");
        ports.onNotice?.({ kind: "handoffOutcome", outcome });
        return outcome;
      }, null);
    },

    cancel(rowId) {
      return runUserAction<HandoffOutcome | null>(async () => {
        const row = findRow(rowId);
        if (!row || !computer || !getHandoffRowActions(row, computer).canCancel) return null;
        const outcome = await ports.handoff.cancelHandoff(row, computer, "dropped");
        ports.onNotice?.({ kind: "handoffOutcome", outcome });
        return outcome;
      }, null);
    },

    reschedule(rowId, scheduledAtIso) {
      return runUserAction<boolean>(async () => {
        const row = findRow(rowId);
        if (!row || !computer || !getHandoffRowActions(row, computer).canReschedule) return false;
        const changed = await ports.handoff.rescheduleHandoff(row, computer, scheduledAtIso);
        if (!changed) {
          ports.onNotice?.({ kind: "undoTooLate" });
        }
        return changed;
      }, false);
    },

    remove(rowId) {
      return runUserAction<boolean>(async () => {
        const row = findRow(rowId);
        if (!row || !getHandoffRowActions(row, computer).canRemove) return false;
        await ports.handoff.dropHandoff(row);
        return true;
      }, false);
    },

    requestCopy(rowId) {
      // Prevents opening multiple confirmation dialogs (fixes Contract §8 defect).
      if (busy || pendingCopyRowId !== null) return false;
      if (!findRow(rowId)) return false;
      pendingCopyRowId = rowId;
      notify();
      return true;
    },

    cancelCopyRequest() {
      if (busy || pendingCopyRowId === null) return;
      pendingCopyRowId = null;
      notify();
    },

    confirmCopy() {
      const rowId = pendingCopyRowId;
      if (!rowId) return Promise.resolve(null);
      pendingCopyRowId = null;
      return runUserAction<"copied" | "sent" | "sending" | null>(async () => {
        const row = findRow(rowId);
        if (!row) return null;
        const result = await ports.handoff.copyHandoffToDraft(row, computer);
        if (result === "copied") {
          ports.onNotice?.({ kind: "copied" });
        } else {
          ports.onNotice?.({ kind: "copySkipped", reason: result });
        }
        return result;
      }, null);
    },

    dispose() {
      disposed = true;
      stopPoll();
      listeners.clear();
    },
  };
}
