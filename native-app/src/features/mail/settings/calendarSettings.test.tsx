import { act, fireEvent, screen } from "@testing-library/react-native";
import { Alert, type AlertButton, Share } from "react-native";

import { settle } from "../../../connection/testing/fakes";
import { MailError } from "../data";
import { account } from "../data/testing";
import { DEFAULT_CALENDAR_PREFS, parseCalendarPrefs, validateWorkingHours } from "./calendarPrefs";
import { openSettings } from "./testing";
import { calendarSettingsWords as say } from "./words/calendar";

type Answers = Parameters<typeof openSettings>[1];

const openCalendarSettings = (answers: Answers = {}) =>
  openSettings("MailCalendarSettings", { ListCalendarCategories: () => [{ id: "cat-1", account_id: "a", name: "Focus", color: "#2563EB" }], ...answers });

test("rolls back a failed preference write and retries a failed load", async () => {
  let failRead = true;
  const app = await openCalendarSettings({
    GetAppSetting: (key) => {
      if (failRead && key.startsWith("calendar.")) throw new MailError("MAIL_UNAVAILABLE", "down");
      return null;
    },
    SetAppSetting: () => {
      throw new MailError("MAIL_WRITE_FAILED", "nope");
    },
  });
  expect(screen.queryByTestId("calendar-hide-weekends")).toBeNull();
  failRead = false;
  await fireEvent.press(screen.getByText(say.retry));
  await act(settle);

  const toggle = screen.getByTestId("calendar-hide-weekends");
  expect(toggle.props.accessibilityState.checked).toBe(false);
  await fireEvent.press(toggle);
  await act(settle);
  expect(app.fake.called("SetAppSetting")).toEqual([["calendar.hide_weekends", "true"]]);
  expect(screen.getByTestId("calendar-hide-weekends").props.accessibilityState.checked).toBe(false);
});

test("syncs the calendars of every account", async () => {
  const app = await openCalendarSettings({
    ListAccounts: () => [account("a"), account("b")],
    SyncAccountCalendar: () => ({ calendars_synced: 1, events_upserted: 2, events_deleted: 0, reauthorize_required: false }),
  });

  await fireEvent.press(screen.getByTestId("calendar-sync-now"));
  await act(settle);
  expect(app.fake.called("SyncAccountCalendar")).toEqual([["a"], ["b"]]);
});

test("rejects inverted working hours and saves valid hours", async () => {
  const app = await openCalendarSettings();
  await fireEvent.press(screen.getByTestId("calendar-working-hours"));
  await act(settle);

  await fireEvent.changeText(screen.getByTestId("working-hours-start"), "18:00");
  await fireEvent.changeText(screen.getByTestId("working-hours-end"), "09:00");
  await fireEvent.press(screen.getByTestId("working-hours-save"));
  await act(settle);
  expect(app.fake.called("SetAppSetting")).toEqual([]);

  await fireEvent.changeText(screen.getByTestId("working-hours-start"), "08:30");
  await fireEvent.changeText(screen.getByTestId("working-hours-end"), "17:30");
  await fireEvent.press(screen.getByTestId("working-hours-save"));
  await act(settle);
  expect(app.fake.called("SetAppSetting")).toEqual([
    ["calendar.working_hours_start", "08:30"],
    ["calendar.working_hours_end", "17:30"],
  ]);
});

test("configures CalDAV with a preset and syncs the account", async () => {
  const app = await openCalendarSettings({
    ConfigureCaldav: (accountId, url, username) => ({ account_id: accountId, url, username, has_password: true }),
    SyncAccountCalendar: () => ({ calendars_synced: 1, events_upserted: 0, events_deleted: 0, reauthorize_required: false }),
  });

  await fireEvent.press(screen.getByTestId("calendar-open-caldav"));
  await act(settle);
  await app.choose("caldav-preset", say.caldav.presets.fastmail);
  await fireEvent.changeText(screen.getByTestId("caldav-password"), "secret-pw");
  await fireEvent.press(screen.getByTestId("caldav-save"));
  await act(settle);

  expect(app.fake.called("ConfigureCaldav")).toEqual([["a", "https://caldav.fastmail.com/dav/", "a@example.com", "secret-pw"]]);
  expect(app.fake.called("SyncAccountCalendar")).toEqual([["a"]]);
});

