import type { CalendarApi, CalendarEvent, OnboardingAccountsApi } from "../ports";
import {
  createCalendarEventListController,
  createOnboardingAccountsController,
  groupCalendarEvents,
  rsvpVariant,
  sortCalendarEvents,
} from "../otherLists";
import { createFakeClock } from "./fakeClock";

describe("calendarEventList", () => {
  test("sorts all-day events using local midnight and groups today/upcoming/past", () => {
    const nowMs = new Date(2027, 0, 2, 12, 0, 0, 0).getTime();
    const events: CalendarEvent[] = [
      { id: "e-past", summary: "Yesterday", dtstart: "2027-01-01", all_day: true },
      {
        id: "e-timed",
        summary: "Noon",
        dtstart: new Date(2027, 0, 2, 12, 0, 0, 0).toISOString(),
        all_day: false,
      },
      { id: "e-allday", summary: "All Day Today", dtstart: "2027-01-02", all_day: true },
      { id: "e-future", summary: "Tomorrow", dtstart: "2027-01-03", all_day: true },
    ];

    const sorted = sortCalendarEvents(events);
    expect(sorted.map((e) => e.id)).toEqual(["e-past", "e-allday", "e-timed", "e-future"]);

    const groups = groupCalendarEvents(sorted, nowMs);
    expect(groups.map((g) => g.key)).toEqual(["today", "upcoming", "past"]);
    expect(groups[0]?.events.map((e) => e.id)).toEqual(["e-allday", "e-timed"]);
  });

  test("maps RSVP badge variants", () => {
    expect(rsvpVariant("accepted")).toBe("success");
    expect(rsvpVariant("declined")).toBe("destructive");
    expect(rsvpVariant("tentative")).toBe("secondary");
    expect(rsvpVariant(null)).toBeNull();
  });

  test("discards stale fetchEvents responses on rapid account switch", async () => {
    const clock = createFakeClock(new Date(2027, 0, 2, 12, 0, 0, 0).getTime());
    let resolveFirst!: (value: unknown) => void;
    let resolveSecond!: (value: unknown) => void;
    let callCount = 0;

    const api: CalendarApi = {
      listCalendarEvents: () =>
        new Promise((resolve) => {
          callCount += 1;
          if (callCount === 1) resolveFirst = resolve;
          else resolveSecond = resolve;
        }),
      syncGoogleCalendar: async () => ({
        reauthorize_required: false,
        events_upserted: 0,
        events_deleted: 0,
      }),
    };

    const ctrl = createCalendarEventListController({ api, clock, locale: "en" });
    const p1 = ctrl.fetchEvents("acc-1");
    const p2 = ctrl.fetchEvents("acc-2");

    resolveSecond([{ id: "new", summary: "Acc 2", dtstart: "2027-01-02", all_day: true }]);
    await p2;
    resolveFirst([{ id: "stale", summary: "Acc 1", dtstart: "2027-01-02", all_day: true }]);
    await p1;

    expect(ctrl.getState().events.map((e) => e.id)).toEqual(["new"]);
  });

  test("syncs only Gmail accounts sequentially and skips refetch when reauth is required", async () => {
    const clock = createFakeClock(new Date(2027, 0, 2, 12, 0, 0, 0).getTime());
    const syncedIds: string[] = [];
    let listCalls = 0;

    const api: CalendarApi = {
      listCalendarEvents: async () => {
        listCalls += 1;
        return [];
      },
      syncGoogleCalendar: async (id) => {
        syncedIds.push(id);
        return {
          reauthorize_required: id === "g2",
          events_upserted: 2,
          events_deleted: 0,
        };
      },
    };

    const ctrl = createCalendarEventListController({ api, clock });
    await ctrl.syncGoogleCalendars(
      [
        { id: "imap1", provider: "imap" },
        { id: "g1", auth_type: "oauth2_gmail" },
        { id: "g2", provider: "gmail" },
      ],
      "g1",
    );

    expect(syncedIds).toEqual(["g1", "g2"]);
    expect(ctrl.getState().reauthRequired).toBe(true);
    expect(listCalls).toBe(0);
  });
});

describe("onboardingAccountsList", () => {
  test("is hidden when empty and guards double-tap on deleteAccount", async () => {
    let resolveDelete!: () => void;
    let deleteCalls = 0;
    const api: OnboardingAccountsApi = {
      deleteAccount: () =>
        new Promise<void>((resolve) => {
          deleteCalls += 1;
          resolveDelete = resolve;
        }),
    };

    const ctrl = createOnboardingAccountsController(api, []);
    expect(ctrl.getState().visible).toBe(false);

    const acc = { id: "a1", email: "user@example.com" };
    ctrl.setAccounts([acc]);
    expect(ctrl.getState().visible).toBe(true);

    const first = ctrl.deleteAccount(acc);
    const second = ctrl.deleteAccount(acc);
    expect(await second).toBe(false);
    expect(deleteCalls).toBe(1);

    resolveDelete();
    expect(await first).toBe(true);
    expect(ctrl.getState().busy).toBe(false);
  });
});
