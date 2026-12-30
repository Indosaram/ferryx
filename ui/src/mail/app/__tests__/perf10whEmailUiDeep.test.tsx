import { createRef } from "react";
import { render, screen, fireEvent, act } from "@testing-library/react";
import { describe, expect, it, vi, beforeEach, afterEach } from "vitest";
import {
  ConversationThread,
  MAX_AUTO_EXPAND_UNREAD,
} from "../components/layout/ConversationThread";
import { toRbcEvent, formatEventRange } from "../components/calendar/CalendarGrid";
import { base64ToUint8Array, uint8ArrayToBase64 } from "../utils/base64";
import type { CalendarEvent, EmailDetail, EmailSummary } from "../types";

const mockGetEmail = vi.fn<(id: string) => Promise<EmailDetail>>();
vi.mock("../api", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../api")>();
  return {
    ...actual,
    getEmail: (id: string) => mockGetEmail(id),
  };
});

vi.mock("../components/layout/EmailBodyView", () => ({
  EmailBodyView: ({ emailDetail }: { emailDetail: EmailDetail }) => (
    <div data-testid={`body-${emailDetail.email.id}`}>{emailDetail.email.body_text}</div>
  ),
}));

function makeSummary(index: number, overrides: Partial<EmailSummary> = {}): EmailSummary {
  const iso = new Date(Date.UTC(2026, 11, 1, 10, index)).toISOString();
  return {
    id: `msg-${index}`,
    account_id: "acc-1",
    folder_id: "INBOX",
    uid: index,
    thread_id: "thread-200",
    from_name: `Sender ${index}`,
    from_address: `sender${index}@example.com`,
    subject: "Huge unread thread",
    snippet: `Snippet ${index}`,
    date: iso,
    is_read: false,
    is_starred: false,
    has_attachments: false,
    ...overrides,
  } as EmailSummary;
}

describe("10WH Wave 2 Email UI Deep regressions", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockGetEmail.mockImplementation(async (id: string) => ({
      email: {
        id,
        account_id: "acc-1",
        folder_id: "INBOX",
        uid: 1,
        from_address: "a@example.com",
        subject: "Huge unread thread",
        body_text: `Body for ${id}`,
        date: new Date().toISOString(),
        is_read: false,
        is_starred: false,
        has_attachments: false,
      },
      attachments: [],
    }) as unknown as EmailDetail);
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("caps auto-expanded unread messages on a 200-unread thread and expands all on click", async () => {
    const threadEmails = Array.from({ length: 200 }, (_, i) => makeSummary(i));
    const latestId = threadEmails[199].id;

    await act(async () => {
      render(
        <ConversationThread
          threadEmails={threadEmails}
          selectedEmailId={latestId}
          selectedDetail={null}
        />,
      );
    });

    const expandedButtons = screen
      .getAllByRole("button")
      .filter((btn) => btn.getAttribute("aria-expanded") === "true");
    // Latest (selected) + MAX_AUTO_EXPAND_UNREAD older unread messages.
    expect(expandedButtons.length).toBe(1 + MAX_AUTO_EXPAND_UNREAD);

    const expandAll = screen.getByRole("button", { name: /expand.*194.*unread/i });
    expect(expandAll).toBeInTheDocument();

    await act(async () => {
      fireEvent.click(expandAll);
    });

    const afterExpandedButtons = screen
      .getAllByRole("button")
      .filter((btn) => btn.getAttribute("aria-expanded") === "true");
    expect(afterExpandedButtons.length).toBe(200);
  });

  it("round-trips a 1 MB binary attachment through chunked uint8ArrayToBase64", () => {
    const bytes = new Uint8Array(1024 * 1024);
    for (let i = 0; i < bytes.length; i += 1) {
      bytes[i] = (i * 31) & 0xff;
    }
    const encoded = uint8ArrayToBase64(bytes);
    const decoded = base64ToUint8Array(encoded);
    expect(decoded.length).toBe(bytes.length);
    // Spot-check start, chunk boundary (32 KB), middle, and end.
    for (const idx of [0, 1, 32767, 32768, 32769, 524288, bytes.length - 1]) {
      expect(decoded[idx]).toBe(bytes[idx]);
    }
  });

  it("preserves exact wall-clock dates on toRbcEvent local-TZ fast path and formats ranges consistently", () => {
    const localTz = Intl.DateTimeFormat().resolvedOptions().timeZone;
    const ev = {
      id: "ev-1",
      account_id: "acc-1",
      summary: "Perf Review",
      dtstart: "2026-12-30T10:00:00.000Z",
      dtend: "2026-12-30T11:30:00.000Z",
      all_day: false,
    } as CalendarEvent;

    const rbc = toRbcEvent(ev, localTz);
    expect((rbc.start as Date).getTime()).toBe(new Date(ev.dtstart).getTime());
    expect((rbc.end as Date).getTime()).toBe(new Date(ev.dtend!).getTime());

    const first = formatEventRange(ev, localTz);
    const second = formatEventRange(ev, localTz);
    expect(first).toBe(second);
    expect(first.length).toBeGreaterThan(0);
  });

  it("supports imperative ref.flush() in RichTextEditor for synchronous send/save", async () => {
    vi.useFakeTimers();
    let triggerUpdate: (() => void) | null = null;
    let triggerBlur: (() => void) | null = null;
    let html = "<p>initial</p>";
    let text = "initial";
    const mockEd = {
      getHTML: vi.fn(() => html),
      getText: vi.fn(() => text),
      commands: { setContent: vi.fn(), focus: vi.fn() },
      chain: vi.fn(() => ({ focus: vi.fn(() => ({})) })),
      isActive: vi.fn(() => false),
      getAttributes: vi.fn(() => ({})),
    };

    vi.doMock("@tiptap/react", () => ({
      useEditor: (opts: { onUpdate?: () => void; onBlur?: () => void }) => {
        triggerUpdate = opts.onUpdate ?? null;
        triggerBlur = opts.onBlur ?? null;
        return mockEd;
      },
      EditorContent: () => <div data-testid="editor" />,
    }));

    const { RichTextEditor } = await import("../components/compose/RichTextEditor");
    const onChange = vi.fn();
    const ref = createRef<{ flush: () => { html: string; text: string } | null }>();
    render(<RichTextEditor ref={ref} content={html} onChange={onChange} />);

    html = "<p>typed fast</p>";
    text = "typed fast";
    act(() => {
      triggerUpdate?.();
    });
    // Debounced: not emitted yet.
    expect(onChange).not.toHaveBeenCalled();

    // Flush synchronously via ref (e.g. clicking Send within 150ms).
    let flushed: { html: string; text: string } | null = null;
    act(() => {
      flushed = ref.current?.flush() ?? null;
    });
    expect(flushed).toEqual({ html: "<p>typed fast</p>", text: "typed fast" });
    expect(onChange).toHaveBeenCalledTimes(1);

    // Trigger blur after clean state: no duplicate emit.
    act(() => {
      triggerBlur?.();
    });
    expect(onChange).toHaveBeenCalledTimes(1);

    // Trigger another update then flush on blur.
    html = "<p>blurred</p>";
    text = "blurred";
    act(() => {
      triggerUpdate?.();
      triggerBlur?.();
    });
    expect(onChange).toHaveBeenCalledTimes(2);
    expect(onChange).toHaveBeenLastCalledWith("<p>blurred</p>", "blurred");

    vi.doUnmock("@tiptap/react");
  });
});