test("deletes a category only after confirmation", async () => {
  const ask = jest.spyOn(Alert, "alert").mockImplementation(() => undefined);
  const app = await openCalendarSettings();

  await fireEvent.press(screen.getByTestId("calendar-open-categories"));
  await act(settle);
  await app.choose("category-cat-1", say.delete);
  expect(app.fake.called("DeleteCalendarCategory")).toEqual([]);

  const buttons = ask.mock.calls[0]?.[2] as AlertButton[];
  await act(async () => buttons[1]?.onPress?.());
  await act(settle);
  expect(app.fake.called("DeleteCalendarCategory")).toEqual([["cat-1"]]);
  ask.mockRestore();
});

test("subscribes to a holiday calendar and exports ICS", async () => {
  const share = jest.spyOn(Share, "share").mockResolvedValue({ action: Share.sharedAction, activityType: undefined });
  const app = await openCalendarSettings({
    SubscribeHolidayCalendar: () => ({ calendars_synced: 1, events_upserted: 12, events_deleted: 0, reauthorize_required: false }),
    ExportCalendarIcs: () => "BEGIN:VCALENDAR\nEND:VCALENDAR",
  });

  await fireEvent.press(screen.getByTestId("calendar-open-holidays"));
  await act(settle);
  await app.choose("holiday-locale", say.holidays.locales.ko_KR);
  await fireEvent.press(screen.getByTestId("holiday-subscribe"));
  await act(settle);
  expect(app.fake.called("SubscribeHolidayCalendar")).toEqual([["a", "ko_KR"]]);

  await fireEvent.press(screen.getByTestId("calendar-open-export"));
  await act(settle);
  await fireEvent.changeText(screen.getByTestId("export-from"), "2027-01-01");
  await fireEvent.changeText(screen.getByTestId("export-to"), "2027-01-31");
  await fireEvent.press(screen.getByTestId("export-run"));
  await act(settle);
  expect(app.fake.called("ExportCalendarIcs")).toEqual([[{ account_id: "a", from_date: "2027-01-01", to_date: "2027-01-31" }]]);
  expect(share).toHaveBeenCalledWith({ message: "BEGIN:VCALENDAR\nEND:VCALENDAR", title: say.export.shareTitle });
  share.mockRestore();
});

describe("calendarPrefs", () => {
  it("falls back to defaults for missing or invalid stored values", () => {
    expect(parseCalendarPrefs({})).toEqual(DEFAULT_CALENDAR_PREFS);
    expect(
      parseCalendarPrefs({
        hide_weekends: "yes",
        week_start: "nope",
        working_hours_start: "99:99",
        working_hours_end: "",
        default_reminder_minutes: "-5",
      }),
    ).toEqual(DEFAULT_CALENDAR_PREFS);
    expect(
      parseCalendarPrefs({
        hide_weekends: "true",
        week_start: "1",
        working_hours_start: "08:00",
        working_hours_end: "17:00",
        default_reminder_minutes: "30",
      }),
    ).toEqual({
      hide_weekends: true,
      week_start: 1,
      working_hours_start: "08:00",
      working_hours_end: "17:00",
      default_reminder_minutes: 30,
    });
  });

  it("validates working hours format and order", () => {
    expect(validateWorkingHours("", "18:00")).toBe("empty");
    expect(validateWorkingHours("9:00", "18:00")).toBe("format");
    expect(validateWorkingHours("18:00", "18:00")).toBe("order");
    expect(validateWorkingHours("09:00", "18:00")).toBe("ok");
  });
});
