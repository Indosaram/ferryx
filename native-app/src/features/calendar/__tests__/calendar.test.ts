import { MailError } from "../../mail/data/errors";
import { createCalendarController } from "../controller";
import {
  buildReadOnlyCalendarIdSet,
  computeIsMobile,
  computeSidebarVisible,
  formatEventRange,
  getContrastTextColor,
  getEventStyle,
  getTimezoneOptions,
  getToolbarLabel,
  groupCalendarsByAccount,
  isMobileSwitcherActive,
  isNonWorkingSlot,
  navigateDate,
  resolveEffectiveAccountId,
  resolveGlobalShortcut,
  resolveRenderer,
  resolveSearchKeyAction,
  roundTo15Minutes,
  toNormalizedEvent,
  toServerTimestamps,
} from "../logic";
import {
  buildCombinedIcs,
  buildGoogleCalendarUrl,
  extractVEvents,
  parseAttendeesJson,
  parseCalendarEventsResponse,
  parseWeekStart,
  parseWorkingHourMinutes,
  truncateDescription,
} from "../parsing";
import { calendarReducer, createInitialCalendarState } from "../reducer";
import type {
  CalendarClock,
  CalendarDateFormatter,
  CalendarEffects,
  CalendarEvent,
  CalendarInfo,
  CalendarStorage,
  CalendarTransport,
  RecurringScopePrompter,
  TimezoneConverter,
  ToastFallback,
  ToastKind,
} from "../types";

interface FakeClock extends CalendarClock {
  advance(ms: number): void;
  pendingCount(): number;
}

function createFakeClock(initialMs = Date.UTC(2026, 4, 15, 9, 0, 0)): FakeClock {
  let current = initialMs;
  let nextId = 1;
  const timers = new Map<number, { dueAt: number; fn: () => void }>();

  return {
    now: () => current,
    after(ms, fn) {
      const id = nextId++;
      timers.set(id, { dueAt: current + Math.max(0, ms), fn });
      return () => {
        timers.delete(id);
      };
    },
    advance(ms) {
      const target = current + ms;
      while (true) {
        let nextTimer: { id: number; dueAt: number; fn: () => void } | null = null;
        for (const [id, entry] of timers) {
          if (entry.dueAt <= target && (!nextTimer || entry.dueAt < nextTimer.dueAt)) {
            nextTimer = { id, ...entry };
          }
        }
        if (!nextTimer) break;
        timers.delete(nextTimer.id);
        current = nextTimer.dueAt;
        nextTimer.fn();
      }
      current = target;
    },
    pendingCount: () => timers.size,
  };
}

async function flushMicrotasks(): Promise<void> {
  for (let i = 0; i < 6; i += 1) {
    await Promise.resolve();
  }
}

function createFakeTz(local = "Asia/Seoul", offsetShiftMs = 3_600_000): TimezoneConverter {
  return {
    localTimezone: () => local,
    toZonedTime: (date, tz) => (tz === local ? new Date(date.getTime()) : new Date(date.getTime() + offsetShiftMs)),
    fromZonedTime: (date, tz) => (tz === local ? new Date(date.getTime()) : new Date(date.getTime() - offsetShiftMs)),
  };
}

const fakeFormatter: CalendarDateFormatter = {
  formatMonthYear: (d, loc) => `${loc}:${d.getFullYear()}-${d.getMonth() + 1}`,
  formatWeekRange: (s, e, loc) => `${loc}:${s.getDate()}-${e.getDate()}`,
  formatDayFull: (d, loc) => `${loc}:${d.getFullYear()}-${d.getMonth() + 1}-${d.getDate()}`,
  formatYear: (d) => String(d.getFullYear()),
  formatEventDay: (d) => `${d.getFullYear()}-${d.getMonth() + 1}-${d.getDate()}`,
  formatEventTime: (d) => `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`,
};

function makeEvent(overrides: Partial<CalendarEvent> = {}): CalendarEvent {
  return {
    id: "ev-1",
    account_id: "acc-1",
    summary: "Standup",
    description: "Daily sync",
    dtstart: "2026-05-15T09:00:00.000Z",
    dtend: "2026-05-15T09:30:00.000Z",
    location: "Room A",
    all_day: false,
    google_calendar_id: "cal-primary",
    uid: "uid-1",
    ...overrides,
  };
}

