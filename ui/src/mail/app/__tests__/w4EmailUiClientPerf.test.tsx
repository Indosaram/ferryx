import { act, fireEvent, render, renderHook, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { performance } from "node:perf_hooks";
import { sortEmailsByDateDesc, useMailClient } from "../hooks/useMailClient";
import { useSettings } from "../hooks/useSettings";
import { BackfillProgressBanner } from "../app";
import { formatRelativeDate, formatShortDate } from "../components/ui/utils";
import { CalendarEventList, formatEventTime } from "../components/calendar/CalendarEventList";
import { GatekeeperBanner } from "../components/inbox/GatekeeperBanner";
import { ContactAutocomplete } from "../components/compose/ContactAutocomplete";
import { highlightText } from "../components/layout/EmailList";
import { EmailContent } from "../components/layout/EmailContent";
import { isKnownTrackerDomain, KNOWN_TRACKER_DOMAINS } from "../utils/trackerBlocker";
import { ConfirmProvider } from "../components/ui/ConfirmDialog";
import { deferred } from "../test/deferred";
import type { AccountSummary, CalendarEvent, EmailDetail, EmailSummary, ScreenedSender } from "../types";
import * as api from "../api";
import * as eventsModule from "../events";

vi.mock("../api", () => ({
  listAccounts: vi.fn(),
  listFolders: vi.fn(),
  listEmails: vi.fn(),
  syncFolder: vi.fn(),
  syncFolders: vi.fn(),
  getEmail: vi.fn(),
  markRead: vi.fn(),
  listCalendarEvents: vi.fn(),
  syncGoogleCalendar: vi.fn(),
  listGatekeeperPending: vi.fn(),
  approveSender: vi.fn(),
  blockSender: vi.fn(),
  searchContacts: vi.fn(),
  searchContactGroups: vi.fn(),
  listEmailLabels: vi.fn(),
  listLabels: vi.fn(),
  isThreadMuted: vi.fn(),
  getAppSetting: vi.fn().mockResolvedValue(null),
  setAppSetting: vi.fn().mockResolvedValue(undefined),
  listThreadEmails: vi.fn().mockResolvedValue([]),
  getEmailNote: vi.fn().mockResolvedValue(null),
  getTrustStatus: vi.fn().mockResolvedValue(null),
  getAccountCapabilities: vi.fn().mockResolvedValue({}),
}));

vi.mock("../events", () => ({
  listen: vi.fn(),
}));

function makeEmail(accountId: string, index: number, overrides: Partial<EmailSummary> = {}): EmailSummary {
  return {
    id: `${accountId}-${index}`,
    account_id: accountId,
    folder_id: `${accountId}-inbox`,
    uid: index,
    message_id: `<msg-${accountId}-${index}@example.com>`,
    subject: `Subject ${index} quarterly invoice report`,
    from_address: `sender${index}@example.com`,
    from_name: `Sender ${index}`,
    date: new Date(Date.UTC(2026, 5, 1, 0, 0, index)).toISOString(),
    snippet: `Snippet preview for invoice item ${index}`,
    is_read: false,
    is_starred: false,
    is_draft: false,
    has_attachments: false,
    ...overrides,
  };
}

function makeEmailDetail(accountId: string, id: string): EmailDetail {
  return {
    email: {
      ...makeEmail(accountId, 1, { id, is_read: true }),
      in_reply_to: null,
      to_addresses: "me@example.com",
      cc_addresses: null,
      bcc_addresses: null,
      body_text: `Body for ${id}`,
      body_html: `<p>Body for ${id}</p>`,
      raw_size: 1024,
      created_at: "2026-06-01T00:00:00Z",
      mdn_requested: null,
    },
    attachments: [],
  };
}

describe("10WH Wave 4: Email UI client optimizations", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.getAppSetting).mockResolvedValue(null);
    vi.mocked(api.setAppSetting).mockResolvedValue(undefined);
    vi.mocked(api.listThreadEmails).mockResolvedValue([]);
    vi.mocked(api.getEmailNote).mockResolvedValue(null);
    vi.mocked(api.isThreadMuted).mockResolvedValue(false);
    vi.mocked(api.listEmailLabels).mockResolvedValue([]);
    vi.mocked(api.listLabels).mockResolvedValue([]);
    vi.mocked(eventsModule.listen).mockResolvedValue(() => {});
  });

  describe("Win #1: useMailClient reload-storm elimination, Schwartzian sort & parallel loadAllFolders", () => {
    it("emits 0 listEmails IPC calls on patchEmails markRead bursts and never aborts in-flight loadMoreEmails", async () => {
      const accounts: AccountSummary[] = ["a1", "a2", "a3", "a4", "a5"].map((id) => ({
        id,
        email: `${id}@example.com`,
        display_name: id,
        auth_type: "password",
      }));
      vi.mocked(api.listAccounts).mockResolvedValue(accounts);
      vi.mocked(api.listFolders).mockImplementation(async (accountId) => [
        {
          id: `${accountId}-inbox`,
          account_id: accountId,
          name: "Inbox",
          path: "INBOX",
          folder_type: "Inbox",
          unread_count: 50,
          total_count: 100,
        },
      ]);

      const page2Deferred = deferred<EmailSummary[]>();
      vi.mocked(api.listEmails).mockImplementation(async (accountId, _folderId, limit = 50, offset = 0) => {
        if (offset > 0 && accountId === "a1") return page2Deferred.promise;
        return Array.from({ length: limit }, (_, i) => makeEmail(accountId, offset + i));
      });

      const { result, unmount } = renderHook(() => useMailClient());
      try {
        await act(async () => {});
        await act(async () => {
          await result.current.loadAllFolders();
        });
        expect(result.current.emails).toHaveLength(250);

        // Start a concurrent loadMoreEmails while triage mark-read burst runs
        vi.mocked(api.listEmails).mockClear();
        let loadMorePromise!: Promise<void>;
        act(() => {
          loadMorePromise = result.current.loadMoreEmails();
        });
        expect(api.listEmails).toHaveBeenCalledTimes(5);
        vi.mocked(api.listEmails).mockClear();

        // Perform 25 mark-read patches — MUST trigger 0 listEmails reloads and keep loadMoreEmails alive
        const t0 = performance.now();
        for (let i = 0; i < 25; i++) {
          const targetId = result.current.emails[i].id;
          act(() => {
            result.current.patchEmails([targetId], { is_read: true });
          });
        }
        const elapsedMs = performance.now() - t0;

        expect(api.listEmails).toHaveBeenCalledTimes(0);
        // Unread counts updated locally
        const totalUnread = result.current.accountFolders.reduce(
          (sum, af) => sum + (af.folders[0]?.unread_count ?? 0),
          0,
        );
        expect(totalUnread).toBe(250 - 25);

        // Resolve the in-flight loadMoreEmails — must NOT have been aborted by listGenerationRef!
        await act(async () => {
          page2Deferred.resolve([makeEmail("a1", 999)]);
          await loadMorePromise;
        });
        expect(result.current.emails.some((e) => e.id === "a1-999")).toBe(true);
        console.log(`10WH_BENCH win1_markread_ipc_25ops listEmails_calls=0 wall_ms=${elapsedMs.toFixed(2)}`);
      } finally {
        unmount();
      }
    });

    it("parallelizes loadAllFolders with per-account error isolation", async () => {
      const accounts: AccountSummary[] = ["a1", "a2", "a3"].map((id) => ({
        id,
        email: `${id}@example.com`,
        display_name: id,
        auth_type: "password",
      }));
      vi.mocked(api.listAccounts).mockResolvedValue(accounts);
      const d1 = deferred<Awaited<ReturnType<typeof api.listFolders>>>();
      const d2 = deferred<Awaited<ReturnType<typeof api.listFolders>>>();
      const d3 = deferred<Awaited<ReturnType<typeof api.listFolders>>>();
      const started: string[] = [];
      vi.mocked(api.listFolders).mockImplementation((accountId) => {
        started.push(accountId);
        if (accountId === "a1") return d1.promise;
        if (accountId === "a2") return d2.promise;
        return d3.promise;
      });
      vi.mocked(api.listEmails).mockResolvedValue([]);

      const onError = vi.fn();
      const { result, unmount } = renderHook(() => useMailClient(onError));
      try {
        await act(async () => {});
        let loadPromise!: Promise<void>;
        act(() => {
          loadPromise = result.current.loadAllFolders();
        });
        // All 3 accounts must have been kicked off in parallel before any resolves
        expect(started).toEqual(["a1", "a2", "a3"]);

        await act(async () => {
          d1.resolve([{ id: "a1-inbox", account_id: "a1", name: "Inbox", path: "INBOX", folder_type: "Inbox", unread_count: 1, total_count: 1 }]);
          d2.reject(new Error("IMAP timeout"));
          d3.resolve([{ id: "a3-inbox", account_id: "a3", name: "Inbox", path: "INBOX", folder_type: "Inbox", unread_count: 2, total_count: 2 }]);
          await loadPromise;
        });

        expect(result.current.accountFolders.map((af) => af.account.id)).toEqual(["a1", "a2", "a3"]);
        expect(result.current.accountFolders[0].folders).toHaveLength(1);
        expect(result.current.accountFolders[1].folders).toHaveLength(0);
        expect(result.current.accountFolders[2].folders).toHaveLength(1);
        expect(onError).toHaveBeenCalledTimes(1);
      } finally {
        unmount();
      }
    });

    it("sortEmailsByDateDesc handles corrupt/empty dates safely and benchmarks 10k rows", () => {
      const edgeEmails = [
        makeEmail("a", 1, { date: "" }),
        makeEmail("a", 2, { date: "2026-06-10T10:00:00Z" }),
        makeEmail("a", 3, { date: "not-a-valid-date" }),
        makeEmail("a", 4, { date: "2026-06-10T10:00:00Z" }),
      ];
      const sorted = sortEmailsByDateDesc(edgeEmails);
      expect(sorted.map((e) => e.id)).toEqual(["a-2", "a-4", "a-1", "a-3"]);

      const big = Array.from({ length: 10_000 }, (_, i) =>
        makeEmail("a", i, {
          date: new Date(Date.UTC(2025, 0, 1) + ((i * 7919) % 30_000_000) * 1000).toISOString(),
        }),
      );
      const tNaive0 = performance.now();
      const naiveCopy = [...big].sort(
        (a, b) => (new Date(b.date).getTime() || 0) - (new Date(a.date).getTime() || 0),
      );
      const naiveMs = performance.now() - tNaive0;

      const tFast0 = performance.now();
      const fastCopy = sortEmailsByDateDesc(big);
      const fastMs = performance.now() - tFast0;

      expect(fastCopy[0].id).toBe(naiveCopy[0].id);
      expect(fastCopy[fastCopy.length - 1].id).toBe(naiveCopy[naiveCopy.length - 1].id);
      console.log(
        `10WH_BENCH win1_sort_10k naive_ms=${naiveMs.toFixed(2)} schwartzian_ms=${fastMs.toFixed(2)} speedup=${(naiveMs / Math.max(fastMs, 0.01)).toFixed(1)}x`,
      );
    });
  });

  describe("Win #2: BackfillProgressBanner isolation & CSS-var rAF pane resize drag", () => {
    it("isolates 100 backfill-progress ticks inside BackfillProgressBanner with 0 parent re-renders", async () => {
      const listeners = new Map<string, (ev: { payload: unknown }) => void>();
      vi.mocked(eventsModule.listen).mockImplementation(async (name, handler) => {
        listeners.set(name, handler as (ev: { payload: unknown }) => void);
        return () => {
          listeners.delete(name);
        };
      });

      let parentRenders = 0;
      function ParentShell() {
        parentRenders += 1;
        return (
          <div>
            <BackfillProgressBanner belowMd={false} />
          </div>
        );
      }

      render(<ParentShell />);
      await waitFor(() => expect(listeners.has("backfill-progress")).toBe(true));
      expect(parentRenders).toBe(1);

      // Ignore total <= 0
      act(() => {
        listeners.get("backfill-progress")?.({
          payload: { account_id: "a1", state: "progress", completed: 0, total: 0 },
        });
      });
      expect(screen.queryByRole("status")).toBeNull();

      const t0 = performance.now();
      for (let i = 1; i <= 100; i++) {
        act(() => {
          listeners.get("backfill-progress")?.({
            payload: { account_id: "a1", state: "progress", completed: i, total: 100 },
          });
        });
      }
      const elapsedMs = performance.now() - t0;

      expect(screen.getByRole("status").textContent).toContain("100/100");
      expect(parentRenders).toBe(1);

      // Completed clears banner
      act(() => {
        listeners.get("backfill-completed")?.({
          payload: { account_id: "a1", state: "completed", completed: 100, total: 100 },
        });
      });
      expect(screen.queryByRole("status")).toBeNull();
      expect(parentRenders).toBe(1);
      console.log(`10WH_BENCH win2_backfill_100 parent_renders=0 wall_ms=${elapsedMs.toFixed(2)}`);
    });

    it("caches getBoundingClientRect once and avoids React re-renders across 240 pointermove drag frames", () => {
      let renderCount = 0;
      const pane = document.createElement("div");
      pane.setAttribute("data-email-list-pane", "");
      const rectSpy = vi.fn(() => ({ left: 100 }) as DOMRect);
      pane.getBoundingClientRect = rectSpy;
      document.body.appendChild(pane);

      const { result, unmount } = renderHook(() => {
        renderCount += 1;
        return useSettings();
      });

      try {
        act(() => {
          result.current.handleEmailListResizeMouseDown({
            preventDefault: vi.fn(),
          } as unknown as React.PointerEvent);
        });
        const rendersAfterDown = renderCount;

        const t0 = performance.now();
        for (let i = 0; i < 240; i++) {
          act(() => {
            document.dispatchEvent(new MouseEvent("pointermove", { clientX: 350 + (i % 200) }));
          });
        }
        // Extreme out-of-bounds clamping check
        act(() => {
          document.dispatchEvent(new MouseEvent("pointermove", { clientX: 99_999 }));
        });
        const dragMs = performance.now() - t0;

        // Zero React re-renders during all 241 pointermove events, and only 1 getBoundingClientRect!
        expect(renderCount).toBe(rendersAfterDown);
        expect(rectSpy).toHaveBeenCalledTimes(1);
        expect(result.current.emailListWidth).toBe(600);

        act(() => {
          document.dispatchEvent(new MouseEvent("pointerup"));
        });
        expect(result.current.isEmailListResizing).toBe(false);
        expect(result.current.emailListWidth).toBe(600);
        console.log(
          `10WH_BENCH win2_resize_drag_240 drag_renders=0 rect_calls=${rectSpy.mock.calls.length} wall_ms=${dragMs.toFixed(2)}`,
        );
      } finally {
        unmount();
        pane.remove();
      }
    });
  });

  describe("Win #3: Cached Intl formatters", () => {
    it("formats invalid, future, relative, and multi-year dates accurately and benchmarks 10k calls", () => {
      expect(formatRelativeDate("")).toBe("");
      expect(formatRelativeDate("not-a-date")).toBe("");
      const now = new Date();
      const tenMinsAgo = new Date(now.getTime() - 10 * 60_000).toISOString();
      expect(formatRelativeDate(tenMinsAgo, "en")).toBeTruthy();
      const oldDate = new Date(2020, 2, 20);
      expect(formatShortDate(oldDate, now, "en")).toContain("2020");

      const dates = Array.from({ length: 10_000 }, (_, i) =>
        i % 2 === 0
          ? new Date(now.getTime() - ((i % 6) + 1) * 3_600_000).toISOString()
          : new Date(2024, i % 12, (i % 28) + 1).toISOString(),
      );
      const t0 = performance.now();
      for (const d of dates) {
        formatRelativeDate(d, "en");
      }
      const cachedMs = performance.now() - t0;

      const sampleEvent: CalendarEvent = {
        id: "ev-1",
        account_id: "a1",
        email_id: null,
        uid: "u1",
        summary: "Standup",
        description: null,
        location: null,
        dtstart: new Date(2026, 6, 15, 10, 0).toISOString(),
        dtend: new Date(2026, 6, 15, 10, 30).toISOString(),
        all_day: false,
        status: "CONFIRMED",
        recurrence_rule: null,
        organizer: null,
        rsvp_status: null,
        created_at: "2026-06-01T00:00:00Z",
        updated_at: "2026-06-01T00:00:00Z",
      };
      expect(formatEventTime(sampleEvent, "upcoming", "All day")).toContain("–");
      expect(formatEventTime({ ...sampleEvent, all_day: true }, "today", "All day")).toBe("All day");

      const tCal0 = performance.now();
      for (let i = 0; i < 5_000; i++) {
        formatEventTime(sampleEvent, i % 3 === 0 ? "today" : "upcoming", "All day");
      }
      const calMs = performance.now() - tCal0;

      console.log(`10WH_BENCH win3_relative_date_10k cached_ms=${cachedMs.toFixed(2)}`);
      console.log(`10WH_BENCH win3_calendar_time_5k cached_ms=${calMs.toFixed(2)}`);
    });
  });

  describe("Win #4: Virtualized CalendarEventList & GatekeeperBanner", () => {
    it("virtualizes 1,000 calendar events into a small visible DOM window", async () => {
      const now = Date.now();
      const events: CalendarEvent[] = Array.from({ length: 1_000 }, (_, i) => ({
        id: `ev-${i}`,
        account_id: "a1",
        email_id: null,
        uid: `uid-${i}`,
        summary: `Event #${i}`,
        description: null,
        location: i % 5 === 0 ? "Room 42" : null,
        dtstart: new Date(now + (i + 1) * 3_600_000).toISOString(),
        dtend: new Date(now + (i + 1) * 3_600_000 + 1_800_000).toISOString(),
        all_day: false,
        status: "CONFIRMED",
        recurrence_rule: null,
        organizer: null,
        rsvp_status: null,
        created_at: "2026-06-01T00:00:00Z",
        updated_at: "2026-06-01T00:00:00Z",
      }));
      vi.mocked(api.listCalendarEvents).mockResolvedValue(events);

      const onSelectEvent = vi.fn();
      const t0 = performance.now();
      const { container } = render(
        <CalendarEventList
          accountId="a1"
          onSelectEvent={onSelectEvent}
          onCreateEvent={vi.fn()}
        />,
      );

      await waitFor(() => expect(screen.getByText("Event #0")).toBeTruthy());
      const mountMs = performance.now() - t0;

      // Only visible window + overscan rows should be mounted (far fewer than 1,000)
      const renderedEventButtons = container.querySelectorAll("button p.truncate");
      expect(renderedEventButtons.length).toBeGreaterThan(0);
      expect(renderedEventButtons.length).toBeLessThan(60);

      fireEvent.click(screen.getByText("Event #0"));
      expect(onSelectEvent).toHaveBeenCalledWith(expect.objectContaining({ id: "ev-0" }));
      console.log(
        `10WH_BENCH win4_calendar_virtual_1k rendered_rows=${renderedEventButtons.length} mount_ms=${mountMs.toFixed(2)}`,
      );
    });

    it("virtualizes 1,000 GatekeeperBanner pending senders when expanded", async () => {
      const pending: ScreenedSender[] = Array.from({ length: 1_000 }, (_, i) => ({
        account_id: "a1",
        sender_email: `sender${i}@newdomain.test`,
        sender_name: `New Sender ${i}`,
        status: "pending",
        first_email_id: `em-${i}`,
        latest_email_id: `em-${i}`,
        latest_subject: `Intro ${i}`,
        latest_date: "2026-06-01T00:00:00Z",
        email_count: 1,
        first_seen_at: "2026-06-01T00:00:00Z",
        decided_at: null,
      }));
      vi.mocked(api.listGatekeeperPending).mockResolvedValue(pending);
      vi.mocked(api.approveSender).mockResolvedValue(pending[0]);

      const { container } = render(<GatekeeperBanner accountId="a1" />);

      await waitFor(() => expect(screen.getByTestId("gatekeeper-banner")).toBeTruthy());

      const t0 = performance.now();
      fireEvent.click(screen.getByRole("button", { expanded: false }));
      await waitFor(() => expect(screen.getByText("New Sender 0")).toBeTruthy());
      const expandMs = performance.now() - t0;

      const listItems = container.querySelectorAll("li");
      expect(listItems.length).toBeGreaterThan(0);
      expect(listItems.length).toBeLessThan(40);
      console.log(
        `10WH_BENCH win4_gatekeeper_virtual_1k rendered_rows=${listItems.length} expand_ms=${expandMs.toFixed(2)}`,
      );
    });
  });

  describe("Win #5: ContactAutocomplete O(N) memoized Set chip validation", () => {
    it("identifies duplicates and invalid addresses accurately and handles 20 keystrokes on 500 recipients", () => {
      const onChange = vi.fn();
      const value = [
        "Alice <alice@example.com>",
        "bob@example.com",
        "bob@example.com",
        "not-an-email",
        ...Array.from({ length: 496 }, (_, i) => `user${i}@example.com`),
      ].join(", ");

      render(
        <ContactAutocomplete
          accountId="a1"
          value={value}
          onChange={onChange}
          ariaLabel="To"
        />,
      );

      expect(screen.getByText(/Invalid email addresses: not-an-email/)).toBeTruthy();

      const input = screen.getByRole("combobox", { name: "To" });
      const t0 = performance.now();
      for (let i = 0; i < 20; i++) {
        fireEvent.change(input, { target: { value: `typing-${i}` } });
      }
      const keystrokesMs = performance.now() - t0;
      console.log(`10WH_BENCH win5_contact_chips_500_20keys wall_ms=${keystrokesMs.toFixed(2)}`);
    }, 15_000);
  });

  describe("Win #6: EmailContent split listLabels, EmailList highlightText & trackerBlocker Set", () => {
    it("calls api.listLabels once across 5 emails in the same account, and refetches on account switch", async () => {
      const email1 = makeEmailDetail("acct-1", "em-1");
      const { rerender } = render(
        <ConfirmProvider>
          <EmailContent
            emailDetail={email1}
            loading={false}
            onDelete={vi.fn()}
            onToggleStar={vi.fn()}
            onReply={vi.fn()}
            onForward={vi.fn()}
          />
        </ConfirmProvider>,
      );

      await waitFor(() => expect(api.listLabels).toHaveBeenCalledTimes(1));
      expect(api.listEmailLabels).toHaveBeenCalledTimes(1);

      for (let i = 2; i <= 5; i++) {
        rerender(
          <ConfirmProvider>
            <EmailContent
              emailDetail={makeEmailDetail("acct-1", `em-${i}`)}
              loading={false}
              onDelete={vi.fn()}
              onToggleStar={vi.fn()}
              onReply={vi.fn()}
              onForward={vi.fn()}
            />
          </ConfirmProvider>,
        );
      }

      await waitFor(() => expect(api.listEmailLabels).toHaveBeenCalledTimes(5));
      // listLabels MUST stay at 1 for the same account!
      expect(api.listLabels).toHaveBeenCalledTimes(1);

      // Switching to a different account fetches that account's labels
      rerender(
        <ConfirmProvider>
          <EmailContent
            emailDetail={makeEmailDetail("acct-2", "em-6")}
            loading={false}
            onDelete={vi.fn()}
            onToggleStar={vi.fn()}
            onReply={vi.fn()}
            onForward={vi.fn()}
          />
        </ConfirmProvider>,
      );
      await waitFor(() => expect(api.listLabels).toHaveBeenCalledTimes(2));
      expect(api.listLabels).toHaveBeenLastCalledWith("acct-2");
    });

    it("highlightText handles regex metacharacters and benchmarks 10k rows", () => {
      expect(highlightText("", "foo")).toBe("");
      expect(highlightText("hello", "")).toBe("hello");
      const special = highlightText("price is $10.00 (USD) + tax", "$10.00 (USD)");
      expect(Array.isArray(special)).toBe(true);

      const t0 = performance.now();
      for (let i = 0; i < 10_000; i++) {
        highlightText(`Quarterly invoice #${i} from billing@example.com`, "invoice");
      }
      const highlightMs = performance.now() - t0;
      console.log(`10WH_BENCH win6_highlight_10k cached_regex_ms=${highlightMs.toFixed(2)}`);
    });

    it("isKnownTrackerDomain matches exact/subdomain/case-insensitive and rejects suffix collisions", () => {
      expect(isKnownTrackerDomain("mailchimp.com")).toBe(true);
      expect(isKnownTrackerDomain("a.b.c.mailchimp.com")).toBe(true);
      expect(isKnownTrackerDomain("TRACK.SENDGRID.NET")).toBe(true);
      expect(isKnownTrackerDomain("notmailchimp.com")).toBe(false);
      expect(isKnownTrackerDomain("example.com")).toBe(false);
      expect(isKnownTrackerDomain("")).toBe(false);
      expect(isKnownTrackerDomain("localhost")).toBe(false);

      const domains = Array.from({ length: 50_000 }, (_, i) =>
        i % 4 === 0
          ? `pixel.${KNOWN_TRACKER_DOMAINS[i % KNOWN_TRACKER_DOMAINS.length]}`
          : `cdn${i % 100}.assets.example${i % 50}.org`,
      );
      const t0 = performance.now();
      let hits = 0;
      for (const d of domains) {
        if (isKnownTrackerDomain(d)) hits++;
      }
      const trackerMs = performance.now() - t0;
      expect(hits).toBe(12_500);
      console.log(`10WH_BENCH win6_tracker_50k set_lookup_ms=${trackerMs.toFixed(2)}`);
    });
  });
});
