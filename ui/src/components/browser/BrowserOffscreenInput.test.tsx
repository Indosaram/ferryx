import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { BrowserOffscreenInput } from "./BrowserOffscreenInput";

type Handler = (event: { payload: unknown }) => void;
const events = vi.hoisted(() => ({ handlers: new Map<string, Handler[]>() }));
const ipc = vi.hoisted(() => ({ invoke: vi.fn() }));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, handler: Handler) => {
    events.handlers.set(name, [...(events.handlers.get(name) ?? []), handler]);
    return () => events.handlers.set(name, (events.handlers.get(name) ?? []).filter((h) => h !== handler));
  }),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: ipc.invoke, isTauri: () => true }));

function emit(name: string, payload: unknown) {
  act(() => {
    for (const handler of events.handlers.get(name) ?? []) handler({ payload });
  });
}

const sent = () =>
  ipc.invoke.mock.calls.filter(([command]) => command === "cmd_browser_osr_input").map(([, args]) => (args as { input: unknown }).input);

describe("BrowserOffscreenInput", () => {
  beforeEach(() => {
    ipc.invoke.mockReset();
    ipc.invoke.mockResolvedValue(undefined);
    events.handlers.clear();
  });
  afterEach(cleanup);

  it("forwards clicks in pane coordinates and takes the keyboard", () => {
    render(<BrowserOffscreenInput browserId="b1" />);
    const layer = screen.getByTestId("browser-offscreen-input");
    layer.getBoundingClientRect = () => ({ left: 100, top: 50, right: 900, bottom: 650, width: 800, height: 600, x: 100, y: 50, toJSON: () => ({}) });
    fireEvent.mouseDown(layer, { clientX: 130, clientY: 70, button: 0, detail: 2 });
    fireEvent.mouseUp(layer, { clientX: 130, clientY: 70, button: 0, detail: 2 });
    expect(sent()).toContainEqual({ kind: "mouse", action: "down", x: 30, y: 20, button: "left", clicks: 2, modifiers: 0 });
    expect(sent()).toContainEqual({ kind: "mouse", action: "up", x: 30, y: 20, button: "left", clicks: 2, modifiers: 0 });
    expect(document.activeElement).toBe(screen.getByTestId("browser-offscreen-keyboard"));
    expect(sent()).toContainEqual({ kind: "focus", focused: true });
  });

  it("forwards typed keys and composed text to the page", () => {
    render(<BrowserOffscreenInput browserId="b1" />);
    const keyboard = screen.getByTestId("browser-offscreen-keyboard");
    fireEvent.keyDown(keyboard, { key: "x", code: "KeyX", keyCode: 88 });
    expect(sent()).toContainEqual({ kind: "key", action: "char", keyCode: 88, nativeCode: 53, character: 120, modifiers: 0 });
    fireEvent.compositionStart(keyboard, { data: "" });
    fireEvent.compositionUpdate(keyboard, { data: "한" });
    fireEvent.compositionEnd(keyboard, { data: "한글" });
    expect(sent()).toContainEqual({ kind: "ime", action: "set", text: "한", start: 1, end: 1 });
    expect(sent()).toContainEqual({ kind: "ime", action: "commit", text: "한글" });
  });

  it("leaves a chord Ferryx claimed out of the page", () => {
    const claim = (event: KeyboardEvent) => {
      if (event.ctrlKey && event.key === "t") event.preventDefault();
    };
    window.addEventListener("keydown", claim, true);
    try {
      render(<BrowserOffscreenInput browserId="b1" />);
      const keyboard = screen.getByTestId("browser-offscreen-keyboard");
      fireEvent.keyDown(keyboard, { key: "t", code: "KeyT", keyCode: 84, ctrlKey: true });
      expect(sent().filter((input) => (input as { kind: string }).kind === "key")).toEqual([]);
    } finally {
      window.removeEventListener("keydown", claim, true);
    }
  });

  it("follows the page's cursor for its own tab only", () => {
    render(<BrowserOffscreenInput browserId="b1" />);
    const layer = screen.getByTestId("browser-offscreen-input");
    return vi.waitFor(() => expect(events.handlers.get("browser_osr_cursor")?.length ?? 0).toBeGreaterThan(0)).then(() => {
      emit("browser_osr_cursor", { browserId: "other", cursor: "text" });
      expect(layer.style.cursor).toBe("default");
      emit("browser_osr_cursor", { browserId: "b1", cursor: "pointer" });
      expect(layer.style.cursor).toBe("pointer");
    });
  });

  it("opens native popup menu on browser_osr_context_menu and sends selected command id", async () => {
    render(<BrowserOffscreenInput browserId="b1" />);
    const layer = screen.getByTestId("browser-offscreen-input");
    layer.getBoundingClientRect = () => ({ left: 100, top: 50, right: 900, bottom: 650, width: 800, height: 600, x: 100, y: 50, toJSON: () => ({}) });
    await vi.waitFor(() => expect(events.handlers.get("browser_osr_context_menu")?.length ?? 0).toBeGreaterThan(0));

    emit("browser_osr_context_menu", {
      browserId: "b1",
      requestId: 12,
      x: 40,
      y: 30,
      items: [{ kind: "item", id: "110", label: "Copy", enabled: true }],
    });

    await vi.waitFor(() => expect(ipc.invoke.mock.calls.some(([cmd]) => cmd === "cmd_native_popup_menu")).toBe(true));
    const popupCall = ipc.invoke.mock.calls.find(([cmd]) => cmd === "cmd_native_popup_menu")!;
    const popupArgs = popupCall[1] as { items: Array<{ id: string; label: string }>; position: { x: number; y: number } };
    expect(popupArgs.position).toEqual({ x: 140, y: 80 });
    expect(popupArgs.items[0]?.label).toBe("Copy");

    emit("ferryx://menu-action", { id: popupArgs.items[0]!.id });
    await vi.waitFor(() => {
      expect(sent()).toContainEqual({ kind: "contextMenuSelect", requestId: 12, commandId: 110 });
    });
  });

  it("cancels pending OSR context menu when dismissed without selecting an item", async () => {
    vi.useFakeTimers();
    try {
      render(<BrowserOffscreenInput browserId="b1" />);
      // Only the pane on screen answers; a layer without an area is a hidden pane.
      const layer = screen.getByTestId("browser-offscreen-input");
      layer.getBoundingClientRect = () => ({ left: 100, top: 50, right: 900, bottom: 650, width: 800, height: 600, x: 100, y: 50, toJSON: () => ({}) });
      await vi.waitFor(() => expect(events.handlers.get("browser_osr_context_menu")?.length ?? 0).toBeGreaterThan(0));

      emit("browser_osr_context_menu", {
        browserId: "b1",
        requestId: 19,
        x: 10,
        y: 20,
        items: [{ kind: "item", id: "200", label: "Inspect", enabled: true }],
      });

      await vi.waitFor(() => expect(ipc.invoke.mock.calls.some(([cmd]) => cmd === "cmd_native_popup_menu")).toBe(true));
      await act(async () => {
        await vi.advanceTimersByTimeAsync(250);
      });
      expect(sent()).toContainEqual({ kind: "contextMenuSelect", requestId: 19, commandId: null });
    } finally {
      vi.useRealTimers();
    }
  });
});
