import { renderHook } from "@testing-library/react";
import { describe, it, expect, afterEach } from "vitest";
import { useMailUnreadCount, setMailUnreadCount } from "../../../unreadStore";
import { useTrayBadge } from "../useTrayBadge";

describe("useTrayBadge", () => {
  afterEach(() => setMailUnreadCount(0));

  it("publishes the unread count to the app shell's Mail badge", () => {
    const badge = renderHook(() => useMailUnreadCount());
    const { rerender } = renderHook(({ count }) => useTrayBadge(count), { initialProps: { count: 3 } });
    expect(badge.result.current).toBe(3);
    rerender({ count: 0 });
    expect(badge.result.current).toBe(0);
  });

  it("clears the badge when the last mail surface unmounts, not before", () => {
    const badge = renderHook(() => useMailUnreadCount());
    const first = renderHook(() => useTrayBadge(4));
    const second = renderHook(() => useTrayBadge(4));
    first.unmount();
    expect(badge.result.current).toBe(4);
    second.unmount();
    expect(badge.result.current).toBe(0);
  });

  it("ignores counts that are not positive integers", () => {
    const badge = renderHook(() => useMailUnreadCount());
    renderHook(() => useTrayBadge(Number.NaN));
    expect(badge.result.current).toBe(0);
    renderHook(() => useTrayBadge(2.7));
    expect(badge.result.current).toBe(2);
  });
});
