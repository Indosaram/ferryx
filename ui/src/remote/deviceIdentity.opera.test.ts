import { describe, expect, it } from "vitest";
import { suggestDeviceName } from "./deviceIdentity";

const chromeUa = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36";
const browsers = [
  { browser: "Opera", ua: `${chromeUa} OPR/114.0.0.0`, expected: "Windows - Opera" },
  { browser: "Edge", ua: `${chromeUa} Edg/128.0.0.0`, expected: "Windows - Edge" },
  { browser: "Chrome", ua: chromeUa, expected: "Windows - Chrome" },
] as const;

describe("Windows Opera device suggestion", () => {
  it.each(browsers)("identifies $browser when its Windows UA contains compatibility tokens", ({ ua, expected }) => {
    // Given: an explicit Windows browser UA, independent of the test host.
    // When: the real parser derives a suggestion.
    const suggestion = suggestDeviceName(ua);
    // Then: the browser-specific identity wins over compatibility markers.
    expect(suggestion).toBe(expected);
  });
});
