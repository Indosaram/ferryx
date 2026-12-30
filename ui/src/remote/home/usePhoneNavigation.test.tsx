import { act, renderHook, waitFor } from "@testing-library/react";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { OVERLAY_HISTORY_KEY, PHONE_HISTORY_KEY, useOverlayHistory, usePhoneNavigation } from "./usePhoneNavigation";

function popTo(state: unknown) {
  act(() => {
    window.dispatchEvent(new PopStateEvent("popstate", { state }));
  });
}

/** The platform back gesture: a real traversal, awaited through the popstate it fires. */
async function goBack() {
  await act(async () => {
    const popped = new Promise((resolve) => window.addEventListener("popstate", resolve, { once: true }));
    window.history.back();
    await popped;
  });
}

afterEach(() => {
  window.history.replaceState(null, "");
});

describe("usePhoneNavigation", () => {
  it("starts on the Worktrees home and anchors that entry in history", () => {
    const { result } = renderHook(() => usePhoneNavigation(true));
    expect(result.current.screen).toEqual({ kind: "home", destination: "worktrees" });
    expect(window.history.state?.[PHONE_HISTORY_KEY]).toEqual({ kind: "home", destination: "worktrees" });
  });

  it("replaces the entry on a tab switch and pushes one per opened session", () => {
    const { result } = renderHook(() => usePhoneNavigation(true));
    const start = window.history.length;
    act(() => result.current.selectTab("worktrees"));
    act(() => result.current.selectTab("supervisor"));
    act(() => result.current.selectTab("worktrees"));
    expect(window.history.length).toBe(start);
    expect(window.history.state?.[PHONE_HISTORY_KEY]).toEqual({ kind: "home", destination: "worktrees" });
    act(() => result.current.openSession());
    expect(window.history.length).toBe(start + 1);
    expect(result.current.screen).toEqual({ kind: "session", from: "worktrees" });
    expect(result.current.destination).toBe("worktrees");
  });

  it("returns to the destination the session came from when the platform back fires", () => {
    const { result } = renderHook(() => usePhoneNavigation(true));
    act(() => result.current.selectTab("worktrees"));
    const homeState = window.history.state;
    act(() => result.current.openSession());
    popTo(homeState);
    expect(result.current.screen).toEqual({ kind: "home", destination: "worktrees" });
  });

  it("treats an entry it did not write as the home of the open session", () => {
    const { result } = renderHook(() => usePhoneNavigation(true));
    act(() => result.current.selectTab("worktrees"));
    act(() => result.current.openSession());
    popTo(null);
    expect(result.current.screen).toEqual({ kind: "home", destination: "worktrees" });
  });

  it("keeps the tab a menu item chose when that menu's own entry is popped", () => {
    const { result } = renderHook(() => usePhoneNavigation(true));
    act(() => result.current.selectTab("supervisor"));
    const underMenu = window.history.state;
    const menu = renderHook(() => useOverlayHistory(true, vi.fn()));
    act(() => result.current.selectTab("worktrees"));
    menu.unmount();
    popTo(underMenu);
    expect(result.current.screen).toEqual({ kind: "home", destination: "worktrees" });
  });

  it("opens a session from a menu in that menu's entry, so one back returns home", () => {
    const { result } = renderHook(() => usePhoneNavigation(true));
    renderHook(() => useOverlayHistory(true, vi.fn()));
    const withMenu = window.history.length;
    act(() => result.current.openSession());
    expect(window.history.length).toBe(withMenu);
    expect(window.history.state?.[OVERLAY_HISTORY_KEY]).toBeUndefined();
    expect(result.current.screen).toEqual({ kind: "session", from: "worktrees" });
  });

  it("neither reads nor writes history while disabled", () => {
    window.history.replaceState({ other: 1 }, "");
    const start = window.history.length;
    const { result } = renderHook(() => usePhoneNavigation(false));
    act(() => result.current.selectTab("worktrees"));
    act(() => result.current.openSession());
    expect(window.history.length).toBe(start);
    expect(window.history.state).toEqual({ other: 1 });
    popTo({ [PHONE_HISTORY_KEY]: { kind: "home", destination: "worktrees" } });
    expect(result.current.screen).toEqual({ kind: "session", from: "worktrees" });
  });

  it("keeps the tab across a layout flip and drops only the pushed session", () => {
    const { result, rerender } = renderHook(({ on }) => usePhoneNavigation(on), { initialProps: { on: true } });
    act(() => result.current.selectTab("worktrees"));
    act(() => result.current.openSession());
    rerender({ on: false });
    expect(result.current.screen).toEqual({ kind: "home", destination: "worktrees" });
  });

  it("returns to the session it left, or one opened meanwhile, when the layout narrows again", () => {
    const { result, rerender } = renderHook(({ on, session }) => usePhoneNavigation(on, session), {
      initialProps: { on: true, session: "a" as string | null },
    });
    act(() => result.current.openSession());
    const opened = window.history.length;
    rerender({ on: false, session: "a" });
    rerender({ on: true, session: "a" });
    expect(result.current.screen).toEqual({ kind: "session", from: "worktrees" });
    expect(window.history.length).toBe(opened);

    // Left from the home screen: only a session opened while wide is shown.
    popTo({ [PHONE_HISTORY_KEY]: { kind: "home", destination: "worktrees" } });
    rerender({ on: false, session: "a" });
    rerender({ on: true, session: "a" });
    expect(result.current.screen).toEqual({ kind: "home", destination: "worktrees" });
    rerender({ on: false, session: "a" });
    rerender({ on: false, session: "b" });
    rerender({ on: true, session: "b" });
    expect(result.current.screen).toEqual({ kind: "session", from: "worktrees" });
    expect(window.history.state?.[PHONE_HISTORY_KEY]).toEqual({ kind: "session", from: "worktrees" });
  });

  it("resets to the Worktrees default on reset (sign-out)", () => {
    const { result } = renderHook(() => usePhoneNavigation(true));
    act(() => result.current.selectTab("supervisor"));
    act(() => result.current.reset());
    expect(result.current.screen).toEqual({ kind: "home", destination: "worktrees" });
    expect(window.history.state?.[PHONE_HISTORY_KEY]).toEqual({ kind: "home", destination: "worktrees" });
  });

  it("stays on home and reaches the home history entry when back runs while an overlay pop is pending", async () => {
    const { result } = renderHook(() => usePhoneNavigation(true));
    act(() => result.current.openSession());
    const sheet = renderHook(({ open }) => useOverlayHistory(open, vi.fn()), { initialProps: { open: true } });

    act(() => {
      sheet.rerender({ open: false });
      result.current.back();
    });

    expect(result.current.screen).toEqual({ kind: "home", destination: "worktrees" });
    await waitFor(() => {
      expect(window.history.state?.[PHONE_HISTORY_KEY]).toEqual({ kind: "home", destination: "worktrees" });
      expect(window.history.state?.[OVERLAY_HISTORY_KEY]).toBeUndefined();
    });
    expect(result.current.screen).toEqual({ kind: "home", destination: "worktrees" });
  });

  it("stays on home and reaches the home history entry when back runs while an overlay pop is in flight", async () => {
    const { result } = renderHook(() => usePhoneNavigation(true));
    act(() => result.current.openSession());
    const sheet = renderHook(({ open }) => useOverlayHistory(open, vi.fn()), { initialProps: { open: true } });

    sheet.rerender({ open: false });
    await Promise.resolve();
    act(() => result.current.back());

    expect(result.current.screen).toEqual({ kind: "home", destination: "worktrees" });
    await waitFor(() => {
      expect(window.history.state?.[PHONE_HISTORY_KEY]).toEqual({ kind: "home", destination: "worktrees" });
      expect(window.history.state?.[OVERLAY_HISTORY_KEY]).toBeUndefined();
    });
    expect(result.current.screen).toEqual({ kind: "home", destination: "worktrees" });
  });

  it("pushes a clean session entry when reopened while a closing overlay pop is in flight", async () => {
    const { result } = renderHook(() => usePhoneNavigation(true));
    act(() => result.current.openSession());
    const sessionState = window.history.state;
    const sheet = renderHook(({ open }) => useOverlayHistory(open, vi.fn()), { initialProps: { open: true } });

    sheet.rerender({ open: false });
    await Promise.resolve();
    act(() => result.current.back());
    act(() => result.current.openSession());

    expect(window.history.state?.[OVERLAY_HISTORY_KEY]).toBeUndefined();
    expect(window.history.state?.[PHONE_HISTORY_KEY]).toEqual({ kind: "session", from: "worktrees" });
    popTo(sessionState);
    expect(result.current.screen).toEqual({ kind: "session", from: "worktrees" });
  });
});