function createHarness(overrides?: {
  transport?: Partial<CalendarTransport>;
  scopePrompter?: RecurringScopePrompter;
  storedWeekStart?: string | null;
  initialOnline?: boolean;
}) {
  const clock = createFakeClock();
  let seq = 1;
  const toasts: Array<{ kind: ToastKind; key: string; fallback?: ToastFallback }> = [];
  const exportedFiles: Array<{ filename: string; content: string }> = [];
  const openedUrls: string[] = [];
  const selectedEvents: CalendarEvent[] = [];

  const transport: CalendarTransport = {
    searchCalendarEvents: jest.fn(async () => []),
    createCalendarEvent: jest.fn(async () => ({})),
    updateCalendarEvent: jest.fn(async () => ({})),
    deleteCalendarEvent: jest.fn(async () => ({})),
    exportCalendarIcs: jest.fn(async () => ""),
    fetchEvents: jest.fn(async () => []),
    refresh: jest.fn(async () => {}),
    loadPreferences: jest.fn(async () => ({})),
    toggleCalendar: jest.fn(async () => {}),
    quickAdd: jest.fn(async () => ({})),
    ...overrides?.transport,
  };

  const storage: CalendarStorage = {
    getItem: jest.fn(() => overrides?.storedWeekStart ?? "0"),
  };

  const effects: CalendarEffects = {
    toast: (kind, key, fallback) => toasts.push({ kind, key, fallback }),
    openExternal: async (url) => {
      openedUrls.push(url);
    },
    exportIcsFile: async (filename, content) => {
      exportedFiles.push({ filename, content });
    },
    onSelectEvent: (ev) => selectedEvents.push(ev),
  };

  const controller = createCalendarController({
    clock,
    transport,
    storage,
    storageKeys: { weekStart: "mail.calendar.weekStart" },
    tz: createFakeTz(),
    effects,
    ids: { nextId: () => `key-${seq++}` },
    scopePrompter: overrides?.scopePrompter,
    initialAccountId: "acc-1",
    initialOnline: overrides?.initialOnline ?? true,
  });

  return { clock, transport, storage, effects, controller, toasts, exportedFiles, openedUrls, selectedEvents };
}

describe("calendar responsive layout & navigation", () => {
  it("computes mobile and sidebar breakpoints from paneWidth or windowWidth", () => {
    expect(computeIsMobile(639, 1280)).toBe(true);
    expect(computeIsMobile(640, 500)).toBe(false);
    expect(computeIsMobile(null, 500)).toBe(true);
    expect(computeSidebarVisible(1024, 500)).toBe(true);
    expect(computeSidebarVisible(1023, 1440)).toBe(false);
    expect(computeSidebarVisible(null, 1024)).toBe(true);
  });

  it("routes renderer and highlights mobile day switcher for non-agenda views", () => {
    expect(resolveRenderer("year", false)).toBe("year");
    expect(resolveRenderer("year", true)).toBe("mobileDay");
    expect(resolveRenderer("month", true)).toBe("mobileDay");
    expect(resolveRenderer("agenda", true)).toBe("grid");
    expect(isMobileSwitcherActive("month", "day")).toBe(true);
    expect(isMobileSwitcherActive("agenda", "day")).toBe(false);
    expect(isMobileSwitcherActive("agenda", "agenda")).toBe(true);
  });

  it("fixes Defect #1: mobile Prev/Next navigates by 1 day when view is month or year", () => {
    const base = new Date(2026, 4, 15, 10, 0, 0);
    const nextMobileMonth = navigateDate(base, "NEXT", "month", true, base);
    expect(nextMobileMonth.getDate()).toBe(16);
    expect(nextMobileMonth.getMonth()).toBe(4);

    const prevMobileYear = navigateDate(base, "PREV", "year", true, base);
    expect(prevMobileYear.getDate()).toBe(14);
    expect(prevMobileYear.getFullYear()).toBe(2026);

    const nextDesktopMonth = navigateDate(base, "NEXT", "month", false, base);
    expect(nextDesktopMonth.getMonth()).toBe(5);
  });

  it("fixes Defect #3: toolbar label reflects weekStart changes", () => {
    const wednesday = new Date(2026, 4, 13); // Wed May 13 2026
    expect(getToolbarLabel(wednesday, "week", false, 0, "en-US", fakeFormatter)).toBe("en-US:10-16");
    expect(getToolbarLabel(wednesday, "week", false, 1, "en-US", fakeFormatter)).toBe("en-US:11-17");
    expect(getToolbarLabel(wednesday, "week", false, 6, "en-US", fakeFormatter)).toBe("en-US:9-15");
  });
});

