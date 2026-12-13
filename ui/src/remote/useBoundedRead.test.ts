import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { BOUNDED_READ_GRACE_MS, useBoundedRead } from "./useBoundedRead";

describe("useBoundedRead", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("stays loading inside the 10 s grace and turns stalled once it passes", () => {
    const { result } = renderHook(() => useBoundedRead("worktrees", false));
    expect(BOUNDED_READ_GRACE_MS).toBe(10_000);
    expect(result.current).toBe("loading");

    act(() => { vi.advanceTimersByTime(9_999); });
    expect(result.current).toBe("loading");

    act(() => { vi.advanceTimersByTime(1); });
    expect(result.current).toBe("stalled");
  });

  it("a read that answers in time is ready and never stalls", () => {
    const { result, rerender } = renderHook(({ ready }) => useBoundedRead("worktrees", ready), {
      initialProps: { ready: false },
    });
    act(() => { vi.advanceTimersByTime(5_000); });
    rerender({ ready: true });
    act(() => { vi.advanceTimersByTime(20_000); });
    expect(result.current).toBe("ready");
  });

  it("a retry under a new key starts a fresh grace window", () => {
    const { result, rerender } = renderHook(({ readKey }) => useBoundedRead(readKey, false), {
      initialProps: { readKey: "worktrees:0" },
    });
    act(() => { vi.advanceTimersByTime(10_000); });
    expect(result.current).toBe("stalled");

    rerender({ readKey: "worktrees:1" });
    expect(result.current).toBe("loading");
    act(() => { vi.advanceTimersByTime(10_000); });
    expect(result.current).toBe("stalled");
  });

  it("no read in flight is never stalled", () => {
    const { result } = renderHook(() => useBoundedRead(null, false));
    act(() => { vi.advanceTimersByTime(60_000); });
    expect(result.current).toBe("loading");
  });

  it("honours a custom grace", () => {
    const { result } = renderHook(() => useBoundedRead("sessions", false, 2_000));
    act(() => { vi.advanceTimersByTime(2_000); });
    expect(result.current).toBe("stalled");
  });
});
