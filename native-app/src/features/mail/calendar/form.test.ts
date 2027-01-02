import type { Wire } from "../data";
import {
  diffEvents,
  eventToForm,
  findAvailableSlots,
  formToUpdateRequest,
  isDstGap,
  isoToZonedDateTime,
  rebaseForm,
  validateEventForm,
  zonedToIso,
} from "./form";

const NY = "America/New_York";

function event(more: Partial<Wire.CalendarEvent> = {}): Wire.CalendarEvent {
  return {
    id: "e1",
    account_id: "acc1",
    email_id: null,
    uid: "uid-1",
    summary: "Sync",
    description: null,
    dtstart: "2027-05-10T14:00:00.000Z",
    dtend: "2027-05-10T15:00:00.000Z",
    location: null,
    organizer: null,
    status: "confirmed",
    rsvp_status: null,
    recurrence_rule: null,
    all_day: false,
    created_at: "2027-05-01T00:00:00.000Z",
    updated_at: "2027-05-01T00:00:00.000Z",
    start_tz: "UTC",
    ...more,
  };
}

describe("calendar form", () => {
  it("keeps the exclusive end of a three-day all-day event when saved unchanged", () => {
    const opened = event({ all_day: true, dtstart: "2027-06-10", dtend: "2027-06-13", start_tz: null });
    const form = eventToForm(opened, NY);
    expect(form.start).toBe("2027-06-10");
    expect(form.end).toBe("2027-06-12");
    expect(validateEventForm(form)).toEqual({ ok: true });

    const req = formToUpdateRequest(form, opened);
    expect(req.dtstart).toBe("2027-06-10");
    expect(req.dtend).toBe("2027-06-13");
    expect(req.time_zone).toBeUndefined();
  });

  it("rejects the America/New_York spring DST gap and accepts the autumn doubled hour", () => {
    expect(isDstGap("2027-03-14T02:30", NY)).toBe(true);
    expect(zonedToIso("2027-03-14T02:30", NY)).toBe("2027-03-14T07:30:00.000Z");

    const base = eventToForm(event({ start_tz: NY }), NY);
    expect(validateEventForm({ ...base, start: "2027-03-14T02:30", end: "2027-03-14T03:30" })).toEqual({
      ok: false,
      start: "dstGap",
    });

    expect(isDstGap("2027-11-07T01:30", NY)).toBe(false);
    expect(zonedToIso("2027-11-07T01:30", NY)).toBe("2027-11-07T05:30:00.000Z");
    expect(isoToZonedDateTime("2027-11-07T05:30:00.000Z", NY)).toBe("2027-11-07T01:30");
    expect(isoToZonedDateTime("2027-11-07T06:30:00.000Z", NY)).toBe("2027-11-07T01:30");
    expect(validateEventForm({ ...base, start: "2027-11-07T01:30", end: "2027-11-07T02:30" })).toEqual({ ok: true });
  });

  it("keeps wall-clock start and end across spring and autumn DST changes", () => {
    const spring = event({ dtstart: "2027-03-14T06:30:00.000Z", dtend: "2027-03-14T07:30:00.000Z", start_tz: NY });
    const springForm = eventToForm(spring, "UTC");
    expect([springForm.start, springForm.end]).toEqual(["2027-03-14T01:30", "2027-03-14T03:30"]);
    expect(validateEventForm(springForm)).toEqual({ ok: true });
    const springReq = formToUpdateRequest(springForm, spring);
    expect([springReq.dtstart, springReq.dtend]).toEqual(["2027-03-14T06:30:00.000Z", "2027-03-14T07:30:00.000Z"]);

    const autumn = event({ dtstart: "2027-11-07T04:30:00.000Z", dtend: "2027-11-07T07:30:00.000Z", start_tz: NY });
    const autumnForm = eventToForm(autumn, "UTC");
    expect([autumnForm.start, autumnForm.end]).toEqual(["2027-11-07T00:30", "2027-11-07T02:30"]);
    expect(validateEventForm(autumnForm)).toEqual({ ok: true });
    const autumnReq = formToUpdateRequest(autumnForm, autumn);
    expect([autumnReq.dtstart, autumnReq.dtend]).toEqual(["2027-11-07T04:30:00.000Z", "2027-11-07T07:30:00.000Z"]);
  });

  it("omits guests on update when unchanged and sends bare emails when one is added", () => {
    const opened = event({
      attendees_json: JSON.stringify([{ email: "a@example.com" }, { email: "b@example.com" }]),
    });
    const form = eventToForm(opened, "UTC");
    expect(formToUpdateRequest(form, opened).attendees).toBeUndefined();

    const added = { ...form, guests: [...form.guests, "Carol <c@example.com>"] };
    expect(formToUpdateRequest(added, opened).attendees).toEqual([
      "a@example.com",
      "b@example.com",
      "c@example.com",
    ]);
  });

  it("preserves default reminders on an unchanged save and replaces them when edited", () => {
    const opened = event({ reminders_json: '{"useDefault":true}' });
    const form = eventToForm(opened, "UTC");
    expect(formToUpdateRequest(form, opened).reminders).toEqual({ useDefault: true });

    const edited = { ...form, reminders: [{ method: "popup" as const, minutes: 15 }] };
    expect(formToUpdateRequest(edited, opened).reminders).toEqual({
      useDefault: false,
      overrides: [{ method: "popup", minutes: 15 }],
    });
  });

  it("sends an emptied location as an empty string", () => {
    const opened = event({ location: "Room 4B" });
    const form = { ...eventToForm(opened, "UTC"), location: "   " };
    expect(formToUpdateRequest(form, opened).location).toBe("");
  });

  it("diffEvents names only the fields that changed", () => {
    const opened = event({
      summary: "Sync",
      location: "Room A",
      attendees_json: JSON.stringify([{ email: "a@example.com" }]),
    });
    expect(diffEvents(opened, opened, "UTC")).toEqual([]);

    const latest = { ...opened, summary: "Weekly sync", location: "Room B" };
    expect(diffEvents(opened, latest, "UTC").map((c) => c.field)).toEqual(["summary", "location"]);
  });

  it("keeps what changed elsewhere, except where the person changed the same", () => {
    const base = eventToForm(event({ location: "Room A" }), "UTC");
    const mine = { ...base, summary: "Mine", start: "2027-05-10T14:30" };
    const latest = { ...base, summary: "Theirs", location: "Room B", end: "2027-05-10T17:00", guests: ["c@example.com"] };
    expect(rebaseForm(mine, base, latest)).toEqual({ ...latest, summary: "Mine", start: "2027-05-10T14:30", end: base.end });
  });

  it("findAvailableSlots skips busy time, weekends and hours outside work", () => {
    const base = {
      timeMinMs: Date.parse("2027-01-08T08:00:00.000Z"),
      timeMaxMs: Date.parse("2027-01-11T12:00:00.000Z"),
      durationMs: 60 * 60_000,
      stepMs: 30 * 60_000,
      timeZone: "UTC",
      workStartMin: 9 * 60,
      workEndMin: 17 * 60,
      busy: [
        { start: "2027-01-08T11:00:00.000Z", end: "2027-01-08T16:30:00.000Z" },
        { start: "2027-01-08T09:00:00.000Z", end: "2027-01-08T12:00:00.000Z" },
        { start: "2027-01-11T09:00:00.000Z", end: "2027-01-11T10:00:00.000Z" },
      ],
    };

    const weekdaySlots = findAvailableSlots({ ...base, hideWeekends: true });
    expect(weekdaySlots.map((s) => [new Date(s.startMs).toISOString(), new Date(s.endMs).toISOString()])).toEqual([
      ["2027-01-11T10:00:00.000Z", "2027-01-11T11:00:00.000Z"],
      ["2027-01-11T10:30:00.000Z", "2027-01-11T11:30:00.000Z"],
      ["2027-01-11T11:00:00.000Z", "2027-01-11T12:00:00.000Z"],
    ]);

    const withWeekend = findAvailableSlots({ ...base, hideWeekends: false, maxResults: 1 });
    expect(withWeekend).toEqual([
      {
        startMs: Date.parse("2027-01-09T09:00:00.000Z"),
        endMs: Date.parse("2027-01-09T10:00:00.000Z"),
      },
    ]);
  });
});