describe("calendar parsing, validation & formatting", () => {
  it("normalizes weekStart to 0, 1, or 6 only", () => {
    expect(parseWeekStart("1")).toBe(1);
    expect(parseWeekStart(6)).toBe(6);
    expect(parseWeekStart("2")).toBe(0);
    expect(parseWeekStart(null)).toBe(0);
  });

  it("validates server event arrays and drops malformed items while preserving order", () => {
    const { events, droppedCount } = parseCalendarEventsResponse([
      makeEvent({ id: "a" }),
      { id: "", account_id: "acc-1", dtstart: "2026-05-15" },
      { id: "bad-date", account_id: "acc-1", dtstart: "not-a-date", all_day: false },
      makeEvent({ id: "b" }),
    ]);
    expect(events.map((e) => e.id)).toEqual(["a", "b"]);
    expect(droppedCount).toBe(2);
    expect(() => parseCalendarEventsResponse({ not: "array" })).toThrow(MailError);
  });

  it("fixes Defect #12: working hours shading respects minutes", () => {
    expect(parseWorkingHourMinutes("09:30", 9)).toBe(570);
    expect(isNonWorkingSlot(new Date(2026, 4, 15, 9, 15), "09:30", "17:45")).toBe(true);
    expect(isNonWorkingSlot(new Date(2026, 4, 15, 9, 30), "09:30", "17:45")).toBe(false);
    expect(isNonWorkingSlot(new Date(2026, 4, 15, 17, 45), "09:30", "17:45")).toBe(true);
  });

  it("fixes Defect #8: extracts individual VEVENTs matching UID and wraps in VCALENDAR", () => {
    const ics = [
      "BEGIN:VCALENDAR",
      "BEGIN:VEVENT",
      "UID:other",
      "SUMMARY:Other",
      "END:VEVENT",
      "BEGIN:VEVENT",
      "UID:target-uid",
      "SUMMARY:Target",
      "END:VEVENT",
      "END:VCALENDAR",
    ].join("\r\n");
    const extracted = extractVEvents(ics, "target-uid");
    expect(extracted).toHaveLength(1);
    expect(extracted[0]).toContain("SUMMARY:Target");
    const combined = buildCombinedIcs(extracted);
    expect(combined).toContain("PRODID:-//Ferryx//Mail Calendar//EN");
    expect(combined).not.toContain("SUMMARY:Other");
  });

  it("fixes Defect #15: encodes Google Calendar URL safely for non-Latin1 Unicode IDs", () => {
    const url = buildGoogleCalendarUrl("회의-123", "cal@example.com");
    expect(url.startsWith("https://calendar.google.com/calendar/event?eid=")).toBe(true);
    expect(url.split("?eid=")[1]).toMatch(/^[^=]+$/);
    expect(buildGoogleCalendarUrl(undefined, "cal@example.com")).toBe(
      "https://calendar.google.com/calendar/r/event",
    );
  });

  it("computes color precedence, luminance contrast, attendee counts, and description truncation", () => {
    expect(getContrastTextColor("#ffffff")).toBe("#1f2937");
    expect(getContrastTextColor("#000000")).toBe("#ffffff");
    expect(getContrastTextColor("#fff")).toBe("#fff");

    const cache = new WeakMap<CalendarEvent, ReturnType<typeof parseAttendeesJson> & object>();
    const ev = makeEvent({
      category: "Work",
      color: "#111111",
      attendees_json: JSON.stringify([
        { responseStatus: "accepted" },
        { response_status: "declined" },
        { responseStatus: "needsAction" },
      ]),
    });
    const style = getEventStyle(ev, {
      categories: [{ name: "work", color: "#facc15" }],
      selectedEventIds: new Set(["ev-1"]),
      readOnlyCalendarIds: new Set(),
      attendeeCache: cache,
    });
    expect(style.color).toEqual({ kind: "hex", backgroundColor: "#facc15", textColor: "#1f2937" });
    expect(style.attendees).toEqual({ total: 3, accepted: 1, declined: 1, pending: 1 });
    expect(truncateDescription("a".repeat(205))).toBe(`${"a".repeat(200)}...`);
  });

  it("fixes Defect #4 & #5: round-trips timed non-local timezone and all-day timestamps", () => {
    const tz = createFakeTz("Asia/Seoul", 3_600_000);
    const ev = makeEvent({ dtstart: "2026-05-15T10:00:00.000Z", dtend: "2026-05-15T11:00:00.000Z" });
    const normalized = toNormalizedEvent(ev, "UTC", tz, "Untitled");
    expect(normalized.start.toISOString()).toBe("2026-05-15T11:00:00.000Z");

    const back = toServerTimestamps(normalized.start, normalized.end, false, "UTC", tz);
    expect(back).toEqual({
      dtstart: "2026-05-15T10:00:00.000Z",
      dtend: "2026-05-15T11:00:00.000Z",
      time_zone: "UTC",
    });

    const allDayBack = toServerTimestamps(new Date(2026, 4, 15), new Date(2026, 4, 17), true, "UTC", tz);
    expect(allDayBack).toEqual({ dtstart: "2026-05-15", dtend: "2026-05-17" });
    expect(roundTo15Minutes(new Date("2026-05-15T10:08:45.500Z")).toISOString()).toBe(
      "2026-05-15T10:15:00.000Z",
    );
  });

  it("formats single-day and multi-day all-day event ranges with exclusive dtend", () => {
    const single = makeEvent({ all_day: true, dtstart: "2026-05-15", dtend: "2026-05-16" });
    expect(formatEventRange(single, "Asia/Seoul", "en-US", fakeFormatter)).toBe("2026-5-15");

    const multi = makeEvent({ all_day: true, dtstart: "2026-05-15", dtend: "2026-05-18" });
    expect(formatEventRange(multi, "Asia/Seoul", "en-US", fakeFormatter)).toBe("2026-5-15 – 2026-5-17");
  });

  it("fixes Defects #11, #13, #14: timezone deduplication and sidebar account grouping", () => {
    const options = getTimezoneOptions("Asia/Seoul");
    expect(options.filter((z) => z === "Asia/Seoul")).toHaveLength(1);
    expect(options[0]).toBe("Asia/Seoul");

    const effective = resolveEffectiveAccountId("", [
      { id: "imap-1", email: "a@imap.test", provider: "imap" },
      { id: "gmail-1", email: "b@gmail.com", auth_type: "oauth2_gmail" },
    ]);
    expect(effective).toBe("gmail-1");

    const cal: CalendarInfo = { id: "c1", account_id: "gmail-1", summary: "Main", active: true };
    const groupsWithAccounts = groupCalendarsByAccount(
      [{ id: "gmail-1", email: "b@gmail.com" }],
      [cal],
      true,
      effective,
    );
    expect(groupsWithAccounts[0]?.reauthBadge).toBe(true);

    const groupsNoAccounts = groupCalendarsByAccount([], [cal], false, "");
    expect(groupsNoAccounts).toHaveLength(1);
    expect(groupsNoAccounts[0]?.calendars).toEqual([cal]);
  });
});

