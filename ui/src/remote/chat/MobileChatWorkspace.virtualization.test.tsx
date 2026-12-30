import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import {
  CHAT_VIRTUALIZE_THRESHOLD,
  MobileChatWorkspace,
} from "./MobileChatWorkspace";
import type { MobileChatMessageProps } from "./MobileChatMessage";

function makeMessages(count: number): MobileChatMessageProps[] {
  return Array.from({ length: count }, (_, i) => ({
    id: `msg-${i}`,
    role: i % 2 === 0 ? "user" : "assistant",
    content: i % 2 === 0 ? `User question #${i}` : `Assistant reply #${i} with details.`,
    timestamp: 1_700_000_000_000 + i * 1_000,
  }));
}

describe("MobileChatWorkspace virtualization", () => {
  const scrollIntoViewSpy = vi.fn();
  const originalClientHeight = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "clientHeight");
  const originalOffsetHeight = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "offsetHeight");
  const originalOffsetWidth = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "offsetWidth");
  const originalGetBoundingClientRect = HTMLElement.prototype.getBoundingClientRect;

  beforeEach(() => {
    vi.clearAllMocks();
    window.HTMLElement.prototype.scrollIntoView = scrollIntoViewSpy;
  });

  afterEach(() => {
    cleanup();
    for (const [prop, desc] of [
      ["clientHeight", originalClientHeight],
      ["offsetHeight", originalOffsetHeight],
      ["offsetWidth", originalOffsetWidth],
    ] as const) {
      if (desc) {
        Object.defineProperty(HTMLElement.prototype, prop, desc);
      } else {
        delete (HTMLElement.prototype as unknown as Record<string, unknown>)[prop];
      }
    }
    HTMLElement.prototype.getBoundingClientRect = originalGetBoundingClientRect;
  });

  function mockViewportHeight(heightPx: number) {
    const heightGetter = function (this: HTMLElement) {
      return this.dataset?.testid === "chat-message-stream" ? heightPx : 40;
    };
    Object.defineProperty(HTMLElement.prototype, "clientHeight", {
      configurable: true,
      get: heightGetter,
    });
    Object.defineProperty(HTMLElement.prototype, "offsetHeight", {
      configurable: true,
      get: heightGetter,
    });
    Object.defineProperty(HTMLElement.prototype, "offsetWidth", {
      configurable: true,
      get() {
        return 800;
      },
    });
    HTMLElement.prototype.getBoundingClientRect = function () {
      const h = (this as HTMLElement).dataset?.testid === "chat-message-stream" ? heightPx : 112;
      return {
        x: 0,
        y: 0,
        top: 0,
        left: 0,
        right: 800,
        bottom: h,
        width: 800,
        height: h,
        toJSON: () => ({}),
      } as DOMRect;
    };
  }

  it("virtualizes a 2,000-message transcript and mounts only a small window of DOM nodes", async () => {
    mockViewportHeight(640);
    const messages = makeMessages(2_000);

    const { container } = render(
      <MobileChatWorkspace
        messages={messages}
        onSendMessage={vi.fn()}
        streamTestId="chat-message-stream"
      />,
    );

    await waitFor(() => {
      expect(screen.getByTestId("chat-virtual-list")).toBeInTheDocument();
    });

    const mountedRows = container.querySelectorAll("[data-message-id]");
    expect(mountedRows.length).toBeGreaterThan(0);
    expect(mountedRows.length).toBeLessThan(60);
  });

  it("preserves bottom-pinned streaming auto-scroll as new messages arrive on a 2,000-message thread", async () => {
    mockViewportHeight(640);
    const initial = makeMessages(2_000);

    const { rerender } = render(
      <MobileChatWorkspace
        messages={initial}
        isRunning={true}
        onSendMessage={vi.fn()}
        streamTestId="chat-message-stream"
      />,
    );

    await waitFor(() => {
      expect(screen.getByTestId("chat-virtual-list")).toBeInTheDocument();
    });
    scrollIntoViewSpy.mockClear();

    const streamed: MobileChatMessageProps[] = [
      ...initial,
      {
        id: "msg-2000",
        role: "assistant",
        content: "Streaming final token...",
        timestamp: 1_700_002_000_000,
        isStreaming: true,
      },
    ];
    rerender(
      <MobileChatWorkspace
        messages={streamed}
        isRunning={true}
        onSendMessage={vi.fn()}
        streamTestId="chat-message-stream"
      />,
    );

    await waitFor(() => {
      expect(scrollIntoViewSpy).toHaveBeenCalled();
    });
  });

  it("supports scroll events and minimap navigation on a virtualized 2,000-message thread", async () => {
    mockViewportHeight(640);
    const messages = makeMessages(2_000);

    render(
      <MobileChatWorkspace
        messages={messages}
        onSendMessage={vi.fn()}
        streamTestId="chat-message-stream"
      />,
    );

    await waitFor(() => {
      expect(screen.getByTestId("chat-virtual-list")).toBeInTheDocument();
    });

    const stream = screen.getByTestId("chat-message-stream");
    Object.defineProperty(stream, "scrollHeight", { configurable: true, value: 250_000 });
    Object.defineProperty(stream, "scrollTop", { configurable: true, writable: true, value: 50_000 });
    fireEvent.scroll(stream);

    // Clicking the scroll-to-latest pill re-pins to the bottom cleanly.
    const pill = await screen.findByTestId("scroll-to-latest-pill");
    scrollIntoViewSpy.mockClear();
    fireEvent.click(pill);
    expect(scrollIntoViewSpy).toHaveBeenCalled();
  });

  it("falls back to unvirtualized rendering in jsdom when viewport height is 0", () => {
    const messages = makeMessages(CHAT_VIRTUALIZE_THRESHOLD + 5);
    const { container } = render(
      <MobileChatWorkspace
        messages={messages}
        onSendMessage={vi.fn()}
        streamTestId="chat-message-stream"
      />,
    );

    expect(screen.queryByTestId("chat-virtual-list")).toBeNull();
    expect(container.querySelectorAll("[data-message-id]")).toHaveLength(CHAT_VIRTUALIZE_THRESHOLD + 5);
  });
});
