import { describe, expect, it, vi } from "vitest";

import {
  createPerfCounters,
  FRONTEND_PERF_EVENT,
  PERF_SUMMARY_INTERVAL_MS,
  startPerfCounters,
  type PerfCounters,
} from "./perfCounters";

describe("perfCounters", () => {
  it("emits one summary per interval with dispatch and long-task counts", () => {
    let clock = 1_000;
    const emit = vi.fn();
    const counters = createPerfCounters({ now: () => clock, emit });

    counters.recordDispatch("SESSION_SCREEN_ACTIVITY");
    counters.recordDispatch("SESSION_SCREEN_ACTIVITY");
    counters.recordDispatch("FOCUS_PANE");
    counters.recordLongTask(30);
    counters.recordLongTask(120);
    expect(emit).not.toHaveBeenCalled();

    clock += PERF_SUMMARY_INTERVAL_MS;
    counters.recordLongTask(80);

    expect(emit).toHaveBeenCalledTimes(1);
    expect(emit).toHaveBeenCalledWith(FRONTEND_PERF_EVENT, {
      intervalMs: PERF_SUMMARY_INTERVAL_MS,
      longTaskCount: 2,
      longTaskTotalMs: 200,
      longTaskMaxMs: 120,
      dispatchCount: 3,
      dispatches: [
        { name: "SESSION_SCREEN_ACTIVITY", count: 2 },
        { name: "FOCUS_PANE", count: 1 },
      ],
      truncated: false,
    });

    clock += PERF_SUMMARY_INTERVAL_MS;
    counters.recordLongTask(10);
    expect(emit).toHaveBeenCalledTimes(1);
  });

  it("caps the listed action types and marks the summary truncated", () => {
    let clock = 0;
    const emit = vi.fn();
    const counters = createPerfCounters({ now: () => clock, emit });
    for (let index = 0; index < 20; index += 1) counters.recordDispatch(`ACTION_${index}`);
    clock = PERF_SUMMARY_INTERVAL_MS;
    counters.recordDispatch("ACTION_0");

    const details = emit.mock.calls[0]?.[1];
    expect(details.dispatchCount).toBe(21);
    expect(details.dispatches).toHaveLength(16);
    expect(details.dispatches[0]).toEqual({ name: "ACTION_0", count: 2 });
    expect(details.truncated).toBe(true);
  });

  it("skips the observer when the WebView has no Long Tasks API", () => {
    const observe = vi.fn();
    class Observer {
      static supportedEntryTypes = ["mark", "measure"];
      observe = observe;
      disconnect() {}
    }
    const stop = startPerfCounters({ PerformanceObserver: Observer as never });
    expect(observe).not.toHaveBeenCalled();
    stop();
    expect(startPerfCounters({})).toBeTypeOf("function");
  });

  it("feeds observed long tasks into the counters and starts only once", () => {
    type Deliver = (list: { getEntries(): Array<{ duration: number }> }) => void;
    const captured: { deliver?: Deliver } = {};
    const observe = vi.fn();
    const disconnect = vi.fn();
    class Observer {
      static supportedEntryTypes = ["longtask"];
      constructor(callback: Deliver) {
        captured.deliver = callback;
      }
      observe = observe;
      disconnect = disconnect;
    }
    const sink: PerfCounters = { recordDispatch: vi.fn(), recordLongTask: vi.fn() };

    const stop = startPerfCounters({ PerformanceObserver: Observer as never }, sink);
    expect(startPerfCounters({ PerformanceObserver: Observer as never }, sink)).toBe(stop);
    expect(observe).toHaveBeenCalledTimes(1);
    expect(observe).toHaveBeenCalledWith({ type: "longtask", buffered: true });

    captured.deliver?.({ getEntries: () => [{ duration: 75 }, { duration: 210 }] });
    expect(sink.recordLongTask).toHaveBeenNthCalledWith(1, 75);
    expect(sink.recordLongTask).toHaveBeenNthCalledWith(2, 210);

    stop();
    expect(disconnect).toHaveBeenCalledTimes(1);
  });
});
