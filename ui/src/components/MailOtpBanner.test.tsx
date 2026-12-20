import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { ActiveMailOtp } from "@/mail/useMailShellMonitor";
import { MailOtpBanner } from "./MailOtpBanner";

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

const T0 = Date.UTC(2026, 11, 20, 12, 0, 0);
const OTP: ActiveMailOtp = {
  accountId: "acct-1",
  emailId: "mail-1",
  sender: "GitHub",
  subject: "Your sign-in code",
  code: "482913",
  expiresAtMs: T0 + 5 * 60_000,
};

afterEach(() => {
  cleanup();
  resetVisibility();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("MailOtpBanner countdown while the window is hidden", () => {
  it("stops ticking while hidden and catches up at once on reveal", () => {
    vi.useFakeTimers();
    vi.setSystemTime(T0);
    render(<MailOtpBanner otp={OTP} onDismiss={vi.fn()} onOpenEmail={vi.fn()} />);
    expect(screen.getByText("5:00")).toBeInTheDocument();
    act(() => vi.advanceTimersByTime(1_000));
    expect(screen.getByText("4:59")).toBeInTheDocument();

    act(() => setVisibility("hidden"));
    expect(document.hidden).toBe(true);
    expect(vi.getTimerCount()).toBe(0);
    act(() => vi.advanceTimersByTime(60_000));
    expect(vi.getTimerCount()).toBe(0);
    // No tick repainted the countdown while nobody could see it.
    expect(screen.getByText("4:59")).toBeInTheDocument();

    act(() => setVisibility("visible"));
    expect(screen.getByText("3:59")).toBeInTheDocument();
    expect(vi.getTimerCount()).toBe(1);
    act(() => vi.advanceTimersByTime(1_000));
    expect(screen.getByText("3:58")).toBeInTheDocument();
  });

  it("removes its interval and visibility listener on unmount", () => {
    vi.useFakeTimers();
    vi.setSystemTime(T0);
    const listeners = trackVisibilityListeners();
    const { unmount } = render(<MailOtpBanner otp={OTP} onDismiss={vi.fn()} onOpenEmail={vi.fn()} />);
    expect(listeners.added()).toBeGreaterThan(0);
    expect(vi.getTimerCount()).toBe(1);

    unmount();
    expect(listeners.live()).toEqual([]);
    expect(vi.getTimerCount()).toBe(0);
    act(() => setVisibility("hidden"));
    act(() => setVisibility("visible"));
    act(() => vi.advanceTimersByTime(60_000));
    expect(vi.getTimerCount()).toBe(0);
  });
});
