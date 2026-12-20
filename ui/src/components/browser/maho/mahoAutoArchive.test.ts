import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { createBrowserStore } from "../../../state/browserStore";
import { useBrowserAutoArchive } from "./mahoAutoArchive";

let visibility: DocumentVisibilityState = "visible";

/** Flips the page's visibility the way a minimize or restore does, then announces it. */
function setVisibility(state: DocumentVisibilityState) {
  visibility = state;
  Object.defineProperty(document, "visibilityState", { configurable: true, get: () => visibility });
  Object.defineProperty(document, "hidden", { configurable: true, get: () => visibility === "hidden" });
  document.dispatchEvent(new Event("visibilitychange"));
}

function resetVisibility() {
  visibility = "visible";
  Reflect.deleteProperty(document, "visibilityState");
  Reflect.deleteProperty(document, "hidden");
}

/** Records `visibilitychange` listeners so a test can prove unmount removed every one it added. */
function trackVisibilityListeners() {
  const add = vi.spyOn(document, "addEventListener");
  const remove = vi.spyOn(document, "removeEventListener");
  const listeners = (calls: ReadonlyArray<readonly unknown[]>) =>
    calls.filter(([type]) => type === "visibilitychange").map(([, listener]) => listener);
  return {
    added: () => listeners(add.mock.calls).length,
    live: () => {
      const removed = new Set(listeners(remove.mock.calls));
      return listeners(add.mock.calls).filter((listener) => !removed.has(listener));
    },
  };
}

const HOUR = 3_600_000;
const T0 = 1_700_000_000_000;
const INTERVAL_MS = 60_000;

afterEach(() => {
  cleanup();
  resetVisibility();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

function mountSweeper() {
  const store = createBrowserStore({ storage: null, now: () => T0 });
  // One clock read per sweep, so the mock counts sweeps.
  const now = vi.fn(() => T0);
  const hook = renderHook(() => useBrowserAutoArchive(store, { intervalMs: INTERVAL_MS, maxIdleHours: 12, now }));
  return { store, now, ...hook };
}

describe("useBrowserAutoArchive while the window is hidden", () => {
  it("sweeps on no timer while hidden and sweeps at once on reveal", () => {
    vi.useFakeTimers();
    const { store, now, result } = mountSweeper();
    expect(now).toHaveBeenCalledTimes(1);
    act(() => vi.advanceTimersByTime(INTERVAL_MS));
    expect(now).toHaveBeenCalledTimes(2);

    act(() => setVisibility("hidden"));
    expect(document.hidden).toBe(true);
    expect(vi.getTimerCount()).toBe(0);
    expect(store.upsertTab({ browserId: "tab-stale", url: "https://stale.example.com/", title: "stale", lastActiveAt: T0 - 13 * HOUR }).ok).toBe(true);
    now.mockClear();
    act(() => vi.advanceTimersByTime(60_000));
    expect(now).not.toHaveBeenCalled();
    expect(store.getState().tabs["tab-stale"]).toBeDefined();

    act(() => setVisibility("visible"));
    expect(now).toHaveBeenCalledTimes(1);
    expect(result.current).toBe(1);
    expect(store.getState().tabs["tab-stale"]).toBeUndefined();
    act(() => vi.advanceTimersByTime(INTERVAL_MS));
    expect(now).toHaveBeenCalledTimes(2);
  });

  it("removes its timer and visibility listener on unmount", () => {
    vi.useFakeTimers();
    const listeners = trackVisibilityListeners();
    const { now, unmount } = mountSweeper();
    expect(listeners.added()).toBeGreaterThan(0);
    expect(vi.getTimerCount()).toBe(1);

    unmount();
    expect(listeners.live()).toEqual([]);
    expect(vi.getTimerCount()).toBe(0);
    now.mockClear();
    act(() => setVisibility("hidden"));
    act(() => setVisibility("visible"));
    act(() => vi.advanceTimersByTime(60_000));
    expect(now).not.toHaveBeenCalled();
  });
});
