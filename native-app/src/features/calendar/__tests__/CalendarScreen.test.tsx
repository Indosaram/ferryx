import { act, fireEvent, render, waitFor, within } from "@testing-library/react-native";
import * as ReactNative from "react-native";
import { SafeAreaProvider } from "react-native-safe-area-context";

import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import { layOut } from "../../testing/phone";
import {
  type CalendarApiActions,
  type CalendarPlatformActions,
  CalendarScreen,
  type CalendarScreenProps,
} from "../CalendarScreen";
import {
  buildGoogleCalendarUrl,
  buildMoveCalendarPayload,
  buildRescheduledEventPayload,
  combineIcsEvents,
  extractVEvents,
  filterEventsForView,
  filterWritableEvents,
  getTimezoneOptions,
  isWithinWorkingHours,
  toDisplayEvent,
} from "../calendarUtils";
import type {
  CalendarAccount,
  CalendarEvent,
  CalendarInfo,
  TimezoneConverter,
} from "../types";

const BASE_DATE = new Date(2027, 0, 15, 10, 0, 0);

const SAMPLE_ACCOUNTS: readonly CalendarAccount[] = [
  { id: "acc-1", email: "user@gmail.com", auth_type: "oauth2_gmail", provider: "gmail" },
];

const SAMPLE_CALENDARS: readonly CalendarInfo[] = [
  { id: "cal-1", account_id: "acc-1", summary: "Primary", color: "#3b82f6", active: true },
  { id: "cal-2", account_id: "acc-1", summary: "Team", color: "#10b981", active: true },
  { id: "cal-ro", account_id: "acc-1", summary: "Holidays", color: "#f59e0b", read_only: true, active: true },
];

const SAMPLE_EVENT: CalendarEvent = {
  id: "ev-1",
  account_id: "acc-1",
  google_calendar_id: "cal-1",
  uid: "uid-1",
  summary: "Design Review",
  description: "Review mobile calendar layouts",
  location: "Room 3B",
  dtstart: "2027-01-15T10:00:00.000Z",
  dtend: "2027-01-15T11:00:00.000Z",
  all_day: false,
  attendees_json: JSON.stringify([
    { responseStatus: "accepted" },
    { response_status: "declined" },
    { responseStatus: "needsAction" },
  ]),
};

const READONLY_EVENT: CalendarEvent = {
  id: "ev-ro",
  account_id: "acc-1",
  google_calendar_id: "cal-ro",
  summary: "Public Holiday",
  dtstart: "2027-01-15",
  dtend: "2027-01-16",
  all_day: true,
};

function makeApi(overrides?: Partial<CalendarApiActions>): CalendarApiActions {
  return {
    searchCalendarEvents: jest.fn(async () => []),
    createCalendarEvent: jest.fn(async () => undefined),
    updateCalendarEvent: jest.fn(async () => undefined),
    exportCalendarIcs: jest.fn(async () => ""),
    fetchEvents: jest.fn(async () => undefined),
    reloadEvents: jest.fn(async () => undefined),
    loadPreferences: jest.fn(async () => undefined),
    refresh: jest.fn(async () => undefined),
    toggleCalendar: jest.fn(async () => undefined),
    duplicateEvent: jest.fn(async () => undefined),
    exportSingleIcs: jest.fn(async () => undefined),
    deleteEvent: jest.fn(async () => undefined),
    deleteSelectedEvents: jest.fn(async () => undefined),
    submitQuickAdd: jest.fn(async () => undefined),
    ...overrides,
  };
}

function makePlatform(overrides?: Partial<CalendarPlatformActions>): CalendarPlatformActions {
  return {
    openExternal: jest.fn(),
    exportIcsFile: jest.fn(),
    showToast: jest.fn(),
    ...overrides,
  };
}

function makeProps(overrides?: Partial<CalendarScreenProps>): CalendarScreenProps {
  return {
    accountId: "acc-1",
    accounts: SAMPLE_ACCOUNTS,
    calendars: SAMPLE_CALENDARS,
    activeCalendarIds: new Set(["cal-1", "cal-2", "cal-ro"]),
    readOnlyCalendarIds: new Set(["cal-ro"]),
    categories: [],
    events: [SAMPLE_EVENT],
    loading: false,
    syncing: false,
    error: null,
    isOffline: false,
    reauthRequired: false,
    language: "en",
    selectedTimezone: "UTC",
    onChangeTimezone: jest.fn(),
    quickAddText: "",
    onChangeQuickAddText: jest.fn(),
    paneWidth: 390,
    initialDate: BASE_DATE,
    now: () => BASE_DATE,
    onCreateEvent: jest.fn(),
    onSelectEvent: jest.fn(),
    onEditEvent: jest.fn(),
    api: makeApi(),
    platform: makePlatform(),
    ...overrides,
  };
}

