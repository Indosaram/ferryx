import { renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { UNDO_WINDOW_MS, useDeferredCommits } from "../useDeferredCommits";

describe("useDeferredCommits", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it("commits after the undo window", () => {
    const commit = vi.fn().mockResolvedValue(undefined);
    const { result } = renderHook(() => useDeferredCommits());
    result.current.schedule("archive:1", commit);
    vi.advanceTimersByTime(UNDO_WINDOW_MS - 1);
    expect(commit).not.toHaveBeenCalled();
    vi.advanceTimersByTime(1);
    expect(commit).toHaveBeenCalledOnce();
  });

  it("an undo inside the window drops the action", () => {
    const commit = vi.fn().mockResolvedValue(undefined);
    const { result } = renderHook(() => useDeferredCommits());
    result.current.schedule("delete:1", commit);
    expect(result.current.cancel("delete:1")).toBe(true);
    vi.advanceTimersByTime(UNDO_WINDOW_MS);
    expect(commit).not.toHaveBeenCalled();
    expect(result.current.cancel("delete:1")).toBe(false);
  });

  it("unmount runs pending commits instead of dropping them", () => {
    const commit = vi.fn().mockResolvedValue(undefined);
    const { result, unmount } = renderHook(() => useDeferredCommits());
    result.current.schedule("archive:1", commit);
    unmount();
    expect(commit).toHaveBeenCalledOnce();
    vi.advanceTimersByTime(UNDO_WINDOW_MS);
    expect(commit).toHaveBeenCalledOnce();
  });
});
