// @vitest-environment node
import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

import { describe, expect, it } from "vitest";

function readSource(relativeUrl: string) {
  // Normalize CRLF so the line-based checks hold on Windows checkouts too.
  return readFileSync(new URL(relativeUrl, import.meta.url), "utf8").replace(/\r\n/g, "\n");
}

function collectMahoProductionFiles(dir: string): string[] {
  const results: string[] = [];
  for (const entry of readdirSync(dir)) {
    const full = join(dir, entry);
    const stat = statSync(full);
    if (stat.isDirectory()) {
      results.push(...collectMahoProductionFiles(full));
    } else if (/\.(?:ts|tsx|css)$/.test(entry) && !/\.test\.(?:ts|tsx)$/.test(entry)) {
      results.push(full);
    }
  }
  return results;
}

// Browser chrome must take status colors from theme tokens (`status-*`, `destructive`), which
// have light and dark values, instead of raw Tailwind palette classes tuned for one scheme.
const RAW_STATUS_PALETTE = /\b(?:text|bg|border|fill|ring)-(?:amber|emerald|red|green|yellow|orange)-\d/;

const BROWSER_CHROME_SOURCES = [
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

  it("completely retires browser-own theme modules (mahoSpacePalette.ts and mahoThemeBase.ts)", () => {
    expect(existsSync(new URL("./browser/maho/mahoSpacePalette.ts", import.meta.url))).toBe(false);
    expect(existsSync(new URL("./browser/maho/mahoThemeBase.ts", import.meta.url))).toBe(false);
  });

  it("forbids browser-own Space theme tokens, color pickers, gradients, and -apple-system overrides across Maho sources", () => {
    const mahoDir = fileURLToPath(new URL("./browser/maho", import.meta.url));
    const files = collectMahoProductionFiles(mahoDir);
    expect(files.length).toBeGreaterThan(0);

    const forbiddenPatterns: ReadonlyArray<[string, RegExp]> = [
      ["spacePalette", /\bspacePalette/],
      ["recolorSpace", /\brecolorSpace\b/],
      ["maho-space-colors", /\bmaho-space-colors\b/],
      ["--maho-space-", /--maho-space-/],
      ["Choose a Theme", /Choose a Theme/],
      ["background-attachment: fixed", /background-attachment\s*:\s*fixed/],
      ["linear-gradient(135deg", /linear-gradient\(\s*135deg/],
      ["-apple-system", /-apple-system/],
    ];

    for (const file of files) {
      const content = readFileSync(file, "utf8").replace(/\r\n/g, "\n");
      for (const [label, pattern] of forbiddenPatterns) {
        expect(pattern.test(content), `${file} must not contain ${label}`).toBe(false);
      }
    }
  });

  it("removes the Library 3px colored side stripe", () => {
    const libraryCss = readSource("./browser/maho/surfaces/library.css");
    expect(libraryCss).not.toMatch(/\.maho-library-rail__item\[aria-selected="true"\]::before/);
  });

  it("keeps command/switcher overlays on solid Ferryx popover tokens without panel backdrop blur", () => {
    const mahoCss = readSource("./browser/maho/maho.css");
    const overlaysCss = readSource("./browser/maho/surfaces/overlays.css");

    expect(mahoCss).not.toMatch(/backdrop-filter/);
    expect(overlaysCss).toContain("var(--popover");
    expect(overlaysCss).toContain("var(--accent");
    expect(overlaysCss).not.toMatch(/#[0-9a-fA-F]{3,8}\b/);
    expect(overlaysCss).not.toMatch(/rgb\((?!0 0 0|255 255 255)/);

    const panelBlocks = [
      ...overlaysCss.matchAll(/\.maho-(?:command|switcher)-panel\s*\{([\s\S]*?)\}/g),
    ].map((match) => match[1]);
    expect(panelBlocks.length).toBeGreaterThanOrEqual(2);
    for (const block of panelBlocks) {
      expect(block).not.toMatch(/backdrop-filter/);
    }
  });

  it("aligns Maho drawer, contents header, and page frame with sibling Ferryx surfaces", () => {
    const shellSource = readSource("./browser/maho/MahoBrowserShell.tsx");
    expect(shellSource).toContain("bg-worktree-sidebar");
    expect(shellSource).toContain("bg-worktree-sidebar-border");

    const canvasCss = readSource("./browser/maho/surfaces/canvas.css");
    const headerMatch = /\.maho-contents-header\s*\{([\s\S]*?)\}/.exec(canvasCss);
    expect(headerMatch).not.toBeNull();
    expect(headerMatch![1]).toContain("var(--card)");
    expect(headerMatch![1]).toContain("var(--border)");

    const pageMatch = /\.maho-canvas__page\s*\{([\s\S]*?)\}/.exec(canvasCss);
    expect(pageMatch).not.toBeNull();
    expect(pageMatch![1]).toMatch(/border-radius\s*:\s*0\s*;/);
  });

  it("preserves keyboard focus rings and Windows forced-colors outlines across Maho surfaces", () => {
    const sidebarCss = readSource("./browser/maho/surfaces/sidebar.css");
    const canvasCss = readSource("./browser/maho/surfaces/canvas.css");
    const overlaysCss = readSource("./browser/maho/surfaces/overlays.css");
    const libraryCss = readSource("./browser/maho/surfaces/library.css");
    const miniCss = readSource("./browser/maho/surfaces/mini-media.css");

    // Broad button:focus { outline: none } must stay scoped to :not(:focus-visible) so nested
    // controls (Agent Tasks, Agents group, error dismiss, Library actions) keep keyboard focus.
    expect(sidebarCss).not.toMatch(/\.maho-sidebar\s+button:focus\s*,/);
    expect(libraryCss).not.toMatch(/\[data-maho-library="true"\]\s+button:focus\s*,/);

    // Selected icon picker button must not clear the keyboard :focus-visible ring.
    const pressedIconMatch =
      /\.maho-create-space-pane__icons\s+button\[aria-pressed="true"\]\s*\{([\s\S]*?)\}/.exec(sidebarCss);
    expect(pressedIconMatch).not.toBeNull();
    expect(pressedIconMatch![1]).not.toMatch(/outline\s*:\s*none/);

    // Input/search focus rings must keep a transparent outline for Windows forced-colors mode.
    const forcedColorRules: ReadonlyArray<[string, string, RegExp]> = [
      ["sidebar space rename input", sidebarCss, /\.maho-space-header__input:focus\s*\{([\s\S]*?)\}/],
      ["sidebar create-space name", sidebarCss, /\.maho-create-space-pane__name:focus-within\s*\{([\s\S]*?)\}/],
      ["command bar search row", overlaysCss, /\.maho-command-search-row:focus-within\s*\{([\s\S]*?)\}/],
      ["library search", libraryCss, /\.maho-library-search:focus-within\s*\{([\s\S]*?)\}/],
      ["library input", libraryCss, /\.maho-library-input:focus\s*\{([\s\S]*?)\}/],
      ["mini address bar", miniCss, /\.maho-mini-integrated:focus-within\s*\{([\s\S]*?)\}/],
    ];
    for (const [label, css, pattern] of forcedColorRules) {
      const match = pattern.exec(css);
      expect(match, `${label} rule must exist`).not.toBeNull();
      expect(match![1], `${label} must keep a transparent outline for forced-colors`).toMatch(
        /outline\s*:\s*1\.5px\s+solid\s+transparent/,
      );
    }

    // Menu item focus-visible must render a ring rather than relying on background fill alone.
    const moreItemFocus = /\.maho-contents-header__more-item:focus-visible\s*\{([\s\S]*?)\}/.exec(canvasCss);
    expect(moreItemFocus).not.toBeNull();
    expect(moreItemFocus![1]).toMatch(/outline\s*:\s*1\.5px\s+solid\s+var\(--ring\)/);
  });

  it("keeps Library favicon sizing, archive list reset, and tab drag-grip hover rules intact", () => {
    const mahoCss = readSource("./browser/maho/maho.css");
    const libraryCss = readSource("./browser/maho/surfaces/library.css");

    expect(libraryCss).toMatch(/\.maho-library-tile\s+img\s*\{[\s\S]*?width\s*:\s*16px/);
    expect(libraryCss).toMatch(/\.maho-library-section__list\s*\{[\s\S]*?list-style\s*:\s*none/);
    expect(mahoCss).toMatch(/\.maho-tab-row:hover\s+\.maho-tab-row__grip/);
  });
});
