import { fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { restoreSearchResultRows } from "../components/layout/EmailList";
import { SmartInboxList } from "../components/inbox/SmartInboxList";
import { MobileDayView } from "../components/calendar/MobileDayView";
import { mergeRestoredCalendarEvents } from "../hooks/useCalendarClient";
import {
  emitMailUpdatedBatch,
  mailUpdatedIncludes,
  resetPopoutEmitChannel,
  type MailUpdatedPayload,
} from "../hooks/usePopoutWindow";
import { TestProviders, createMockEmail } from "../test/mocks";
import type { CalendarEvent, SearchResult } from "../types";

vi.mock("@/lib/windowIdentity", () => ({
  isDesktopRuntime: () => false,
  currentWindowLabel: () => "main",
}));

function makeCalendarEvent(id: string, dtstart: string, summary = `Event ${id}`): CalendarEvent {
  return {
    id,
    account_id: "acc-1",
    email_id: null,
    uid: `uid-${id}`,
    summary,
    description: null,
    dtstart,
    dtend: null,
    location: null,
    organizer: null,
    status: "confirmed",
    rsvp_status: null,
    recurrence_rule: null,
    all_day: false,
    created_at: "2026-09-01T00:00:00Z",
    updated_at: "2026-09-01T00:00:00Z",
  };
}

describe("10WH Wave 6 Email UI Deep2 regressions", () => {
  afterEach(() => {
    resetPopoutEmitChannel();
    vi.restoreAllMocks();
  });

  describe("Win #1: restoreSearchResultRows", () => {
    it("restores a large batch at exact original indices in one O(N + K) pass", () => {
      const all = Array.from({ length: 2000 }, (_, i) =>
        createMockEmail({ id: `em-${i}`, subject: `Subject ${i}` }),
      );
      const removedRows: Array<{ index: number; email: (typeof all)[number] }> = [];
      const remaining: typeof all = [];
      for (let i = 0; i < all.length; i++) {
        if (i % 4 === 0) removedRows.push({ index: i, email: all[i] });
        else remaining.push(all[i]);
      }

      const current: SearchResult = {
        emails: remaining,
        total_count: remaining.length,
        query: "subject",
      };
      // Pass removedRows in shuffled order to verify sorting
      const shuffled = [...removedRows].reverse();
      const restored = restoreSearchResultRows(current, shuffled);

      expect(restored).not.toBeNull();
      expect(restored!.total_count).toBe(2000);
      expect(restored!.emails.map((e) => e.id)).toEqual(all.map((e) => e.id));
    });

    it("handles null current, duplicates, and out-of-bounds indices safely", () => {
      const e0 = createMockEmail({ id: "e0" });
      const e1 = createMockEmail({ id: "e1" });
      const e2 = createMockEmail({ id: "e2" });

      expect(restoreSearchResultRows(null, [{ index: 0, email: e0 }])).toBeNull();

      const current: SearchResult = { emails: [e0], total_count: 1, query: "q" };
      // e0 is already present; e1 is duplicated in removedRows; e2 has index > current length
      const restored = restoreSearchResultRows(current, [
        { index: 0, email: e0 },
        { index: 5, email: e2 },
        { index: 1, email: e1 },
        { index: 1, email: e1 },
      ]);
      expect(restored!.emails.map((e) => e.id)).toEqual(["e0", "e1", "e2"]);
      expect(restored!.total_count).toBe(3);

      // No-op when all rows already exist returns exact same reference
      expect(restoreSearchResultRows(current, [{ index: 0, email: e0 }])).toBe(current);
    });
  });

  describe("Win #2: emitMailUpdatedBatch & BroadcastChannel reuse", () => {
    const originalBC = globalThis.BroadcastChannel;

    beforeEach(() => {
      resetPopoutEmitChannel();
    });

    afterEach(() => {
      resetPopoutEmitChannel();
      globalThis.BroadcastChannel = originalBC;
    });

    it("emits 1 batched payload for 2,000 IDs, reuses channel, and recovers from closed channel", async () => {
      const posted: unknown[] = [];
      let constructed = 0;
      let throwOnce = false;

      class FakeBroadcastChannel {
        name: string;
        constructor(name: string) {
          this.name = name;
          constructed++;
        }
        postMessage(msg: unknown) {
          if (throwOnce) {
            throwOnce = false;
            throw new Error("Channel is closed");
          }
          posted.push(msg);
        }
        close() {}
      }

      globalThis.BroadcastChannel = FakeBroadcastChannel as unknown as typeof BroadcastChannel;

      await emitMailUpdatedBatch([], "delete");
      expect(posted).toHaveLength(0);
      expect(constructed).toBe(0);

      await emitMailUpdatedBatch(["em-only"], "markRead");
      expect(posted).toHaveLength(1);
      expect(constructed).toBe(1);
      expect((posted[0] as { payload: MailUpdatedPayload }).payload).toEqual({
        emailId: "em-only",
        action: "markRead",
        sourceLabel: "main",
      });

      const bulkIds = Array.from({ length: 2000 }, (_, i) => `em-${i}`);
      await emitMailUpdatedBatch(bulkIds, "delete");
      expect(posted).toHaveLength(2);
      expect(constructed).toBe(1); // Reused the cached BroadcastChannel
      const batchPayload = (posted[1] as { payload: MailUpdatedPayload }).payload;
      expect(batchPayload.emailId).toBe("em-0");
      expect(batchPayload.emailIds).toHaveLength(2000);
      expect(batchPayload.action).toBe("delete");

      expect(mailUpdatedIncludes(batchPayload, "em-1999")).toBe(true);
      expect(mailUpdatedIncludes(batchPayload, "em-missing")).toBe(false);

      // Simulate closed channel error -> recovers transparently
      throwOnce = true;
      await emitMailUpdatedBatch(["em-a", "em-b"], "move");
      expect(posted).toHaveLength(3);
      expect(constructed).toBe(2);
    });
  });

  describe("Win #3: SmartInboxList virtualization on large inbox", () => {
    it("mounts only a bounded virtual window for 2,000 emails instead of all rows", () => {
      const emails = Array.from({ length: 2000 }, (_, i) => {
        const categories = ["personal", "notification", "newsletter", "promotion"] as const;
        return createMockEmail({
          id: `sm-${i}`,
          subject: `Message ${i}`,
          from_address: `sender${i % 20}@example.com`,
          is_pinned: i < 2,
          is_read: i % 2 === 0,
          smart_category: categories[i % categories.length],
        });
      });

      const { container } = render(
        <SmartInboxList
          emails={emails}
          renderRow={(email) => <div data-testid="smart-row" data-email-row-id={email.id}>{email.subject}</div>}
        />,
        { wrapper: TestProviders },
      );

      // 2 pinned + 500 personal + 500 notification = 1,002 open emails, but virtualization keeps DOM bounded
      const mountedRows = container.querySelectorAll("[data-testid='smart-row']");
      expect(mountedRows.length).toBeGreaterThan(0);
      expect(mountedRows.length).toBeLessThan(60);
    });
  });

  describe("Win #5: mergeRestoredCalendarEvents", () => {
    it("merges large restored batches in sorted dtstart order without duplicates", () => {
      const prev = [
        makeCalendarEvent("e1", "2026-09-01T09:00:00Z"),
        makeCalendarEvent("e3", "2026-09-01T11:00:00Z"),
      ];
      const removed = [
        makeCalendarEvent("e2", "2026-09-01T10:00:00Z"),
        makeCalendarEvent("e1", "2026-09-01T09:00:00Z"), // duplicate
        makeCalendarEvent("e0", "2026-09-01T08:00:00Z"),
      ];

      const merged = mergeRestoredCalendarEvents(prev, removed);
      expect(merged.map((e) => e.id)).toEqual(["e0", "e1", "e2", "e3"]);
      expect(mergeRestoredCalendarEvents(prev, [])).toBe(prev);
      expect(mergeRestoredCalendarEvents(prev, [prev[0]])).toBe(prev);
    });
  });

  describe("Win #6: MobileDayView pre-indexed day lookup with corrupt dates", () => {
    it("skips corrupt/empty dtstart entries and switches days accurately across 1,000 events", () => {
      const events: CalendarEvent[] = [
        makeCalendarEvent("bad-empty", "", "Empty Date"),
        makeCalendarEvent("bad-invalid", "not-a-valid-date", "Invalid Date"),
        makeCalendarEvent("day1-late", "2026-09-10T15:00:00", "Afternoon Sync"),
        makeCalendarEvent("day1-early", "2026-09-10T09:00:00", "Morning Standup"),
        makeCalendarEvent("day2-only", "2026-09-11T11:00:00", "Next Day Demo"),
      ];
      for (let i = 0; i < 1000; i++) {
        events.push(makeCalendarEvent(`bg-${i}`, "2026-10-01T10:00:00", `Bulk ${i}`));
      }

      const onNavigate = vi.fn();
      const { rerender } = render(
        <MobileDayView
          date={new Date("2026-09-10T12:00:00")}
          onNavigate={onNavigate}
          events={events}
          onSelectEvent={vi.fn()}
        />,
      );

      expect(screen.getByText("Morning Standup")).toBeInTheDocument();
      expect(screen.getByText("Afternoon Sync")).toBeInTheDocument();
      expect(screen.queryByText("Next Day Demo")).toBeNull();
      expect(screen.queryByText("Invalid Date")).toBeNull();

      rerender(
        <MobileDayView
          date={new Date("2026-09-11T12:00:00")}
          onNavigate={onNavigate}
          events={events}
          onSelectEvent={vi.fn()}
        />,
      );

      expect(screen.getByText("Next Day Demo")).toBeInTheDocument();
      expect(screen.queryByText("Morning Standup")).toBeNull();

      // Verify next day button triggers navigation
      fireEvent.click(screen.getByRole("button", { name: "Next day" }));
      expect(onNavigate).toHaveBeenCalledTimes(1);
    });
  });
});
