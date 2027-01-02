import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

// Bootstrap jsdom when invoked directly via `bun test` outside Vitest's jsdom environment.
if (typeof globalThis.document === "undefined") {
  const { JSDOM } = await import("jsdom");
  const dom = new JSDOM("<!doctype html><html><body></body></html>", { url: "http://localhost/" });
  const globals = globalThis as unknown as Record<string, unknown>;
  const domWindow = dom.window as unknown as Record<string, unknown>;
  globals.window = dom.window;
  globals.document = dom.window.document;
  for (const key of Object.getOwnPropertyNames(dom.window)) {
    if (key in globals) continue;
    const value = domWindow[key];
    globals[key] = typeof value === "function" ? value.bind(dom.window) : value;
  }
  globals.navigator = dom.window.navigator;
  globals.PointerEvent = dom.window.MouseEvent;
  globals.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  };
}

const { act, cleanup, fireEvent, render, screen } = await import("@testing-library/react");
await import("@testing-library/jest-dom/vitest");

const {
  ENTER_DELIVERY_ACK_TIMEOUT_MS,
  ENTER_DELIVERY_WARNING_TEXT,
  isSubmitInputPayload,
  RemoteTerminal,
} = await import("./RemoteTerminal");
const { parseSimpleInputAck } = await import("../lib/terminalProtocol");

class MockSocket {
  static readonly OPEN = 1;
  static latest: MockSocket;
  url?: string;
  readyState = 1;
  binaryType = "";
  send = vi.fn();
  close = vi.fn();
  onopen: ((event?: unknown) => void) | null = null;
  onmessage: ((event: { data: unknown }) => void) | null = null;
  onerror: ((event?: unknown) => void) | null = null;
  onclose: ((event?: unknown) => void) | null = null;

  constructor(url?: string) {
    this.url = url;
    MockSocket.latest = this;
  }
}

const CURSOR = { x: 2, y: 0, visible: true, blinking: false, wideTail: false, visualStyle: "block" };

function deliver(frame: Record<string, unknown>) {
  act(() => {
    MockSocket.latest.onmessage?.({ data: JSON.stringify(frame) });
  });
}

function establishSimpleReady() {
  act(() => {
    MockSocket.latest.onopen?.();
    MockSocket.latest.onmessage?.({
      data: JSON.stringify({ type: "grid", cols: 80, rows: 20, cursor: CURSOR, lines: [] }),
    });
  });
  MockSocket.latest.send.mockClear();
}

function establishSequencedReady() {
  act(() => {
    MockSocket.latest.onopen?.();
    MockSocket.latest.onmessage?.({
      data: JSON.stringify({
        type: "remoteStatus",
        state: "connected",
        generation: "0",
        capabilities: ["inputAckV1"],
        ptyIncarnation: "inc-1",
        inputEpoch: 1,
      }),
    });
    MockSocket.latest.onmessage?.({
      data: JSON.stringify({ type: "grid", cols: 80, rows: 20, cursor: CURSOR, lines: [] }),
    });
  });
  MockSocket.latest.send.mockClear();
}

function grid() {
  return screen.getByTestId("remote-terminal-grid");
}

function warning() {
  return screen.queryByTestId("remote-terminal-enter-delivery-warning");
}

