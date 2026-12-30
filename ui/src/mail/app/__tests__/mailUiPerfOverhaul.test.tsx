import React from "react";
import { describe, expect, it, vi } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";

import type { EmailDetail, EmailSummary } from "../types";
import {
  patchEmailsInList,
  removeEmailsFromList,
  restoreEmailsIntoList,
  sortEmailsByDateDesc,
} from "../hooks/useMailClient";
import { collectUniqueSenders } from "../components/inbox/SmartInboxList";
import { areEmailRowPropsEqual, EmailRow } from "../components/layout/EmailList";
import {
  applyIframeThemeAndFont,
  prepareIframeHtml,
  prepareSanitizedIframeDocument,
} from "../utils/emailHtmlProcessing";
import {
  ConversationThread,
  MAX_CACHED_DETAILS,
  MAX_INITIAL_UNREAD_EXPAND,
  pruneDetailsCache,
  selectInitialExpandedIds,
} from "../components/layout/ConversationThread";
import { ConfirmProvider } from "../components/ui/ConfirmDialog";
import { hasUnmutedArrival, type ArrivalBatch } from "../hooks/arrivalBatcher";
import * as api from "../api";

vi.mock("../api", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../api")>();
  return {
    ...actual,
    getEmail: vi.fn(),
  };
});

vi.mock("../components/layout/EmailBodyView", () => ({
  EmailBodyView: ({ emailDetail }: { emailDetail: EmailDetail }) => (
    <div data-testid={`body-${emailDetail.email.id}`}>body {emailDetail.email.id}</div>
  ),
}));

function makeEmail(index: number, overrides: Partial<EmailSummary> = {}): EmailSummary {
  const ts = new Date(Date.UTC(2026, 0, 1, 0, 0, 0) + index * 60_000).toISOString();
  return {
    id: `email-${index}`,
    account_id: "acc-1",
    folder_id: "folder-inbox",
    uid: index + 1,
    message_id: `<msg-${index}@example.com>`,
    subject: `Subject ${index}`,
    from_name: `Sender ${index}`,
    from_address: `sender${index}@example.com`,
    to_addresses: "me@example.com",
    date: ts,
    snippet: `Snippet ${index}`,
    is_read: index % 2 === 0,
    is_starred: false,
    has_attachments: false,
    size: 4096,
    ...overrides,
  };
}

function makeDetail(email: EmailSummary, body = `<p>Body for ${email.id}</p>`): EmailDetail {
  return {
    email: {
      ...email,
      cc_addresses: null,
      body_text: `Body for ${email.id}`,
      body_html: body,
      in_reply_to: null,
      references: null,
    },
    attachments: [],
  };
}

