import { NavigationContainer } from "@react-navigation/native";
import { createNativeStackNavigator } from "@react-navigation/native-stack";
import { act, fireEvent, render, screen } from "@testing-library/react-native";
import { Alert, type AlertButton, Linking, View } from "react-native";
import { initialWindowMetrics, SafeAreaProvider } from "react-native-safe-area-context";

import { fakeNetwork, manualClock, settle } from "../../../connection/testing/fakes";
import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import { MailError, MailStoreProvider, type Wire } from "../data";
import { createMailStore } from "../data/store";
import { fakeMailSource } from "../data/testing";
import { MailNoticeProvider } from "../reader/Notices";
import { allDayLastDay, EventScreen, isInternalGoogleOrganizer, parseAttendees } from "./EventScreen";
import { hasCalendarInvite, InviteCard } from "./InviteCard";

type TestStackParams = {
  InviteHost: undefined;
  MailEvent: { id: string };
  MailEventEdit: { id: string; scope?: "single" | "all" };
};

const Stack = createNativeStackNavigator<TestStackParams>();
type Answers = NonNullable<Parameters<typeof fakeMailSource>[0]>;

function makeEvent(more: Partial<Wire.CalendarEvent> = {}): Wire.CalendarEvent {
  return {
    id: "ev-1",
    account_id: "acc-1",
    email_id: "mail-1",
    uid: "uid-1",
    summary: "Design review",
    description: "Walk through screens",
    dtstart: "2027-01-10T10:00:00Z",
    dtend: "2027-01-10T11:00:00Z",
    location: "Room 4B",
    organizer: "ada@example.com",
    status: "confirmed",
    rsvp_status: null,
    recurrence_rule: null,
    all_day: false,
    created_at: "2027-01-01T00:00:00Z",
    updated_at: "2027-01-01T00:00:00Z",
    google_calendar_id: "cal-1",
    hangout_link: "https://meet.google.com/abc-defg-hij",
    attendees_json: JSON.stringify([
      { email: "ada@example.com", displayName: "Ada", responseStatus: "accepted", organizer: true },
      { email: "bob@example.com", responseStatus: "declined" },
    ]),
    ...more,
  };
}

function makeEmail(more: Partial<Wire.Email> = {}): Wire.Email {
  return {
    id: "mail-1",
    account_id: "acc-1",
    folder_id: "in",
    uid: 1,
    message_id: "<m1@example.com>",
    in_reply_to: null,
    subject: "Invite: Design review",
    from_address: "ada@example.com",
    from_name: "Ada",
    to_addresses: "me@example.com",
    cc_addresses: null,
    bcc_addresses: null,
    date: "2027-01-02T10:00:00Z",
    snippet: "",
    is_read: true,
    is_starred: false,
    is_draft: false,
    has_attachments: false,
    body_text: "BEGIN:VCALENDAR\nBEGIN:VEVENT\nEND:VEVENT\nEND:VCALENDAR",
    body_html: null,
    raw_size: 100,
    created_at: "2027-01-02T10:00:00Z",
    mdn_requested: null,
    ...more,
  };
}

async function openEvent(answers: Answers, id = "ev-1") {
  const fake = fakeMailSource(answers);
  const store = createMailStore(fake.source, { clock: manualClock(), network: fakeNetwork().port });
  await render(
    <SafeAreaProvider initialMetrics={initialWindowMetrics}>
      <ThemeProvider storage={createMemoryThemeStorage()}>
        <MailStoreProvider store={store}>
          <MailNoticeProvider>
            <NavigationContainer>
              <Stack.Navigator initialRouteName="MailEvent">
                <Stack.Screen name="MailEvent" component={EventScreen as never} initialParams={{ id }} />
                <Stack.Screen name="MailEventEdit" component={() => <View testID="event-edit-screen" />} />
              </Stack.Navigator>
            </NavigationContainer>
          </MailNoticeProvider>
        </MailStoreProvider>
      </ThemeProvider>
    </SafeAreaProvider>,
  );
  await act(settle);
  return fake;
}