describe("instant remote Enter delivery verification", () => {
  let prevWebSocket: typeof globalThis.WebSocket;
  let prevMatchMedia: typeof globalThis.matchMedia;
  let prevResizeObserver: typeof globalThis.ResizeObserver;

  beforeEach(() => {
    vi.useFakeTimers();
    prevWebSocket = globalThis.WebSocket;
    prevMatchMedia = globalThis.matchMedia;
    prevResizeObserver = globalThis.ResizeObserver;
    (globalThis as unknown as Record<string, unknown>).WebSocket = MockSocket;
    (globalThis as unknown as Record<string, unknown>).matchMedia = vi.fn(() => ({ matches: true }));
    (globalThis as unknown as Record<string, unknown>).ResizeObserver = class {
      observe() {}
      unobserve() {}
      disconnect() {}
    };
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      const cell = this.hasAttribute("data-terminal-cell-measure");
      return { width: cell ? 10 : 800, height: cell ? 20 : 400 } as DOMRect;
    });
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.restoreAllMocks();
    globalThis.WebSocket = prevWebSocket;
    globalThis.matchMedia = prevMatchMedia;
    globalThis.ResizeObserver = prevResizeObserver;
  });

  it("parses additive simple inputAck frames and ignores unknown extra fields", () => {
    expect(parseSimpleInputAck({ type: "inputAck", inputSeq: 1 })).toEqual({ type: "inputAck", inputSeq: 1 });
    expect(parseSimpleInputAck({ type: "inputAck", inputSeq: 42, futureMeta: "ok", latencyMs: 3 })).toEqual({
      type: "inputAck",
      inputSeq: 42,
    });
    expect(parseSimpleInputAck({ type: "inputAck", inputSeq: 0 })).toBeNull();
    expect(parseSimpleInputAck({ type: "inputAck", inputSeq: -1 })).toBeNull();
    expect(parseSimpleInputAck({ type: "inputAck", inputSeq: "1" })).toBeNull();
    expect(parseSimpleInputAck({ type: "pong", inputSeq: 1 })).toBeNull();
  });

  it("classifies submit payloads while excluding plain typing and bracketed paste", () => {
    expect(isSubmitInputPayload("\r")).toBe(true);
    expect(isSubmitInputPayload("\n")).toBe(true);
    expect(isSubmitInputPayload("git status\r")).toBe(true);
    expect(isSubmitInputPayload("ls")).toBe(false);
    expect(isSubmitInputPayload("")).toBe(false);
    expect(isSubmitInputPayload("\x1b[200~line1\nline2\x1b[201~")).toBe(false);
  });

  it("confirms Enter silently via inputAckV1 committedSeq and emits no false warning on immediate disconnect", () => {
    render(<RemoteTerminal sessionId="enter-seq" token="token-a" />);
    establishSequencedReady();

    fireEvent.keyDown(grid(), { key: "Enter" });
    const sent = JSON.parse(MockSocket.latest.send.mock.calls[0][0] as string);
    expect(sent.type).toBe("remoteWrite");
    expect(sent.inputSeq).toBe(1);

    // Accepted alone does not confirm yet; committedSeq confirms delivery.
    deliver({
      type: "inputAck",
      clientInstanceId: sent.clientInstanceId,
      ptyIncarnation: "inc-1",
      inputEpoch: 1,
      acceptedSeq: 1,
      committedSeq: 1,
    });

    // Even if the socket disconnects right after the command ran (e.g. `exit` or transient drop),
    // no false-positive warning is surfaced.
    act(() => MockSocket.latest.onclose?.());
    act(() => { vi.advanceTimersByTime(ENTER_DELIVERY_ACK_TIMEOUT_MS + 100); });
    expect(warning()).toBeNull();
  });

  it("confirms Enter silently via additive simple inputAck only once matching monotonic inputSeq arrives", () => {
    render(<RemoteTerminal sessionId="enter-simple" token="token-a" />);
    establishSimpleReady();

    // Seq 1: non-submit typing; Seq 2: Enter submit.
    fireEvent.keyDown(grid(), { key: "a" });
    fireEvent.keyDown(grid(), { key: "Enter" });

    // Ack for seq 1 must NOT prematurely settle Enter (seq 2).
    deliver({ type: "inputAck", inputSeq: 1, futureField: true });
    act(() => { vi.advanceTimersByTime(ENTER_DELIVERY_ACK_TIMEOUT_MS - 1); });
    expect(warning()).toBeNull();

    // Ack for seq 2 settles silently before the 250ms deadline.
    deliver({ type: "inputAck", inputSeq: 2, serverTag: "v2" });
    act(() => { vi.advanceTimersByTime(500); });
    expect(warning()).toBeNull();

    // Disconnecting after confirmation stays silent.
    act(() => MockSocket.latest.onclose?.());
    expect(warning()).toBeNull();
  });

  it("confirms Enter silently when a post-send PTY output delta arrives from an older server without inputAck", () => {
    render(<RemoteTerminal sessionId="enter-delta" token="token-a" />);
    establishSimpleReady();

    fireEvent.keyDown(grid(), { key: "Enter" });
    act(() => { vi.advanceTimersByTime(40); });

    // Post-send PTY output delta confirms delivery immediately.
    deliver({
      type: "gridDiff",
      cols: 80,
      rows: 20,
      cursor: { ...CURSOR, y: 1 },
      lines: [{ index: 0, runs: [{ text: "$ ", fg: null, bg: null, attrs: 0 }] }],
    });

    act(() => { vi.advanceTimersByTime(ENTER_DELIVERY_ACK_TIMEOUT_MS + 50); });
    expect(warning()).toBeNull();

    // Disconnect after output delta must NOT emit a false warning.
    act(() => MockSocket.latest.onclose?.());
    expect(warning()).toBeNull();
  });

  it("surfaces the delivery warning at exactly 250ms when neither inputAck nor output arrives", () => {
    render(<RemoteTerminal sessionId="enter-timeout" token="token-a" />);
    establishSimpleReady();

    fireEvent.keyDown(grid(), { key: "Enter" });

    act(() => { vi.advanceTimersByTime(ENTER_DELIVERY_ACK_TIMEOUT_MS - 1); });
    expect(warning()).toBeNull();

    act(() => { vi.advanceTimersByTime(1); });
    const alert = warning();
    expect(alert).not.toBeNull();
    expect(alert).toHaveAttribute("role", "alert");
    expect(alert).toHaveTextContent(ENTER_DELIVERY_WARNING_TEXT);

    // Late matching ack clears the warning automatically.
    deliver({ type: "inputAck", inputSeq: 1 });
    expect(warning()).toBeNull();
  });

  it("surfaces the delivery warning immediately when the WebSocket drops before inputAck arrives", () => {
    render(<RemoteTerminal sessionId="enter-drop" token="token-a" />);
    establishSimpleReady();

    fireEvent.keyDown(grid(), { key: "Enter" });
    act(() => { vi.advanceTimersByTime(30); });
    expect(warning()).toBeNull();

    // Socket drops before ack or output arrives -> immediate warning.
    act(() => MockSocket.latest.onclose?.());
    expect(warning()).toHaveTextContent(ENTER_DELIVERY_WARNING_TEXT);

    // Explicit Dismiss clears it.
    fireEvent.click(screen.getByTestId("remote-terminal-dismiss-enter-warning"));
    expect(warning()).toBeNull();
  });

  it("arms Enter delivery verification for MobileKeyDock Enter and Line-mode submit", () => {
    render(<RemoteTerminal sessionId="enter-dock" token="token-a" showKeyDock />);
    establishSimpleReady();

    // MobileKeyDock Enter button.
    fireEvent.click(screen.getByRole("button", { name: "Enter" }));
    act(() => { vi.advanceTimersByTime(ENTER_DELIVERY_ACK_TIMEOUT_MS); });
    expect(warning()).toHaveTextContent(ENTER_DELIVERY_WARNING_TEXT);

    // Switch to Line mode and submit a command; confirmation settles it cleanly.
    fireEvent.click(screen.getByTestId("remote-terminal-input-mode-toggle"));
    fireEvent.change(screen.getByTestId("remote-terminal-line-input"), { target: { value: "pwd" } });
    fireEvent.click(screen.getByTestId("remote-terminal-line-send"));
    expect(warning()).toBeNull();

    deliver({ type: "inputAck", inputSeq: 2 });
    act(() => { vi.advanceTimersByTime(ENTER_DELIVERY_ACK_TIMEOUT_MS + 50); });
    expect(warning()).toBeNull();
  });

  it("does not arm the Enter delivery warning for non-submit keystrokes or bracketed paste", () => {
    render(<RemoteTerminal sessionId="non-submit" token="token-a" />);
    establishSimpleReady();

    fireEvent.keyDown(grid(), { key: "l" });
    fireEvent.keyDown(grid(), { key: "s" });
    fireEvent.paste(grid(), { clipboardData: { getData: () => "line1\nline2" } });

    act(() => { vi.advanceTimersByTime(500); });
    expect(warning()).toBeNull();

    act(() => MockSocket.latest.onclose?.());
    expect(warning()).toBeNull();
  });

  it("clears pending timer and warning cleanly on session switch", () => {
    const view = render(<RemoteTerminal sessionId="sess-1" token="token-a" />);
    establishSimpleReady();

    fireEvent.keyDown(grid(), { key: "Enter" });
    act(() => { vi.advanceTimersByTime(ENTER_DELIVERY_ACK_TIMEOUT_MS); });
    expect(warning()).toHaveTextContent(ENTER_DELIVERY_WARNING_TEXT);

    view.rerender(<RemoteTerminal sessionId="sess-2" token="token-a" />);
    expect(warning()).toBeNull();
  });
});