const SAFE_AREA_METRICS = {
  frame: { x: 0, y: 0, width: 390, height: 844 },
  insets: { top: 0, left: 0, right: 0, bottom: 0 },
};

async function renderCalendar(overrides?: Partial<CalendarScreenProps>) {
  const storage = createMemoryThemeStorage();
  const result = await render(
    <SafeAreaProvider initialMetrics={SAFE_AREA_METRICS}>
      <ThemeProvider storage={storage}>
        <CalendarScreen {...makeProps(overrides)} />
      </ThemeProvider>
    </SafeAreaProvider>,
  );
  return {
    ...result,
    rerenderCalendar: (nextOverrides?: Partial<CalendarScreenProps>) =>
      result.rerender(
        <SafeAreaProvider initialMetrics={SAFE_AREA_METRICS}>
          <ThemeProvider storage={storage}>
            <CalendarScreen {...makeProps(nextOverrides)} />
          </ThemeProvider>
        </SafeAreaProvider>,
      ),
  };
}

describe("CalendarScreen", () => {
  afterEach(() => {
    jest.restoreAllMocks();
    jest.useRealTimers();
  });

  it("renders loading state with slow retry option when no events are loaded", async () => {
    const api = makeApi();
    const { getByLabelText, getByText } = await renderCalendar({
      events: [],
      loading: true,
      loadingSlow: true,
      api,
    });

    expect(getByLabelText("Loading calendar events")).toBeTruthy();
    await fireEvent.press(getByText("Try again"));
    expect(api.refresh).toHaveBeenCalledTimes(1);
  });

  it("renders empty state and triggers event creation", async () => {
    const onCreateEvent = jest.fn();
    const { getByText, getAllByText } = await renderCalendar({
      events: [],
      onCreateEvent,
    });

    expect(getByText("No events")).toBeTruthy();
    const buttons = getAllByText("New event");
    const lastButton = buttons[buttons.length - 1];
    expect(lastButton).toBeDefined();
    if (lastButton) await fireEvent.press(lastButton);
    expect(onCreateEvent).toHaveBeenCalledTimes(1);
  });

  it("renders error banner and retries refresh", async () => {
    const api = makeApi();
    const { getByTestId, getByText } = await renderCalendar({
      error: "Could not load events.",
      api,
    });

    expect(getByTestId("calendar-error-banner")).toBeTruthy();
    await fireEvent.press(getByText("Try again"));
    expect(api.refresh).toHaveBeenCalledTimes(1);
  });

  it("renders offline state and disables mutating actions", async () => {
    const onCreateEvent = jest.fn();
    const api = makeApi();
    const { getByTestId } = await renderCalendar({
      isOffline: true,
      onCreateEvent,
      api,
    });

    expect(getByTestId("calendar-offline-banner")).toBeTruthy();
    await fireEvent.press(getByTestId("calendar-create-button"));
    await fireEvent.press(getByTestId("calendar-refresh-button"));
    expect(onCreateEvent).not.toHaveBeenCalled();
    expect(api.refresh).not.toHaveBeenCalled();
  });

  it("shows reauthorization banner and only shows action button when onReauthorize is provided", async () => {
    const onReauthorize = jest.fn();
    const { rerenderCalendar, queryByText, getByText } = await renderCalendar({
      reauthRequired: true,
      onReauthorize: undefined,
    });
    expect(queryByText("Reauthorize")).toBeNull();

    await rerenderCalendar({ reauthRequired: true, onReauthorize });
    await fireEvent.press(getByText("Reauthorize"));
    expect(onReauthorize).toHaveBeenCalledTimes(1);
  });

  it("handles largest text scale without crashing and keeps accessible labels", async () => {
    jest.spyOn(ReactNative, "useWindowDimensions").mockReturnValue({
      width: 390,
      height: 844,
      scale: 3,
      fontScale: 2.0,
    });

    const { getByTestId, getByLabelText } = await renderCalendar();
    expect(getByTestId("calendar-screen")).toBeTruthy();
    expect(getByLabelText("Search calendar events")).toBeTruthy();
    expect(getByLabelText("Quick add event")).toBeTruthy();
  });

  it("steps by 1 day (not 1 month) on mobile Prev/Next navigation (Defect #1 fix)", async () => {
    const { getByTestId } = await renderCalendar({ paneWidth: 390 });

    expect(getByTestId("calendar-view-day")).toBeTruthy();
    expect(getByTestId("calendar-view-agenda")).toBeTruthy();
    expect(getByTestId("calendar-toolbar-label").props.children).toContain("15");

    await fireEvent.press(getByTestId("calendar-nav-next"));
    expect(getByTestId("calendar-toolbar-label").props.children).toContain("16");

    await fireEvent.press(getByTestId("calendar-nav-prev"));
    expect(getByTestId("calendar-toolbar-label").props.children).toContain("15");
  });

  it("shows 5 views and inline sidebar at >= 1024px", async () => {
    const { getByTestId } = await renderCalendar({ paneWidth: 1200 });
    expect(getByTestId("calendar-inline-sidebar")).toBeTruthy();
    expect(getByTestId("calendar-view-month")).toBeTruthy();
    expect(getByTestId("calendar-view-week")).toBeTruthy();
    expect(getByTestId("calendar-view-day")).toBeTruthy();
    expect(getByTestId("calendar-view-agenda")).toBeTruthy();
    expect(getByTestId("calendar-view-year")).toBeTruthy();
  });

  it("debounces search by 200ms and guards against stale search responses", async () => {
    jest.useFakeTimers();
    let resolveFirst: ((value: readonly CalendarEvent[]) => void) | undefined;
    const searchCalendarEvents = jest
      .fn<Promise<readonly CalendarEvent[]>, [string, string]>()
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveFirst = resolve;
          }),
      )
      .mockResolvedValueOnce([SAMPLE_EVENT]);

    const api = makeApi({ searchCalendarEvents });
    const onSelectEvent = jest.fn();
    const { getByTestId } = await renderCalendar({ api, onSelectEvent });

    const input = getByTestId("calendar-search-input");
    await fireEvent(input, "focus");
    await fireEvent.changeText(input, "Des");
    await act(async () => {
      jest.advanceTimersByTime(200);
    });

    await fireEvent.changeText(input, "Design");
    await act(async () => {
      jest.advanceTimersByTime(200);
    });

    await waitFor(() => {
      expect(getByTestId("calendar-search-result-ev-1")).toBeTruthy();
    });

    await act(async () => {
      resolveFirst?.([]);
    });
    expect(getByTestId("calendar-search-result-ev-1")).toBeTruthy();

    await fireEvent.press(getByTestId("calendar-search-result-ev-1"));
    expect(onSelectEvent).toHaveBeenCalledWith(SAMPLE_EVENT);
  });

  it("renders quick add preview and prevents duplicate submissions while in flight", async () => {
    let resolveSubmit: (() => void) | undefined;
    const submitQuickAdd = jest.fn(
      () =>
        new Promise<void>((resolve) => {
          resolveSubmit = resolve;
        }),
    );
    const api = makeApi({ submitQuickAdd });
    const { getByTestId } = await renderCalendar({
      quickAddText: "Lunch 12pm",
      quickAddPreview: {
        summary: "Lunch",
        start: "12:00",
        end: "13:00",
        location: "Cafe",
        isAssumed: true,
      },
      api,
    });

    expect(getByTestId("calendar-quick-add-preview")).toBeTruthy();
    const submitBtn = getByTestId("calendar-quick-add-submit");
    await fireEvent.press(submitBtn);
    await fireEvent.press(submitBtn);
    expect(submitQuickAdd).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveSubmit?.();
    });
  });

  it("renders orphan calendars when accounts list is empty (Defect #13 fix)", async () => {
    const { getByTestId } = await renderCalendar({
      paneWidth: 1200,
      accounts: [],
      calendars: SAMPLE_CALENDARS,
    });
    expect(getByTestId("calendar-orphan-group")).toBeTruthy();
    expect(getByTestId("calendar-filter-cal-1")).toBeTruthy();
  });

  it("renders focusTime and outOfOffice events using ThemeProvider palette without custom palette prop", async () => {
    const focusEvent: CalendarEvent = {
      ...SAMPLE_EVENT,
      id: "ev-focus",
      summary: "Deep Work",
      event_type: "focusTime",
    };
    const oooEvent: CalendarEvent = {
      ...SAMPLE_EVENT,
      id: "ev-ooo",
      summary: "Vacation",
      event_type: "outOfOffice",
    };
    const { getByTestId } = await renderCalendar({
      events: [focusEvent, oooEvent],
    });
    await layOut("calendar-event-list");
    expect(getByTestId("calendar-event-ev-focus")).toBeTruthy();
    expect(getByTestId("calendar-event-ev-ooo")).toBeTruthy();
  });

  it("filters read-only events on bulk delete (Defect #6 fix)", async () => {
    const api = makeApi();
    const { getByTestId, getByText } = await renderCalendar({
      events: [SAMPLE_EVENT, READONLY_EVENT],
      api,
    });
    await layOut("calendar-event-list");

    await fireEvent.press(getByTestId("calendar-event-menu-ev-1"));
    await fireEvent.press(getByText("Select"));
    await fireEvent.press(getByTestId("calendar-event-menu-ev-ro"));
    await fireEvent.press(getByText("Select"));

    await fireEvent.press(getByTestId("calendar-bulk-delete"));
    await waitFor(() => {
      expect(api.deleteSelectedEvents).toHaveBeenCalledWith([SAMPLE_EVENT]);
    });

    expect(filterWritableEvents([SAMPLE_EVENT, READONLY_EVENT], new Set(["cal-ro"]))).toEqual([
      SAMPLE_EVENT,
    ]);
    expect(buildMoveCalendarPayload(SAMPLE_EVENT, "cal-2", "UTC").description).toBe(
      SAMPLE_EVENT.description,
    );
    expect(buildMoveCalendarPayload(SAMPLE_EVENT, "cal-2", "UTC").dtend).toBe(SAMPLE_EVENT.dtend);
  });

  it("keeps search results mounted on input blur so tapping a result opens it", async () => {
    jest.useFakeTimers();
    const api = makeApi({
      searchCalendarEvents: jest.fn(async () => [SAMPLE_EVENT]),
    });
    const onSelectEvent = jest.fn();
    const { getByTestId } = await renderCalendar({ api, onSelectEvent });

    const input = getByTestId("calendar-search-input");
    await fireEvent(input, "focus");
    await fireEvent.changeText(input, "Design");
    await act(async () => {
      jest.advanceTimersByTime(200);
    });

    await waitFor(() => {
      expect(getByTestId("calendar-search-result-ev-1")).toBeTruthy();
    });

    await fireEvent(input, "blur");
    await fireEvent.press(getByTestId("calendar-search-result-ev-1"));
    expect(onSelectEvent).toHaveBeenCalledWith(SAMPLE_EVENT);
  });

  it("renders event MenuButton as a sibling of Touch for screen-reader reachability", async () => {
    const { getByTestId } = await renderCalendar({ events: [SAMPLE_EVENT] });
    await layOut("calendar-event-list");

    const eventTouch = getByTestId("calendar-event-ev-1");
    expect(getByTestId("calendar-event-menu-ev-1")).toBeTruthy();
    expect(within(eventTouch).queryByTestId("calendar-event-menu-ev-1")).toBeNull();
  });

  it("prompts recurring scope sequentially on move and skips success toast when cancelled", async () => {
    const recurringA: CalendarEvent = {
      ...SAMPLE_EVENT,
      id: "ev-rec-1",
      summary: "Standup A",
      recurrence_rule: "FREQ=DAILY",
    };
    const recurringB: CalendarEvent = {
      ...SAMPLE_EVENT,
      id: "ev-rec-2",
      summary: "Standup B",
      recurrence_rule: "FREQ=WEEKLY",
    };
    const api = makeApi();
    const platform = makePlatform();
    let resolveFirstScope: ((scope: "single" | null) => void) | undefined;
    const requestRecurringScope = jest
      .fn<Promise<"single" | null>, [CalendarEvent, "edit" | "delete"]>()
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveFirstScope = resolve;
          }),
      )
      .mockResolvedValueOnce(null);

    const { getByTestId, getByText } = await renderCalendar({
      events: [recurringA, recurringB],
      api,
      platform,
      requestRecurringScope,
    });
    await layOut("calendar-event-list");

    await fireEvent.press(getByTestId("calendar-event-menu-ev-rec-1"));
    await fireEvent.press(getByText("Select"));
    await fireEvent.press(getByTestId("calendar-event-menu-ev-rec-2"));
    await fireEvent.press(getByText("Select"));

    await fireEvent.press(getByTestId("calendar-bulk-move"));
    await fireEvent.press(getByTestId("calendar-move-target-cal-2"));

    expect(requestRecurringScope).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveFirstScope?.(null);
    });

    await waitFor(() => {
      expect(requestRecurringScope).toHaveBeenCalledTimes(2);
    });
    expect(api.updateCalendarEvent).not.toHaveBeenCalled();
    expect(api.reloadEvents).not.toHaveBeenCalled();
    expect(platform.showToast).not.toHaveBeenCalledWith("success", expect.any(String));
  });

  it("shows an error toast when single ICS export rejects", async () => {
    const api = makeApi({
      exportSingleIcs: jest.fn(async () => {
        throw new Error("export failed");
      }),
    });
    const platform = makePlatform();
    const { getByTestId, getByText } = await renderCalendar({
      events: [SAMPLE_EVENT],
      api,
      platform,
    });
    await layOut("calendar-event-list");

    await fireEvent.press(getByTestId("calendar-event-menu-ev-1"));
    await fireEvent.press(getByText("Export ICS"));

    await waitFor(() => {
      expect(platform.showToast).toHaveBeenCalledWith("error", "Couldn't export the event.");
    });
  });
});

