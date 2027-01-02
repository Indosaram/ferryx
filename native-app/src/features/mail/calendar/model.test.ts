import type * as Wire from "../data/wire";
import {
  assignLanes,
  dayTimeline,
  eventDayKeys,
  eventsForDay,
  formatEventTime,
  monthGrid,
  parseWeekStart,
  timeZoneLabel,
  weekdayIndices,
} from "./model";

const ev = (id: string, more: Partial<Wire.CalendarEvent> = {}): Wire.CalendarEvent => ({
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
});

describe("calendar model", () => {
  it("builds full-week month grids for Sunday, Monday, and Saturday week starts", () => {
    const today = new Date(2027, 0, 15);
    const sun = monthGrid(2027, 0, 0, today);
    expect(sun[0]?.[0]?.date.getDay()).toBe(0);
    expect(sun.flat().filter((c) => c.inMonth)).toHaveLength(31);
    expect(sun.flat().find((c) => c.isToday)?.key).toBe("2027-01-15");

    const mon = monthGrid(2027, 0, 1, today);
    expect(mon[0]?.[0]?.date.getDay()).toBe(1);
    expect(mon[0]?.[0]?.key).toBe("2026-12-28");

    const sat = monthGrid(2027, 0, 6, today);
    expect(sat[0]?.[0]?.date.getDay()).toBe(6);

    expect(weekdayIndices(1, true)).toEqual([1, 2, 3, 4, 5]);
    expect([parseWeekStart("1"), parseWeekStart("6"), parseWeekStart(null)]).toEqual([1, 6, 0]);
  });

  it("places all-day, multi-day all-day, and cross-midnight timed events on every covered day", () => {
    const singleAllDay = ev("a1", { all_day: true, dtstart: "2027-03-10", dtend: "2027-03-11" });
    const multiAllDay = ev("a2", { all_day: true, dtstart: "2027-03-10", dtend: "2027-03-13" });
    const crossMidnight = ev("t1", { dtstart: "2027-03-10T22:30:00Z", dtend: "2027-03-11T02:00:00Z" });
    const broken = ev("bad", { dtstart: "not-a-date", dtend: null });
    const list = [singleAllDay, multiAllDay, crossMidnight, broken];

    const keys = eventDayKeys(list, "UTC");
    expect([...keys].sort()).toEqual(["2027-03-10", "2027-03-11", "2027-03-12"]);

    const day10 = eventsForDay(list, new Date(2027, 2, 10), "UTC");
    expect(day10.allDay.map((e) => e.id)).toEqual(["a1", "a2"]);
    expect(day10.timed).toHaveLength(1);
    expect(day10.timed[0]).toMatchObject({ startMinute: 22 * 60 + 30, endMinute: 24 * 60, continuesBefore: false, continuesAfter: true });

    const day11 = eventsForDay(list, new Date(2027, 2, 11), "UTC");
    expect(day11.allDay.map((e) => e.id)).toEqual(["a2"]);
    expect(day11.timed[0]).toMatchObject({ startMinute: 0, endMinute: 120, continuesBefore: true, continuesAfter: false });

    const day13 = eventsForDay(list, new Date(2027, 2, 13), "UTC");
    expect(day13.allDay).toHaveLength(0);
    expect(day13.timed).toHaveLength(0);
  });

  it("assigns side-by-side lanes to overlapping events and full width to disjoint ones", () => {
    const placed = assignLanes([
      { event: ev("1"), startMinute: 60, endMinute: 180, continuesBefore: false, continuesAfter: false },
      { event: ev("2"), startMinute: 90, endMinute: 150, continuesBefore: false, continuesAfter: false },
      { event: ev("3"), startMinute: 120, endMinute: 240, continuesBefore: false, continuesAfter: false },
      { event: ev("4"), startMinute: 300, endMinute: 360, continuesBefore: false, continuesAfter: false },
    ]);
    const byId = new Map(placed.map((p) => [p.event.id, p]));
    expect(byId.get("1")).toMatchObject({ lane: 0, lanes: 3 });
    expect(byId.get("2")).toMatchObject({ lane: 1, lanes: 3 });
    expect(byId.get("3")).toMatchObject({ lane: 2, lanes: 3 });
    expect(byId.get("4")).toMatchObject({ lane: 0, lanes: 1 });

    // A overlaps B, B overlaps C, A does not overlap C: A and C share lane 0.
    const chain = assignLanes([
      { event: ev("a"), startMinute: 0, endMinute: 60, continuesBefore: false, continuesAfter: false },
      { event: ev("b"), startMinute: 30, endMinute: 90, continuesBefore: false, continuesAfter: false },
      { event: ev("c"), startMinute: 60, endMinute: 120, continuesBefore: false, continuesAfter: false },
    ]);
    const chainMap = new Map(chain.map((p) => [p.event.id, p]));
    expect(chainMap.get("a")).toMatchObject({ lane: 0, lanes: 2 });
    expect(chainMap.get("b")).toMatchObject({ lane: 1, lanes: 2 });
    expect(chainMap.get("c")).toMatchObject({ lane: 0, lanes: 2 });
  });

  it("handles 23-hour spring-forward and 25-hour fall-back DST days", () => {
    const spring = dayTimeline(new Date(2027, 2, 14), "America/New_York");
    expect(spring.totalMinutes).toBe(23 * 60);
    expect(spring.hours).toHaveLength(23);
    expect(spring.hours.map((h) => h.hour)).not.toContain(2);

    const fall = dayTimeline(new Date(2027, 10, 7), "America/New_York");
    expect(fall.totalMinutes).toBe(25 * 60);
    expect(fall.hours).toHaveLength(25);
    expect(fall.hours.filter((h) => h.hour === 1)).toHaveLength(2);

    const normal = dayTimeline(new Date(2027, 0, 10), "America/New_York");
    expect(normal.totalMinutes).toBe(24 * 60);
    expect(normal.hours).toHaveLength(24);
  });

  it("formats time zone labels and event time ranges in the selected time zone", () => {
    expect(timeZoneLabel("UTC")).toBe("UTC");
    expect(timeZoneLabel("Asia/Seoul")).toContain("Seoul");
    const meeting = ev("m", { dtstart: "2027-01-10T01:00:00Z", dtend: "2027-01-10T02:30:00Z" });
    expect(formatEventTime(meeting, "Asia/Seoul", false)).toBe("10:00 - 11:30");
    expect(formatEventTime(meeting, "UTC", false)).toBe("01:00 - 02:30");
  });
});
