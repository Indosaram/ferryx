import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import { RemoteTerminal } from "./RemoteTerminal";

class Socket {
  static OPEN = 1;
  static latest: Socket;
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
    Socket.latest = this;
  }
}
const sink = () => screen.getByTestId("remote-terminal-input-sink") as HTMLTextAreaElement;
const grid = () => screen.getByTestId("remote-terminal-grid");
const touch = (y: number) => [{ clientX: 100, clientY: y }];
function pointerDown(pointerType: string) {
  const event = new Event("pointerdown", { bubbles: true, cancelable: true });
  Object.defineProperty(event, "pointerType", { value: pointerType });
  fireEvent(grid(), event);
  return event;
}
function frame(y: number) {
  act(() => Socket.latest.onmessage?.({ data: JSON.stringify({
    type: "grid", cols: 80, rows: 20,
    cursor: { x: 3, y, visible: true, blinking: false, wideTail: false, visualStyle: "block" },
    lines: [],
  }) } as MessageEvent));
}
function establishReady(y = 0) {
  act(() => {
    Socket.latest.onopen?.();
    Socket.latest.onmessage?.({ data: JSON.stringify({
      type: "grid", cols: 80, rows: 20,
      cursor: { x: 3, y, visible: true, blinking: false, wideTail: false, visualStyle: "block" },
      lines: [],
    }) } as MessageEvent);
  });
  Socket.latest.send.mockClear();
}

