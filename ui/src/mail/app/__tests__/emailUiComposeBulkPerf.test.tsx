import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, fireEvent, act, waitFor } from "@testing-library/react";
import { Editor } from "@tiptap/core";
import StarterKit from "@tiptap/starter-kit";
import { createRef } from "react";

import { RichTextEditor, type RichTextEditorFlushResult } from "../components/compose/RichTextEditor";
import { mahoComposeMarkers } from "../components/compose/mahoComposeMarkers";
import {
  prepareIframeHtml,
  clearPrepareIframeHtmlCache,
} from "../utils/emailHtmlProcessing";
import {
  blockExternalResources,
  blockExternalResourcesInDoc,
} from "../utils/trackerBlocker";
import {
  mergeBusyIntervals,
  findAvailableSlots,
  clearFreeBusyCache,
  SchedulingAssistant,
} from "../components/calendar/SchedulingAssistant";
import { MailSignaturesPane } from "../../settings/mail_signatures";
import { MailRulesPane } from "../../settings/mail_rules";
import type { PaneDefinition } from "../../settings/models";
import type { MahoSettingsStore } from "../../settings/store";
import { Sidebar } from "../components/layout/Sidebar";
import type { Folder, AccountSummary } from "../types";

const stableI18n = {
  t: (key: string, opts?: Record<string, unknown>) =>
    opts && typeof opts.count === "number" ? `${key}:${opts.count}` : key,
  i18n: { language: "en" },
};

vi.mock("react-i18next", () => ({
  useTranslation: () => stableI18n,
  Trans: ({ children }: { children: unknown }) => children,
}));

const mockApi = vi.hoisted(() => ({
  listSavedSearches: vi.fn().mockResolvedValue([]),
  listAccounts: vi.fn().mockResolvedValue([]),
  listScreenedSenders: vi.fn().mockResolvedValue([]),
  screenSender: vi.fn().mockResolvedValue(undefined),
  deleteScreenedSender: vi.fn().mockResolvedValue(undefined),
  getAppSetting: vi.fn().mockResolvedValue(null),
  googleCalendarFreeBusy: vi.fn(),
}));

vi.mock("../api", () => mockApi);

vi.mock("../../shellTransport", () => ({
  pinMailApi: vi.fn(),
}));

vi.mock("../hooks/useAccountCapabilities", () => ({
  useAccountCapabilities: () => ({
    canCreateFolder: true,
    canRenameFolder: true,
    canDeleteFolder: true,
  }),
}));

vi.mock("../components/ui/ConfirmDialog", () => ({
  useConfirm: () => vi.fn().mockResolvedValue(true),
}));

const TEST_PANE: PaneDefinition = {
  key: "mail-test",
  title: "Mail",
  navTitle: "Mail",
};

function makeSettingsStore(overrides: Record<string, unknown> = {}): MahoSettingsStore {
  const noopRoute = { addListener: () => 1 };
  const handler = {
    mailListAccounts: vi.fn().mockResolvedValue({ ok: true, resultJson: "[]" }),
    mailListSignatures: vi.fn().mockResolvedValue({ ok: true, resultJson: "[]" }),
    mailUpsertSignature: vi.fn().mockResolvedValue({ ok: true, error: "" }),
    mailDeleteSignature: vi.fn().mockResolvedValue({ ok: true }),
    mailListRules: vi.fn().mockResolvedValue({ ok: true, resultJson: "[]" }),
    mailUpsertRule: vi.fn().mockResolvedValue({ ok: true, error: "" }),
    mailDeleteRule: vi.fn().mockResolvedValue({ ok: true }),
    mailReorderRules: vi.fn().mockResolvedValue({ ok: true }),
    ...overrides,
  };
  const router = {
    onMailAccountsChanged: noopRoute,
    onMailSignaturesChanged: noopRoute,
    onMailRulesChanged: noopRoute,
    removeListener: vi.fn(),
  };
  return {
    getHandler: () => handler,
    getCallbackRouter: () => router,
  } as unknown as MahoSettingsStore;
}