describe("10WH Mail UI Perf Overhaul — Scope 1: uniqueSenders & EmailRow memo", () => {
  it("collectUniqueSenders matches O(N^2) filter+findIndex parity and exits early on 10k rows", () => {
    const emails: EmailSummary[] = [
      makeEmail(0, { from_name: null, from_address: "anon@example.com" }),
      makeEmail(1, { from_name: "Alice", from_address: "alice@example.com" }),
      makeEmail(2, { from_name: "Alice Duplicate", from_address: "alice@example.com" }),
      makeEmail(3, { from_name: "Bob", from_address: "bob@example.com" }),
      makeEmail(4, { from_name: "Carol", from_address: "carol@example.com" }),
    ];

    // Legacy O(N^2) filter + findIndex
    const legacy = emails
      .filter((e, idx, arr) => arr.findIndex((other) => other.from_address === e.from_address) === idx)
      .slice(0, 3);
    const fast = collectUniqueSenders(emails, 3);
    expect(fast.map((e) => e.id)).toEqual(legacy.map((e) => e.id));
    expect(fast.map((e) => e.from_address)).toEqual([
      "anon@example.com",
      "alice@example.com",
      "bob@example.com",
    ]);

    // Scale / bad-condition check: 10,000 rows where first 3 senders repeat
    const large = Array.from({ length: 10_000 }, (_, i) =>
      makeEmail(i, { from_name: `Sender ${i % 5}`, from_address: `s${i % 5}@example.com` }),
    );
    expect(collectUniqueSenders(large, 3).map((e) => e.from_address)).toEqual([
      "s0@example.com",
      "s1@example.com",
      "s2@example.com",
    ]);
  });

  it("EmailRow React.memo skips re-rendering untouched rows when selection moves", () => {
    const emails = [makeEmail(0), makeEmail(1), makeEmail(2), makeEmail(3)];
    const selectedIds = new Set<string>();
    const onSelectEmail = vi.fn();
    const onToggleStar = vi.fn();
    const toggleSelection = vi.fn();
    const onArchive = vi.fn();
    const onDelete = vi.fn();
    const onReply = vi.fn();
    const onForward = vi.fn();
    const onUnsnooze = vi.fn();
    const onClearReminder = vi.fn();

    const makeRowProps = (email: EmailSummary, selectedEmailId: string) => ({
      email,
      isPinned: false,
      highlightQuery: "",
      selectedIds,
      selectedEmailId,
      batchMode: false,
      isMobile: false,
      density: "comfortable" as const,
      onSelectEmail,
      onToggleStar,
      toggleSelection,
      onArchive,
      onDelete,
      onReply,
      onForward,
      onUnsnooze,
      onClearReminder,
    });

    // Direct comparator check: moving selection from email-0 -> email-1 only invalidates 0 and 1
    expect(
      areEmailRowPropsEqual(makeRowProps(emails[0], "email-0"), makeRowProps(emails[0], "email-1")),
    ).toBe(false);
    expect(
      areEmailRowPropsEqual(makeRowProps(emails[1], "email-0"), makeRowProps(emails[1], "email-1")),
    ).toBe(false);
    expect(
      areEmailRowPropsEqual(makeRowProps(emails[2], "email-0"), makeRowProps(emails[2], "email-1")),
    ).toBe(true);
    expect(
      areEmailRowPropsEqual(makeRowProps(emails[3], "email-0"), makeRowProps(emails[3], "email-1")),
    ).toBe(true);

    // Real React render check with stable callbacks
    const renderCounts = new Map<string, number>();
    const TrackedRow = React.memo(function TrackedRow(
      props: React.ComponentProps<typeof EmailRow>,
    ) {
      renderCounts.set(props.email.id, (renderCounts.get(props.email.id) ?? 0) + 1);
      return <EmailRow {...props} />;
    }, areEmailRowPropsEqual);

    function ListHarness({ selectedEmailId }: { selectedEmailId: string }) {
      return (
        <div>
          {emails.map((email) => (
            <TrackedRow key={email.id} {...makeRowProps(email, selectedEmailId)} />
          ))}
        </div>
      );
    }

    const { rerender } = render(<ListHarness selectedEmailId="email-0" />);
    expect(renderCounts.get("email-0")).toBe(1);
    expect(renderCounts.get("email-1")).toBe(1);
    expect(renderCounts.get("email-2")).toBe(1);
    expect(renderCounts.get("email-3")).toBe(1);

    // Move selection from email-0 to email-1: email-2 and email-3 MUST NOT re-render
    rerender(<ListHarness selectedEmailId="email-1" />);
    expect(renderCounts.get("email-0")).toBe(2);
    expect(renderCounts.get("email-1")).toBe(2);
    expect(renderCounts.get("email-2")).toBe(1);
    expect(renderCounts.get("email-3")).toBe(1);
  });
});

