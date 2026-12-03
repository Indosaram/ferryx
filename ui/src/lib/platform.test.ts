import { describe, expect, it } from "vitest";

import { classifyNavigatorPlatform, normalizeHostPlatform } from "./platform";

describe("normalizeHostPlatform", () => {
  it.each([
    ["darwin", "macos"], ["macos", "macos"], ["mac", "macos"],
    ["linux", "linux"], ["freebsd", "unknown"], ["openbsd", "unknown"], ["netbsd", "unknown"],
    ["windows", "windows"], ["win32", "windows"], ["win", "windows"],
    ["  DaRwIn\t", "macos"], [" WINDOWS ", "windows"], [" FreeBSD ", "unknown"],
    ["", "unknown"], [" \t", "unknown"], [null, "unknown"], [undefined, "unknown"],
    ["unknown", "unknown"], ["MacIntel", "unknown"], ["darwin-extra", "unknown"],
  ] as const)("normalizes %s to %s", (raw, expected) => {
    expect(normalizeHostPlatform(raw)).toBe(expected);
  });
});

describe("classifyNavigatorPlatform", () => {
  it("classifies the webview platform signals shared by every UI caller", () => {
    expect(classifyNavigatorPlatform({ platform: "MacIntel" })).toBe("macos");
    expect(classifyNavigatorPlatform({ platform: "iPhone" })).toBe("macos");
    expect(classifyNavigatorPlatform({ platform: "Win32", userAgent: "Windows NT 10.0" })).toBe("windows");
    expect(classifyNavigatorPlatform({ platform: "Linux x86_64", userAgent: "X11; Linux x86_64" })).toBe("linux");
    expect(classifyNavigatorPlatform({ userAgent: "Mozilla/5.0 (X11; CrOS x86_64)" })).toBe("linux");
    expect(classifyNavigatorPlatform({ userAgentData: { platform: "macOS" } })).toBe("macos");
    // jsdom (and some webviews) report a Darwin user agent: "darwin" contains "win", so a bare
    // /Win/i check misclassified every macOS test environment as Windows.
    expect(
      classifyNavigatorPlatform({
        platform: "MacIntel",
        userAgent: "Mozilla/5.0 (darwin) AppleWebKit/537.36 (KHTML, like Gecko) jsdom/26.1.0",
      }),
    ).toBe("macos");
    expect(classifyNavigatorPlatform({})).toBe("unknown");
    expect(classifyNavigatorPlatform(undefined)).toBe("unknown");
  });
});
