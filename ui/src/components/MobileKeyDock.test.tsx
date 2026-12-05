import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  HOLD_ENTER_DELAY_MS,
  HOLD_REPEAT_DELAY_MS,
  HOLD_REPEAT_INTERVAL_MS,
  MobileKeyDock,
} from "./MobileKeyDock";

describe("MobileKeyDock", () => {
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("keeps Enter, the arrows, Slash, More keys and the Line toggle in fixed grid rows instead of a hidden scroller", () => {
    // Given: a dock with the input-mode toggle
    render(<MobileKeyDock onSendKey={vi.fn()} inputMode="direct" onInputModeChange={vi.fn()} />);

    // Then: no row relies on horizontal overflow, and every primary key is present
    const dock = screen.getByTestId("mobile-key-dock");
    expect(dock.innerHTML).not.toMatch(/overflow-x-auto/);
    for (const name of ["Enter", "Left", "Up", "Down", "Right", "/", "More keys", "Ctrl-C"]) {
      expect(screen.getByRole("button", { name })).toBeInTheDocument();
    }
    expect(screen.getByRole("button", { name: "Line" })).toHaveAttribute("aria-pressed", "false");

    // And: expanding More keys never duplicates the slash key
    fireEvent.click(screen.getByRole("button", { name: "More keys" }));
    expect(screen.getAllByRole("button", { name: "/" })).toHaveLength(1);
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

  it("repeats held navigation keys, consuming one-shot Shift once while keeping locked Shift across repeats", () => {
    vi.useFakeTimers();
    const vibrate = vi.fn();
    Object.defineProperty(navigator, "vibrate", { configurable: true, value: vibrate });
    const onSendKey = vi.fn();
    render(<MobileKeyDock onSendKey={onSendKey} />);

    const shift = screen.getByRole("button", { name: "Shift" });
    const left = screen.getByRole("button", { name: "Left" });

    // One-shot Shift applies only to the first hold tick, then plain repeats continue without buzzer spam.
    fireEvent.click(shift);
    vibrate.mockClear();

    fireEvent.pointerDown(left, { pointerType: "touch", button: 0 });
    act(() => {
      vi.advanceTimersByTime(HOLD_REPEAT_DELAY_MS + HOLD_REPEAT_INTERVAL_MS * 2);
    });
    fireEvent.pointerUp(left);
    fireEvent.click(left);

    expect(onSendKey.mock.calls.map(([key]) => key)).toEqual(["shift-left", "left", "left"]);
    expect(vibrate).toHaveBeenCalledTimes(1);

    // A subsequent normal tap after a drag-out hold (no synthetic click) is never swallowed.
    onSendKey.mockClear();
    fireEvent.pointerDown(left, { pointerType: "touch", button: 0 });
    act(() => {
      vi.advanceTimersByTime(HOLD_REPEAT_DELAY_MS);
    });
    fireEvent.pointerLeave(left);
    expect(onSendKey.mock.calls.map(([key]) => key)).toEqual(["left"]);

    onSendKey.mockClear();
    fireEvent.pointerDown(left, { pointerType: "touch", button: 0 });
    fireEvent.pointerUp(left);
    fireEvent.click(left);
    expect(onSendKey.mock.calls.map(([key]) => key)).toEqual(["left"]);

    // Locked Shift applies to every repeated arrow.
    onSendKey.mockClear();
    fireEvent.click(shift);
    fireEvent.click(shift);
    expect(shift).toHaveAttribute("data-state", "locked");

    fireEvent.pointerDown(left, { pointerType: "touch", button: 0 });
    act(() => {
      vi.advanceTimersByTime(HOLD_REPEAT_DELAY_MS + HOLD_REPEAT_INTERVAL_MS);
    });
    fireEvent.pointerUp(left);
    fireEvent.click(left);
    expect(onSendKey.mock.calls.map(([key]) => key)).toEqual(["shift-left", "shift-left"]);

    Reflect.deleteProperty(navigator, "vibrate");
  });

  it("stops repeating immediately if window loses focus mid-hold", () => {
    vi.useFakeTimers();
    const onSendKey = vi.fn();
    render(<MobileKeyDock onSendKey={onSendKey} />);
    const right = screen.getByRole("button", { name: "Right" });

    fireEvent.pointerDown(right, { pointerType: "touch", button: 0 });
    act(() => {
      vi.advanceTimersByTime(HOLD_REPEAT_DELAY_MS);
    });
    expect(onSendKey).toHaveBeenCalledTimes(1);

    act(() => {
      window.dispatchEvent(new Event("blur"));
      vi.advanceTimersByTime(HOLD_REPEAT_INTERVAL_MS * 5);
    });
    expect(onSendKey).toHaveBeenCalledTimes(1);
  });

  it("switches direct input into multi-line mode when Enter is held without sending carriage return", () => {
    vi.useFakeTimers();
    const onSendKey = vi.fn();
    const onInputModeChange = vi.fn();
    render(
      <MobileKeyDock
        onSendKey={onSendKey}
        inputMode="direct"
        onInputModeChange={onInputModeChange}
      />,
    );

    const enter = screen.getByRole("button", { name: "Enter" });
    fireEvent.pointerDown(enter, { pointerType: "touch", button: 0 });
    act(() => {
      vi.advanceTimersByTime(HOLD_ENTER_DELAY_MS);
    });
    fireEvent.pointerUp(enter);
    fireEvent.click(enter);

    expect(onInputModeChange).toHaveBeenCalledWith("line");
    expect(onSendKey).not.toHaveBeenCalled();
  });
});