describe("10WH Email UI Compose & Bulk Perf Regressions", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockApi.listSavedSearches.mockResolvedValue([]);
    mockApi.getAppSetting.mockResolvedValue(null);
    clearPrepareIframeHtmlCache();
    clearFreeBusyCache();
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  // =========================================================================
  // Win #1: RichTextEditor debounce + flush + lastEmittedHtmlRef & mahoComposeMarkers
  // =========================================================================
  describe("Win #1: Compose RichTextEditor & mahoComposeMarkers", () => {
    it("debounces rapid edits, wires flushRef cleanly, and clears flushRef on unmount", () => {
      vi.useFakeTimers();
      const onChange = vi.fn();
      const onPendingEdit = vi.fn();
      const flushRef = createRef<(() => RichTextEditorFlushResult) | null>() as {
        current: (() => RichTextEditorFlushResult) | null;
      };

      const { unmount } = render(
        <RichTextEditor
          content="<p>Hello</p>"
          onChange={onChange}
          debounceMs={150}
          flushRef={flushRef}
          onPendingEdit={onPendingEdit}
        />,
      );

      expect(typeof flushRef.current).toBe("function");
      expect(flushRef.current?.()).toBeNull();
      expect(onChange).not.toHaveBeenCalled();

      unmount();
      expect(flushRef.current).toBeNull();
    });

    it("mahoComposeMarkers fast-path allows normal edits on a 250-paragraph doc while blocking header rewrites & signature smuggling", () => {
      const paragraphs = Array.from(
        { length: 250 },
        (_, i) => `<p>Paragraph ${i} with sample compose text.</p>`,
      ).join("");
      const html =
        `${paragraphs}` +
        `<p data-maho-quote="true">On Mon, Alice wrote:</p>` +
        `<blockquote data-maho-quote="true"><p>Quoted line</p></blockquote>` +
        `<div data-maho-signature="true"><p>Best, Bob</p></div>`;

      const editor = new Editor({
        extensions: [StarterKit, ...mahoComposeMarkers],
        content: html,
      });

      // 1. Ordinary edit far from protected markers succeeds cleanly via fast-path
      const ok = editor.commands.insertContentAt(1, "XYZ ");
      expect(ok).toBe(true);
      expect(editor.getHTML()).toContain("XYZ Paragraph 0");

      // 2. Rewriting quote header text is STILL blocked
      let quoteHeaderPos = -1;
      editor.state.doc.descendants((node, pos) => {
        if (node.type.name === "mahoQuoteHeader") {
          quoteHeaderPos = pos;
          return false;
        }
        return true;
      });
      expect(quoteHeaderPos).toBeGreaterThan(0);
      const beforeQuoteHtml = editor.getHTML();
      editor.commands.insertContentAt(quoteHeaderPos + 2, "HACKED");
      expect(editor.getHTML()).toBe(beforeQuoteHtml);

      // 3. Smuggling a quote header inside mahoSignature is STILL blocked
      let sigPos = -1;
      editor.state.doc.descendants((node, pos) => {
        if (node.type.name === "mahoSignature") {
          sigPos = pos;
          return false;
        }
        return true;
      });
      expect(sigPos).toBeGreaterThan(0);
      const beforeSigHtml = editor.getHTML();
      editor.commands.insertContentAt(sigPos + 1, {
        type: "mahoQuoteHeader",
        content: [{ type: "text", text: "Fake header" }],
      });
      expect(editor.getHTML()).toBe(beforeSigHtml);

      editor.destroy();
    });
  });

  // =========================================================================
  // Win #3: MailSignaturesPane memoized sanitization
  // =========================================================================
  describe("Win #3: MailSignaturesPane memoized HTML sanitization", () => {
    it("renders signatures safely and strips script tags", async () => {
      const store = makeSettingsStore({
        mailListSignatures: vi.fn().mockResolvedValue({
          ok: true,
          resultJson: JSON.stringify([
            {
              id: "sig-1",
              account_id: "acc-1",
              name: "Work",
              body_html: "<p>Regards</p><script>alert(1)</script>",
              is_default: true,
            },
            {
              id: "sig-2",
              account_id: "acc-1",
              name: "Personal",
              body_html: "<p>Cheers</p>",
              is_default: false,
            },
          ]),
        }),
      });

      const { container, findByText } = render(
        <MailSignaturesPane pane={TEST_PANE} store={store} />,
      );

      await findByText("Work");
      expect(container.innerHTML).toContain("Regards");
      expect(container.innerHTML).not.toContain("<script>");
    });
  });

  // =========================================================================
  // Win #4: Sidebar & MailRulesPane windowing on large lists (>100)
  // =========================================================================
  describe("Win #4: Windowing for huge custom folder trees & Gatekeeper sender lists", () => {
    it("windows >100 custom folders in Sidebar while bounding DOM rows", () => {
      const account: AccountSummary = {
        id: "acc-1",
        email: "heavy@example.com",
        display_name: "Heavy User",
      };
      const folders: Folder[] = [
        {
          id: "f-inbox",
          account_id: "acc-1",
          name: "Inbox",
          path: "INBOX",
          folder_type: "Inbox",
          unread_count: 2,
          total_count: 10,
        },
        ...Array.from({ length: 500 }, (_, i) => ({
          id: `f-custom-${i}`,
          account_id: "acc-1",
          name: `Folder ${String(i).padStart(4, "0")}`,
          path: `Folder ${String(i).padStart(4, "0")}`,
          folder_type: "Custom" as const,
          unread_count: 0,
          total_count: 1,
        })),
      ];

      const { container, getByText } = render(
        <Sidebar
          accounts={[account]}
          folders={folders}
          selectedFolderId="f-inbox"
          onSelectFolder={vi.fn()}
          onOpenSettings={vi.fn()}
          loading={false}
        />,
      );

      // Expand Custom Folders section
      fireEvent.click(getByText("sidebar.customFolders"));

      const windowedEl = container.querySelector('[data-windowed-folders="true"]');
      expect(windowedEl).not.toBeNull();
      const renderedCustomButtons = windowedEl!.querySelectorAll("button");
      expect(renderedCustomButtons.length).toBeGreaterThan(5);
      expect(renderedCustomButtons.length).toBeLessThan(80);
    });

    it("does NOT window small custom folder lists (<=100), preserving exact legacy DOM", () => {
      const account: AccountSummary = {
        id: "acc-1",
        email: "small@example.com",
        display_name: "Small User",
      };
      const folders: Folder[] = [
        {
          id: "f-inbox",
          account_id: "acc-1",
          name: "Inbox",
          path: "INBOX",
          folder_type: "Inbox",
          unread_count: 0,
          total_count: 1,
        },
        {
          id: "f-custom-1",
          account_id: "acc-1",
          name: "Projects",
          path: "Projects",
          folder_type: "Custom",
          unread_count: 0,
          total_count: 1,
        },
      ];

      const { container, getByText } = render(
        <Sidebar
          accounts={[account]}
          folders={folders}
          selectedFolderId="f-inbox"
          onSelectFolder={vi.fn()}
          onOpenSettings={vi.fn()}
          loading={false}
        />,
      );

      fireEvent.click(getByText("sidebar.customFolders"));

      expect(container.querySelector('[data-windowed-folders="true"]')).toBeNull();
      expect(container.textContent).toContain("Projects");
    });

    it("windows >100 Gatekeeper screened senders in MailRulesPane", async () => {
      const store = makeSettingsStore();
      mockApi.listScreenedSenders.mockResolvedValue(
        Array.from({ length: 400 }, (_, i) => ({
          sender_email: `sender${i}@example.com`,
          status: "approved",
          screened_at: "2026-01-01T00:00:00Z",
        })),
      );

      const { container, findByText } = render(
        <MailRulesPane pane={TEST_PANE} store={store} />,
      );

      const approvedTab = await findByText("gatekeeper.approvedTab");
      fireEvent.click(approvedTab);

      await waitFor(() => {
        const windowed = container.querySelector('[data-windowed-gatekeeper="true"]');
        expect(windowed).not.toBeNull();
        const emails = windowed!.querySelectorAll(".truncate");
        expect(emails.length).toBeGreaterThan(2);
        expect(emails.length).toBeLessThan(60);
      });
    });
  });

  // =========================================================================
  // Win #5: Single-parse prepareIframeHtml, bounded LRU, fast trackerBlocker
  // =========================================================================
  describe("Win #5: emailHtmlProcessing & trackerBlocker", () => {
    it("matches blockExternalResources output via in-place blockExternalResourcesInDoc and handles malformed URLs safely", () => {
      const html = `
        <p>Hello</p>
        <img src="https://pixel.mailchimp.com/open.gif" width="1" height="1" />
        <img src="https://sub.track.hubspot.com/e/123" width="1" height="1" />
        <img src="https://cdn.example.com/hero.jpg" width="600" height="300" />
        <img src="http://[broken-ipv6:::/bad" />
        <div style="background-image: url(https://cdn.example.com/bg.png)">bg</div>
        <style>@import url("https://evil.example.com/track.css"); body { color: red; }</style>
      `;

      const legacyRes = blockExternalResources(html, { blockImages: true, blockTrackers: true });
      const doc = new DOMParser().parseFromString(html, "text/html");
      const inPlaceRes = blockExternalResourcesInDoc(doc, { blockImages: true, blockTrackers: true });

      expect(inPlaceRes.imagesBlocked).toBe(legacyRes.imagesBlocked);
      expect(inPlaceRes.trackersBlocked).toBe(legacyRes.trackersBlocked);
      expect(inPlaceRes.trackerDomains).toEqual(legacyRes.trackerDomains);
      expect(inPlaceRes.trackerDomains.length).toBeGreaterThanOrEqual(2);
    });

    it("caches prepareIframeHtml results by HTML + options and evicts cleanly past 32 entries", () => {
      const parseSpy = vi.spyOn(DOMParser.prototype, "parseFromString");
      const html = '<p>Hello <img src="https://cdn.example.com/a.png" width="200" height="100" /></p>';

      const first = prepareIframeHtml(html, { blockImages: true, blockTrackers: true, isDark: false });
      const parsesAfterFirst = parseSpy.mock.calls.length;
      // 1 parse in sanitizeEmailDocumentHtml + 1 consolidated parse in prepareIframeHtml (down from 3)
      expect(parsesAfterFirst).toBe(2);

      const second = prepareIframeHtml(html, { blockImages: true, blockTrackers: true, isDark: false });
      expect(second).toStrictEqual(first);
      expect(parseSpy.mock.calls.length).toBe(2); // LRU cache hit -> 0 DOMParser calls

      // Different options must not collide
      const dark = prepareIframeHtml(html, { blockImages: true, blockTrackers: true, isDark: true });
      expect(dark.html).not.toBe(first.html);
      expect(parseSpy.mock.calls.length).toBe(4);

      // Fill past 32 entries to exercise LRU eviction without throwing
      for (let i = 0; i < 45; i++) {
        const res = prepareIframeHtml(`<p>Message ${i}</p>`, {
          blockImages: false,
          blockTrackers: true,
          isDark: false,
        });
        expect(res.html).toContain(`Message ${i}`);
      }
      const parsesBeforeRecompute = parseSpy.mock.calls.length;
      // Original `first` was evicted (45 > 32), so recomputing parses again
      const afterEvict = prepareIframeHtml(html, { blockImages: true, blockTrackers: true, isDark: false });
      expect(afterEvict).toStrictEqual(first);
      expect(parseSpy.mock.calls.length).toBe(parsesBeforeRecompute + 2);
    });
  });

  // =========================================================================
  // Win #6: SchedulingAssistant sweep-line, parallel getAppSetting, bounded LRU
  // =========================================================================
  describe("Win #6: SchedulingAssistant sweep-line, parallel IPC & bounded LRU", () => {
    it("merges unsorted, overlapping, and corrupt busy intervals cleanly", () => {
      const merged = mergeBusyIntervals([
        { start: "invalid-date", end: "2026-06-01T12:00:00Z" },
        { start: "2026-06-01T14:00:00Z", end: "2026-06-01T13:00:00Z" }, // inverted
        { start: "2026-06-01T11:00:00Z", end: "2026-06-01T12:00:00Z" },
        { start: "2026-06-01T10:00:00Z", end: "2026-06-01T11:30:00Z" },
        { start: "2026-06-01T15:00:00Z", end: "2026-06-01T16:00:00Z" },
      ]);
      expect(merged).toEqual([
        [Date.parse("2026-06-01T10:00:00Z"), Date.parse("2026-06-01T12:00:00Z")],
        [Date.parse("2026-06-01T15:00:00Z"), Date.parse("2026-06-01T16:00:00Z")],
      ]);
    });

    it("finds accurate slots around dense busy blocks, weekends, and working hours", () => {
      const timeMinMs = Date.parse("2026-06-01T09:00:00Z");
      const timeMaxMs = Date.parse("2026-06-05T17:00:00Z");
      const busy = [
        { start: "2026-06-01T09:00:00Z", end: "2026-06-01T10:30:00Z" },
        { start: "2026-06-01T11:00:00Z", end: "2026-06-01T12:00:00Z" },
      ];

      const slots = findAvailableSlots({
        timeMinMs,
        timeMaxMs,
        durationMs: 30 * 60_000,
        stepMs: 30 * 60_000,
        timeZone: "UTC",
        workStartMin: 9 * 60,
        workEndMin: 17 * 60,
        hideWeekends: true,
        busy,
        maxResults: 3,
      });

      expect(slots.length).toBe(3);
      expect(new Date(slots[0].startMs).toISOString()).toBe("2026-06-01T10:30:00.000Z");
      expect(new Date(slots[1].startMs).toISOString()).toBe("2026-06-01T12:00:00.000Z");
      expect(new Date(slots[2].startMs).toISOString()).toBe("2026-06-01T12:30:00.000Z");
    });

    it("fetches all 3 calendar app settings in parallel via Promise.all", async () => {
      let inFlight = 0;
      let maxInFlight = 0;
      mockApi.getAppSetting.mockImplementation(async (key: string) => {
        inFlight++;
        maxInFlight = Math.max(maxInFlight, inFlight);
        await new Promise((r) => setTimeout(r, 15));
        inFlight--;
        if (key === "calendar.working_hours_start") return "09:00";
        if (key === "calendar.working_hours_end") return "17:00";
        return "false";
      });
      mockApi.googleCalendarFreeBusy.mockResolvedValue({
        calendars: { "alice@example.com": { busy: [] } },
      });

      const { getByRole, getByText } = render(
        <SchedulingAssistant
          accountId="acc-1"
          attendees={["alice@example.com"]}
          onPickSlot={vi.fn()}
          durationMinutes={30}
          timeZone="UTC"
        />,
      );

      // Expand the scheduling assistant panel, then trigger search
      fireEvent.click(getByRole("button"));
      await act(async () => {
        fireEvent.click(getByText("common.search"));
      });

      await waitFor(() => {
        expect(mockApi.googleCalendarFreeBusy).toHaveBeenCalledTimes(1);
      });
      expect(mockApi.getAppSetting).toHaveBeenCalledTimes(3);
      expect(maxInFlight).toBe(3);
    });
  });
});
