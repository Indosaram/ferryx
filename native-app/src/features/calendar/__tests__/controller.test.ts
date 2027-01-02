import { type CalendarControllerPorts, createCalendarController } from "../controller";
import type { CalendarEvent, CalendarInfo, RecurringEditScope } from "../types";

const CALENDARS: readonly CalendarInfo[] = [
  { id: "cal-1", account_id: "acc-1", summary: "Primary", active: true },
  { id: "cal-2", account_id: "acc-1", summary: "Team", active: true },
];

const RECURRING_EVENT: CalendarEvent = {
  id: "ev-rec-1",
  account_id: "acc-1",
  google_calendar_id: "cal-1",
  summary: "Weekly Sync",
  dtstart: "2027-01-15T10:00:00.000Z",
  dtend: "2027-01-15T11:00:00.000Z",
  all_day: false,
  recurrence_rule: "FREQ=WEEKLY",
};

const SIMPLE_EVENT: CalendarEvent = {
  id: "ev-1",
  account_id: "acc-1",
  google_calendar_id: "cal-1",
  summary: "Lunch",
  dtstart: "2027-01-15T12:00:00.000Z",
  dtend: "2027-01-15T13:00:00.000Z",
  all_day: false,
};

function makePorts(overrides?: Partial<CalendarControllerPorts>) {
  let idSeq = 0;
  const timers: Array<() => void> = [];
  const ports: CalendarControllerPorts = {
    clock: {
      now: () => Date.parse("2027-01-15T09:00:00.000Z"),
      after: (_ms, fn) => {
        timers.push(fn);
        return () => undefined;
      },
    },
    transport: {
      fetchEvents: jest.fn(async () => []),
      loadPreferences: jest.fn(async () => ({})),
      refresh: jest.fn(async () => undefined),
      searchCalendarEvents: jest.fn(async () => []),
      createCalendarEvent: jest.fn(async () => undefined),
      updateCalendarEvent: jest.fn(async () => undefined),
      deleteCalendarEvent: jest.fn(async () => undefined),
      exportCalendarIcs: jest.fn(async () => ""),
      toggleCalendar: jest.fn(async () => undefined),
    },
    storage: {
      getItem: () => null,
      setItem: () => undefined,
    },
    storageKeys: {
      weekStart: "weekStart",
    },
    tz: {
      localTimezone: () => "UTC",
      toZonedTime: (d) => d,
      fromZonedTime: (d) => d,
    },
    effects: {
      toast: jest.fn(),
      exportIcsFile: jest.fn(async () => undefined),
      openExternal: jest.fn(async () => undefined),
    },
    ids: {
      nextId: () => `id-${++idSeq}`,
    },
    initialAccountId: "acc-1",
    initialOnline: true,
    ...overrides,
  };
  return { ports, timers };
}

describe("createCalendarController", () => {
  it("ignores stale reloadEvents responses and keeps loading true until latest finishes", async () => {
    let resolveFirst: ((value: unknown) => void) | undefined;
    let resolveSecond: ((value: unknown) => void) | undefined;
    const fetchEvents = jest
      .fn<Promise<unknown>, [string]>()
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveFirst = resolve;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveSecond = resolve;
          }),
      );

    const { ports } = makePorts({
      transport: {
        ...makePorts().ports.transport,
        fetchEvents,
      },
    });
    const controller = createCalendarController(ports);

    const first = controller.reloadEvents();
    const second = controller.reloadEvents();

    resolveSecond?.([SIMPLE_EVENT]);
    await second;
    expect(controller.getState().events).toEqual([SIMPLE_EVENT]);
    expect(controller.getState().loading).toBe(false);

    resolveFirst?.([RECURRING_EVENT]);
    await first;
    expect(controller.getState().events).toEqual([SIMPLE_EVENT]);
  });

  it("prompts for recurring scope in bulkChangeCalendar and bulkDeleteSelected", async () => {
    const requestScope = jest
      .fn<Promise<RecurringEditScope | null>, [CalendarEvent, "edit" | "delete"]>()
      .mockResolvedValueOnce("single")
      .mockResolvedValueOnce("all");
    const updateCalendarEvent = jest.fn(async () => undefined);
    const deleteCalendarEvent = jest.fn(async () => undefined);

    const base = makePorts().ports;
    const controller = createCalendarController({
      ...base,
      scopePrompter: { requestScope },
      transport: {
        ...base.transport,
        fetchEvents: jest.fn(async () => [RECURRING_EVENT]),
        updateCalendarEvent,
        deleteCalendarEvent,
      },
    });

    controller.dispatch({ type: "SET_CALENDARS", calendars: CALENDARS });
    controller.dispatch({ type: "SET_EVENTS", events: [RECURRING_EVENT] });
    (controller.getState().selectedEventIds as string[]).push(RECURRING_EVENT.id);

    await controller.bulkChangeCalendar("cal-2");
    expect(requestScope).toHaveBeenCalledWith(RECURRING_EVENT, "edit");
    expect(updateCalendarEvent).toHaveBeenCalledWith(
      expect.objectContaining({ event_id: RECURRING_EVENT.id, edit_scope: "single" }),
    );

    (controller.getState().selectedEventIds as string[]).push(RECURRING_EVENT.id);
    await controller.bulkDeleteSelected();
    expect(requestScope).toHaveBeenCalledWith(RECURRING_EVENT, "delete");
    expect(deleteCalendarEvent).toHaveBeenCalledWith(
      expect.objectContaining({ event_id: RECURRING_EVENT.id, edit_scope: "all" }),
    );
  });

  it("preserves FIFO order by queuing online mutations behind pending offlineQueue items", async () => {
    const callOrder: string[] = [];
    let failFirstUpdate = true;
    const base = makePorts({ initialOnline: false }).ports;
    const updateCalendarEvent = jest.fn(async () => {
      if (failFirstUpdate) {
        failFirstUpdate = false;
        throw new Error("temporary network failure");
      }
      callOrder.push("update");
    });
    const deleteCalendarEvent = jest.fn(async () => {
      callOrder.push("delete");
    });

    const controller = createCalendarController({
      ...base,
      transport: {
        ...base.transport,
        updateCalendarEvent,
        deleteCalendarEvent,
      },
    });

    controller.dispatch({ type: "SET_CALENDARS", calendars: CALENDARS });
    await controller.changeEventCalendar(SIMPLE_EVENT, "cal-2");
    expect(controller.getState().offlineQueue).toHaveLength(1);

    controller.setOnline(true);
    await Promise.resolve();
    await Promise.resolve();
    expect(controller.getState().offlineQueue).toHaveLength(1);

    await controller.deleteEvent(SIMPLE_EVENT);
    await controller.flushOfflineQueue();

    expect(callOrder).toEqual(["update", "delete"]);
  });
});
