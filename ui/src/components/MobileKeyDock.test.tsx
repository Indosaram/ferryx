import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, onTestFinished, vi } from "vitest";

const { mockHaptic } = vi.hoisted(() => ({
  mockHaptic: vi.fn(),
}));

vi.mock("../remote/haptics", () => ({
  haptic: mockHaptic,
}));

import { MOBILE_KEY_DOCK_CONFIG_STORAGE_KEY } from "../lib/storageKeys";
import {
  AGENT_QA_PACK_ID,
  ARROW_SWIPE_SEQUENCES,
  ARROW_SWIPE_THRESHOLD_PX,
  HOLD_REPEAT_INITIAL_DELAY_MS,
  HOLD_REPEAT_INTERVAL_MS,
  loadMobileKeyDockConfig,
  MobileKeyDock,
  MODIFIER_LONG_PRESS_MS,
  trackpadSteps,
} from "./MobileKeyDock";

// jsdom has no PointerEvent, so pointer coordinates would be dropped from fireEvent.pointer*.
class TestPointerEvent extends MouseEvent {
  readonly pointerType: string;
  readonly pointerId: number;
  constructor(type: string, init: PointerEventInit = {}) {
    super(type, init);
    this.pointerType = init.pointerType ?? "touch";
    this.pointerId = init.pointerId ?? 1;
  }
}

function stubPointerEvents() {
  vi.stubGlobal("PointerEvent", TestPointerEvent);
  onTestFinished(() => {
    vi.unstubAllGlobals();
  });
}

function useFakeTimers() {
  vi.useFakeTimers();
  onTestFinished(() => {
    vi.useRealTimers();
  });
}

const button = (name: string) => screen.getByRole("button", { name });