describe("keyboard shortcuts & IME composition", () => {
  it("fixes Defect #9: ignores Enter in search while Korean IME is composing", () => {
    const ev = makeEvent();
    const search = { query: "회의", results: [ev], focused: true, searching: false, activeResultIndex: 0 };
    expect(resolveSearchKeyAction({ key: "Enter", isComposing: true }, search)).toBeNull();
    expect(resolveSearchKeyAction({ key: "Enter", isComposing: false }, search)).toEqual({
      kind: "openResult",
      event: ev,
    });
  });

  it("wraps search ArrowDown/ArrowUp modulo results length", () => {
    const e1 = makeEvent({ id: "1" });
    const e2 = makeEvent({ id: "2" });
    const search = { query: "a", results: [e1, e2], focused: true, searching: false, activeResultIndex: 1 };
    expect(resolveSearchKeyAction({ key: "ArrowDown", isComposing: false }, search)).toEqual({
      kind: "moveActiveIndex",
      index: 0,
    });
    expect(resolveSearchKeyAction({ key: "ArrowUp", isComposing: false }, { ...search, activeResultIndex: 0 })).toEqual({
      kind: "moveActiveIndex",
      index: 1,
    });
  });

  it("targets last-selected event for shortcuts and resets altKeyPressed on window blur (Defect #10)", () => {
    const ev1 = makeEvent({ id: "1" });
    const ev2 = makeEvent({ id: "2", google_calendar_id: "cal-ro" });
    let state = createInitialCalendarState({ now: new Date(2026, 4, 15), localTimezone: "Asia/Seoul" });
    state = calendarReducer(state, {
      type: "SET_CALENDARS",
      calendars: [{ id: "cal-ro", account_id: "acc-1", summary: "RO", active: true, read_only: true }],
    });
    state = calendarReducer(state, { type: "SET_EVENTS", events: [ev1, ev2] });
    state = calendarReducer(state, { type: "SET_SELECTED_EVENTS", eventIds: ["1", "2"] });
    state = calendarReducer(state, { type: "SET_ALT_KEY", pressed: true });
    state = calendarReducer(state, { type: "WINDOW_BLUR" });
    expect(state.altKeyPressed).toBe(false);

    // Last selected is read-only ev2 -> edit blocked, but bulk delete allowed (controller filters RO).
    const baseInput = {
      defaultPrevented: false,
      metaKey: false,
      ctrlKey: false,
      altKey: false,
      isComposing: false,
      isEditableTarget: false,
      hasOpenModal: false,
    };
    expect(resolveGlobalShortcut({ ...baseInput, key: "e" }, state)).toBeNull();
    expect(resolveGlobalShortcut({ ...baseInput, key: "Delete" }, state)).toEqual({ kind: "bulkDelete" });
    expect(buildReadOnlyCalendarIdSet(state.calendars).has("cal-ro")).toBe(true);
  });
});

