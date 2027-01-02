import { cleanup, fireEvent, renderHook } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import { useShortcuts } from "./shortcuts";
import { supervisorViewHandlers, supervisorViewTakes } from "./supervisorViewShortcuts";

afterEach(cleanup);

const tabHandlers = () => ({
  "tab.close": vi.fn(),
  "tab.next": vi.fn(),
  "terminal.splitRight": vi.fn(),
  "settings.toggle": vi.fn(),
});

it("closes only the view on close tab and keeps every chord off the tab behind it", () => {
  const behind = tabHandlers();
  const closeView = vi.fn();
  const handlers = supervisorViewHandlers(behind, closeView);
  renderHook(() => useShortcuts(handlers, { isMac: false, isTauriRuntime: true }));

  fireEvent.keyDown(window, { key: "w", code: "KeyW", ctrlKey: true, shiftKey: true });
  expect(closeView).toHaveBeenCalledTimes(1);
  expect(behind["tab.close"]).not.toHaveBeenCalled();

  // Consumed, so the chord is not typed into the shown pane either.
  expect(fireEvent.keyDown(window, { key: "Tab", code: "Tab", ctrlKey: true })).toBe(false);
  expect(behind["tab.next"]).not.toHaveBeenCalled();

  // Typed into the terminal, Ctrl+W and Ctrl+C are the shell's: they reach the shown pane.
  const terminal = document.body.appendChild(document.createElement("div"));
  terminal.className = "terminal-host";
  expect(fireEvent.keyDown(terminal, { key: "w", code: "KeyW", ctrlKey: true })).toBe(true);
  expect(fireEvent.keyDown(terminal, { key: "c", code: "KeyC", ctrlKey: true })).toBe(true);
  expect(closeView).toHaveBeenCalledTimes(1);
  terminal.remove();
});

it("decides the same for a native menu action, and leaves app-wide actions alone", () => {
  const behind = tabHandlers();
  const closeView = vi.fn();
  expect(supervisorViewTakes("terminal.splitRight", closeView)).toBe(true);
  expect(closeView).not.toHaveBeenCalled();
  expect(supervisorViewTakes("tab.close", closeView)).toBe(true);
  expect(closeView).toHaveBeenCalledTimes(1);
  expect(supervisorViewTakes("settings.toggle", closeView)).toBe(false);
  expect(supervisorViewHandlers(behind, closeView)["settings.toggle"]).toBe(behind["settings.toggle"]);
  expect(supervisorViewTakes("tab.close", null)).toBe(false);
  expect(supervisorViewHandlers(behind, null)).toBe(behind);
});