describe("MobileKeyDock", () => {
  afterEach(() => {
    cleanup();
    mockHaptic.mockReset();
    window.localStorage.clear();
  });

  it("keeps Enter, the arrows, More keys and the Line toggle in fixed grid rows instead of a hidden scroller", () => {
    // Given: a dock with the input-mode toggle
    render(<MobileKeyDock onSendKey={vi.fn()} inputMode="direct" onInputModeChange={vi.fn()} />);

    // Then: no row relies on horizontal overflow, and every primary key is present
    const dock = screen.getByTestId("mobile-key-dock");
    expect(dock.innerHTML).not.toMatch(/overflow-x-auto/);
    for (const name of ["Enter", "Left", "Up", "Down", "Right", "More keys", "Ctrl-C"]) {
      expect(screen.getByRole("button", { name })).toBeInTheDocument();
    }
    expect(screen.getByRole("button", { name: "Line" })).toHaveAttribute("aria-pressed", "false");
  });

  it("moves the navigation row behind More keys when compact", () => {
    // Given: a compact dock
    render(<MobileKeyDock onSendKey={vi.fn()} compact />);
    expect(screen.queryByRole("button", { name: "Enter" })).toBeNull();

    // When: More keys is opened
    fireEvent.click(screen.getByRole("button", { name: "More keys" }));

    // Then: the navigation row is reachable again
    expect(screen.getByRole("button", { name: "Enter" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "More keys" })).toHaveAttribute("aria-pressed", "true");
  });

  it("marks a one-shot modifier with a dot and a locked one with a lock glyph, never a ring", () => {
    // Given: a dock
    vi.spyOn(Date, "now").mockReturnValue(1000);
    render(<MobileKeyDock onSendKey={vi.fn()} />);
    const ctrl = screen.getByRole("button", { name: "Ctrl" });

    // When: Ctrl is tapped once
    fireEvent.click(ctrl);

    // Then: one-shot shows a dot
    expect(ctrl).toHaveAttribute("data-state", "oneshot");
    expect(ctrl.querySelector('[data-testid="dock-modifier-oneshot"]')).not.toBeNull();

    // When: tapped again inside the lock window
    fireEvent.click(ctrl);

    // Then: locked shows a lock glyph and no ring outline
    expect(ctrl).toHaveAttribute("data-state", "locked");
    expect(ctrl.querySelector('[data-testid="dock-modifier-locked"]')).not.toBeNull();
    expect(ctrl.className).not.toMatch(/ring-2/);
    vi.restoreAllMocks();
  });

  it("drops the bottom safe-area padding while the soft keyboard is open", () => {
    // Given / When: the keyboard is open
    const view = render(<MobileKeyDock onSendKey={vi.fn()} keyboardOpen />);

    // Then: no home-indicator gap above the keyboard
    expect(screen.getByTestId("mobile-key-dock").className).not.toMatch(/pb-safe/);
    view.rerender(<MobileKeyDock onSendKey={vi.fn()} />);
    expect(screen.getByTestId("mobile-key-dock").className).toMatch(/pb-safe/);
  });

  it("styles Ctrl-C with the danger ink on a neutral key rather than dark text on a red tint", () => {
    render(<MobileKeyDock onSendKey={vi.fn()} />);
    const ctrlC = screen.getByRole("button", { name: "Ctrl-C" });
    expect(ctrlC.className).toMatch(/text-chat-danger/);
    expect(ctrlC.className).not.toMatch(/destructive/);
  });

  it("keeps the soft keyboard's field focused through a key press, so the first tap is not lost", () => {
    const onSendKey = vi.fn();
    render(
      <>
        <textarea aria-label="terminal input" />
        <MobileKeyDock onSendKey={onSendKey} keyboardOpen />
      </>,
    );
    const field = screen.getByLabelText("terminal input");
    act(() => field.focus());

    const esc = button("Esc");
    expect(fireEvent.pointerDown(esc)).toBe(false);
    expect(fireEvent.mouseDown(esc)).toBe(false);
    expect(field).toHaveFocus();
    fireEvent.mouseUp(esc);
    fireEvent.click(esc);

    expect(onSendKey).toHaveBeenCalledWith("esc");
    expect(field).toHaveFocus();
  });

  describe("hold to repeat", () => {
    it("sends on press, repeats after the delay at the interval, and stops on pointercancel", () => {
      useFakeTimers();
      const onSendKey = vi.fn();
      render(<MobileKeyDock onSendKey={onSendKey} />);
      const up = button("Up");

      fireEvent.pointerDown(up);
      expect(onSendKey.mock.calls).toEqual([["up"]]);
      act(() => vi.advanceTimersByTime(HOLD_REPEAT_INITIAL_DELAY_MS + HOLD_REPEAT_INTERVAL_MS - 1));
      expect(onSendKey).toHaveBeenCalledTimes(1);
      act(() => vi.advanceTimersByTime(1));
      expect(onSendKey).toHaveBeenCalledTimes(2);
      act(() => vi.advanceTimersByTime(HOLD_REPEAT_INTERVAL_MS * 2));
      expect(onSendKey).toHaveBeenCalledTimes(4);

      fireEvent.pointerCancel(up);
      act(() => vi.advanceTimersByTime(5_000));
      expect(onSendKey).toHaveBeenCalledTimes(4);
      expect(vi.getTimerCount()).toBe(0);
    });

    it("stops on pointerup, pointerleave, lost capture and window blur", () => {
      useFakeTimers();
      const onSendKey = vi.fn();
      render(<MobileKeyDock onSendKey={onSendKey} />);
      const backspace = button("Backspace");
      const release = [
        () => fireEvent.pointerUp(backspace),
        () => fireEvent.pointerLeave(backspace),
        () => fireEvent.lostPointerCapture(backspace),
        () => fireEvent.blur(window),
      ];
      for (const end of release) {
        onSendKey.mockClear();
        fireEvent.pointerDown(backspace);
        act(() => vi.advanceTimersByTime(HOLD_REPEAT_INITIAL_DELAY_MS + HOLD_REPEAT_INTERVAL_MS));
        expect(onSendKey.mock.calls).toEqual([["backspace"], ["backspace"]]);
        end();
        act(() => vi.advanceTimersByTime(1_000));
        expect(onSendKey).toHaveBeenCalledTimes(2);
        expect(vi.getTimerCount()).toBe(0);
      }
    });

    it("leaves no timer behind when the dock unmounts mid-hold", () => {
      useFakeTimers();
      const onSendKey = vi.fn();
      const view = render(<MobileKeyDock onSendKey={onSendKey} />);
      fireEvent.pointerDown(button("Left"));
      act(() => vi.advanceTimersByTime(HOLD_REPEAT_INITIAL_DELAY_MS + 1));
      view.unmount();
      expect(vi.getTimerCount()).toBe(0);
      const sent = onSendKey.mock.calls.length;
      act(() => vi.advanceTimersByTime(1_000));
      expect(onSendKey).toHaveBeenCalledTimes(sent);
    });

    it("sends once for a pointer tap and once for keyboard activation", () => {
      const onSendKey = vi.fn();
      render(<MobileKeyDock onSendKey={onSendKey} />);
      const right = button("Right");
      fireEvent.pointerDown(right);
      fireEvent.pointerUp(right);
      fireEvent.click(right, { detail: 1 });
      expect(onSendKey.mock.calls).toEqual([["right"]]);
      fireEvent.click(right, { detail: 0 });
      expect(onSendKey.mock.calls).toEqual([["right"], ["right"]]);
    });

    it("applies a one-shot modifier to the first repeat only", () => {
      useFakeTimers();
      const onSendKey = vi.fn();
      render(<MobileKeyDock onSendKey={onSendKey} />);
      fireEvent.click(button("Shift"));
      fireEvent.pointerDown(button("Left"));
      act(() => vi.advanceTimersByTime(HOLD_REPEAT_INITIAL_DELAY_MS + HOLD_REPEAT_INTERVAL_MS));
      fireEvent.pointerUp(button("Left"));
      expect(onSendKey.mock.calls).toEqual([["shift-left"], ["left"]]);
      expect(button("Shift")).toHaveAttribute("data-state", "off");
    });
  });

  describe("long press to lock", () => {
    it("locks a modifier held past the threshold and keeps it locked through the release click", () => {
      useFakeTimers();
      render(<MobileKeyDock onSendKey={vi.fn()} />);
      const alt = button("Alt");

      fireEvent.pointerDown(alt);
      act(() => vi.advanceTimersByTime(MODIFIER_LONG_PRESS_MS - 1));
      expect(alt).toHaveAttribute("data-state", "off");
      act(() => vi.advanceTimersByTime(1));
      expect(alt).toHaveAttribute("data-state", "locked");
      expect(alt).toHaveAttribute("aria-pressed", "true");
      fireEvent.pointerUp(alt);
      fireEvent.click(alt, { detail: 1 });
      expect(alt).toHaveAttribute("data-state", "locked");

      // A plain tap on a locked modifier releases it.
      fireEvent.pointerDown(alt);
      fireEvent.pointerUp(alt);
      fireEvent.click(alt, { detail: 1 });
      expect(alt).toHaveAttribute("data-state", "off");
      expect(vi.getTimerCount()).toBe(0);
    });

    it("treats a press released before the threshold as a one-shot tap", () => {
      useFakeTimers();
      render(<MobileKeyDock onSendKey={vi.fn()} />);
      const ctrl = button("Ctrl");
      fireEvent.pointerDown(ctrl);
      act(() => vi.advanceTimersByTime(MODIFIER_LONG_PRESS_MS - 1));
      fireEvent.pointerCancel(ctrl);
      fireEvent.click(ctrl, { detail: 1 });
      act(() => vi.advanceTimersByTime(MODIFIER_LONG_PRESS_MS));
      expect(ctrl).toHaveAttribute("data-state", "oneshot");
    });
  });

  describe("chords, paging and paste", () => {
    it("keeps the existing keys and adds PgUp/PgDn and fixed chords that ignore latched modifiers", () => {
      const onSendKey = vi.fn();
      render(<MobileKeyDock onSendKey={onSendKey} />);
      fireEvent.click(button("More keys"));
      for (const name of ["Esc", "Tab", "Ctrl", "Alt", "Shift", "Ctrl-C", "~", "\\", "Home", "End", "Ctrl-Z", "Ctrl-D"]) {
        expect(button(name)).toBeInTheDocument();
      }

      fireEvent.click(button("Page up"));
      fireEvent.click(button("Page down"));
      fireEvent.click(button("Alt"));
      for (const name of ["Ctrl+A", "Ctrl+E", "Ctrl+R", "Ctrl+L", "Ctrl+K", "Ctrl+W", "Shift+Tab"]) {
        fireEvent.click(button(name));
      }
      expect(onSendKey.mock.calls.map(([key]) => key)).toEqual([
        "pageup", "pagedown", "ctrl-a", "ctrl-e", "ctrl-r", "ctrl-l", "ctrl-k", "ctrl-w", "shift-tab",
      ]);
      // The fixed chords did not consume the latched Alt.
      expect(button("Alt")).toHaveAttribute("data-state", "oneshot");
    });

    it("reads the clipboard only on an explicit Paste tap and hands the text over", async () => {
      const readText = vi.fn(async () => "echo hi");
      Object.defineProperty(navigator, "clipboard", { value: { readText }, configurable: true });
      onTestFinished(() => { Reflect.deleteProperty(navigator, "clipboard"); });
      const onPasteText = vi.fn();
      const onSendKey = vi.fn();
      render(<MobileKeyDock onSendKey={onSendKey} onPasteText={onPasteText} />);
      expect(readText).not.toHaveBeenCalled();

      fireEvent.click(button("More keys"));
      await act(async () => { fireEvent.click(button("Paste")); });
      expect(readText).toHaveBeenCalledTimes(1);
      expect(onPasteText).toHaveBeenCalledWith("echo hi");
      expect(onSendKey).not.toHaveBeenCalled();
    });

    it("hides Paste when nothing can receive the text", () => {
      render(<MobileKeyDock onSendKey={vi.fn()} />);
      fireEvent.click(button("More keys"));
      expect(screen.queryByRole("button", { name: "Paste" })).toBeNull();
    });
  });

  describe("arrow pad and trackpad", () => {
    it("maps drag deltas to arrows past the deadzone, one per step on the dominant axis", () => {
      expect(trackpadSteps(13, 0)).toMatchObject({ action: null, count: 0 });
      expect(trackpadSteps(15, 2)).toMatchObject({ action: null, count: 0 });
      expect(trackpadSteps(40, 3)).toEqual({ action: "right", count: 2, consumedX: 36, consumedY: 0 });
      expect(trackpadSteps(-5, -37)).toEqual({ action: "up", count: 2, consumedX: 0, consumedY: -36 });
    });

    it("turns a trackpad drag into arrow keys and stops at release", () => {
      stubPointerEvents();
      const onSendKey = vi.fn();
      render(<MobileKeyDock onSendKey={onSendKey} />);
      fireEvent.click(button("More keys"));
      fireEvent.click(button("Arrow pad"));
      expect(button("Arrow pad")).toHaveAttribute("aria-pressed", "true");
      const pad = screen.getByTestId("mobile-key-dock-trackpad");

      fireEvent.pointerDown(pad, { clientX: 100, clientY: 100 });
      fireEvent.pointerMove(pad, { clientX: 110, clientY: 100 });
      expect(onSendKey).not.toHaveBeenCalled();
      fireEvent.pointerMove(pad, { clientX: 140, clientY: 100 });
      fireEvent.pointerMove(pad, { clientX: 140, clientY: 140 });
      fireEvent.pointerUp(pad, { clientX: 140, clientY: 140 });
      fireEvent.pointerMove(pad, { clientX: 300, clientY: 300 });
      expect(onSendKey.mock.calls.map(([key]) => key)).toEqual(["right", "right", "down", "down"]);
    });

    it("offers a D-pad whose keys hold-repeat like the navigation row", () => {
      useFakeTimers();
      const onSendKey = vi.fn();
      render(<MobileKeyDock onSendKey={onSendKey} />);
      fireEvent.click(button("More keys"));
      fireEvent.click(button("Arrow pad"));
      fireEvent.pointerDown(button("Pad down"));
      act(() => vi.advanceTimersByTime(HOLD_REPEAT_INITIAL_DELAY_MS + HOLD_REPEAT_INTERVAL_MS));
      fireEvent.pointerCancel(button("Pad down"));
      act(() => vi.advanceTimersByTime(1_000));
      expect(onSendKey.mock.calls).toEqual([["down"], ["down"]]);
      expect(vi.getTimerCount()).toBe(0);
    });
  });

  describe("floating mini dock", () => {
    it("collapses to Esc / Ctrl / Enter / Expand, snaps to the nearer edge after a drag, and expands back", () => {
      stubPointerEvents();
      const onSendKey = vi.fn();
      render(<MobileKeyDock onSendKey={onSendKey} />);
      fireEvent.click(button("More keys"));
      fireEvent.click(button("Mini dock"));

      const mini = screen.getByTestId("mobile-key-dock-mini");
      expect(screen.queryByTestId("mobile-key-dock")).toBeNull();
      expect(mini).toHaveAttribute("data-side", "right");
      fireEvent.click(button("Esc"));
      fireEvent.click(button("Ctrl"));
      expect(button("Ctrl")).toHaveAttribute("data-state", "oneshot");
      fireEvent.click(button("Enter"));
      expect(onSendKey.mock.calls.map(([key]) => key)).toEqual(["esc", "ctrl-enter"]);

      const handle = screen.getByTestId("mobile-key-dock-mini-handle");
      const startTop = Math.round(window.innerHeight / 2);
      fireEvent.pointerDown(handle, { clientX: window.innerWidth - 20, clientY: startTop });
      fireEvent.pointerMove(handle, { clientX: 30, clientY: startTop - 100 });
      fireEvent.pointerUp(handle, { clientX: 30, clientY: startTop - 100 });
      expect(mini).toHaveAttribute("data-side", "left");
      expect(mini.style.top).toBe(`${startTop - 100}px`);
      expect(mini.style.left).toBe("8px");

      fireEvent.click(button("Expand key dock"));
      expect(screen.queryByTestId("mobile-key-dock-mini")).toBeNull();
      expect(screen.getByTestId("mobile-key-dock")).toBeInTheDocument();
    });

    it("keeps a drag inside the visible viewport", () => {
      stubPointerEvents();
      render(<MobileKeyDock onSendKey={vi.fn()} />);
      fireEvent.click(button("More keys"));
      fireEvent.click(button("Mini dock"));
      const handle = screen.getByTestId("mobile-key-dock-mini-handle");
      fireEvent.pointerDown(handle, { clientX: 900, clientY: 300 });
      fireEvent.pointerMove(handle, { clientX: 900, clientY: -5_000 });
      fireEvent.pointerUp(handle, { clientX: 900, clientY: -5_000 });
      expect(screen.getByTestId("mobile-key-dock-mini").style.top).toBe("8px");
    });
  });

  describe("arrow swipe shortcuts and hide keyboard", () => {
    it("emits Home/End/PageUp/PageDown on upward swipe (dy <= -28px) on arrow keys with haptic tick", () => {
      stubPointerEvents();
      const onSendKey = vi.fn();
      render(<MobileKeyDock onSendKey={onSendKey} />);

      expect(ARROW_SWIPE_THRESHOLD_PX).toBe(-28);

      const cases: ReadonlyArray<[label: string, expected: string]> = [
        ["Left", ARROW_SWIPE_SEQUENCES.left],
        ["Right", ARROW_SWIPE_SEQUENCES.right],
        ["Up", ARROW_SWIPE_SEQUENCES.up],
        ["Down", ARROW_SWIPE_SEQUENCES.down],
      ];

      for (const [label, expected] of cases) {
        onSendKey.mockClear();
        mockHaptic.mockClear();
        const arrowBtn = button(label);

        fireEvent.pointerDown(arrowBtn, { clientX: 50, clientY: 100 });
        fireEvent.pointerMove(arrowBtn, { clientX: 50, clientY: 72 });
        fireEvent.pointerUp(arrowBtn, { clientX: 50, clientY: 72 });

        expect(onSendKey).toHaveBeenCalledWith(expected);
        expect(mockHaptic).toHaveBeenCalledWith("light");
      }
    });

    it("does not emit swipe-up sequence when upward movement is shorter than 28px", () => {
      stubPointerEvents();
      const onSendKey = vi.fn();
      render(<MobileKeyDock onSendKey={onSendKey} />);

      const leftBtn = button("Left");
      fireEvent.pointerDown(leftBtn, { clientX: 50, clientY: 100 });
      fireEvent.pointerMove(leftBtn, { clientX: 50, clientY: 80 });
      fireEvent.pointerUp(leftBtn, { clientX: 50, clientY: 80 });

      expect(onSendKey).toHaveBeenCalledWith("left");
      expect(onSendKey).not.toHaveBeenCalledWith("\x1b[H");
    });

    it("calls onHideKeyboard when Hide keyboard button is clicked", () => {
      const onSendKey = vi.fn();
      const onHideKeyboard = vi.fn();
      render(<MobileKeyDock onSendKey={onSendKey} onHideKeyboard={onHideKeyboard} />);

      fireEvent.click(screen.getByTestId("mobile-key-dock-hide-keyboard"));

      expect(onHideKeyboard).toHaveBeenCalledTimes(1);
      expect(mockHaptic).toHaveBeenCalledWith("selection");
    });

    it("blurs the active element when Hide keyboard is clicked without onHideKeyboard prop", () => {
      const onSendKey = vi.fn();
      const input = document.createElement("input");
      document.body.appendChild(input);
      input.focus();
      const blurSpy = vi.spyOn(input, "blur");

      render(<MobileKeyDock onSendKey={onSendKey} />);
      fireEvent.click(screen.getByTestId("mobile-key-dock-hide-keyboard"));

      expect(blurSpy).toHaveBeenCalledTimes(1);
      input.remove();
    });
  });

  describe("customizable key bar packs, favorites, editor, and ferryx.* persistence", () => {
    it("switches to the built-in Agent / Q&A pack and sends 질문=Alt+A, 다음=Alt+Down, /answer", () => {
      const onSendKey = vi.fn();
      render(<MobileKeyDock onSendKey={onSendKey} />);

      fireEvent.click(button("More keys"));
      const agentPackTab = screen.getByTestId(`mobile-key-pack-${AGENT_QA_PACK_ID}`);
      expect(agentPackTab.className).toMatch(/min-h-11/);
      fireEvent.click(agentPackTab);

      expect(agentPackTab).toHaveAttribute("aria-selected", "true");
      fireEvent.click(button("질문"));
      fireEvent.click(button("다음"));
      fireEvent.click(button("/answer"));

      expect(onSendKey.mock.calls.map(([key]) => key)).toEqual(["\u001ba", "\u001b[1;3B", "/answer"]);
      expect(window.localStorage.getItem(MOBILE_KEY_DOCK_CONFIG_STORAGE_KEY)).toContain(`"activePackId":"${AGENT_QA_PACK_ID}"`);
      expect(MOBILE_KEY_DOCK_CONFIG_STORAGE_KEY.startsWith("ferryx.")).toBe(true);
    });

    it("adds custom favorite 질문=Alt+A in the editor, persists under ferryx.*, round-trips on reload, and sends exact Alt+A bytes", () => {
      const onSendKey = vi.fn();
      const view = render(<MobileKeyDock onSendKey={onSendKey} />);

      fireEvent.click(button("More keys"));
      fireEvent.click(screen.getByTestId("mobile-key-dock-customize"));

      fireEvent.change(screen.getByTestId("mobile-key-editor-label"), { target: { value: "질문" } });
      fireEvent.change(screen.getByTestId("mobile-key-editor-sequence"), { target: { value: "Alt+A" } });
      fireEvent.click(screen.getByTestId("mobile-key-editor-add"));

      // Persisted under canonical ferryx.* storage key (never legacy orca.*/rorca.*)
      const raw = window.localStorage.getItem(MOBILE_KEY_DOCK_CONFIG_STORAGE_KEY);
      expect(raw).not.toBeNull();
      for (let i = 0; i < window.localStorage.length; i += 1) {
        const key = window.localStorage.key(i) ?? "";
        expect(key).not.toMatch(/^(orca|rorca)\./);
      }

      const reloaded = loadMobileKeyDockConfig();
      expect(reloaded.favorites).toHaveLength(1);
      expect(reloaded.favorites[0]).toMatchObject({ label: "질문", sequence: "\u001ba", chordLabel: "Alt+A" });

      // Unmount and remount to verify persistence round-trip in the dock UI
      view.unmount();
      const onSendKeyAfterReload = vi.fn();
      render(<MobileKeyDock onSendKey={onSendKeyAfterReload} />);

      const favRow = screen.getByTestId("mobile-key-dock-favorites");
      const favButton = button("질문");
      expect(favRow.contains(favButton)).toBe(true);
      expect(favButton.className).toMatch(/min-h-11/);

      fireEvent.click(favButton);
      expect(onSendKeyAfterReload).toHaveBeenCalledWith("\u001ba");
    });

    it("reorders, deletes, and resets favorites in the key editor sheet", () => {
      render(<MobileKeyDock onSendKey={vi.fn()} />);
      fireEvent.click(button("More keys"));
      fireEvent.click(screen.getByTestId("mobile-key-dock-customize"));

      fireEvent.click(screen.getByTestId("mobile-key-editor-preset-builtin-agent-ask"));
      fireEvent.click(screen.getByTestId("mobile-key-editor-preset-builtin-agent-next"));
      expect(loadMobileKeyDockConfig().favorites.map((item) => item.label)).toEqual(["질문", "다음"]);

      // Reorder: move 다음 up
      fireEvent.click(button("Move 다음 up"));
      expect(loadMobileKeyDockConfig().favorites.map((item) => item.label)).toEqual(["다음", "질문"]);

      // Delete 다음
      fireEvent.click(button("Delete 다음"));
      expect(loadMobileKeyDockConfig().favorites.map((item) => item.label)).toEqual(["질문"]);

      // Reset defaults clears favorites and removes persisted override
      fireEvent.click(screen.getByTestId("mobile-key-editor-reset"));
      expect(loadMobileKeyDockConfig().favorites).toEqual([]);
      expect(window.localStorage.getItem(MOBILE_KEY_DOCK_CONFIG_STORAGE_KEY)).toBeNull();
    });

    it("rejects empty label or invalid control sequence inline without corrupting persisted state", () => {
      render(<MobileKeyDock onSendKey={vi.fn()} />);
      fireEvent.click(button("More keys"));
      fireEvent.click(screen.getByTestId("mobile-key-dock-customize"));

      // Seed one valid favorite first
      fireEvent.change(screen.getByTestId("mobile-key-editor-label"), { target: { value: "질문" } });
      fireEvent.change(screen.getByTestId("mobile-key-editor-sequence"), { target: { value: "\\u001ba" } });
      fireEvent.click(screen.getByTestId("mobile-key-editor-add"));
      const snapshotBeforeInvalid = window.localStorage.getItem(MOBILE_KEY_DOCK_CONFIG_STORAGE_KEY);
      expect(snapshotBeforeInvalid).not.toBeNull();

      // 1. Empty label rejected
      fireEvent.change(screen.getByTestId("mobile-key-editor-label"), { target: { value: "   " } });
      fireEvent.change(screen.getByTestId("mobile-key-editor-sequence"), { target: { value: "Alt+B" } });
      fireEvent.click(screen.getByTestId("mobile-key-editor-add"));
      expect(screen.getByTestId("mobile-key-editor-error")).toHaveTextContent(/label is required/i);
      expect(window.localStorage.getItem(MOBILE_KEY_DOCK_CONFIG_STORAGE_KEY)).toBe(snapshotBeforeInvalid);

      // 2. Invalid control sequence rejected
      fireEvent.change(screen.getByTestId("mobile-key-editor-label"), { target: { value: "Bad" } });
      fireEvent.change(screen.getByTestId("mobile-key-editor-sequence"), { target: { value: "Ctrl+NotAKey" } });
      fireEvent.click(screen.getByTestId("mobile-key-editor-add"));
      expect(screen.getByTestId("mobile-key-editor-error")).toHaveTextContent(/invalid/i);
      expect(window.localStorage.getItem(MOBILE_KEY_DOCK_CONFIG_STORAGE_KEY)).toBe(snapshotBeforeInvalid);

      // 3. Incomplete escape literal rejected
      fireEvent.change(screen.getByTestId("mobile-key-editor-label"), { target: { value: "BrokenEsc" } });
      fireEvent.change(screen.getByTestId("mobile-key-editor-sequence"), { target: { value: "\\xZZ" } });
      fireEvent.click(screen.getByTestId("mobile-key-editor-add"));
      expect(screen.getByTestId("mobile-key-editor-error")).toHaveTextContent(/invalid escape/i);
      expect(window.localStorage.getItem(MOBILE_KEY_DOCK_CONFIG_STORAGE_KEY)).toBe(snapshotBeforeInvalid);
    });
  });
});
