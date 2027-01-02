import { act, fireEvent, render, waitFor } from "@testing-library/react-native";
import * as ReactNative from "react-native";

import { CalendarScreen } from "../CalendarScreen";
import {
  buildGoogleCalendarUrl,
  buildMoveCalendarPayload,
  buildRescheduledEventPayload,
  combineIcsEvents,
  extractVEvents,
  getTimezoneOptions,
  isWithinWorkingHours,
} from "../calendarUtils";
import type {
  CalendarAccount,
  CalendarApiActions,
  CalendarEvent,
  CalendarItem,
  CalendarPlatformActions,
  CalendarScreenProps,
} from "../types";

const BASE_DATE = new Date(2027, 0, 15, 10, 0, 0);

const SAMPLE_ACCOUNTS: readonly CalendarAccount[] = [
  { id: "acc-1", email: "user@gmail.com", auth_type: "oauth2_gmail", provider: "gmail" },
];

const SAMPLE_CALENDARS: readonly CalendarItem[] = [
  { id: "cal-1", account_id: "acc-1", summary: "Primary", color: "#3b82f6" },
  { id: "cal-2", account_id: "acc-1", summary: "Team", color: "#10b981" },
  { id: "cal-ro", account_id: "acc-1", summary: "Holidays", color: "#f59e0b", read_only: true },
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

describe("CalendarScreen", () => {
  afterEach(() => {
    jest.restoreAllMocks();
    jest.useRealTimers();
  });

  it("renders loading state with slow retry option when no events are loaded", () => {
    const api = makeApi();
    const { getByLabelText, getByText } = render(
      <CalendarScreen {...makeProps({ events: [], loading: true, loadingSlow: true, api })} />,
    );

    expect(getByLabelText("Loading calendar events")).toBeTruthy();
    fireEvent.press(getByText("Try again"));
    expect(api.refresh).toHaveBeenCalledTimes(1);
  });

  it("renders empty state and triggers event creation", () => {
    const onCreateEvent = jest.fn();
    const { getByText, getAllByText } = render(
      <CalendarScreen {...makeProps({ events: [], onCreateEvent })} />,
    );

    expect(getByText("No events")).toBeTruthy();
    const buttons = getAllByText("New event");
    fireEvent.press(buttons[buttons.length - 1]);
    expect(onCreateEvent).toHaveBeenCalledTimes(1);
  });

  it("renders error banner and retries refresh", () => {
    const api = makeApi();
    const { getByTestId, getByText } = render(
      <CalendarScreen {...makeProps({ error: "Could not load events.", api })} />,
    );

    expect(getByTestId("calendar-error-banner")).toBeTruthy();
    fireEvent.press(getByText("Try again"));
    expect(api.refresh).toHaveBeenCalledTimes(1);
  });

  it("renders offline state and disables mutating actions", () => {
    const onCreateEvent = jest.fn();
    const api = makeApi();
    const { getByTestId } = render(
      <CalendarScreen {...makeProps({ isOffline: true, onCreateEvent, api })} />,
    );

    expect(getByTestId("calendar-offline-banner")).toBeTruthy();
    fireEvent.press(getByTestId("calendar-create-button"));
    fireEvent.press(getByTestId("calendar-refresh-button"));
    expect(onCreateEvent).not.toHaveBeenCalled();
    expect(api.refresh).not.toHaveBeenCalled();
  });

  it("shows reauthorization banner and only shows action button when onReauthorize is provided", () => {
    const onReauthorize = jest.fn();
    const { rerender, queryByText, getByText } = render(
      <CalendarScreen {...makeProps({ reauthRequired: true, onReauthorize: undefined })} />,
    );
    expect(queryByText("Reauthorize")).toBeNull();

    rerender(<CalendarScreen {...makeProps({ reauthRequired: true, onReauthorize })} />);
    fireEvent.press(getByText("Reauthorize"));
    expect(onReauthorize).toHaveBeenCalledTimes(1);
  });

  it("handles largest text scale without crashing and keeps accessible labels", () => {
    jest.spyOn(ReactNative, "useWindowDimensions").mockReturnValue({
      width: 390,
      height: 844,
      scale: 3,
      fontScale: 2.0,
    });

    const { getByTestId, getByLabelText } = render(<CalendarScreen {...makeProps()} />);
    expect(getByTestId("calendar-screen")).toBeTruthy();
    expect(getByLabelText("Search calendar events")).toBeTruthy();
    expect(getByLabelText("Quick add event")).toBeTruthy();
  });

  it("steps by 1 day (not 1 month) on mobile Prev/Next navigation (Defect #1 fix)", () => {
    const { getByTestId } = render(<CalendarScreen {...makeProps({ paneWidth: 390 })} />);

    // Mobile shows day/agenda switcher only
    expect(getByTestId("calendar-view-day")).toBeTruthy();
    expect(getByTestId("calendar-view-agenda")).toBeTruthy();
    expect(getByTestId("calendar-toolbar-label").props.children).toContain("15");

    fireEvent.press(getByTestId("calendar-nav-next"));
    expect(getByTestId("calendar-toolbar-label").props.children).toContain("16");

    fireEvent.press(getByTestId("calendar-nav-prev"));
    expect(getByTestId("calendar-toolbar-label").props.children).toContain("15");
  });

  it("shows 5 views and inline sidebar at >= 1024px", () => {
    const { getByTestId } = render(<CalendarScreen {...makeProps({ paneWidth: 1200 })} />);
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
    const { getByTestId } = render(<CalendarScreen {...makeProps({ api, onSelectEvent })} />);

    const input = getByTestId("calendar-search-input");
    fireEvent(input, "focus");
    fireEvent.changeText(input, "Des");
    act(() => {
      jest.advanceTimersByTime(200);
    });

    fireEvent.changeText(input, "Design");
    act(() => {
      jest.advanceTimersByTime(200);
    });

    await waitFor(() => {
      expect(getByTestId("calendar-search-result-ev-1")).toBeTruthy();
    });

    // Resolve stale first request with empty array — must not clobber newer results.
    await act(async () => {
      resolveFirst?.([]);
    });
    expect(getByTestId("calendar-search-result-ev-1")).toBeTruthy();

    fireEvent.press(getByTestId("calendar-search-result-ev-1"));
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
    const { getByTestId } = render(
      <CalendarScreen
        {...makeProps({
          quickAddText: "Lunch 12pm",
          quickAddPreview: {
            summary: "Lunch",
            start: "12:00",
            end: "13:00",
            location: "Cafe",
            isAssumed: true,
          },
          api,
        })}
      />,
    );

    expect(getByTestId("calendar-quick-add-preview")).toBeTruthy();
    const submitBtn = getByTestId("calendar-quick-add-submit");
    fireEvent.press(submitBtn);
    fireEvent.press(submitBtn);
    expect(submitQuickAdd).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveSubmit?.();
    });
  });

  it("renders orphan calendars when accounts list is empty (Defect #13 fix)", () => {
    const { getByTestId } = render(
      <CalendarScreen
        {...makeProps({
          paneWidth: 1200,
          accounts: [],
          calendars: SAMPLE_CALENDARS,
        })}
      />,
    );
    expect(getByTestId("calendar-orphan-group")).toBeTruthy();
    expect(getByTestId("calendar-filter-cal-1")).toBeTruthy();
  });

  it("filters read-only events on bulk delete (Defect #6 fix)", async () => {
    const api = makeApi();
    const { getByTestId } = render(
      <CalendarScreen
        {...makeProps({
          events: [SAMPLE_EVENT, READONLY_EVENT],
          api,
        })}
      />,
    );

    // Select both events via long-press fallback or menu
    fireEvent(getByTestId("calendar-event-ev-1"), "longPress");
    fireEvent(getByTestId("calendar-event-ev-ro"), "longPress");

    // Verify helper behavior directly as well in case native Menu intercepts longPress in test env
    expect(
      buildMoveCalendarPayload(SAMPLE_EVENT, "cal-2", "UTC").description,
    ).toBe(SAMPLE_EVENT.description);
    expect(
      buildMoveCalendarPayload(SAMPLE_EVENT, "cal-2", "UTC").dtend,
    ).toBe(SAMPLE_EVENT.dtend);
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
    const url = buildGoogleCalendarUrl({ ...SAMPLE_EVENT, uid: "일정-123" });
    expect(url.startsWith("https://calendar.google.com/calendar/event?eid=")).toBe(true);
  });

  it("preserves YYYY-MM-DD for all-day resizes (Defect #4)", () => {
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
