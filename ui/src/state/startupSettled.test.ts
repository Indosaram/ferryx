import { act, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, onTestFinished, vi } from "vitest";

const core = vi.hoisted(() => ({ isTauri: vi.fn(() => true) }));
const tauri = vi.hoisted(() => ({ revealWindow: vi.fn(async () => undefined) }));
vi.mock("@tauri-apps/api/core", () => core);
vi.mock("../lib/tauri", () => tauri);

import {
  getStartupSettledSnapshot,
  markStartupSettled,
  requirePairedHosts,
  resetStartupSettledForTests,
  scheduleStartupBootstraps,
  STARTUP_SETTLE_DEADLINE_MS,
  subscribeStartupSettled,
  useStartupSettled,
} from "./startupSettled";

function manualFrames() {
  const pending: Array<() => void> = [];
  return {
    scheduleFrame: (callback: () => void) => {
      pending.push(callback);
    },
    flush: () => {
      for (const callback of pending.splice(0)) callback();
    },
    get size() {
      return pending.length;
    },
  };
}

afterEach(() => {
  resetStartupSettledForTests();
  tauri.revealWindow.mockClear();
  core.isTauri.mockReturnValue(true);
});

describe("startupSettled", () => {
  it("settles once, records the first reason and reveals once on the next frame", async () => {
    const frames = manualFrames();
    const reveal = vi.fn(async () => undefined);
    resetStartupSettledForTests({ reveal, scheduleFrame: frames.scheduleFrame, now: () => 1234 });

    expect(markStartupSettled("first-meaningful-paint")).toBe(true);
    expect(markStartupSettled("deadline")).toBe(false);
    expect(markStartupSettled("boot-error")).toBe(false);

    expect(getStartupSettledSnapshot()).toEqual({
      settled: true,
      reason: "first-meaningful-paint",
      settledAtMs: 1234,
    });
    expect(frames.size).toBe(1);
    expect(reveal).not.toHaveBeenCalled();
    frames.flush();
    expect(reveal).toHaveBeenCalledTimes(1);
  });

  it("notifies subscribers exactly once and keeps a stable snapshot afterwards", () => {
    const frames = manualFrames();
    resetStartupSettledForTests({ reveal: async () => undefined, scheduleFrame: frames.scheduleFrame });
    const listener = vi.fn();
    const unsubscribe = subscribeStartupSettled(listener);
    onTestFinished(unsubscribe);

    markStartupSettled("empty-project");
    const first = getStartupSettledSnapshot();
    markStartupSettled("empty-project");
    markStartupSettled("deadline");

    expect(listener).toHaveBeenCalledTimes(1);
    expect(getStartupSettledSnapshot()).toBe(first);
  });

  it("drives useSyncExternalStore readers from unsettled to settled", () => {
    const frames = manualFrames();
    resetStartupSettledForTests({ reveal: async () => undefined, scheduleFrame: frames.scheduleFrame, now: () => 7 });
    const { result } = renderHook(() => useStartupSettled());
    expect(result.current).toEqual({ settled: false, reason: null, settledAtMs: null });

    act(() => {
      markStartupSettled("boot-error");
    });
    expect(result.current).toEqual({ settled: true, reason: "boot-error", settledAtMs: 7 });
  });

  it("reports a failed reveal without throwing and still stays settled", async () => {
    const frames = manualFrames();
    const failure = new Error("window gone");
    const reveal = vi.fn(async () => {
      throw failure;
    });
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    onTestFinished(() => warn.mockRestore());
    resetStartupSettledForTests({ reveal, scheduleFrame: frames.scheduleFrame });

    markStartupSettled("deadline");
    frames.flush();
    await vi.waitFor(() => expect(warn).toHaveBeenCalledWith("Startup window reveal failed:", failure));
    expect(reveal).toHaveBeenCalledTimes(2);
    expect(getStartupSettledSnapshot().settled).toBe(true);
  });

  it("falls back to a timer when a hidden webview suspends rAF and reveals exactly once", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const cancelFrame = vi.fn();
    vi.stubGlobal("requestAnimationFrame", () => 1);
    vi.stubGlobal("cancelAnimationFrame", cancelFrame);
    onTestFinished(() => {
      vi.unstubAllGlobals();
      vi.useRealTimers();
    });
    resetStartupSettledForTests();

    markStartupSettled("deadline");
    await vi.advanceTimersByTimeAsync(249);
    expect(tauri.revealWindow).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(tauri.revealWindow).toHaveBeenCalledTimes(1);
    expect(cancelFrame).toHaveBeenCalledWith(1);
    await vi.advanceTimersByTimeAsync(1000);
    expect(tauri.revealWindow).toHaveBeenCalledTimes(1);
  });

  it("reveals through cmd_window_reveal inside one animation frame by default", async () => {
    const frames: FrameRequestCallback[] = [];
    vi.stubGlobal("requestAnimationFrame", (callback: FrameRequestCallback) => {
      frames.push(callback);
      return frames.length;
    });
    onTestFinished(() => {
      vi.unstubAllGlobals();
    });
    resetStartupSettledForTests();

    markStartupSettled("first-meaningful-paint");
    markStartupSettled("first-meaningful-paint");
    expect(frames).toHaveLength(1);
    expect(tauri.revealWindow).not.toHaveBeenCalled();

    frames[0](0);
    await vi.waitFor(() => expect(tauri.revealWindow).toHaveBeenCalledTimes(1));
  });

  it("does not invoke the desktop reveal outside Tauri", async () => {
    core.isTauri.mockReturnValue(false);
    const frames = manualFrames();
    resetStartupSettledForTests({ scheduleFrame: frames.scheduleFrame });

    markStartupSettled("deadline");
    frames.flush();
    await Promise.resolve();
    expect(tauri.revealWindow).not.toHaveBeenCalled();
  });

  describe("startup bootstraps", () => {
    function schedule() {
      vi.useFakeTimers();
      onTestFinished(() => { vi.useRealTimers(); });
      resetStartupSettledForTests({ reveal: async () => undefined, scheduleFrame: () => undefined });
      const run = { pairedHosts: vi.fn(), secondary: vi.fn() };
      onTestFinished(scheduleStartupBootstraps(run));
      return run;
    }

    it("waits for startup to settle, then runs each part once", () => {
      const run = schedule();
      expect(run.pairedHosts).not.toHaveBeenCalled();
      markStartupSettled("first-meaningful-paint");
      requirePairedHosts();
      expect(run.pairedHosts).toHaveBeenCalledTimes(1);
      expect(run.secondary).toHaveBeenCalledTimes(1);
    });

    it("starts only the paired part for a project on a paired machine", () => {
      const run = schedule();
      requirePairedHosts();
      expect(run.pairedHosts).toHaveBeenCalledTimes(1);
      expect(run.secondary).not.toHaveBeenCalled();
      markStartupSettled("first-meaningful-paint");
      expect(run.pairedHosts).toHaveBeenCalledTimes(1);
      expect(run.secondary).toHaveBeenCalledTimes(1);
    });

    it("settles at the deadline when nothing else does", () => {
      const run = schedule();
      vi.advanceTimersByTime(STARTUP_SETTLE_DEADLINE_MS);
      expect(getStartupSettledSnapshot().reason).toBe("deadline");
      expect(run.pairedHosts).toHaveBeenCalledTimes(1);
      expect(run.secondary).toHaveBeenCalledTimes(1);
    });
  });

  it("can be reset for the next test", () => {
    resetStartupSettledForTests({ scheduleFrame: () => undefined, reveal: async () => undefined });
    markStartupSettled("deadline");
    resetStartupSettledForTests();
    expect(getStartupSettledSnapshot()).toEqual({ settled: false, reason: null, settledAtMs: null });
  });
});
