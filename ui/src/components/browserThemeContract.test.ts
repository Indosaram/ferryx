import { readFileSync } from "node:fs";

import { describe, expect, it } from "vitest";

function readSource(relativeUrl: string) {
  // Normalize CRLF so the line-based checks hold on Windows checkouts too.
  return readFileSync(new URL(relativeUrl, import.meta.url), "utf8").replace(/\r\n/g, "\n");
}

// Browser chrome must take status colors from theme tokens (`status-*`, `destructive`), which
// have light and dark values, instead of raw Tailwind palette classes tuned for one scheme.
const RAW_STATUS_PALETTE = /\b(?:text|bg|border|fill|ring)-(?:amber|emerald|red|green|yellow|orange)-\d/;

const BROWSER_CHROME_SOURCES = [
  "./BrowserEngineFallbackNotice.tsx",
  "./BrowserCodecFallbackBar.tsx",
  "./BrowserDownloadRow.tsx",
  "./BrowserPermissionPrompt.tsx",
  "./BrowserPane.tsx",
  "./BrowserToolbar.tsx",
  "./browser/maho/MahoLibraryMode.tsx",
];

describe("browser chrome theme contract", () => {
  it.each(BROWSER_CHROME_SOURCES)("%s uses status tokens instead of raw palette classes", (path) => {
    const offenders = readSource(path)
      .split("\n")
      .filter((line) => RAW_STATUS_PALETTE.test(line));
    expect(offenders).toEqual([]);
  });

  it("tints the Maho mini pane with the app scheme instead of a fixed dark palette", () => {
    const source = readSource("./browser/maho/MahoMiniPane.tsx");
    expect(source).not.toMatch(/spacePaletteStyle\([^)]*"dark"\)/);
  });

  it("gives the tab switcher the same light override as the command bar", () => {
    const css = readSource("./browser/maho/maho.css");
    expect(css).toContain(':root[data-theme="light"] .maho-switcher-backdrop');
    const switcherRules = css
      .split("\n")
      .filter((line) => /\.maho-(?:switcher|command-chevron|command-picker-button)/.test(line));
    expect(switcherRules.filter((line) => /rgb\(255 255 255|:\s*white\b|rgb\(2[0-9]{2} 2[0-9]{2} 2[0-9]{2}\)/.test(line))).toEqual([]);
  });
});
