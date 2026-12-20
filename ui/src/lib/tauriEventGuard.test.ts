import { describe, expect, it, vi } from "vitest";
import { installTauriEventUnlistenGuard } from "./tauriEventGuard";

describe("installTauriEventUnlistenGuard", () => {
  it("returns false when Tauri event internals are absent", () => {
    expect(installTauriEventUnlistenGuard({})).toBe(false);
    expect(installTauriEventUnlistenGuard(undefined)).toBe(false);
  });

  it("forwards live listener removals and swallows missing listeners[eventId].handlerId throws", async () => {
    const liveMap = new Map<number, { handlerId: number }>([[7, { handlerId: 42 }]]);
    const unregisterCallback = vi.fn();
    const internals = {
      unregisterListener(_event: string, eventId: number) {
        const entry = liveMap.get(eventId);
        const handlerId = (entry as { handlerId: number }).handlerId;
        liveMap.delete(eventId);
        unregisterCallback(handlerId);
      },
    };

    const fakeWindow = { __TAURI_EVENT_PLUGIN_INTERNALS__: internals };
    expect(installTauriEventUnlistenGuard(fakeWindow)).toBe(true);
    const wrapped = fakeWindow.__TAURI_EVENT_PLUGIN_INTERNALS__.unregisterListener;
    expect(installTauriEventUnlistenGuard(fakeWindow)).toBe(true);
    expect(fakeWindow.__TAURI_EVENT_PLUGIN_INTERNALS__.unregisterListener).toBe(wrapped);

    fakeWindow.__TAURI_EVENT_PLUGIN_INTERNALS__.unregisterListener!("terminal:output", 7);
    expect(unregisterCallback).toHaveBeenCalledTimes(1);
    expect(unregisterCallback).toHaveBeenCalledWith(42);

    const asyncUnlisten = async () => {
      fakeWindow.__TAURI_EVENT_PLUGIN_INTERNALS__.unregisterListener!("terminal:output", 7);
    };
    await expect(asyncUnlisten()).resolves.toBeUndefined();
    expect(unregisterCallback).toHaveBeenCalledTimes(1);
  });

  it("handles WebKit TypeError wording without swallowing unrelated errors", () => {
    const fakeWindow = {
      __TAURI_EVENT_PLUGIN_INTERNALS__: {
        unregisterListener(event: string, _eventId: number) {
          if (event === "webkit") {
            throw new TypeError("undefined is not an object (evaluating 'listeners[eventId].handlerId')");
          }
          throw new Error("unexpected failure");
        },
      },
    };

    expect(installTauriEventUnlistenGuard(fakeWindow)).toBe(true);
    expect(() =>
      fakeWindow.__TAURI_EVENT_PLUGIN_INTERNALS__.unregisterListener("webkit", 99),
    ).not.toThrow();
    expect(() =>
      fakeWindow.__TAURI_EVENT_PLUGIN_INTERNALS__.unregisterListener("other", 99),
    ).toThrow("unexpected failure");
  });
});
