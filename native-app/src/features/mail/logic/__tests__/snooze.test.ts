import {
  computeQuickSnoozeDate,
  createSnoozePickerController,
  DEFAULT_CUSTOM_SNOOZE_TIME,
  getQuickSnoozeOptions,
  parseCustomSnoozeDate,
} from "../snooze";
import { createFakeClock } from "./fakeClock";

describe("snooze", () => {
  test("computes all 6 quick options and omits laterToday when +3h crosses midnight", () => {
    // Saturday 2027-01-02 12:04:55 local time
    const noonSaturday = new Date(2027, 0, 2, 12, 4, 55, 0).getTime();
    const options = getQuickSnoozeOptions(noonSaturday);
    expect(options.map((o) => o.key)).toEqual([
      "laterToday",
      "tomorrowMorning",
      "tomorrowEvening",
      "thisWeekend",
      "nextWeek",
      "nextMonth",
    ]);

    const later = computeQuickSnoozeDate("laterToday", noonSaturday);
    expect(later?.getHours()).toBe(15);
    expect(later?.getMinutes()).toBe(4);

    // On Saturday, thisWeekend picks NEXT Saturday (+7 days) at 09:00
    const weekend = computeQuickSnoozeDate("thisWeekend", noonSaturday);
    expect(weekend?.getDate()).toBe(9);
    expect(weekend?.getHours()).toBe(9);

    // After 21:00, laterToday would land tomorrow so it is omitted.
    const lateNight = new Date(2027, 0, 2, 22, 0, 0, 0).getTime();
    expect(computeQuickSnoozeDate("laterToday", lateNight)).toBeNull();
    expect(getQuickSnoozeOptions(lateNight).map((o) => o.key)).not.toContain("laterToday");
  });

  test("rejects empty customTime or invalid calendar date without throwing", () => {
    expect(parseCustomSnoozeDate("2027-01-10", "")).toBeNull();
    expect(parseCustomSnoozeDate("2027-02-30", "09:00")).toBeNull();
    const valid = parseCustomSnoozeDate("2027-01-10", "14:30");
    expect(valid?.getFullYear()).toBe(2027);
    expect(valid?.getMonth()).toBe(0);
    expect(valid?.getDate()).toBe(10);
    expect(valid?.getHours()).toBe(14);
    expect(valid?.getMinutes()).toBe(30);
  });

  test("validates past time, guards double-tap, auto-closes, and resets customTime on close", async () => {
    const nowMs = new Date(2027, 0, 2, 12, 0, 0, 0).getTime();
    const clock = createFakeClock(nowMs);
    const calls: string[] = [];
    let resolveSnooze!: () => void;

    const ctrl = createSnoozePickerController(clock, (iso) => {
      calls.push(iso);
      return new Promise<void>((resolve) => {
        resolveSnooze = resolve;
      });
    });

    ctrl.open();
    ctrl.setCustomDate("2027-01-02");
    ctrl.setCustomTime("11:00");
    const pastResult = await ctrl.submitCustom();
    expect(pastResult).toEqual({ ok: false, error: "pastTime" });
    expect(calls).toHaveLength(0);

    ctrl.setCustomTime("16:30");
    const first = ctrl.submitCustom();
    const second = ctrl.submitCustom();
    expect(await second).toEqual({ ok: false, skipped: true });
    expect(calls).toHaveLength(1);

    resolveSnooze();
    const done = await first;
    expect(done.ok).toBe(true);
    expect(ctrl.getState().isOpen).toBe(false);
    expect(ctrl.getState().customDate).toBe("");
    expect(ctrl.getState().customTime).toBe(DEFAULT_CUSTOM_SNOOZE_TIME);
  });
});
