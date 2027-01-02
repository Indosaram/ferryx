import { NavigationContainer } from "@react-navigation/native";
import { createNativeStackNavigator } from "@react-navigation/native-stack";
import { act, fireEvent, render, screen } from "@testing-library/react-native";
import { Text as RNText } from "react-native";
import { initialWindowMetrics, SafeAreaProvider } from "react-native-safe-area-context";

import { settle } from "../../../connection/testing/fakes";
import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import { layOut, openRow } from "../../testing/phone";
import { MailError } from "../data/errors";
import { MailStoreProvider } from "../data/MailProvider";
import type { MailStore } from "../data/store";
import { account, fakePhoneMail } from "../data/testing";
import type * as Wire from "../data/wire";
import { MailNoticeProvider } from "../reader/Notices";
import { CalendarScreen } from "./CalendarScreen";
import { CalendarsSheet } from "./CalendarsSheet";

beforeEach(() => void jest.useFakeTimers({ doNotFake: ["nextTick", "setImmediate", "queueMicrotask"] }));
afterEach(() => void jest.useRealTimers());

type Answers = NonNullable<Parameters<typeof fakePhoneMail>[0]>;

const Stack = createNativeStackNavigator();

function eventFixture(id: string, more: Partial<Wire.CalendarEvent> = {}): Wire.CalendarEvent {
  return {
    id,
    account_id: "a",
    email_id: null,
    uid: `uid-${id}`,
    summary: `Event ${id}`,
    description: null,
    dtstart: "2027-01-10T09:00:00Z",
    dtend: "2027-01-10T10:00:00Z",
    location: null,
    organizer: null,
    status: "confirmed",
    rsvp_status: null,
    recurrence_rule: null,
    all_day: false,
    created_at: "",
    updated_at: "",
    ...more,
  };
}

function calendarFixture(id: string, more: Partial<Wire.GoogleCalendarEntry> = {}): Wire.GoogleCalendarEntry {
  return {
    id,
    account_id: "a",
    calendar_id: `cal-${id}`,
    summary: `Cal ${id}`,
    background_color: "#3b82f6",
    foreground_color: "#ffffff",
    is_primary: true,
    access_role: "owner",
    visible: true,
    ...more,
  };
}

async function openCalendar(answers: Answers = {}) {
  const accounts = [account("a")];
  const mail = fakePhoneMail({
    ListAccounts: () => accounts,
    ListAccountCalendars: () => [calendarFixture("c1", { summary: "Work" })],
    ListCalendarCategories: () => [],
    ListCalendarEvents: () => [],
    ...answers,
  });

  const store = {
    source: mail.phone,
    accounts: {
      get: () => ({ value: accounts, error: null, reading: false }),
      subscribe: () => () => {},
      refresh: async () => undefined,
    },
  } as unknown as MailStore;

  const openedEvents: string[] = [];
  const createdDrafts: { start: string; allDay: boolean }[] = [];

  await render(
    <SafeAreaProvider initialMetrics={initialWindowMetrics}>
      <ThemeProvider storage={createMemoryThemeStorage()}>
        <MailStoreProvider store={store}>
          <MailNoticeProvider>
            <NavigationContainer>
              <Stack.Navigator>
                <Stack.Screen name="MailCalendar" component={CalendarScreen as never} />
                <Stack.Screen name="MailCalendars" component={CalendarsSheet as never} />
                <Stack.Screen name="MailEvent">
                  {({ route }: { route: { params?: { id: string } } }) => {
                    if (route.params?.id) openedEvents.push(route.params.id);
                    return <RNText testID="opened-event">{route.params?.id}</RNText>;
                  }}
                </Stack.Screen>
                <Stack.Screen name="MailEventEdit">
                  {({ route }: { route: { params?: { start: string; allDay: boolean } } }) => {
                    if (route.params) createdDrafts.push(route.params);
                    return <RNText testID="opened-edit">{route.params?.start}</RNText>;
                  }}
                </Stack.Screen>
              </Stack.Navigator>
            </NavigationContainer>
          </MailNoticeProvider>
        </MailStoreProvider>
      </ThemeProvider>
    </SafeAreaProvider>,
  );
  await act(settle);
  return { mail, openedEvents, createdDrafts };
}

test("selecting a day shows its events and tapping one navigates to MailEvent", async () => {
  const today = new Date();
  const y = today.getFullYear();
  const m = String(today.getMonth() + 1).padStart(2, "0");
  const targetKey = `${y}-${m}-15`;
  const { openedEvents } = await openCalendar({
    ListCalendarEvents: () => [eventFixture("e1", { summary: "Design review", all_day: true, dtstart: targetKey, dtend: `${y}-${m}-16` })],
  });

  await fireEvent.press(screen.getByTestId(`cal-day-${targetKey}`));
  await act(settle);
  await layOut("cal-day-agenda");
  expect(screen.getByText("Design review")).toBeTruthy();

  await openRow("cal-event-e1");
  await act(settle);
  expect(openedEvents).toEqual(["e1"]);
});

test("switching between day, agenda, and year views renders each view and tapping a year day returns to month", async () => {
  const today = new Date();
  const y = today.getFullYear();
  await openCalendar({
    ListCalendarEvents: () => [eventFixture("e1", { summary: "Standup", all_day: true, dtstart: `${y}-05-03`, dtend: `${y}-05-04` })],
  });

  await fireEvent.press(screen.getByTestId("cal-view-day"));
  await act(settle);
  expect(screen.getByTestId("cal-day-scroll")).toBeTruthy();
  expect(screen.getByTestId("cal-now-line")).toBeTruthy();

  await fireEvent.press(screen.getByTestId("cal-view-agenda"));
  await act(settle);
  await layOut("cal-agenda-list");
  expect(screen.getByText("Standup")).toBeTruthy();

  await fireEvent.press(screen.getByTestId("cal-view-year"));
  await act(settle);
  await layOut("cal-year-list");
  await fireEvent.press(screen.getByTestId(`cal-year-day-${y}-05-03`));
  await act(settle);
  expect(screen.getByTestId("cal-month-grid")).toBeTruthy();
});

test("toggling calendar visibility in CalendarsSheet reverts when saving fails", async () => {
  const { mail } = await openCalendar({
    ListAccountCalendars: () => [calendarFixture("c1", { summary: "Work", visible: true })],
    SetCalendarVisibility: () => {
      throw new MailError("NETWORK", "offline");
    },
  });

  await fireEvent.press(screen.getByTestId("cal-calendars"));
  await act(settle);
  const row = screen.getByTestId("cal-toggle-c1");
  expect(row.props.accessibilityState.checked).toBe(true);

  await fireEvent.press(row);
  await act(settle);

  expect(mail.called("SetCalendarVisibility")).toEqual([["c1", false]]);
  expect(screen.getByTestId("cal-toggle-c1").props.accessibilityState.checked).toBe(true);
});

test("failed initial load offers a retry that reloads events", async () => {
  let fail = true;
  const today = new Date();
  const key = `${today.getFullYear()}-${String(today.getMonth() + 1).padStart(2, "0")}-${String(today.getDate()).padStart(2, "0")}`;
  await openCalendar({
    ListCalendarEvents: () => {
      if (fail) throw new MailError("NETWORK", "offline");
      return [eventFixture("e2", { summary: "Recovered", all_day: true, dtstart: key })];
    },
  });

  await layOut("cal-day-agenda");
  fail = false;
  await fireEvent.press(screen.getByText("Try again"));
  await act(settle);
  await layOut("cal-day-agenda");
  expect(screen.getByText("Recovered")).toBeTruthy();
});