describe("calendar controller: debounce, guards, mutations, ICS & offline queue", () => {
  it("debounces search by 200ms and discards stale out-of-order responses", async () => {
    let resolveFirst: ((v: CalendarEvent[]) => void) | undefined;
    let resolveSecond: ((v: CalendarEvent[]) => void) | undefined;
    const searchMock = jest
      .fn<Promise<CalendarEvent[]>, [string, string]>()
      .mockImplementationOnce(() => new Promise((r) => { resolveFirst = r; }))
      .mockImplementationOnce(() => new Promise((r) => { resolveSecond = r; }));

    const { clock, controller } = createHarness({ transport: { searchCalendarEvents: searchMock } });

    controller.setSearchQuery("alpha");
    clock.advance(200);
    expect(searchMock).toHaveBeenCalledWith("acc-1", "alpha");

    controller.setSearchQuery("beta");
    clock.advance(200);
    expect(searchMock).toHaveBeenCalledWith("acc-1", "beta");

    resolveSecond?.([makeEvent({ id: "beta-1" })]);
    await flushMicrotasks();
    expect(controller.getState().search.results.map((e) => e.id)).toEqual(["beta-1"]);

    // Stale response for "alpha" must not overwrite "beta".
    resolveFirst?.([makeEvent({ id: "alpha-1" })]);
    await flushMicrotasks();
    expect(controller.getState().search.results.map((e) => e.id)).toEqual(["beta-1"]);
  });

  it("fixes Defect #6 & #7: blocks read-only move and preserves full event fields on calendar change", async () => {
    const { controller, transport } = createHarness();
    const roCal: CalendarInfo = { id: "cal-ro", account_id: "acc-1", summary: "Holidays", active: true, read_only: true };
    const rwCal: CalendarInfo = { id: "cal-rw", account_id: "acc-1", summary: "Work", active: true, read_only: false };
    controller.dispatch({ type: "SET_CALENDARS", calendars: [roCal, rwCal] });

    const roEv = makeEvent({ id: "ro-1", google_calendar_id: "cal-ro" });
    const rwEv = makeEvent({ id: "rw-1", google_calendar_id: "cal-rw", description: "Keep me", location: "HQ" });
    controller.dispatch({ type: "SET_EVENTS", events: [roEv, rwEv] });

    await controller.changeEventCalendar(roEv, "cal-rw");
    expect(transport.updateCalendarEvent).not.toHaveBeenCalled();

    await controller.changeEventCalendar(rwEv, "cal-other");
    expect(transport.updateCalendarEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        event_id: "rw-1",
        description: "Keep me",
        location: "HQ",
        dtend: rwEv.dtend,
        target_calendar_id: "cal-other",
        idempotency_key: "key-1",
      }),
    );
  });

  it("fixes Defect #17: prevents duplicate concurrent calls on rapid double-tap", async () => {
    let finishUpdate: (() => void) | undefined;
    const updateMock = jest.fn(
      () => new Promise<void>((resolve) => { finishUpdate = resolve; }),
    );
    const { controller } = createHarness({ transport: { updateCalendarEvent: updateMock } });
    const ev = makeEvent();

    const p1 = controller.changeEventCalendar(ev, "cal-2");
    const p2 = controller.changeEventCalendar(ev, "cal-2");
    await flushMicrotasks();
    expect(updateMock).toHaveBeenCalledTimes(1);

    finishUpdate?.();
    await Promise.all([p1, p2]);
  });

  it("exports selected events sequentially in selectedEventIds order (contract §14)", async () => {
    const order: string[] = [];
    const exportMock = jest.fn(async (_acc: string, _cals: readonly string[] | undefined, start: string) => {
      order.push(start);
      return `BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:${start}\r\nEND:VEVENT\r\nEND:VCALENDAR`;
    });
    const { controller, exportedFiles } = createHarness({ transport: { exportCalendarIcs: exportMock } });
    const e1 = makeEvent({ id: "1", uid: "2026-05-15T09:00:00.000Z", dtstart: "2026-05-15T09:00:00.000Z" });
    const e2 = makeEvent({ id: "2", uid: "2026-05-16T09:00:00.000Z", dtstart: "2026-05-16T09:00:00.000Z" });
    controller.dispatch({ type: "SET_EVENTS", events: [e1, e2] });
    controller.dispatch({ type: "SET_SELECTED_EVENTS", eventIds: ["2", "1"] });

    await controller.exportSelectedEventsIcs();
    expect(order).toEqual(["2026-05-16T09:00:00.000Z", "2026-05-15T09:00:00.000Z"]);
    expect(exportedFiles).toHaveLength(1);
    expect(exportedFiles[0]?.filename).toBe("exported_events.ics");
    expect(controller.getState().selectedEventIds).toEqual([]);
  });

  it("queues mutations offline, flushes FIFO on reconnect, retries with backoff, and flags reauth on auth errors", async () => {
    const updateMock = jest
      .fn()
      .mockRejectedValueOnce(new MailError("MAIL_UNAVAILABLE", "Temporary failure"))
      .mockResolvedValueOnce({});
    const deleteMock = jest
      .fn()
      .mockRejectedValueOnce(new MailError("MAIL_AUTH_REQUIRED", "Reauth needed"));

    const { clock, controller } = createHarness({
      initialOnline: false,
      transport: { updateCalendarEvent: updateMock, deleteCalendarEvent: deleteMock },
    });

    const ev = makeEvent();
    await controller.changeEventCalendar(ev, "cal-2");
    await controller.deleteEvent(ev);
    expect(controller.getState().offlineQueue.map((m) => m.kind)).toEqual(["update", "delete"]);

    // Reconnect triggers FIFO flush: first mutation hits retryable error -> schedules 1000ms backoff.
    controller.setOnline(true);
    await flushMicrotasks();
    expect(updateMock).toHaveBeenCalledTimes(1);
    expect(controller.getState().offlineQueue).toHaveLength(2);
    expect(controller.getState().offlineQueue[0]?.attempts).toBe(1);

    // Advance 1000ms -> retry succeeds with same idempotency_key; second mutation fails permanently with auth error.
    clock.advance(1_000);
    await flushMicrotasks();
    expect(updateMock).toHaveBeenCalledTimes(2);
    expect(updateMock.mock.calls[0]?.[0]).toEqual(updateMock.mock.calls[1]?.[0]);
    expect(deleteMock).toHaveBeenCalledTimes(1);
    expect(controller.getState().offlineQueue).toHaveLength(0);
    expect(controller.getState().reauthRequired).toBe(true);
  });

  it("handles cross-surface sync events scoped to effectiveAccountId", async () => {
    const { controller, transport } = createHarness();
    await controller.handleSyncEvent("calendar-events-changed", "other-acc");
    expect(transport.fetchEvents).not.toHaveBeenCalled();

    await controller.handleSyncEvent("calendar-events-changed", "acc-1");
    expect(transport.fetchEvents).toHaveBeenCalledTimes(1);

    await controller.handleSyncEvent("calendar-preferences-changed");
    expect(transport.loadPreferences).toHaveBeenCalledTimes(1);
    expect(transport.fetchEvents).toHaveBeenCalledTimes(2);
  });
});
