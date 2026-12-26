// @vitest-environment node
import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { formatDurationCompact, useLiveStopwatch } from "./useLiveStopwatch";

describe("formatDurationCompact", () => {
  it("keeps milliseconds for a finished sub-second call", () => {
    expect(formatDurationCompact(340, false)).toBe("340ms");
  });

  it("shows tenths while live and above a second", () => {
    expect(formatDurationCompact(400, true)).toBe("0.4s");
    expect(formatDurationCompact(12_345, false)).toBe("12.3s");
  });

  it("switches to minutes with padded seconds", () => {
    expect(formatDurationCompact(125_000, true)).toBe("2m 05s");
  });
});

describe("useLiveStopwatch", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it("ticks while running and freezes when stopped", () => {
    let clock = 1_000;
    const now = () => clock;
    const { result, rerender } = renderHook(({ running }) => useLiveStopwatch(1_000, running, now), {
      initialProps: { running: true },
    });
    expect(result.current).toBe(0);
    clock = 1_250;
    act(() => {
      vi.advanceTimersByTime(100);
    });
    expect(result.current).toBe(250);
    rerender({ running: false });
    expect(result.current).toBe(250);
    clock = 20_000;
    act(() => {
      vi.advanceTimersByTime(1_000);
    });
    expect(result.current).toBe(250);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("returns null without a start time", () => {
    const { result } = renderHook(() => useLiveStopwatch(null, true));
    expect(result.current).toBeNull();
    expect(vi.getTimerCount()).toBe(0);
  });
});