async function openInvite(email: Wire.Email, attachments: readonly Wire.Attachment[], answers: Answers) {
  const fake = fakeMailSource(answers);
  const store = createMailStore(fake.source, { clock: manualClock(), network: fakeNetwork().port });
  const Host = () => <InviteCard email={email} attachments={attachments} />;
  await render(
    <SafeAreaProvider initialMetrics={initialWindowMetrics}>
      <ThemeProvider storage={createMemoryThemeStorage()}>
        <MailStoreProvider store={store}>
          <MailNoticeProvider>
            <NavigationContainer>
              <Stack.Navigator initialRouteName="InviteHost">
                <Stack.Screen name="InviteHost" component={Host} />
                <Stack.Screen name="MailEvent" component={EventScreen as never} />
                <Stack.Screen name="MailEventEdit" component={() => <View testID="event-edit-screen" />} />
              </Stack.Navigator>
            </NavigationContainer>
          </MailNoticeProvider>
        </MailStoreProvider>
      </ThemeProvider>
    </SafeAreaProvider>,
  );
  await act(settle);
  return fake;
}

test("EventScreen shows details, hides internal organizer, opens join link, and handles RSVP rollback", async () => {
  const openUrl = jest.spyOn(Linking, "openURL").mockResolvedValue(undefined);
  let failNext = false;
  const event = makeEvent({ organizer: "abc@group.calendar.google.com" });
  const fake = await openEvent({
    GetCalendarEvent: () => event,
    ListAccountCalendars: () => [],
    UpdateRsvp: (_id, answer) => {
      if (failNext) throw new MailError("NETWORK", "offline");
      return { ...event, rsvp_status: answer };
    },
  });

  expect(screen.getByText("Design review")).toBeTruthy();
  expect(screen.getByText("Room 4B")).toBeTruthy();
  expect(screen.getByText("Ada")).toBeTruthy();
  expect(screen.getByText("bob@example.com")).toBeTruthy();
  expect(screen.queryByText("abc@group.calendar.google.com")).toBeNull();

  await fireEvent.press(screen.getByTestId("event-join-link"));
  expect(openUrl).toHaveBeenCalledWith("https://meet.google.com/abc-defg-hij");

  await fireEvent.press(screen.getByTestId("event-rsvp-accepted"));
  await act(settle);
  expect(fake.called("UpdateRsvp")).toEqual([["ev-1", "accepted"]]);

  failNext = true;
  await fireEvent.press(screen.getByTestId("event-rsvp-declined"));
  await act(settle);
  expect(screen.getByTestId("mail-notice")).toBeTruthy();
  openUrl.mockRestore();
});

test("EventScreen hides edit, duplicate, and delete on read-only calendars", async () => {
  await openEvent({
    GetCalendarEvent: () => makeEvent({ google_calendar_id: "cal-ro" }),
    ListAccountCalendars: () => [
      {
        id: "row-1",
        account_id: "acc-1",
        calendar_id: "cal-ro",
        summary: "Holidays",
        background_color: null,
        foreground_color: null,
        is_primary: false,
        access_role: "reader",
        visible: true,
      },
    ],
  });

  expect(screen.queryByTestId("event-duplicate")).toBeNull();
  expect(screen.queryByTestId("event-delete")).toBeNull();
});

test("a reminder is put off", async () => {
  const fake = await openEvent({ GetCalendarEvent: () => makeEvent(), ListAccountCalendars: () => [] });
  await fireEvent.press(screen.getByTestId("event-snooze-5"));
  await act(settle);
  expect(fake.called("SnoozeCalendarEvent")).toEqual([[{ event_id: "ev-1", minutes: 5 }]]);
});

test("deleting a repeating event asks which ones are meant", async () => {
  const alert = jest.spyOn(Alert, "alert").mockImplementation(() => undefined);
  const fake = await openEvent({ GetCalendarEvent: () => makeEvent({ recurrence_rule: "FREQ=WEEKLY" }), ListAccountCalendars: () => [] });
  await fireEvent.press(screen.getByTestId("event-delete"));
  const buttons = alert.mock.calls[0]?.[2] as AlertButton[];
  await act(async () => {
    buttons[2]?.onPress?.();
    await settle();
  });
  expect(fake.called("DeleteCalendarEvent")).toEqual([["ev-1", "all"]]);
  alert.mockRestore();
});

