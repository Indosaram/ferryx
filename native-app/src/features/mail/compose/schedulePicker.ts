// Schedule Picker presets, custom date/time validation & controller (Contract §6a + §8 fixes).
import type { Clock } from "./sendPorts";

export type SchedulePresetId =
  | "in1Hour"
  | "in2Hours"
  | "in4Hours"
  | "tomorrowMorning"
  | "tomorrowAfternoon"
  | "nextMondayMorning";

export interface SchedulePreset {
  readonly id: SchedulePresetId;
  readonly isoString: string;
  readonly timestampMs: number;
}

export const DEFAULT_CUSTOM_TIME = "09:00";

const DATE_RE = /^(\d{4})-(\d{2})-(\d{2})$/;
const TIME_RE = /^(\d{2}):(\d{2})$/;

/**
 * Computes the 6 quick presets from the injected clock (Contract §6a).
 * CHECK: Uses device-local `Date` methods (`setHours`, `getDay`) matching the web contract;
 * confirm whether an account-configured timezone should override device-local time on mobile.
 */
export function computeSchedulePresets(clock: Clock): readonly SchedulePreset[] {
  const nowMs = clock.now();

  const plusHours = (hours: number): Date => new Date(nowMs + hours * 3_600_000);

  const tomorrowAt = (hour: number): Date => {
    const d = new Date(nowMs);
    d.setDate(d.getDate() + 1);
    d.setHours(hour, 0, 0, 0);
    return d;
  };

  const nextMondayAt = (hour: number): Date => {
    const d = new Date(nowMs);
    const dayOfWeek = d.getDay();
    const daysUntilMonday = (1 - dayOfWeek + 7) % 7 || 7;
    d.setDate(d.getDate() + daysUntilMonday);
    d.setHours(hour, 0, 0, 0);
    return d;
  };

  const entries: readonly [SchedulePresetId, Date][] = [
    ["in1Hour", plusHours(1)],
    ["in2Hours", plusHours(2)],
    ["in4Hours", plusHours(4)],
    ["tomorrowMorning", tomorrowAt(9)],
    ["tomorrowAfternoon", tomorrowAt(14)],
    ["nextMondayMorning", nextMondayAt(9)],
  ];

  return entries.map(([id, date]) => ({
    id,
    isoString: date.toISOString(),
    timestampMs: date.getTime(),
  }));
}

export type ScheduleValidationResult =
  | { readonly ok: true; readonly isoString: string; readonly timestampMs: number }
  | { readonly ok: false; readonly reason: "missingDate" | "invalidDateTime" | "pastTime" };

/**
 * Parses and validates `YYYY-MM-DD` + `HH:MM` against `clock.now()`.
 * Fixes Contract §8 defect: rejects invalid/cleared `customTime` before `toISOString()` so
 * `NaN` never slips past `<= Date.now()` and throws `RangeError`.
 */
export function validateCustomSchedule(
  customDate: string,
  customTime: string,
  clock: Clock,
): ScheduleValidationResult {
  const trimmedDate = customDate.trim();
  if (trimmedDate.length === 0) {
    return { ok: false, reason: "missingDate" };
  }

  const dateMatch = DATE_RE.exec(trimmedDate);
  const timeMatch = TIME_RE.exec(customTime.trim());
  if (!dateMatch || !timeMatch) {
    return { ok: false, reason: "invalidDateTime" };
  }

  const year = Number(dateMatch[1]);
  const month = Number(dateMatch[2]);
  const day = Number(dateMatch[3]);
  const hour = Number(timeMatch[1]);
  const minute = Number(timeMatch[2]);

  if (month < 1 || month > 12 || day < 1 || day > 31 || hour > 23 || minute > 59) {
    return { ok: false, reason: "invalidDateTime" };
  }

  const dt = new Date(year, month - 1, day, hour, minute, 0, 0);
  // Reject calendar rollovers (e.g. 2027-02-30 -> March 2) and NaN.
  if (
    Number.isNaN(dt.getTime()) ||
    dt.getFullYear() !== year ||
    dt.getMonth() !== month - 1 ||
    dt.getDate() !== day
  ) {
    return { ok: false, reason: "invalidDateTime" };
  }

  if (dt.getTime() <= clock.now()) {
    return { ok: false, reason: "pastTime" };
  }

  return { ok: true, isoString: dt.toISOString(), timestampMs: dt.getTime() };
}

export interface SchedulePickerState {
  readonly customDate: string;
  readonly customTime: string;
  readonly submitting: boolean;
  readonly error: "missingDate" | "invalidDateTime" | "pastTime" | null;
}

export interface SchedulePickerController {
  get(): SchedulePickerState;
  subscribe(listener: () => void): () => void;
  getPresets(): readonly SchedulePreset[];
  setCustomDate(date: string): void;
  setCustomTime(time: string): void;
  selectPreset(id: SchedulePresetId): Promise<boolean>;
  submitCustom(): Promise<boolean>;
  /** Resets both `customDate` and `customTime` (fixes Contract §8 defect) and calls `onClose`. */
  close(): void;
}

export interface SchedulePickerPorts {
  readonly clock: Clock;
  readonly onSelect: (isoString: string) => Promise<void> | void;
  readonly onClose: () => void;
}

export function createSchedulePickerController(
  ports: SchedulePickerPorts,
): SchedulePickerController {
  const listeners = new Set<() => void>();
  let state: SchedulePickerState = {
    customDate: "",
    customTime: DEFAULT_CUSTOM_TIME,
    submitting: false,
    error: null,
  };

  const notify = () => {
    for (const listener of [...listeners]) listener();
  };

  const runSelect = async (isoString: string): Promise<boolean> => {
    // Double-tap guard (fixes Contract §8 defect).
    if (state.submitting) return false;
    state = { ...state, submitting: true, error: null };
    notify();
    try {
      await ports.onSelect(isoString);
      return true;
    } finally {
      state = { ...state, submitting: false };
      notify();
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

    getPresets: () => computeSchedulePresets(ports.clock),

    setCustomDate(date) {
      state = { ...state, customDate: date, error: null };
      notify();
    },

    setCustomTime(time) {
      state = { ...state, customTime: time, error: null };
      notify();
    },

    async selectPreset(id) {
      const preset = computeSchedulePresets(ports.clock).find((p) => p.id === id);
      if (!preset) return false;
      return runSelect(preset.isoString);
    },

    async submitCustom() {
      if (state.submitting) return false;
      const result = validateCustomSchedule(state.customDate, state.customTime, ports.clock);
      if (!result.ok) {
        state = { ...state, error: result.reason };
        notify();
        return false;
      }
      return runSelect(result.isoString);
    },

    close() {
      if (state.submitting) return;
      state = {
        customDate: "",
        customTime: DEFAULT_CUSTOM_TIME,
        submitting: false,
        error: null,
      };
      notify();
      ports.onClose();
    },
  };
}