describe("mobile terminal input lifecycle", () => {
  let resize: ResizeObserverCallback;
  let height: number;
  beforeEach(() => {
    height = 400;
    vi.stubGlobal("WebSocket", Socket);
    vi.stubGlobal("matchMedia", vi.fn(() => ({ matches: true })));
    vi.stubGlobal("ResizeObserver", class {
      constructor(callback: ResizeObserverCallback) { resize = callback; }
      observe() {}
      disconnect() {}
    });
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      const cell = this.hasAttribute("data-terminal-cell-measure");
      return { width: cell ? 10 : 800, height: cell ? 20 : height } as DOMRect;
    });
  });
  afterEach(() => { cleanup(); vi.restoreAllMocks(); vi.unstubAllGlobals(); });

  it("does not summon the keyboard on mobile mount, socket open, or tab change", () => {
    const view = render(<RemoteTerminal sessionId="a" token="token-a" activeTabId="a" />);
    expect(document.activeElement).not.toBe(sink());
    act(() => Socket.latest.onopen?.());
    expect(document.activeElement).not.toBe(sink());
    view.rerender(<RemoteTerminal sessionId="a" token="token-a" activeTabId="b" />);
    expect(document.activeElement).not.toBe(sink());
  });

  it("scrolls to the bottom without focusing, including compatibility mouse events", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    sink().blur();
    pointerDown("touch");
    fireEvent.touchStart(grid(), { touches: touch(200) });
    expect(document.activeElement).not.toBe(sink());
    fireEvent.touchMove(grid(), { touches: touch(120) });
    fireEvent.touchEnd(grid(), { touches: [], changedTouches: touch(120) });
    frame(19); // Server returns the bottom viewport with the prompt cursor visible.
    fireEvent.mouseDown(grid());
    fireEvent.click(grid());
    expect(Socket.latest.send).toHaveBeenCalledWith(JSON.stringify({ type: "scroll", rows: 4 }));
    expect(document.activeElement).not.toBe(sink());
    expect(grid().style.touchAction).toBe("none");
  });

  it("focuses a completed prompt tap and keeps the same stationary sink through keyboard resize and cursor output", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    sink().blur();
    const input = sink();
    pointerDown("touch");
    fireEvent.touchStart(grid(), { touches: touch(200) });
    expect(document.activeElement).not.toBe(input);
    fireEvent.touchEnd(grid(), { touches: [], changedTouches: touch(200) });
    expect(document.activeElement).toBe(input);
    // Model the browser default focus transfer, which jsdom does not perform.
    if (fireEvent.mouseDown(grid())) grid().focus();
    fireEvent.click(grid());
    act(() => Socket.latest.onopen?.());
    const transform = input.style.transform;
    height = 200;
    act(() => resize([], {} as ResizeObserver));
    frame(9);
    expect(sink()).toBe(input);
    expect(document.activeElement).toBe(input);
    expect(input.style.transform).toBe(transform);
    expect(Number.parseFloat(input.style.fontSize)).toBeGreaterThanOrEqual(16);
  });

  it("cancels touch without focusing and flushes a fast scroll's throttled tail on release", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    sink().blur();
    vi.spyOn(Date, "now").mockReturnValue(1000);
    fireEvent.touchStart(grid(), { touches: touch(200) });
    fireEvent.touchMove(grid(), { touches: touch(160) });
    fireEvent.touchMove(grid(), { touches: touch(100) });
    fireEvent.touchEnd(grid(), { touches: [], changedTouches: touch(100) });
    expect(Socket.latest.send.mock.calls.map(([data]) => JSON.parse(data).rows)).toEqual([2, 3]);
    fireEvent.touchStart(grid(), { touches: touch(200) });
    fireEvent.touchCancel(grid());
    fireEvent.touchEnd(grid(), { touches: [], changedTouches: touch(200) });
    expect(document.activeElement).not.toBe(sink());
  });

  it.each(["insertFromComposition", "insertText"])("sends Hangul once when %s follows compositionend", (inputType) => {
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    establishReady();
    fireEvent.compositionStart(sink());
    fireEvent.input(sink(), { target: { value: "한" }, isComposing: true, inputType: "insertCompositionText" });
    expect(Socket.latest.send).not.toHaveBeenCalled();
    fireEvent.compositionEnd(sink(), { data: "한" });
    fireEvent.input(sink(), { target: { value: "한" }, data: "한", inputType });
    fireEvent.compositionStart(sink());
    fireEvent.input(sink(), { target: { value: "한" }, isComposing: true });
    fireEvent.compositionEnd(sink(), { data: "한" });
    expect(Socket.latest.send.mock.calls).toEqual([[new TextEncoder().encode("한")], [new TextEncoder().encode("한")]]);
  });

  it("does not emit canceled or blurred preedit as separated jamo", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    establishReady();
    fireEvent.compositionStart(sink());
    fireEvent.input(sink(), { target: { value: "ㅎ" }, isComposing: true });
    fireEvent.compositionEnd(sink(), { data: "" });
    expect(Socket.latest.send).not.toHaveBeenCalled();
    fireEvent.compositionStart(sink());
    fireEvent.input(sink(), { target: { value: "ㄱ" }, isComposing: true });
    fireEvent.blur(sink());
    expect(Socket.latest.send).not.toHaveBeenCalled();
  });

  it("honors native composing input even before compositionstart and lets sink printable keydown reach the IME", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    establishReady();
    expect(fireEvent.keyDown(sink(), { key: "g", code: "KeyG" })).toBe(true);
    expect(Socket.latest.send).not.toHaveBeenCalled();
    fireEvent.input(sink(), { target: { value: "ㅎ" }, isComposing: true, inputType: "insertCompositionText" });
    expect(Socket.latest.send).not.toHaveBeenCalled();
    fireEvent.compositionEnd(sink(), { data: "하" });
    expect(Socket.latest.send).toHaveBeenCalledWith(new TextEncoder().encode("하"));
  });

  // WKWebView's Korean IME (iOS/iPadOS) fires no composition events at all - it rewrites the sink
  // in place through plain input events whose isComposing is false (xtermjs/xterm.js#6084).
  it("holds the mutable Hangul tail of a composition-free IME instead of shipping lone jamo", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    establishReady();
    const input = sink();
    const rewrite = (value: string) => fireEvent.input(input, { target: { value }, inputType: "insertText" });

    rewrite("ㅎ");
    rewrite("하");
    rewrite("한");
    rewrite("한ㄱ"); // the next syllable began; 한 can still absorb this consonant
    rewrite("한그");
    rewrite("한글");
    expect(Socket.latest.send).not.toHaveBeenCalled();
    expect(screen.getByTestId("remote-terminal-preedit")).toHaveTextContent("한글");

    rewrite("한글 "); // a non-Hangul insertion settles the run
    expect(Socket.latest.send).toHaveBeenCalledTimes(1);
    expect(Socket.latest.send).toHaveBeenLastCalledWith(new TextEncoder().encode("한글 "));
    expect(sink()).toHaveValue("");
    expect(screen.queryByTestId("remote-terminal-preedit")).toBeNull();
  });

  it("commits a held Hangul run before the key that ends the line", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    establishReady();
    const input = sink();
    const rewrite = (value: string) => fireEvent.input(input, { target: { value }, inputType: "insertText" });

    rewrite("ㅁ");
    rewrite("모");
    rewrite("모바일");
    expect(Socket.latest.send).not.toHaveBeenCalled();

    fireEvent.keyDown(input, { key: "Enter" });
    expect(Socket.latest.send.mock.calls.map(([data]) => new TextDecoder().decode(data as Uint8Array)))
      .toEqual(["모바일", "\r"]);
    expect(sink()).toHaveValue("");
    expect(screen.queryByTestId("remote-terminal-preedit")).toBeNull();
  });

  it("lets Backspace edit a pending IME tail instead of deleting echoed terminal content", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    establishReady();
    const input = sink();
    fireEvent.input(input, { target: { value: "한" }, inputType: "insertText" });
    expect(Socket.latest.send).not.toHaveBeenCalled();

    fireEvent.keyDown(input, { key: "Backspace" });
    expect(Socket.latest.send).not.toHaveBeenCalled();
    fireEvent.input(input, { target: { value: "하" }, inputType: "deleteContentBackward" });
    fireEvent.input(input, { target: { value: "" }, inputType: "deleteContentBackward" });
    expect(Socket.latest.send).not.toHaveBeenCalled();

    fireEvent.keyDown(input, { key: "Backspace" });
    expect(Socket.latest.send).toHaveBeenCalledWith(new TextEncoder().encode("\u007f"));
  });

  it("keeps settled ASCII immediate and never forwards WebKit's U+00A0 space", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    establishReady();
    const input = sink();

    fireEvent.input(input, { target: { value: "l" }, inputType: "insertText" });
    expect(Socket.latest.send).toHaveBeenLastCalledWith(new TextEncoder().encode("l"));
    expect(input).toHaveValue("");

    fireEvent.input(input, { target: { value: "cd\u00a0" }, inputType: "insertText" });
    expect(Socket.latest.send).toHaveBeenLastCalledWith(new TextEncoder().encode("cd "));
    expect(input).toHaveValue("");
  });

  // Android WebKit and Gboard commit one jamo per composition and clear the field between commits;
  // emitting each commit as it arrives is what shards 이렇게 into ㅇㅣㄹㅓㅎㄱㅔ in the PTY.
  it("reassembles jamo an IME commits one at a time into syllables", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    establishReady();
    const input = sink();
    const commitJamo = (jamo: string) => {
      fireEvent.compositionStart(input);
      fireEvent.input(input, { target: { value: jamo }, isComposing: true, inputType: "insertCompositionText" });
      fireEvent.compositionEnd(input, { data: jamo });
      fireEvent.input(input, { target: { value: jamo }, inputType: "insertFromComposition" });
    };

    for (const jamo of "ㅇㅣㄹㅓㅎㄱㅔ") commitJamo(jamo);
    expect(Socket.latest.send).not.toHaveBeenCalled();
    expect(screen.getByTestId("remote-terminal-preedit")).toHaveTextContent("이렇게");

    fireEvent.input(input, { target: { value: " " }, inputType: "insertText" });
    expect(Socket.latest.send.mock.calls).toEqual([[new TextEncoder().encode("이렇게 ")]]);
    expect(screen.queryByTestId("remote-terminal-preedit")).toBeNull();
  });

  it("sends the reassembled jamo run before the key that ends the line", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    establishReady();
    const input = sink();
    const commitJamo = (jamo: string) => {
      fireEvent.compositionStart(input);
      fireEvent.input(input, { target: { value: jamo }, isComposing: true, inputType: "insertCompositionText" });
      fireEvent.compositionEnd(input, { data: jamo });
      fireEvent.input(input, { target: { value: jamo }, inputType: "insertFromComposition" });
    };

    for (const jamo of "ㅁㅗㅂㅏㅇㅣㄹ") commitJamo(jamo);
    fireEvent.keyDown(input, { key: "Enter" });
    expect(Socket.latest.send.mock.calls.map(([data]) => new TextDecoder().decode(data as Uint8Array)))
      .toEqual(["모바일", "\r"]);
  });

  it("deletes one committed jamo per Backspace while the sink is empty", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    establishReady();
    const input = sink();
    const commitJamo = (jamo: string) => {
      fireEvent.compositionStart(input);
      fireEvent.input(input, { target: { value: jamo }, isComposing: true, inputType: "insertCompositionText" });
      fireEvent.compositionEnd(input, { data: jamo });
      fireEvent.input(input, { target: { value: jamo }, inputType: "insertFromComposition" });
    };

    for (const jamo of "ㅇㅣㄹ") commitJamo(jamo);
    expect(screen.getByTestId("remote-terminal-preedit")).toHaveTextContent("일");

    fireEvent.keyDown(input, { key: "Backspace" });
    expect(Socket.latest.send).not.toHaveBeenCalled();
    expect(input).toHaveValue("");
    expect(screen.getByTestId("remote-terminal-preedit")).toHaveTextContent("이");

    fireEvent.keyDown(input, { key: "Backspace" });
    fireEvent.keyDown(input, { key: "Backspace" });
    expect(screen.queryByTestId("remote-terminal-preedit")).toBeNull();
    expect(Socket.latest.send).not.toHaveBeenCalled();

    fireEvent.keyDown(input, { key: "Backspace" });
    expect(Socket.latest.send).toHaveBeenCalledWith(new TextEncoder().encode("\u007f"));
  });

  it("keeps repeated jamo in a held run instead of treating them as duplicates", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    establishReady();
    const input = sink();
    const commitJamo = (jamo: string, inputType = "insertFromComposition") => {
      fireEvent.compositionStart(input);
      fireEvent.input(input, { target: { value: jamo }, isComposing: true, inputType: "insertCompositionText" });
      fireEvent.compositionEnd(input, { data: jamo });
      fireEvent.input(input, { target: { value: jamo }, inputType });
    };

    commitJamo("ㅋ");
    commitJamo("ㅋ");
    expect(screen.getByTestId("remote-terminal-preedit")).toHaveTextContent("ㅋㅋ");

    fireEvent.input(input, { target: { value: " " }, inputType: "insertText" });
    expect(Socket.latest.send.mock.calls).toEqual([[new TextEncoder().encode("ㅋㅋ ")]]);
  });

  it("does not double a commit whose mirror insertion carries no input type", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    establishReady();
    const input = sink();
    const commitJamo = (jamo: string) => {
      fireEvent.compositionStart(input);
      fireEvent.input(input, { target: { value: jamo }, isComposing: true, inputType: "insertCompositionText" });
      fireEvent.compositionEnd(input, { data: jamo });
      // WebKit reports some mirrors with an empty input type; the commit is still already held.
      fireEvent.input(input, { target: { value: jamo }, inputType: "" });
    };

    for (const jamo of "ㅁㅗㅂㅏㅇㅣㄹ") commitJamo(jamo);
    expect(sink()).toHaveValue("");
    expect(Socket.latest.send).not.toHaveBeenCalled();

    fireEvent.keyDown(input, { key: "Enter" });
    expect(Socket.latest.send.mock.calls.map(([data]) => new TextDecoder().decode(data as Uint8Array)))
      .toEqual(["모바일", "\r"]);
  });

  it("composes jamo a composition-free IME accumulates in the sink", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    establishReady();
    const input = sink();
    const jamo = "ㅇㅣㄹㅓㅎㄱㅔ";
    for (let end = 1; end <= jamo.length; end += 1) {
      fireEvent.input(input, { target: { value: jamo.slice(0, end) }, inputType: "insertText" });
    }
    expect(Socket.latest.send).not.toHaveBeenCalled();
    expect(screen.getByTestId("remote-terminal-preedit")).toHaveTextContent("이렇게");

    fireEvent.input(input, { target: { value: `${jamo} ` }, inputType: "insertText" });
    expect(Socket.latest.send.mock.calls).toEqual([[new TextEncoder().encode("이렇게 ")]]);
    expect(sink()).toHaveValue("");
  });

  describe("Android virtual-keyboard space+digit and IME regression", () => {
    const sent = () => Socket.latest.send.mock.calls.map(([data]) => new TextDecoder().decode(data as Uint8Array));

    it("strips already-committed space prefix when synthetic digit keydown interleaves before mirrored input", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      const input = sink();

      fireEvent.compositionStart(input);
      fireEvent.input(input, { target: { value: " " }, isComposing: true, inputType: "insertCompositionText" });
      fireEvent.compositionEnd(input, { data: " " });
      // Android Gboard / Samsung Keyboard emits a synthetic non-229 digit keydown before the
      // coalesced input event that still carries the committed space prefix (" 1").
      expect(fireEvent.keyDown(input, { key: "1", code: "Digit1", keyCode: 49 })).toBe(true);
      fireEvent.input(input, { target: { value: " 1" }, inputType: "insertText" });

      expect(sent()).toEqual([" ", "1"]);
      expect(sent().join("")).toBe(" 1");
      expect(input).toHaveValue("");
    });

    it("strips already-committed word+space prefix on Android word+digit input", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      const input = sink();

      fireEvent.compositionStart(input);
      fireEvent.input(input, { target: { value: "word " }, isComposing: true, inputType: "insertCompositionText" });
      fireEvent.compositionEnd(input, { data: "word " });
      expect(fireEvent.keyDown(input, { key: "2", code: "Digit2", keyCode: 50 })).toBe(true);
      fireEvent.input(input, { target: { value: "word 2" }, inputType: "insertText" });

      expect(sent()).toEqual(["word ", "2"]);
      expect(sent().join("")).toBe("word 2");
      expect(input).toHaveValue("");
    });

    it("handles Samsung Keyboard / Gboard synthetic keydown interleaving across spaces, NBSP, and Unidentified keys", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      const input = sink();

      fireEvent.compositionStart(input);
      fireEvent.input(input, { target: { value: " " }, isComposing: true, inputType: "insertCompositionText" });
      fireEvent.compositionEnd(input, { data: " " });
      fireEvent.keyDown(input, { key: "3", code: "Digit3", keyCode: 51 });
      fireEvent.input(input, { target: { value: " 3" }, inputType: "insertText" });

      fireEvent.compositionStart(input);
      fireEvent.input(input, { target: { value: " " }, isComposing: true, inputType: "insertCompositionText" });
      fireEvent.compositionEnd(input, { data: " " });
      fireEvent.keyDown(input, { key: "Unidentified", keyCode: 0 });
      fireEvent.input(input, { target: { value: "\u00a04" }, inputType: "insertText" });

      expect(sent().join("")).toBe(" 3 4");
      expect(input).toHaveValue("");
    });

    it("clears pendingCompositionInputRef cleanly on Escape so subsequent input is not swallowed or stripped", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      const input = sink();

      fireEvent.compositionStart(input);
      fireEvent.input(input, { target: { value: "한" }, isComposing: true, inputType: "insertCompositionText" });
      fireEvent.compositionEnd(input, { data: "한" });
      fireEvent.keyDown(input, { key: "Escape", code: "Escape", keyCode: 27 });
      fireEvent.input(input, { target: { value: "1" }, inputType: "insertText" });

      expect(sent()).toEqual(["한", "\u001b", "1"]);

      // Also verify prefix stripping does not trigger after Escape cleared the pending commit.
      fireEvent.compositionStart(input);
      fireEvent.input(input, { target: { value: " " }, isComposing: true, inputType: "insertCompositionText" });
      fireEvent.compositionEnd(input, { data: " " });
      fireEvent.keyDown(input, { key: "Escape", code: "Escape", keyCode: 27 });
      fireEvent.input(input, { target: { value: " 1" }, inputType: "insertText" });

      expect(sent()).toEqual(["한", "\u001b", "1", " ", "\u001b", " 1"]);
    });

    it("expires unmirrored pendingCompositionInputRef on the next animation frame so a later identical keystroke is emitted", () => {
      let scheduled: FrameRequestCallback | null = null;
      vi.stubGlobal("requestAnimationFrame", vi.fn((cb: FrameRequestCallback) => {
        scheduled = cb;
        return 1;
      }));
      vi.stubGlobal("cancelAnimationFrame", vi.fn());

      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      const input = sink();

      fireEvent.compositionStart(input);
      fireEvent.input(input, { target: { value: " " }, isComposing: true, inputType: "insertCompositionText" });
      fireEvent.compositionEnd(input, { data: " " });
      expect(scheduled).not.toBeNull();

      act(() => { scheduled?.(16); });
      fireEvent.input(input, { target: { value: " " }, inputType: "insertText" });

      expect(sent()).toEqual([" ", " "]);
    });

    it("preserves Korean Hangul jamo reassembly when the final jamo mirror coalesces with space and digit", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      const input = sink();
      const commitJamo = (jamo: string, mirrorValue = jamo) => {
        fireEvent.compositionStart(input);
        fireEvent.input(input, { target: { value: jamo }, isComposing: true, inputType: "insertCompositionText" });
        fireEvent.compositionEnd(input, { data: jamo });
        fireEvent.input(input, { target: { value: mirrorValue }, inputType: "insertFromComposition" });
      };

      for (const jamo of "ㅇㅣㄹㅓㅎㄱ") commitJamo(jamo);
      // Final jamo mirror arrives coalesced with the trailing space.
      commitJamo("ㅔ", "ㅔ ");
      fireEvent.keyDown(input, { key: "1", code: "Digit1", keyCode: 49 });
      fireEvent.input(input, { target: { value: "1" }, inputType: "insertText" });

      expect(sent()).toEqual(["이렇게 ", "1"]);
      expect(sent().join("")).toBe("이렇게 1");
      expect(screen.queryByTestId("remote-terminal-preedit")).toBeNull();
    });
  });

  describe("mobile key dock modifiers", () => {
    const sent = () => Socket.latest.send.mock.calls.map(([data]) => new TextDecoder().decode(data as Uint8Array));
    const type = (value: string) => fireEvent.input(sink(), { target: { value }, inputType: "insertText" });
    const dockKey = (name: string) => fireEvent.click(screen.getByRole("button", { name }));

    it("sends a carriage return from the Enter key", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      dockKey("Enter");
      expect(sent()).toEqual(["\r"]);
    });

    it("applies a double-tapped (locked) Ctrl to every typed letter", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      dockKey("Ctrl");
      dockKey("Ctrl");
      expect(screen.getByRole("button", { name: "Ctrl" })).toHaveAttribute("aria-pressed", "true");
      type("c");
      type("c");
      expect(sent()).toEqual(["\u0003", "\u0003"]);
      expect(screen.getByRole("button", { name: "Ctrl" })).toHaveAttribute("aria-pressed", "true");
      dockKey("Ctrl");
      expect(screen.getByRole("button", { name: "Ctrl" })).toHaveAttribute("aria-pressed", "false");
    });

    it("applies a one-shot Alt to the next typed character only", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      dockKey("Alt");
      type("b");
      type("b");
      expect(sent()).toEqual(["\u001bb", "b"]);
      expect(screen.getByRole("button", { name: "Alt" })).toHaveAttribute("aria-pressed", "false");
    });

    it("combines Ctrl and Alt instead of letting Ctrl win", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      dockKey("Ctrl");
      dockKey("Alt");
      type("x");
      expect(sent()).toEqual(["\u001b\u0018"]);
    });

    it("sends composed text unmodified while Ctrl is locked", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      dockKey("Ctrl");
      dockKey("Ctrl");
      fireEvent.compositionStart(sink());
      fireEvent.input(sink(), { target: { value: "한" }, isComposing: true, inputType: "insertCompositionText" });
      fireEvent.compositionEnd(sink(), { data: "한" });
      fireEvent.input(sink(), { target: { value: "한" }, data: "한", inputType: "insertFromComposition" });
      expect(sent()).toEqual(["한"]);
      expect(screen.getByRole("button", { name: "Ctrl" })).toHaveAttribute("aria-pressed", "true");
    });
  });

  describe("mobile key dock modifiers around IME input", () => {
    const sent = () => Socket.latest.send.mock.calls.map(([data]) => new TextDecoder().decode(data as Uint8Array));
    const dockKey = (name: string) => fireEvent.click(screen.getByRole("button", { name }));
    const ctrlPressed = () => screen.getByRole("button", { name: "Ctrl" }).getAttribute("aria-pressed");

    it("applies a one-shot Ctrl to the first key typed after a commit that had no mirror insertion", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      fireEvent.compositionStart(sink());
      fireEvent.input(sink(), { target: { value: "한" }, isComposing: true, inputType: "insertCompositionText" });
      fireEvent.compositionEnd(sink(), { data: "한" });
      dockKey("Ctrl");
      fireEvent.input(sink(), { target: { value: "c" }, inputType: "insertText" });
      expect(ctrlPressed()).toBe("false");
      fireEvent.input(sink(), { target: { value: "d" }, inputType: "insertText" });
      expect(sent()).toEqual(["한", "\u0003", "d"]);
    });

    it("applies Ctrl to the ASCII typed after Hangul a composition-free IME still holds", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      fireEvent.input(sink(), { target: { value: "한" }, inputType: "insertText" });
      dockKey("Ctrl");
      fireEvent.input(sink(), { target: { value: "한c" }, inputType: "insertText" });
      expect(sent()).toEqual(["한", "\u0003"]);
      expect(ctrlPressed()).toBe("false");
    });

    it("keeps composition-free Hangul whole and unmodified while Ctrl is locked", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      dockKey("Ctrl");
      dockKey("Ctrl");
      for (const value of ["ㅎ", "하", "한", "한ㄱ", "한그", "한글"]) {
        fireEvent.input(sink(), { target: { value }, inputType: "insertText" });
      }
      expect(Socket.latest.send).not.toHaveBeenCalled();
      expect(screen.getByTestId("remote-terminal-preedit")).toHaveTextContent("한글");
      dockKey("Enter");
      expect(sent()).toEqual(["한글", "\r"]);
      expect(ctrlPressed()).toBe("true");
    });
  });

  describe("line input mode", () => {
    const sent = () => Socket.latest.send.mock.calls.map(([data]) => new TextDecoder().decode(data as Uint8Array));
    afterEach(() => localStorage.removeItem("ferryx.remote.terminalInputMode"));

    it("sends the whole edited line with Enter exactly once and persists the mode", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      fireEvent.click(screen.getByTestId("remote-terminal-input-mode-toggle"));
      expect(localStorage.getItem("ferryx.remote.terminalInputMode")).toBe("line");
      const line = screen.getByTestId("remote-terminal-line-input");
      fireEvent.change(line, { target: { value: "echo hi" } });
      expect(Socket.latest.send).not.toHaveBeenCalled();
      fireEvent.click(screen.getByTestId("remote-terminal-line-send"));
      expect(sent()).toEqual(["echo hi\r"]);
      expect(line).toHaveValue("");
    });

    it("leaves Enter to an IME that is still composing in the line", () => {
      localStorage.setItem("ferryx.remote.terminalInputMode", "line");
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      const line = screen.getByTestId("remote-terminal-line-input");
      fireEvent.change(line, { target: { value: "한" } });
      expect(fireEvent.keyDown(line, { key: "Enter", isComposing: true })).toBe(true);
      expect(Socket.latest.send).not.toHaveBeenCalled();
      expect(line).toHaveValue("한");
    });

    it("leaves Enter reported as an IME process key (229) to the IME", () => {
      localStorage.setItem("ferryx.remote.terminalInputMode", "line");
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      const line = screen.getByTestId("remote-terminal-line-input");
      fireEvent.change(line, { target: { value: "한" } });
      expect(fireEvent.keyDown(line, { key: "Enter", keyCode: 229 })).toBe(true);
      expect(Socket.latest.send).not.toHaveBeenCalled();
      expect(line).toHaveValue("한");
    });

    it("submits on Enter and keeps Shift+Enter in the line", () => {
      localStorage.setItem("ferryx.remote.terminalInputMode", "line");
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      const line = screen.getByTestId("remote-terminal-line-input");
      fireEvent.change(line, { target: { value: "ls" } });
      expect(fireEvent.keyDown(line, { key: "Enter", shiftKey: true })).toBe(true);
      expect(Socket.latest.send).not.toHaveBeenCalled();
      fireEvent.keyDown(line, { key: "Enter" });
      expect(sent()).toEqual(["ls\r"]);
    });

    it("keeps the line focused when Send is pressed, so the key dock never shifts under the press", () => {
      localStorage.setItem("ferryx.remote.terminalInputMode", "line");
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      const line = screen.getByTestId("remote-terminal-line-input");
      act(() => line.focus());
      expect(screen.queryByTestId("mobile-key-dock-navigation")).not.toBeInTheDocument();
      fireEvent.change(line, { target: { value: "echo f3 > proof.txt" } });

      const send = screen.getByTestId("remote-terminal-line-send");
      // A press that took focus would blur the line and expand the dock before the release.
      expect(fireEvent.mouseDown(send)).toBe(false);
      expect(line).toHaveFocus();
      expect(screen.queryByTestId("mobile-key-dock-navigation")).not.toBeInTheDocument();
      fireEvent.mouseUp(send);
      fireEvent.click(send);
      expect(sent()).toEqual(["echo f3 > proof.txt\r"]);
      expect(line).toHaveValue("");
    });

    it("submits on a software keyboard's send key that reports only a line-break insertion", () => {
      localStorage.setItem("ferryx.remote.terminalInputMode", "line");
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      const line = screen.getByTestId("remote-terminal-line-input") as HTMLTextAreaElement;
      fireEvent.change(line, { target: { value: "echo 한글" } });

      const insertion = new InputEvent("beforeinput", { inputType: "insertLineBreak", bubbles: true, cancelable: true });
      act(() => { line.dispatchEvent(insertion); });

      expect(insertion.defaultPrevented).toBe(true);
      expect(sent()).toEqual(["echo 한글\r"]);
      expect(line).toHaveValue("");
    });

    it("keeps the line break a Shift+Enter asked for instead of submitting", () => {
      localStorage.setItem("ferryx.remote.terminalInputMode", "line");
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      const line = screen.getByTestId("remote-terminal-line-input") as HTMLTextAreaElement;
      fireEvent.change(line, { target: { value: "ls" } });

      fireEvent.keyDown(line, { key: "Enter", shiftKey: true });
      const insertion = new InputEvent("beforeinput", { inputType: "insertLineBreak", bubbles: true, cancelable: true });
      act(() => { line.dispatchEvent(insertion); });

      expect(insertion.defaultPrevented).toBe(false);
      expect(Socket.latest.send).not.toHaveBeenCalled();
    });
  });

  describe("desktop parity", () => {
    type Line = { index: number; text: string; wrapped?: boolean };
    const deliver = (lines: Line[], extra: Record<string, unknown> = {}, cols = 80) => {
      act(() => Socket.latest.onmessage?.({ data: JSON.stringify({
        type: "grid", cols, rows: 20,
        cursor: { x: 0, y: 1, visible: true, blinking: false, wideTail: false, visualStyle: "block" },
        lines: lines.map(({ index, text, wrapped }) => ({
          index, wrapped, runs: [{ text, fg: null, bg: null, attrs: 0 }],
        })),
        ...extra,
      }) } as MessageEvent));
    };
    const message = (value: unknown) => {
      act(() => Socket.latest.onmessage?.({ data: JSON.stringify(value) } as MessageEvent));
    };
    const tapCell = (col: number, row: number) => {
      const at = [{ clientX: col * 10 + 5, clientY: row * 20 + 10 }];
      fireEvent.touchStart(grid(), { touches: at });
      fireEvent.touchEnd(grid(), { touches: [], changedTouches: at });
    };
    const controls = () => Socket.latest.send.mock.calls.flatMap(([data]) =>
      typeof data === "string" ? [JSON.parse(data) as Record<string, unknown>] : []);
    const searchControls = () => controls().filter(({ type }) => type === "search" || type === "searchJump");
    const openFind = (query: string) => {
      fireEvent.click(screen.getByTestId("remote-terminal-menu-button"));
      fireEvent.click(screen.getByTestId("remote-terminal-find"));
      fireEvent.change(screen.getByTestId("remote-terminal-search-input"), { target: { value: query } });
    };
    const activeMatch = () => grid().querySelector('[data-search-active="true"]')?.textContent ?? null;
    beforeEach(() => {
      vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
        const cell = this.hasAttribute("data-terminal-cell-measure");
        return { left: 0, top: 0, width: cell ? 10 : 800, height: cell ? 20 : 400 } as DOMRect;
      });
    });

    it.each([
      ["a URL", [{ index: 0, text: "see https://example.com/docs" }], 80, 8, 0],
      ["a URL continued on a soft-wrapped row", [
        { index: 0, text: "see https://exam", wrapped: true },
        { index: 1, text: "ple.com/docs" },
      ], 16, 3, 1],
    ])("opens %s when tapped", (_name, lines, cols, col, row) => {
      const open = vi.spyOn(window, "open").mockReturnValue(null);
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      deliver(lines, {}, cols);

      tapCell(col, row);

      expect(open).toHaveBeenCalledWith("https://example.com/docs", "_blank", "noopener,noreferrer");
    });

    it("searches the host's history, follows a match and returns to the live screen", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      deliver([{ index: 0, text: "live needle" }], { search: true });
      openFind("needle");
      const [request] = searchControls();
      expect(request).toMatchObject({ type: "search", query: "needle", caseSensitive: false });
      const matches = [
        { row: 3, startCol: 0, endCol: 5, text: "needle in history" },
        { row: 40, startCol: 5, endCol: 10, text: "live needle" },
      ];

      message({ type: "searchResult", id: Number(request.id) - 1, matches: [matches[0]], truncated: false });
      expect(searchControls()).toHaveLength(1);

      message({ type: "searchResult", id: request.id, matches, truncated: false });
      expect(screen.getByTestId("remote-terminal-search-count")).toHaveTextContent("2 of 2");
      expect(searchControls().at(-1)).toEqual({ type: "searchJump", row: 40, text: "live needle" });

      fireEvent.click(screen.getByTestId("remote-terminal-search-prev"));
      expect(searchControls().at(-1)).toEqual({ type: "searchJump", row: 3, text: "needle in history" });
      deliver([{ index: 0, text: "needle in history" }], { search: true });
      message({ type: "searchView", row: 3, viewportRow: 0 });
      expect(activeMatch()).toBe("needle");

      deliver([{ index: 0, text: "unrelated output" }], { search: true });
      expect(activeMatch()).toBeNull();

      fireEvent.click(screen.getByTestId("remote-terminal-search-close"));
      expect(searchControls().at(-1)).toEqual({ type: "searchJump", row: null, text: "" });
    });

    it("searches only the loaded rows on a host without history search", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      deliver([{ index: 0, text: "live needle" }]);
      openFind("needle");

      expect(activeMatch()).toBe("needle");
      expect(screen.getByTestId("remote-terminal-search-count")).toHaveTextContent("1 of 1");
      expect(searchControls()).toEqual([]);
    });

    it.each([
      ["a single line without the mode", false, "ls", "ls"],
      ["a single line with the mode", true, "ls", "\u001b[200~ls\u001b[201~"],
      ["several lines and a tab without the mode", false, "a\tb\r\nc", "\u001b[200~a\tb\nc\u001b[201~"],
      ["a nested terminator", true, "a\u001b[20\u001b[201~1~b", "\u001b[200~a [20 [201~1~b\u001b[201~"],
    ])("pastes %s", (_name, bracketedPaste, clipboard, expected) => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      deliver([], { bracketedPaste });

      fireEvent.paste(grid(), { clipboardData: { getData: () => clipboard } });

      expect(Socket.latest.send.mock.calls.map(([data]) => new TextDecoder().decode(data as Uint8Array)))
        .toEqual([expected]);
    });
  });

  describe("file links", () => {
    const showLine = (text: string) => {
      act(() => Socket.latest.onmessage?.({ data: JSON.stringify({
        type: "grid", cols: 80, rows: 20,
        cursor: { x: 0, y: 1, visible: true, blinking: false, wideTail: false, visualStyle: "block" },
        lines: [{ index: 0, runs: [{ text, fg: null, bg: null, attrs: 4 }] }],
      }) } as MessageEvent));
    };
    const tapCell = (col: number, row: number) => {
      const at = [{ clientX: col * 10 + 5, clientY: row * 20 + 10 }];
      fireEvent.touchStart(grid(), { touches: at });
      fireEvent.touchEnd(grid(), { touches: [], changedTouches: at });
    };
    beforeEach(() => {
      vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
        const cell = this.hasAttribute("data-terminal-cell-measure");
        return { left: 0, top: 0, width: cell ? 10 : 800, height: cell ? 20 : 400 } as DOMRect;
      });
    });

    it("opens a tapped file path in the viewer instead of summoning the keyboard", () => {
      const onOpenFile = vi.fn();
      render(<RemoteTerminal sessionId="a" token="token-a" onOpenFile={onOpenFile} />);
      establishReady();
      showLine("error at src/main.rs:42:7 and README.md");
      sink().blur();

      tapCell(12, 0);
      expect(onOpenFile).toHaveBeenLastCalledWith("src/main.rs", 42, 7);
      tapCell(34, 0);
      expect(onOpenFile).toHaveBeenLastCalledWith("README.md", undefined, undefined);
      expect(document.activeElement).not.toBe(sink());
    });

    it("still focuses the input when the tap is not on a path", () => {
      const onOpenFile = vi.fn();
      render(<RemoteTerminal sessionId="a" token="token-a" onOpenFile={onOpenFile} />);
      establishReady();
      showLine("error at src/main.rs");
      sink().blur();

      tapCell(2, 0);
      expect(onOpenFile).not.toHaveBeenCalled();
      expect(document.activeElement).toBe(sink());
    });

    it("ignores non-primary, Ctrl+Click, and dragged mouse interactions on file paths, opening on a clean primary click", () => {
      const onOpenFile = vi.fn();
      render(<RemoteTerminal sessionId="a" token="token-a" onOpenFile={onOpenFile} />);
      establishReady();
      showLine("error at src/main.rs:42");

      // Right-click, middle-click, and macOS Ctrl+Click must never open the file viewer.
      fireEvent.pointerDown(grid(), { pointerId: 1, pointerType: "mouse", button: 2, clientX: 125, clientY: 10 });
      fireEvent.pointerUp(grid(), { pointerId: 1, pointerType: "mouse", button: 2, clientX: 125, clientY: 10 });
      fireEvent.pointerDown(grid(), { pointerId: 2, pointerType: "mouse", button: 1, clientX: 125, clientY: 10 });
      fireEvent.pointerUp(grid(), { pointerId: 2, pointerType: "mouse", button: 1, clientX: 125, clientY: 10 });
      fireEvent.pointerDown(grid(), { pointerId: 3, pointerType: "mouse", button: 0, ctrlKey: true, clientX: 125, clientY: 10 });
      fireEvent.pointerUp(grid(), { pointerId: 3, pointerType: "mouse", button: 0, ctrlKey: true, clientX: 125, clientY: 10 });
      // Dragging across the path (> 8px) must not trigger a click open.
      fireEvent.pointerDown(grid(), { pointerId: 4, pointerType: "mouse", button: 0, clientX: 125, clientY: 10 });
      fireEvent.pointerUp(grid(), { pointerId: 4, pointerType: "mouse", button: 0, clientX: 180, clientY: 10 });
      expect(onOpenFile).not.toHaveBeenCalled();

      // A clean primary click opens the file link.
      fireEvent.pointerDown(grid(), { pointerId: 5, pointerType: "mouse", button: 0, clientX: 125, clientY: 10 });
      fireEvent.pointerUp(grid(), { pointerId: 5, pointerType: "mouse", button: 0, clientX: 125, clientY: 10 });
      expect(onOpenFile).toHaveBeenCalledWith("src/main.rs", 42, undefined);
    });
  });

  describe("keep screen on", () => {
    type Sentinel = { released: boolean; release: ReturnType<typeof vi.fn> };
    let visibility: DocumentVisibilityState;
    beforeEach(() => {
      visibility = "visible";
      Object.defineProperty(document, "visibilityState", { configurable: true, get: () => visibility });
    });
    afterEach(() => {
      Reflect.deleteProperty(document, "visibilityState");
      Reflect.deleteProperty(navigator, "wakeLock");
      localStorage.removeItem("ferryx.remote.keepScreenOn");
    });

    it("requests the screen lock when turned on and again when the page becomes visible after a release", async () => {
      const sentinels: Sentinel[] = [];
      const request = vi.fn(async () => {
        const sentinel: Sentinel = { released: false, release: vi.fn(async () => { sentinel.released = true; }) };
        sentinels.push(sentinel);
        return sentinel;
      });
      Object.defineProperty(navigator, "wakeLock", { configurable: true, value: { request } });
      const view = render(<RemoteTerminal sessionId="a" token="token-a" />);
      fireEvent.click(screen.getByTestId("remote-terminal-menu-button"));
      const toggle = screen.getByRole("switch", { name: /keep screen on/i });
      expect(toggle).toHaveAttribute("aria-checked", "false");
      await act(async () => { fireEvent.click(toggle); });
      expect(request).toHaveBeenCalledTimes(1);
      expect(request).toHaveBeenLastCalledWith("screen");
      expect(localStorage.getItem("ferryx.remote.keepScreenOn")).toBe("true");

      // The browser drops the lock while the page is hidden.
      visibility = "hidden";
      sentinels[0].released = true;
      await act(async () => { document.dispatchEvent(new Event("visibilitychange")); });
      expect(request).toHaveBeenCalledTimes(1);
      visibility = "visible";
      await act(async () => { document.dispatchEvent(new Event("visibilitychange")); });
      expect(request).toHaveBeenCalledTimes(2);
      expect(request).toHaveBeenLastCalledWith("screen");

      view.unmount();
      expect(sentinels[1].release).toHaveBeenCalledTimes(1);
    });

    it("keeps the options menu and explains the disabled toggle when the browser has no wake lock", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      expect("wakeLock" in navigator).toBe(false);
      fireEvent.click(screen.getByTestId("remote-terminal-menu-button"));
      const toggle = screen.getByRole("switch", { name: /keep screen on/i });
      expect(toggle).toBeDisabled();
      expect(toggle).toHaveAttribute("aria-checked", "false");
      expect(toggle).toHaveTextContent("This browser can't keep the screen on");
    });
  });

  it("sends resize on ResizeObserver change and remoteResize on remoteStatus generation when followHostSize is false", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    expect(Socket.latest.url).toContain("cols=80&rows=20");
    act(() => Socket.latest.onopen?.());
    expect(Socket.latest.send).not.toHaveBeenCalled();

    height = 200;
    act(() => resize([], {} as ResizeObserver));
    expect(Socket.latest.send).toHaveBeenCalledWith(
      JSON.stringify({ type: "resize", cols: 80, rows: 10 })
    );

    act(() => {
      Socket.latest.onmessage?.({
        data: JSON.stringify({ type: "remoteStatus", generation: "gen-1" }),
      } as MessageEvent);
    });
    expect(Socket.latest.send).toHaveBeenCalledWith(
      JSON.stringify({ type: "remoteResize", generation: "gen-1", cols: 80, rows: 10 })
    );
  });

  it("keeps the host PTY size while the soft keyboard shrinks the terminal, then resumes resizing", () => {
    // Given: a connected terminal and a soft keyboard covering the bottom of the viewport
    const listeners = new Set<() => void>();
    const viewport = {
      height: 300,
      addEventListener: (_: string, listener: () => void) => listeners.add(listener),
      removeEventListener: (_: string, listener: () => void) => listeners.delete(listener),
    };
    vi.stubGlobal("visualViewport", viewport);
    vi.stubGlobal("innerHeight", 800);
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    act(() => Socket.latest.onopen?.());
    Socket.latest.send.mockClear();

    // When: the keyboard takes rows away from the grid
    height = 200;
    act(() => resize([], {} as ResizeObserver));

    // Then: no resize reaches the host
    expect(Socket.latest.send).not.toHaveBeenCalled();

    // When: the keyboard closes and the layout changes for a real reason
    viewport.height = 800;
    act(() => listeners.forEach((listener) => listener()));
    height = 600;
    act(() => resize([], {} as ResizeObserver));

    // Then: the new size is sent
    expect(Socket.latest.send).toHaveBeenCalledWith(JSON.stringify({ type: "resize", cols: 80, rows: 30 }));
  });

  it("lets touch drag inspect upper rows clipped by an open soft keyboard, holds position across streaming frames, and resumes cursor follow on input", () => {
    const listeners = new Set<() => void>();
    const viewport = {
      height: 300,
      addEventListener: (_: string, listener: () => void) => listeners.add(listener),
      removeEventListener: (_: string, listener: () => void) => listeners.delete(listener),
    };
    vi.stubGlobal("visualViewport", viewport);
    vi.stubGlobal("innerHeight", 800);

    render(<RemoteTerminal sessionId="a" token="token-a" />);
    const surfaceEl = grid();
    Object.defineProperty(surfaceEl, "clientHeight", { configurable: true, get: () => 200 });

    establishReady(19);
    // 20 rows * 20px = 400px total height inside 200px visible height -> cursor at y=19 pins scrollTop=200.
    expect(surfaceEl.scrollTop).toBe(200);

    // Drag downward (+120px) to inspect hidden upper rows: pans local scrollTop from 200 -> 80 without remote scroll.
    fireEvent.touchStart(surfaceEl, { touches: touch(100) });
    fireEvent.touchMove(surfaceEl, { touches: touch(220) });
    fireEvent.touchEnd(surfaceEl, { touches: [], changedTouches: touch(220) });

    expect(surfaceEl.scrollTop).toBe(80);
    expect(Socket.latest.send).not.toHaveBeenCalledWith(expect.stringMatching(/"type":"scroll"/));

    // A streaming grid update at cursor y=19 does not yank scrollTop away from the user's inspection position.
    frame(19);
    expect(surfaceEl.scrollTop).toBe(80);

    // Typing resumes following the cursor above the keyboard.
    fireEvent.input(sink(), { target: { value: "a" }, inputType: "insertText" });
    frame(19);
    expect(surfaceEl.scrollTop).toBe(200);

    // Closing the keyboard resets scrollTop to 0.
    viewport.height = 800;
    act(() => listeners.forEach((listener) => listener()));
    expect(surfaceEl.scrollTop).toBe(0);
  });

  it("copies the visible screen text from the options sheet", async () => {
    // Given: a grid with two rows of output
    const writeText = vi.fn(async () => {});
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
    render(<RemoteTerminal sessionId="a" token="token-a" />);
    act(() => {
      Socket.latest.onopen?.();
      Socket.latest.onmessage?.({ data: JSON.stringify({
        type: "grid", cols: 80, rows: 20,
        cursor: { x: 0, y: 1, visible: true, blinking: false, wideTail: false, visualStyle: "block" },
        lines: [
          { index: 0, runs: [{ text: "error: boom   ", fg: null, bg: null, attrs: 0 }] },
          { index: 1, runs: [{ text: "$ ", fg: null, bg: null, attrs: 0 }] },
        ],
      }) } as MessageEvent);
    });

    // When: Copy screen is chosen
    fireEvent.click(screen.getByTestId("remote-terminal-menu-button"));
    await act(async () => { fireEvent.click(screen.getByTestId("remote-terminal-copy-screen")); });

    // Then: the trimmed text is on the clipboard and the row confirms it
    expect(writeText).toHaveBeenCalledWith("error: boom\n$");
    expect(screen.getByTestId("remote-terminal-copy-screen")).toHaveTextContent("Copied");
    Reflect.deleteProperty(navigator, "clipboard");
  });

  it("portals terminal options into optionsContainer without a menu button or connected header row", () => {
    const container = document.createElement("div");
    container.dataset.testid = "hosted-options-container";
    document.body.appendChild(container);
    onTestFinished(() => {
      container.remove();
    });
    const onOptionsClose = vi.fn();

    render(
      <RemoteTerminal
        sessionId="a"
        token="token-a"
        showTitleBar={false}
        optionsContainer={container}
        onOptionsClose={onOptionsClose}
      />,
    );

    expect(screen.queryByTestId("remote-terminal-menu-button")).toBeNull();
    expect(screen.queryByTestId("remote-terminal-menu")).toBeNull();
    expect(within(container).getByTestId("remote-terminal-copy-screen")).toBeInTheDocument();
    expect(within(container).getByTestId("remote-terminal-reset-text-size")).toBeInTheDocument();
    expect(within(container).getByTestId("remote-terminal-show-keyboard")).toBeInTheDocument();
    expect(within(container).getByRole("switch", { name: /keep screen on/i })).toBeInTheDocument();

    establishReady();
    const status = screen.getByTestId("remote-terminal-connection-status");
    expect(status.parentElement?.parentElement).toHaveClass("contents");
    expect(status.parentElement?.parentElement).not.toHaveClass("border-b");

    fireEvent.click(within(container).getByTestId("remote-terminal-show-keyboard"));
    expect(onOptionsClose).toHaveBeenCalledTimes(1);
    expect(document.activeElement).toBe(sink());
  });

  it("never puts cols/rows in socket URL and never sends resize or remoteResize when followHostSize is true", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" followHostSize={true} />);
    expect(Socket.latest.url).toMatch(/\/api\/v1\/terminal\/a\?token=token-a&render=grid&inputAck=1&refusal=frame$/);
    expect(Socket.latest.url).not.toContain("cols=");
    expect(Socket.latest.url).not.toContain("rows=");

    act(() => Socket.latest.onopen?.());
    expect(Socket.latest.send).not.toHaveBeenCalled();

    height = 200;
    act(() => resize([], {} as ResizeObserver));
    expect(Socket.latest.send).not.toHaveBeenCalled();

    act(() => {
      Socket.latest.onmessage?.({
        data: JSON.stringify({ type: "remoteStatus", generation: "gen-1" }),
      } as MessageEvent);
    });
    expect(Socket.latest.send).not.toHaveBeenCalled();

    expect(grid().className).toContain("overflow-x-auto");
    expect(grid().className).toContain("overflow-y-hidden");
    expect(grid().style.touchAction).toBe("pan-x");
  });

  it("enables overflow-x-auto and pan-x when rendered grid width exceeds viewport width even when followHostSize is false", () => {
    render(<RemoteTerminal sessionId="a" token="token-a" followHostSize={false} />);
    act(() => Socket.latest.onopen?.());

    // Initially no wide grid: horizontal overflow disabled, touchAction is "none".
    expect(grid().className).toContain("overflow-hidden");
    expect(grid().className).not.toContain("overflow-x-auto");
    expect(grid().style.touchAction).toBe("none");

    // Wide grid frame arrives during transient resize lag (120 cols * 10px = 1200px > viewport 800px).
    act(() => {
      Socket.latest.onmessage?.({
        data: JSON.stringify({
          type: "grid",
          cols: 120,
          rows: 24,
          cursor: { x: 0, y: 0, visible: true, blinking: false, wideTail: false, visualStyle: "block" },
          lines: [{ index: 0, runs: [{ text: "┌" + "─".repeat(118) + "┐", fg: null, bg: null, attrs: 0, cells: 120 }] }],
        }),
      } as MessageEvent);
    });

    expect(grid().className).toContain("overflow-x-auto");
    expect(grid().className).toContain("overflow-y-hidden");
    expect(grid().style.touchAction).toBe("pan-x");

    // Multi-touch pinch-zoom still works while overflowing horizontally.
    fireEvent.touchStart(grid(), { touches: [{ clientX: 100, clientY: 100 }, { clientX: 200, clientY: 100 }] });
    fireEvent.touchMove(grid(), { touches: [{ clientX: 50, clientY: 100 }, { clientX: 250, clientY: 100 }] });
    expect(screen.getByTestId("remote-terminal-gesture-hud")).toBeInTheDocument();
    fireEvent.touchEnd(grid(), { touches: [], changedTouches: [{ clientX: 50, clientY: 100 }, { clientX: 250, clientY: 100 }] });

    // Once host catches up to viewport width (80 cols * 10px = 800px <= viewport 800px), overflow-x-auto turns off.
    act(() => {
      Socket.latest.onmessage?.({
        data: JSON.stringify({
          type: "grid",
          cols: 80,
          rows: 24,
          cursor: { x: 0, y: 0, visible: true, blinking: false, wideTail: false, visualStyle: "block" },
          lines: [{ index: 0, runs: [{ text: "narrow", fg: null, bg: null, attrs: 0, cells: 6 }] }],
        }),
      } as MessageEvent);
    });

    expect(grid().className).toContain("overflow-hidden");
    expect(grid().className).not.toContain("overflow-x-auto");
    expect(grid().style.touchAction).toBe("none");
  });

  describe("enhanced key dock wiring", () => {
    const sent = () => Socket.latest.send.mock.calls.map(([data]) => new TextDecoder().decode(data as Uint8Array));
    const dockKey = (name: string) => fireEvent.click(screen.getByRole("button", { name }));

    it("routes dock chords and paging keys through the terminal input path", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      dockKey("More keys");
      for (const name of ["Ctrl+A", "Ctrl+E", "Ctrl+R", "Ctrl+L", "Ctrl+K", "Ctrl+W", "Shift+Tab", "Page up", "Page down"]) dockKey(name);
      expect(sent()).toEqual(["\u0001", "\u0005", "\u0012", "\u000c", "\u000b", "\u0017", "\u001b[Z", "\u001b[5~", "\u001b[6~"]);
    });

    it("pastes clipboard text verbatim from the dock's Paste key", async () => {
      const readText = vi.fn(async () => "up\nls");
      Object.defineProperty(navigator, "clipboard", { value: { readText }, configurable: true });
      onTestFinished(() => { Reflect.deleteProperty(navigator, "clipboard"); });
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      dockKey("More keys");
      await act(async () => { dockKey("Paste"); });
      expect(sent()).toEqual(["\u001b[200~up\nls\u001b[201~"]);
    });

    it("stops a held arrow at pointercancel with no key after it", () => {
      vi.useFakeTimers();
      onTestFinished(() => {
        vi.useRealTimers();
      });
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      const up = screen.getByRole("button", { name: "Up" });
      fireEvent.pointerDown(up);
      act(() => vi.advanceTimersByTime(380 + 55));
      expect(sent()).toEqual(["\u001b[A", "\u001b[A"]);
      fireEvent.pointerCancel(up);
      act(() => vi.advanceTimersByTime(2_000));
      expect(sent()).toHaveLength(2);
    });

    it("sends Backspace as DEL from the dock", () => {
      render(<RemoteTerminal sessionId="a" token="token-a" />);
      establishReady();
      dockKey("Backspace");
      expect(sent()).toEqual(["\u007f"]);
    });

    it("renders the compact pending-questions pill with count=2 and jumps on tap or Alt+A Agent/Q&A shortcut", () => {
      const onJump = vi.fn();
      render(
        <RemoteTerminal
          sessionId="a"
          token="token-a"
          pendingQuestionCount={2}
          onJumpToPendingQuestions={onJump}
        />,
      );
      establishReady();

      const pill = screen.getByTestId("remote-terminal-pending-questions-pill");
      expect(screen.getByTestId("remote-terminal-pending-questions-count")).toHaveTextContent("2");
      expect(pill.className).toMatch(/min-h-11/);

      // Tapping the pill jumps straight to the stacked agent question card without sending PTY bytes
      fireEvent.click(pill);
      expect(onJump).toHaveBeenCalledTimes(1);
      expect(sent()).toEqual([]);

      // Triggering the bound 질문 (Alt+A) shortcut from the Agent / Q&A pack also jumps to pending questions
      dockKey("More keys");
      fireEvent.click(screen.getByTestId("mobile-key-pack-agent-qa"));
      dockKey("질문");
      expect(onJump).toHaveBeenCalledTimes(2);
      expect(sent()).toEqual([]);

      window.localStorage.clear();
    });

    it("sends raw Alt+A bytes to PTY when no pending questions are waiting", () => {
      window.localStorage.clear();
      render(<RemoteTerminal sessionId="a" token="token-a" pendingQuestionCount={0} />);
      establishReady();

      expect(screen.queryByTestId("remote-terminal-pending-questions-pill")).toBeNull();
      dockKey("More keys");
      fireEvent.click(screen.getByTestId("mobile-key-pack-agent-qa"));
      dockKey("질문");
      expect(sent()).toEqual(["\u001ba"]);
      window.localStorage.clear();
    });
  });

  it("renders the desktop compatibility terminal without mobile globals or a key dock", () => {
    vi.stubGlobal("matchMedia", undefined);
    const local = new Socket();
    render(
      <RemoteTerminal sessionId="local-1" token="local" embedded showTitleBar={false} showKeyDock={false} createLocalSocket={() => local} />,
    );
    expect(screen.queryByTestId("mobile-key-dock")).toBeNull();
    expect(screen.queryByTestId("mobile-key-dock-mini")).toBeNull();
    expect(screen.queryByTestId("remote-terminal-build-stamp")).toBeNull();
    expect(grid()).toBeInTheDocument();
  });
});