test("EventScreen offers retry when loading fails", async () => {
  let attempt = 0;
  await openEvent({
    GetCalendarEvent: () => {
      attempt += 1;
      if (attempt === 1) throw new MailError("NETWORK", "down");
      return makeEvent();
    },
    ListAccountCalendars: () => [],
  });

  expect(screen.queryByText("Design review")).toBeNull();
  await fireEvent.press(screen.getByRole("button"));
  await act(settle);
  expect(screen.getByText("Design review")).toBeTruthy();
});

test("InviteCard imports invite, shows conflicts, sends RSVP, and opens EventScreen", async () => {
  const event = makeEvent();
  const conflict = makeEvent({ id: "ev-2", summary: "1:1 with Sam" });
  const fake = await openInvite(makeEmail(), [], {
    AutoImportCalendarEvents: () => [event],
    CheckEventConflict: () => [conflict],
    UpdateRsvp: () => {
      throw new MailError("MAIL_RSVP_REPLY_QUEUED", "queued");
    },
    GetCalendarEvent: () => event,
    ListAccountCalendars: () => [],
  });

  expect(screen.getByText("Design review")).toBeTruthy();
  expect(screen.getByTestId("invite-conflicts")).toBeTruthy();
  expect(screen.getByText("1:1 with Sam")).toBeTruthy();

  await fireEvent.press(screen.getByTestId("invite-rsvp-tentative"));
  await act(settle);
  expect(fake.called("UpdateRsvp")).toEqual([["ev-1", "tentative"]]);
  expect(screen.getByTestId("mail-notice")).toBeTruthy();

  await fireEvent.press(screen.getByTestId("invite-open"));
  await act(settle);
  expect(screen.getByTestId("mail-event-screen")).toBeTruthy();
});

test("InviteCard renders nothing for ordinary mail and retries after import failure", async () => {
  const plain = await openInvite(makeEmail({ body_text: "Hello", body_html: null }), [], {});
  expect(plain.called("AutoImportCalendarEvents")).toEqual([]);
  expect(screen.queryByTestId("invite-detected")).toBeNull();

  let attempt = 0;
  const attachment: Wire.Attachment = {
    id: "att-1",
    part_id: "2",
    email_id: "mail-1",
    filename: "invite.ics",
    mime_type: "text/calendar",
    size: 200,
    content_id: null,
  };
  await openInvite(makeEmail({ body_text: "See attached", body_html: null }), [attachment], {
    AutoImportCalendarEvents: () => {
      attempt += 1;
      if (attempt === 1) throw new MailError("NETWORK", "fail");
      return [makeEvent()];
    },
    CheckEventConflict: () => [],
  });

  await fireEvent.press(screen.getByRole("button"));
  await act(settle);
  expect(screen.getByText("Design review")).toBeTruthy();
});

describe("calendar event helpers", () => {
  it("computes the last day of an all-day event", () => {
    expect(allDayLastDay("2027-03-10", "2027-03-11")).toBeNull();
    expect(allDayLastDay("2027-03-10", "2027-03-13")?.getDate()).toBe(12);
  });

  it("identifies internal Google calendar organizer addresses and safely parses attendees", () => {
    expect(isInternalGoogleOrganizer("xyz@import.calendar.google.com")).toBe(true);
    expect(isInternalGoogleOrganizer("xyz@group.calendar.google.com")).toBe(true);
    expect(isInternalGoogleOrganizer("ada@example.com")).toBe(false);
    expect(parseAttendees("{bad")).toEqual([]);
    expect(parseAttendees(null)).toEqual([]);
  });

  it("detects calendar invites from body text, html, or .ics attachments", () => {
    expect(hasCalendarInvite({ body_text: "BEGIN:VEVENT", body_html: null }, [])).toBe(true);
    expect(hasCalendarInvite({ body_text: null, body_html: "BEGIN:VCALENDAR" }, [])).toBe(true);
    expect(
      hasCalendarInvite({ body_text: "hi", body_html: null }, [
        { id: "1", part_id: "1", email_id: "m", filename: "meeting.ics", mime_type: "application/octet-stream", size: 1, content_id: null },
      ]),
    ).toBe(true);
    expect(hasCalendarInvite({ body_text: "hi", body_html: "<p>hi</p>" }, [])).toBe(false);
  });
});
