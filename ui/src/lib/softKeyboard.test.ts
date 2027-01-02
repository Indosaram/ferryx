import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { isSoftKeyboardOpen, subscribeSoftKeyboard, visibleViewport } from "./softKeyboard";

const report = (height: number | null, open: boolean) => window.__ferryxSoftKeyboard!(height, open);

beforeEach(() => {
  vi.stubGlobal("innerWidth", 390);
  vi.stubGlobal("innerHeight", 800);
  vi.stubGlobal("visualViewport", Object.assign(new EventTarget(), { height: 800, offsetTop: 0 }));
});

afterEach(() => {
  report(null, false);
  vi.unstubAllGlobals();
});

describe("softKeyboard", () => {
  it("follows the shell while the webview is still full height, then the smaller viewport", () => {
    report(700, true);
    expect(visibleViewport()).toEqual({ top: 0, height: 700 });
    expect(isSoftKeyboardOpen()).toBe(true);
    // The webview is resized after the slide: the same space must not be taken off twice.
    report(500, true);
    vi.stubGlobal("innerHeight", 500);
    vi.stubGlobal("visualViewport", Object.assign(new EventTarget(), { height: 500, offsetTop: 0 }));
    expect(visibleViewport()?.height).toBe(500);
    expect(isSoftKeyboardOpen()).toBe(true);
  });

  it("drops a report made before the screen was rotated", () => {
    report(400, true);
    vi.stubGlobal("innerWidth", 800);
    expect(visibleViewport()?.height).toBe(800);
    expect(isSoftKeyboardOpen()).toBe(false);
  });

  it("tells subscribers about shell reports until they leave", () => {
    const listener = vi.fn();
    const stop = subscribeSoftKeyboard(listener);
    report(600, true);
    expect(listener).toHaveBeenCalledTimes(1);
    stop();
    report(500, true);
    expect(listener).toHaveBeenCalledTimes(1);
  });
});