describe("calendarUtils defect fixes", () => {
  it("deduplicates local timezone options (Defect #11)", () => {
    const opts = getTimezoneOptions("Asia/Seoul");
    expect(opts.filter((tz) => tz === "Asia/Seoul")).toHaveLength(1);
    expect(opts[0]).toBe("Asia/Seoul");
  });

  it("respects working-hours minutes (Defect #12)", () => {
    expect(isWithinWorkingHours(new Date(2027, 0, 15, 9, 15), "09:30", "17:30")).toBe(false);
    expect(isWithinWorkingHours(new Date(2027, 0, 15, 9, 30), "09:30", "17:30")).toBe(true);
    expect(isWithinWorkingHours(new Date(2027, 0, 15, 17, 30), "09:30", "17:30")).toBe(false);
  });

  it("encodes non-Latin1 UIDs safely for Google Calendar links (Defect #15)", () => {
    const prefix = "https://calendar.google.com/calendar/event?eid=";
    const url = buildGoogleCalendarUrl({ ...SAMPLE_EVENT, uid: "일정-123" });
    expect(url.startsWith(prefix)).toBe(true);
    const eid = url.slice(prefix.length);
    expect(eid.length).toBeGreaterThan(0);
    expect(eid).not.toContain("=");
  });

  it("preserves YYYY-MM-DD for all-day resizes and converts non-local timezones via TimezoneConverter (Defects #4 & #5)", () => {
    const payload = buildRescheduledEventPayload(
      READONLY_EVENT,
      new Date(2027, 0, 16),
      new Date(2027, 0, 18),
      true,
      "Asia/Seoul",
    );
    expect(payload.dtstart).toBe("2027-01-16");
    expect(payload.dtend).toBe("2027-01-18");
    expect(payload.time_zone).toBeUndefined();

    const tz: TimezoneConverter = {
      localTimezone: () => "Asia/Seoul",
      toZonedTime: (d) => new Date(d.getTime() + 3_600_000),
      fromZonedTime: (d) => new Date(d.getTime() - 3_600_000),
    };
    const timedPayload = buildRescheduledEventPayload(
      SAMPLE_EVENT,
      new Date("2027-01-15T11:00:00.000Z"),
      new Date("2027-01-15T12:00:00.000Z"),
      false,
      "UTC",
      "single",
      tz,
    );
    expect(timedPayload.dtstart).toBe("2027-01-15T10:00:00.000Z");
    expect(timedPayload.dtend).toBe("2027-01-15T11:00:00.000Z");
    expect(timedPayload.edit_scope).toBe("single");
  });

  it("does not leak an ended all-day event from the previous day into the next day", () => {
    const prevAllDay: CalendarEvent = {
      ...READONLY_EVENT,
      id: "ev-prev",
      dtstart: "2027-01-14",
      dtend: "2027-01-15",
      all_day: true,
    };
    const displayed = [
      toDisplayEvent(prevAllDay, "UTC", "Untitled"),
      toDisplayEvent(READONLY_EVENT, "UTC", "Untitled"),
    ];
    const visible = filterEventsForView(displayed, BASE_DATE, "day", 0, false);
    expect(visible.map((e) => e.id)).toEqual(["ev-ro"]);
  });

  it("extracts individual VEVENT blocks without greedy slicing (Defect #8)", () => {
    const raw = [
      "BEGIN:VCALENDAR",
      "BEGIN:VEVENT",
      "UID:uid-1",
      "SUMMARY:Target",
      "END:VEVENT",
      "BEGIN:VEVENT",
      "UID:uid-2",
      "SUMMARY:Other",
      "END:VEVENT",
      "END:VCALENDAR",
    ].join("\r\n");

    const extracted = extractVEvents(raw, "uid-1");
    expect(extracted).toHaveLength(1);
    expect(extracted[0]).toContain("SUMMARY:Target");
    expect(combineIcsEvents(extracted)).toContain("PRODID:-//Ferryx//Mail Calendar//EN");
  });
});