describe("10WH Mail UI Perf Overhaul — Scope 2: Bulk Mutations, Date Sort & Arrival Early-Exit", () => {
  it("removeEmailsFromList and patchEmailsInList preserve exact order and skip no-op copies", () => {
    const list = Array.from({ length: 1_000 }, (_, i) => makeEmail(i));
    expect(removeEmailsFromList(list, [])).toBe(list);
    expect(removeEmailsFromList(list, ["non-existent"])).toBe(list);

    const toRemove = ["email-0", "email-500", "email-999"];
    const removed = removeEmailsFromList(list, toRemove);
    expect(removed).toHaveLength(997);
    expect(removed.some((e) => toRemove.includes(e.id))).toBe(false);
    expect(removed[0].id).toBe("email-1");
    expect(removed[removed.length - 1].id).toBe("email-998");

    expect(patchEmailsInList(list, [], { is_read: true })).toBe(list);
    const patched = patchEmailsInList(list, ["email-1", "email-3"], { is_starred: true });
    expect(patched[1].is_starred).toBe(true);
    expect(patched[3].is_starred).toBe(true);
    expect(patched[2]).toBe(list[2]); // untouched reference preserved
  });

  it("restoreEmailsIntoList matches legacy splice semantics including duplicate indices and out-of-bounds", () => {
    const base = [makeEmail(0), makeEmail(2), makeEmail(4), makeEmail(6)];
    const entries = [
      { email: makeEmail(5), index: 3 },
      { email: makeEmail(1), index: 1 },
      { email: makeEmail(99), index: 100 }, // clamped to end
      { email: makeEmail(2), index: 0 }, // already present -> skipped
      { email: makeEmail(3), index: 1 }, // duplicate index 1
    ];

    // Reference legacy O(N*K) implementation
    const legacy = [...base];
    for (const { email, index } of [...entries].sort((a, b) => a.index - b.index)) {
      if (legacy.some((e) => e.id === email.id)) continue;
      legacy.splice(Math.min(index, legacy.length), 0, email);
    }

    const fast = restoreEmailsIntoList(base, entries);
    expect(fast.map((e) => e.id)).toEqual(legacy.map((e) => e.id));
  });

  it("sortEmailsByDateDesc sorts descending by timestamp and handles invalid dates", () => {
    const items = [
      makeEmail(2),
      makeEmail(5),
      makeEmail(0),
      makeEmail(99, { date: "not-a-date" }),
      makeEmail(3),
    ];
    const sorted = sortEmailsByDateDesc(items);
    expect(sorted.map((e) => e.id)).toEqual([
      "email-5",
      "email-3",
      "email-2",
      "email-0",
      "email-99",
    ]);
  });

  it("hasUnmutedArrival checks in chunks of 4 and exits early on first unmuted message", async () => {
    const listThreadEmails = vi.fn(async (_acc: string, id: string) => [
      { message_id: id } as EmailSummary,
    ]);
    // Make msg-2 unmuted (returns [msg-2]), all others muted (returns [])
    const filterMutedMessageIds = vi.fn(async (_acc: string, ids: string[]) =>
      ids.includes("msg-2") ? ids : [],
    );

    const batch: ArrivalBatch = {
      byAccount: new Map([
        ["acc-1", Array.from({ length: 500 }, (_, i) => `msg-${i}`)],
      ]),
      hasUnmatchable: false,
    };

    const shouldNotify = await hasUnmutedArrival(
      batch,
      { listThreadEmails, filterMutedMessageIds },
      4,
    );

    expect(shouldNotify).toBe(true);
    // 1st chunk of 4 -> 4 listThreadEmails + 4 filterMutedMessageIds = 8 IPCs instead of 1,000!
    expect(listThreadEmails).toHaveBeenCalledTimes(4);
    expect(filterMutedMessageIds).toHaveBeenCalledTimes(4);
  });

  it("hasUnmutedArrival returns true immediately with 0 IPCs when hasUnmatchable is true", async () => {
    const listThreadEmails = vi.fn();
    const filterMutedMessageIds = vi.fn();
    const batch: ArrivalBatch = {
      byAccount: new Map([["acc-1", ["msg-0", "msg-1"]]]),
      hasUnmatchable: true,
    };
    const result = await hasUnmutedArrival(batch, {
      listThreadEmails,
      filterMutedMessageIds,
    });
    expect(result).toBe(true);
    expect(listThreadEmails).not.toHaveBeenCalled();
    expect(filterMutedMessageIds).not.toHaveBeenCalled();
  });

  it("hasUnmutedArrival returns false when every arrival across all accounts is muted", async () => {
    const listThreadEmails = vi.fn(async (_acc: string, id: string) => [
      { message_id: id } as EmailSummary,
    ]);
    const filterMutedMessageIds = vi.fn(async () => []);
    const batch: ArrivalBatch = {
      byAccount: new Map([
        ["acc-1", ["m1", "m2", "m3"]],
        ["acc-2", ["m4", "m5"]],
      ]),
      hasUnmatchable: false,
    };
    const result = await hasUnmutedArrival(
      batch,
      { listThreadEmails, filterMutedMessageIds },
      2,
    );
    expect(result).toBe(false);
    expect(listThreadEmails).toHaveBeenCalledTimes(5);
    expect(filterMutedMessageIds).toHaveBeenCalledTimes(5);
  });
});

