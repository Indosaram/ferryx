import type { Clock } from "./ports";

export type QuickSnoozeKey =
  | "laterToday"
  | "tomorrowMorning"
  | "tomorrowEvening"
  | "thisWeekend"
  | "nextWeek"
  | "nextMonth";

export const QUICK_SNOOZE_ORDER: readonly QuickSnoozeKey[] = [
  "laterToday",
  "tomorrowMorning",
  "tomorrowEvening",
  "thisWeekend",
  "nextWeek",
  "nextMonth",
];

export const DEFAULT_CUSTOM_SNOOZE_TIME = "09:00";

export interface QuickSnoozeOption {
  readonly key: QuickSnoozeKey;
  readonly targetDate: Date;
  readonly isoString: string;
}

/**
 * Computes the target date for a quick-snooze option.
 * Returns `null` for `laterToday` if adding 3 hours crosses into the next local calendar day
 * (fixes contract defect where "Later today" after 21:00 scheduled into tomorrow).
 * CHECK: Confirm whether UX prefers hiding `laterToday` after 21:00 (implemented here)
 * or clamping it to 23:59 today.
 */
export function computeQuickSnoozeDate(key: QuickSnoozeKey, nowMs: number): Date | null {
  const now = new Date(nowMs);
  const year = now.getFullYear();
  const month = now.getMonth();
  const day = now.getDate();

  switch (key) {
    case "laterToday": {
      const target = new Date(nowMs);
      target.setHours(target.getHours() + 3);
      if (
        target.getFullYear() !== year ||
        target.getMonth() !== month ||
        target.getDate() !== day
      ) {
        return null;
      }
      return target;
    }
    case "tomorrowMorning":
      return new Date(year, month, day + 1, 9, 0, 0, 0);
    case "tomorrowEvening":
      return new Date(year, month, day + 1, 18, 0, 0, 0);
    case "thisWeekend": {
      const dayOfWeek = now.getDay();
      const daysUntilSaturday = (6 - dayOfWeek + 7) % 7 || 7;
      return new Date(year, month, day + daysUntilSaturday, 9, 0, 0, 0);
    }
    case "nextWeek":
      return new Date(year, month, day + 7, 9, 0, 0, 0);
    case "nextMonth":
      // CHECK: Contract explicitly specifies `+30 days` at 09:00 local time rather than calendar month.
      return new Date(year, month, day + 30, 9, 0, 0, 0);
  }
}

export function getQuickSnoozeOptions(nowMs: number): readonly QuickSnoozeOption[] {
  const options: QuickSnoozeOption[] = [];
  for (const key of QUICK_SNOOZE_ORDER) {
    const targetDate = computeQuickSnoozeDate(key, nowMs);
    if (!targetDate) continue;
    options.push({
      key,
      targetDate,
      isoString: targetDate.toISOString(),
    });
  }
  return options;
}

const DATE_PART_RE = /^(\d{4})-(\d{2})-(\d{2})$/;
const TIME_PART_RE = /^(\d{2}):(\d{2})$/;

/**
 * Strictly parses local custom date + time without throwing RangeError on empty/invalid input.
 * Fixes contract defect: empty `customTime` produced `Invalid Date` and crashed `toISOString()`.
 */
export function parseCustomSnoozeDate(customDate: string, customTime: string): Date | null {
  const dateMatch = DATE_PART_RE.exec(customDate.trim());
  const timeMatch = TIME_PART_RE.exec(customTime.trim());
  if (!dateMatch || !timeMatch) return null;

  const year = Number(dateMatch[1]);
  const month = Number(dateMatch[2]);
  const day = Number(dateMatch[3]);
  const hour = Number(timeMatch[1]);
  const minute = Number(timeMatch[2]);

  if (month < 1 || month > 12 || day < 1 || day > 31 || hour < 0 || hour > 23 || minute < 0 || minute > 59) {
    return null;
  }

  const dt = new Date(year, month - 1, day, hour, minute, 0, 0);
  if (
    !Number.isFinite(dt.getTime()) ||
    dt.getFullYear() !== year ||
    dt.getMonth() !== month - 1 ||
    dt.getDate() !== day ||
    dt.getHours() !== hour ||
    dt.getMinutes() !== minute
  ) {
    return null;
  }
  return dt;
}

