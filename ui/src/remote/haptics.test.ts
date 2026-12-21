import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { mockInvoke, mockIsMobileCompanion } = vi.hoisted(() => ({
  mockInvoke: vi.fn<(cmd: string, args?: Record<string, unknown>) => Promise<void>>(),
  mockIsMobileCompanion: vi.fn<() => boolean>(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: mockInvoke,
}));

vi.mock("../lib/clientRuntime", () => ({
  isMobileCompanion: mockIsMobileCompanion,
}));

import { haptic, isNativeHapticsAvailable } from "./haptics";

function stubReducedMotion(matches: boolean): void {
  vi.stubGlobal(
    "matchMedia",
    vi.fn((query: string) => ({
      matches: query === "(prefers-reduced-motion: reduce)" ? matches : false,
      media: query,
      onchange: null,
      addListener: vi.fn(),
      removeListener: vi.fn(),
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
      dispatchEvent: vi.fn(() => false),
    })),
  );
}

describe("haptic", () => {
  beforeEach(() => {
    mockInvoke.mockReset();
    mockInvoke.mockResolvedValue(undefined);
    mockIsMobileCompanion.mockReset();
    mockIsMobileCompanion.mockReturnValue(false);
    delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    stubReducedMotion(false);
  });

  afterEach(() => {
    delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    vi.unstubAllGlobals();
  });

  it("does nothing where the browser has no vibrate", () => {
    vi.stubGlobal("navigator", { ...navigator, vibrate: undefined });
    expect(() => haptic("selection")).not.toThrow();
  });

  it("swallows a vibrate that throws", () => {
    const vibrate = vi.fn(() => {
      throw new Error("NotAllowedError");
    });
    vi.stubGlobal("navigator", { ...navigator, vibrate });
    expect(() => haptic("warning")).not.toThrow();
    expect(vibrate).toHaveBeenCalledTimes(1);
  });

  it("vibrates with the kind's pattern on web/PWA", () => {
    const vibrate = vi.fn(() => true);
    vi.stubGlobal("navigator", { ...navigator, vibrate });
    haptic("selection");
    haptic("success");
    haptic("warning");
    haptic("light");
    expect(vibrate.mock.calls).toEqual([[8], [[10, 40, 10]], [20], [6]]);
    expect(mockInvoke).not.toHaveBeenCalled();
  });

  it("invokes native trigger_haptic on Tauri mobile runtime without falling back to vibrate", () => {
    const vibrate = vi.fn(() => true);
    vi.stubGlobal("navigator", { ...navigator, vibrate });
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    mockIsMobileCompanion.mockReturnValue(true);

    expect(isNativeHapticsAvailable()).toBe(true);
    haptic("selection");
    haptic("light");
    haptic("success");

    expect(mockInvoke.mock.calls).toEqual([
      ["trigger_haptic", { style: "selection" }],
      ["trigger_haptic", { style: "light" }],
      ["trigger_haptic", { style: "success" }],
    ]);
    expect(vibrate).not.toHaveBeenCalled();
  });

  it("swallows native trigger_haptic rejections and synchronous throws silently", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    mockIsMobileCompanion.mockReturnValue(true);

    mockInvoke.mockRejectedValueOnce(new Error("bridge failure"));
    expect(() => haptic("warning")).not.toThrow();
    await Promise.resolve();

    mockInvoke.mockImplementationOnce(() => {
      throw new Error("sync throw");
    });
    expect(() => haptic("error")).not.toThrow();
  });

  it("falls back to navigator.vibrate on Tauri desktop (non-mobile build)", () => {
    const vibrate = vi.fn(() => true);
    vi.stubGlobal("navigator", { ...navigator, vibrate });
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    mockIsMobileCompanion.mockReturnValue(false);

    expect(isNativeHapticsAvailable()).toBe(false);
    haptic("selection");
    expect(mockInvoke).not.toHaveBeenCalled();
    expect(vibrate).toHaveBeenCalledWith(8);
  });

  it("respects prefers-reduced-motion: reduce by invoking neither native nor web haptics", () => {
    const vibrate = vi.fn(() => true);
    vi.stubGlobal("navigator", { ...navigator, vibrate });
    stubReducedMotion(true);
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    mockIsMobileCompanion.mockReturnValue(true);

    haptic("selection");
    expect(mockInvoke).not.toHaveBeenCalled();
    expect(vibrate).not.toHaveBeenCalled();

    mockIsMobileCompanion.mockReturnValue(false);
    haptic("warning");
    expect(mockInvoke).not.toHaveBeenCalled();
    expect(vibrate).not.toHaveBeenCalled();
  });
});