describe("10WH Mail UI Perf Overhaul — Scope 3: Single-Pass HTML Pipeline & Bounded ConversationThread", () => {
  it("single-pass prepareIframeHtml preserves XSS stripping, tracker blocking, CSP, and decoupled theme toggle", () => {
    const maliciousHtml = `
      <html>
        <head>
          <meta http-equiv="refresh" content="0;url=https://evil.example/phish" />
          <base href="https://evil.example/" />
          <style>@import url("https://track.hubspot.com/s.css"); .bg { background-image: url("https://evil.example/bg.png"); }</style>
        </head>
        <body>
          <script>alert("xss")</script>
          <img src="https://pixel.mailchimp.com/open.gif" width="1" height="1" onerror="alert(1)" />
          <a href="javascript:alert(1)">Bad Link</a>
          <a href="https://phish.example.com">https://bank.example.com</a>
          <p>Contact help@example.com for details.</p>
        </body>
      </html>
    `;

    const sanitized = prepareSanitizedIframeDocument(maliciousHtml, {
      blockImages: false,
      blockTrackers: true,
    });

    // Security & tracker invariants
    expect(sanitized.html).not.toContain("<script");
    expect(sanitized.html).not.toContain("onerror");
    expect(sanitized.html).not.toContain("javascript:");
    expect(sanitized.html).not.toContain("http-equiv=\"refresh\"");
    expect(sanitized.html).not.toContain("<base");
    expect(sanitized.html).toContain("Content-Security-Policy");
    expect(sanitized.trackersBlocked).toBeGreaterThanOrEqual(2);
    expect(sanitized.html).toContain('class="maho-suspicious-link"');
    expect(sanitized.html).toContain('data-maho-warning="suspicious"');
    expect(sanitized.html).toContain('data-email="help@example.com"');

    // Decoupled O(1) theme/font toggle produces identical output to full prepareIframeHtml
    const lightHtml = applyIframeThemeAndFont(sanitized.html, {
      isDark: false,
      fontFamily: "system-ui",
      fontSize: 14,
    });
    const darkHtml = applyIframeThemeAndFont(sanitized.html, {
      isDark: true,
      fontFamily: "Georgia",
      fontSize: 16,
    });
    expect(lightHtml).not.toContain('class="dark"');
    expect(darkHtml).toContain('class="dark"');
    expect(darkHtml).toContain("16px");
    expect(darkHtml).toContain("Georgia");

    const fullWrapper = prepareIframeHtml(maliciousHtml, {
      isDark: true,
      blockImages: false,
      blockTrackers: true,
      fontFamily: "Georgia",
      fontSize: 16,
    });
    expect(fullWrapper.html).toBe(darkHtml);
    expect(fullWrapper.trackersBlocked).toBe(sanitized.trackersBlocked);
  });

  it("pruneDetailsCache evicts prior-thread entries and bounds retained payloads to MAX_CACHED_DETAILS", () => {
    const prev: Record<string, EmailDetail> = {};
    for (let i = 0; i < 30; i++) {
      const e = makeEmail(i);
      prev[e.id] = makeDetail(e);
    }

    // Switching to a new thread evicts all 30 stale entries
    const newThreadIds = new Set(["email-100", "email-101"]);
    const afterSwitch = pruneDetailsCache(prev, newThreadIds, new Set(["email-100"]));
    expect(Object.keys(afterSwitch)).toHaveLength(0);

    // Within a single huge thread, cap to MAX_CACHED_DETAILS (20) while prioritizing expanded IDs
    const activeIds = new Set(Object.keys(prev));
    const priorityIds = new Set(["email-25", "email-29"]);
    const capped = pruneDetailsCache(prev, activeIds, priorityIds, MAX_CACHED_DETAILS);
    expect(Object.keys(capped)).toHaveLength(MAX_CACHED_DETAILS);
    expect(capped["email-25"]).toBeDefined();
    expect(capped["email-29"]).toBeDefined();
  });

  it("selectInitialExpandedIds caps huge 50-message unread threads and allows manual expand", async () => {
    const thread = Array.from({ length: 50 }, (_, i) =>
      makeEmail(i, { is_read: false }),
    );
    const expanded = selectInitialExpandedIds(thread, "email-0", "email-49");
    // selected (email-0) + latest (email-49) + 5 most recent unread (email-48..44) = 7
    expect(expanded.size).toBe(2 + MAX_INITIAL_UNREAD_EXPAND);
    expect(expanded.has("email-0")).toBe(true);
    expect(expanded.has("email-49")).toBe(true);
    expect(expanded.has("email-48")).toBe(true);
    expect(expanded.has("email-44")).toBe(true);
    expect(expanded.has("email-10")).toBe(false);

    // Verify ConversationThread only fetches capped initial set and expands collapsed message on click
    const mockedGetEmail = vi.mocked(api.getEmail);
    mockedGetEmail.mockReset();
    mockedGetEmail.mockImplementation(async (id: string) => {
      const found = thread.find((m) => m.id === id) ?? thread[0];
      return makeDetail(found);
    });

    const selectedDetail = makeDetail(thread[0]);
    render(
      <ConfirmProvider>
        <ConversationThread
          threadEmails={thread}
          selectedEmailId="email-0"
          selectedDetail={selectedDetail}
        />
      </ConfirmProvider>,
    );

    // Only the 6 non-selected expanded messages should be fetched (not all 50!)
    await waitFor(() => {
      expect(mockedGetEmail).toHaveBeenCalledTimes(1 + MAX_INITIAL_UNREAD_EXPAND);
    });

    // Clicking a collapsed message (email-10) expands and fetches it on demand
    fireEvent.click(screen.getByText("Sender 10"));
    await waitFor(() => {
      expect(mockedGetEmail).toHaveBeenCalledWith("email-10");
    });
  });
});