describe("useOverlayHistory", () => {
  it("pushes an entry while open and closes on the platform back gesture", () => {
    const onClose = vi.fn();
    const start = window.history.length;
    renderHook(({ open }) => useOverlayHistory(open, onClose), { initialProps: { open: true } });
    expect(window.history.length).toBe(start + 1);
    expect(window.history.state?.[OVERLAY_HISTORY_KEY]).toBeDefined();
    popTo(null);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("keeps catching back while the overlay declines to close", async () => {
    const { result } = renderHook(() => usePhoneNavigation(true));
    act(() => result.current.openSession());
    const decline = vi.fn();
    renderHook(() => useOverlayHistory(true, decline));
    await goBack();
    await goBack();
    expect(decline).toHaveBeenCalledTimes(2);
    expect(result.current.screen).toEqual({ kind: "session", from: "worktrees" });
    expect(window.history.state?.[OVERLAY_HISTORY_KEY]).toBeDefined();
  });

  it("leaves the sheet underneath open while the one on top declines to close", async () => {
    const closeLower = vi.fn();
    const declineUpper = vi.fn();
    renderHook(() => useOverlayHistory(true, closeLower));
    const lowerId = window.history.state?.[OVERLAY_HISTORY_KEY];
    const upper = renderHook(({ open }) => useOverlayHistory(open, declineUpper), { initialProps: { open: true } });
    await goBack();
    await goBack();
    expect(declineUpper).toHaveBeenCalledTimes(2);
    expect(closeLower).not.toHaveBeenCalled();

    const popped = new Promise((resolve) => window.addEventListener("popstate", resolve, { once: true }));
    upper.rerender({ open: false });
    await popped;
    expect(window.history.state?.[OVERLAY_HISTORY_KEY]).toBe(lowerId);
    expect(closeLower).not.toHaveBeenCalled();
  });

  it("adds no entry when the back gesture closes the overlay", async () => {
    renderHook(() => {
      const [open, setOpen] = useState(true);
      useOverlayHistory(open, () => setOpen(false));
    });
    await goBack();
    expect(window.history.state?.[OVERLAY_HISTORY_KEY]).toBeUndefined();
  });

  it("keeps the page's own history key on the overlay entry", () => {
    window.history.replaceState({ [PHONE_HISTORY_KEY]: { kind: "home", destination: "worktrees" } }, "");
    renderHook(() => useOverlayHistory(true, vi.fn()));
    expect(window.history.state?.[PHONE_HISTORY_KEY]).toEqual({ kind: "home", destination: "worktrees" });
  });
});