export type SnoozeError = "pastTime" | "invalidDateTime";

export interface SnoozePickerState {
  readonly isOpen: boolean;
  readonly customDate: string;
  readonly customTime: string;
  readonly submitting: boolean;
  readonly error: SnoozeError | null;
}

export interface SnoozeSubmitResult {
  readonly ok: boolean;
  readonly isoString?: string;
  readonly error?: SnoozeError;
  readonly skipped?: boolean;
}

export interface SnoozePickerController {
  getState(): SnoozePickerState;
  subscribe(listener: () => void): () => void;
  open(): void;
  close(): void;
  setCustomDate(value: string): void;
  setCustomTime(value: string): void;
  canSubmitCustom(): boolean;
  getQuickOptions(): readonly QuickSnoozeOption[];
  selectQuick(key: QuickSnoozeKey): Promise<SnoozeSubmitResult>;
  submitCustom(): Promise<SnoozeSubmitResult>;
}

export function createSnoozePickerController(
  clock: Clock,
  onSnooze: (isoString: string) => Promise<void>,
): SnoozePickerController {
  const listeners = new Set<() => void>();
  let state: SnoozePickerState = {
    isOpen: false,
    customDate: "",
    customTime: DEFAULT_CUSTOM_SNOOZE_TIME,
    submitting: false,
    error: null,
  };

  function setState(next: SnoozePickerState): void {
    state = next;
    for (const listener of [...listeners]) listener();
  }

  function resetAndClose(): void {
    // Fixes contract defect: resets BOTH customDate and customTime on close.
    setState({
      isOpen: false,
      customDate: "",
      customTime: DEFAULT_CUSTOM_SNOOZE_TIME,
      submitting: false,
      error: null,
    });
  }

  async function commit(target: Date): Promise<SnoozeSubmitResult> {
    if (state.submitting) {
      return { ok: false, skipped: true };
    }
    if (target.getTime() <= clock.now()) {
      setState({ ...state, error: "pastTime" });
      return { ok: false, error: "pastTime" };
    }

    const isoString = target.toISOString();
    setState({ ...state, submitting: true, error: null });
    try {
      await onSnooze(isoString);
      // Fixes contract defect: auto-closes and resets after successful snooze.
      resetAndClose();
      return { ok: true, isoString };
    } catch (err) {
      setState({ ...state, submitting: false });
      throw err;
    }
  }

  return {
    getState: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    open() {
      setState({ ...state, isOpen: true, error: null });
    },
    close() {
      resetAndClose();
    },
    setCustomDate(value) {
      setState({ ...state, customDate: value, error: null });
    },
    setCustomTime(value) {
      setState({ ...state, customTime: value, error: null });
    },
    canSubmitCustom() {
      return !state.submitting && state.customDate.trim().length > 0 && state.customTime.trim().length > 0;
    },
    getQuickOptions() {
      return getQuickSnoozeOptions(clock.now());
    },
    async selectQuick(key) {
      if (state.submitting) return { ok: false, skipped: true };
      const target = computeQuickSnoozeDate(key, clock.now());
      if (!target) {
        setState({ ...state, error: "invalidDateTime" });
        return { ok: false, error: "invalidDateTime" };
      }
      return commit(target);
    },
    async submitCustom() {
      if (state.submitting) return { ok: false, skipped: true };
      const target = parseCustomSnoozeDate(state.customDate, state.customTime);
      if (!target) {
        setState({ ...state, error: "invalidDateTime" });
        return { ok: false, error: "invalidDateTime" };
      }
      return commit(target);
    },
  };
}
