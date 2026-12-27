import { readFileSync } from "node:fs";

import { describe, expect, it } from "vitest";

import {
  contrastRatio,
  deriveAccentRingHex,
  parseHexRgb,
  pickAccessibleForeground,
  relativeLuminance,
  type ThemeMode,
} from "./lib/contrastAudit";
import { parseLegacyThemeDocument, parseThemeColor } from "./lib/themeDocument";
import {
  createVividThemeColors,
  CURATED_THEMES,
  getThemeModes,
  resolveDocumentRoles,
  T3_CODE_DARK_THEME_COLORS,
  T3_CODE_LIGHT_THEME_COLORS,
  themeColorsToFerryxTokens,
  themeColorToHex,
  themeDefinitionToDocument,
  type ThemeColors,
} from "./lib/themePalettes";
import { parseAnyThemeImport } from "./lib/vscodeThemeImport";

function readSource(relativeUrl: string): string {
  return readFileSync(new URL(relativeUrl, import.meta.url), "utf8").replace(/\r\n/g, "\n");
}

function parseCssCustomProperties(css: string, selector: string): Record<string, string> {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const blockPattern = new RegExp(`${escaped}\\s*\\{([\\s\\S]*?)\\}`, "g");
  const tokens: Record<string, string> = {};
  let match: RegExpExecArray | null;
  while ((match = blockPattern.exec(css)) !== null) {
    const body = match[1];
    const propPattern = /(--[a-z0-9-]+)\s*:\s*([^;]+);/gi;
    let propMatch: RegExpExecArray | null;
    while ((propMatch = propPattern.exec(body)) !== null) {
      tokens[propMatch[1].trim()] = propMatch[2].trim();
    }
  }
  return tokens;
}

function loadBuiltInThemeTokens(): Record<ThemeMode, Record<string, string>> {
  const indexCss = readSource("./index.css");
  const settingsCss = readSource("./settings-runtime.css");
  const charcoal = parseCssCustomProperties(indexCss, ":root");
  const darkOverrides = parseCssCustomProperties(settingsCss, ':root[data-theme="dark"]');
  const lightOverrides = parseCssCustomProperties(settingsCss, ':root[data-theme="light"]');
  return {
    charcoal,
    dark: { ...charcoal, ...darkOverrides },
    light: { ...charcoal, ...lightOverrides },
  };
}

function assertPair(
  label: string,
  fgHex: string,
  bgHex: string,
  minRatio: number,
  summary: string[],
): number {
  expect(parseHexRgb(fgHex), `${label}: invalid foreground hex ${fgHex}`).not.toBeNull();
  expect(parseHexRgb(bgHex), `${label}: invalid background hex ${bgHex}`).not.toBeNull();
  const ratio = contrastRatio(fgHex, bgHex);
  summary.push(`${label}: ${fgHex} on ${bgHex} = ${ratio.toFixed(2)}:1 (min ${minRatio.toFixed(1)}:1)`);
  expect(ratio, `${label} (${fgHex} on ${bgHex}) below ${minRatio}:1`).toBeGreaterThanOrEqual(minRatio);
  return ratio;
}

const TEXT_PAIRS: ReadonlyArray<readonly [string, string]> = [
  ["--foreground", "--background"],
  ["--foreground", "--card"],
  ["--muted-foreground", "--background"],
  ["--muted-foreground", "--card"],
  ["--primary-foreground", "--primary"],
  ["--destructive-foreground", "--destructive"],
];

const STATUS_SURFACE_TOKENS = [
  "--status-working-solid",
  "--status-warning-solid",
  "--status-success-solid",
] as const;

const STATUS_CONTAINER_PAIRS: ReadonlyArray<readonly [string, string]> = [
  ["--status-working-on-container", "--status-working-container"],
  ["--status-warning-on-container", "--status-warning-container"],
  ["--status-success-on-container", "--status-success-container"],
  ["--status-idle-on-container", "--status-idle-container"],
];

describe("WCAG 2.1 contrast utilities", () => {
  it("parses valid #rgb and #rrggbb hex strings and rejects malformed inputs", () => {
    expect(parseHexRgb("#fff")).toEqual([255, 255, 255]);
    expect(parseHexRgb("#0a0a0a")).toEqual([10, 10, 10]);
    expect(parseHexRgb("  #1D4ED8  ")).toEqual([29, 78, 216]);
    expect(parseHexRgb("not-a-color")).toBeNull();
    expect(parseHexRgb("#12345")).toBeNull();
    expect(parseHexRgb("#1234567")).toBeNull();
    expect(parseHexRgb("#ggg")).toBeNull();
    expect(parseHexRgb("ffffff")).toBeNull();
    expect(parseHexRgb("")).toBeNull();
  });

  it("computes relative luminance and contrast ratio accurately", () => {
    expect(relativeLuminance("#000000")).toBe(0);
    expect(relativeLuminance("#ffffff")).toBeCloseTo(1, 5);
    expect(relativeLuminance("not-a-color")).toBe(0);
    expect(contrastRatio("#000000", "#ffffff")).toBeCloseTo(21, 5);
    expect(contrastRatio("#ffffff", "#000000")).toBeCloseTo(21, 5);
    expect(contrastRatio("#23262d", "#23262d")).toBeCloseTo(1, 5);
  });

  it("picks WCAG-safe foreground for extreme, mid-tone, and invalid accent colors", () => {
    const cases: ReadonlyArray<readonly [string, "#0a0a0a" | "#fafafa"]> = [
      ["#ffffff", "#0a0a0a"],
      ["#000000", "#fafafa"],
      ["#facc15", "#0a0a0a"],
      ["#1d4ed8", "#fafafa"],
    ];
    for (const [bg, expected] of cases) {
      const picked = pickAccessibleForeground(bg);
      expect(picked).toBe(expected);
      expect(contrastRatio(picked, bg)).toBeGreaterThanOrEqual(4.5);
    }
    expect(() => pickAccessibleForeground("not-a-color")).not.toThrow();
    expect(pickAccessibleForeground("not-a-color")).toBe("#fafafa");
  });

  it("derives visible focus ring hex values per theme and falls back on invalid input", () => {
    expect(deriveAccentRingHex("not-a-color", "dark")).toBe("#737373");
    expect(deriveAccentRingHex("not-a-color", "light")).toBe("#737373");
    const darkRing = deriveAccentRingHex("#0a0a0a", "dark");
    expect(relativeLuminance(darkRing)).toBeGreaterThan(relativeLuminance("#0a0a0a"));
    const lightRing = deriveAccentRingHex("#fefefe", "light");
    expect(relativeLuminance(lightRing)).toBeLessThan(relativeLuminance("#fefefe"));
    const charcoalRing = deriveAccentRingHex("#1D4ED8", "charcoal");
    expect(relativeLuminance(charcoalRing)).toBeGreaterThan(relativeLuminance("#1D4ED8"));
    expect(deriveAccentRingHex("#1D4ED8", "light")).toBe("#1d4ed8");
  });

  it("enforces >= 3.0:1 WCAG 2.1 focus-ring contrast for extreme accents", () => {
    expect(contrastRatio(deriveAccentRingHex("#000000", "dark"), "#0a0a0a")).toBeGreaterThanOrEqual(3.0);
    expect(contrastRatio(deriveAccentRingHex("#000000", "charcoal"), "#23262d")).toBeGreaterThanOrEqual(3.0);
    expect(contrastRatio(deriveAccentRingHex("#ffffff", "light"), "#f6f7f9")).toBeGreaterThanOrEqual(3.0);
  });
});

describe("built-in CSS theme WCAG 2.1 contrast audit", () => {
  const builtIns = loadBuiltInThemeTokens();

  for (const mode of ["charcoal", "dark", "light"] as const) {
    it(`meets AA text (>= 4.5:1) and status indicator (>= 3.0:1) contrast for ${mode}`, () => {
      const tokens = builtIns[mode];
      const summary: string[] = [];

      for (const [fgKey, bgKey] of TEXT_PAIRS) {
        assertPair(`${mode} ${fgKey}/${bgKey}`, tokens[fgKey], tokens[bgKey], 4.5, summary);
      }

      for (const statusKey of STATUS_SURFACE_TOKENS) {
        assertPair(`${mode} ${statusKey}/--background`, tokens[statusKey], tokens["--background"], 3.0, summary);
        assertPair(`${mode} ${statusKey}/--card`, tokens[statusKey], tokens["--card"], 3.0, summary);
      }

      for (const [fgKey, bgKey] of STATUS_CONTAINER_PAIRS) {
        assertPair(`${mode} ${fgKey}/${bgKey}`, tokens[fgKey], tokens[bgKey], 3.0, summary);
      }

      console.info(`[wcag-audit] built-in ${mode}\n  ${summary.join("\n  ")}`);
    });
  }
});

const BRIDGE_AA_PAIRS: ReadonlyArray<readonly [string, string]> = [
  ["--foreground", "--background"],
  ["--foreground", "--card"],
  ["--popover-foreground", "--popover"],
  ["--muted-foreground", "--background"],
  ["--muted-foreground", "--card"],
  ["--muted-foreground", "--popover"],
  ["--primary-foreground", "--primary"],
  ["--destructive-foreground", "--destructive"],
  ["--destructive", "--background"],
  ["--destructive", "--card"],
  ["--status-working", "--background"],
  ["--status-working", "--card"],
  ["--status-warning", "--background"],
  ["--status-warning", "--card"],
  ["--status-success", "--background"],
  ["--status-success", "--card"],
  ["--status-working-on-container", "--status-working-container"],
  ["--status-warning-on-container", "--status-warning-container"],
  ["--status-success-on-container", "--status-success-container"],
  ["--status-idle-on-container", "--status-idle-container"],
  ["--chat-link", "--chat-screen"],
];

function auditBridgedTokens(label: string, colors: ThemeColors, summary: string[]) {
  const tokens = themeColorsToFerryxTokens(colors);
  for (const [fgKey, bgKey] of BRIDGE_AA_PAIRS) {
    const fgHex = themeColorToHex(tokens[fgKey]);
    const bgHex = themeColorToHex(tokens[bgKey]);
    expect(fgHex, `${label} ${fgKey} failed hex conversion`).not.toBeNull();
    expect(bgHex, `${label} ${bgKey} failed hex conversion`).not.toBeNull();
    assertPair(`${label} ${fgKey}/${bgKey}`, fgHex!, bgHex!, 4.5, summary);
  }
  const destHex = themeColorToHex(tokens["--destructive"]);
  const popHex = themeColorToHex(tokens["--popover"]);
  expect(destHex, `${label} --destructive failed hex conversion`).not.toBeNull();
  expect(popHex, `${label} --popover failed hex conversion`).not.toBeNull();
  assertPair(`${label} --destructive/--popover`, destHex!, popHex!, 3.0, summary);
}

describe("CURATED_THEMES WCAG 2.1 contrast audit", () => {
  const summary: string[] = [];

  for (const theme of CURATED_THEMES) {
    const doc = themeDefinitionToDocument(theme);
    for (const mode of getThemeModes(theme)) {
      it(`meets AA text (>= 4.5:1) for curated theme ${theme.id} (${mode})`, () => {
        const resolvedRoles = resolveDocumentRoles(doc, mode);
        auditBridgedTokens(`${theme.id}(${mode})`, resolvedRoles, summary);
      });
    }
  }

  it("meets AA contrast for T3 defaults, vivid seeds, VS Code imports, and legacy themes", () => {
    const extraSummary: string[] = [];
    auditBridgedTokens("T3_CODE_LIGHT", T3_CODE_LIGHT_THEME_COLORS, extraSummary);
    auditBridgedTokens("T3_CODE_DARK", T3_CODE_DARK_THEME_COLORS, extraSummary);
    auditBridgedTokens("vivid-dark", createVividThemeColors("dark", "#1a1b26", "#7aa2f7"), extraSummary);
    auditBridgedTokens("vivid-light", createVividThemeColors("light", "#faf8fb", "#a84370"), extraSummary);

    const vscDark = parseAnyThemeImport(JSON.stringify({
      name: "Dracula Audit",
      type: "dark",
      colors: {
        "editor.background": "#282a36",
        "editor.foreground": "#f8f8f2",
        "button.background": "#bd93f9",
        "editorError.foreground": "#ff5555",
        "editorWarning.foreground": "#f1fa8c",
        "sideBar.background": "#21222c",
      },
    }));
    expect(vscDark.ok).toBe(true);
    if (vscDark.ok) auditBridgedTokens("vscode-dracula", resolveDocumentRoles(vscDark.doc, "dark"), extraSummary);

    const vscLight = parseAnyThemeImport(JSON.stringify({
      name: "GitHub Light Audit",
      type: "light",
      colors: {
        "editor.background": "#ffffff",
        "editor.foreground": "#24292f",
        "button.background": "#0969da",
        "editorError.foreground": "#cf222e",
        "editorWarning.foreground": "#9a6700",
        "sideBar.background": "#f6f8fa",
      },
    }));
    expect(vscLight.ok).toBe(true);
    if (vscLight.ok) auditBridgedTokens("vscode-gh-light", resolveDocumentRoles(vscLight.doc, "light"), extraSummary);

    const legacy = parseLegacyThemeDocument({
      version: 1,
      id: "legacy-slate",
      name: "Legacy Slate",
      base: "dark",
      tokens: { "--background": "#1e293b", "--primary": "#38bdf8" },
    });
    expect(legacy.ok).toBe(true);
    if (legacy.ok) auditBridgedTokens("legacy-slate", resolveDocumentRoles(legacy.doc, "dark"), extraSummary);
  });

  it("handles mid-luminance reds, translucent errors, and inverted-polarity popovers safely", () => {
    for (const errorHex of ["#e61a2e", "#dc2626", "#ef4444", "#f7086c", "#fb414a", "#9d174d"]) {
      for (const base of [T3_CODE_DARK_THEME_COLORS, T3_CODE_LIGHT_THEME_COLORS]) {
        const tokens = themeColorsToFerryxTokens({ ...base, error: errorHex });
        const fgHex = themeColorToHex(tokens["--destructive-foreground"])!;
        const bgHex = themeColorToHex(tokens["--destructive"])!;
        expect(contrastRatio(fgHex, bgHex), `${errorHex}: ${fgHex} on ${bgHex}`).toBeGreaterThanOrEqual(4.5);
      }
    }

    for (const translucentError of ["rgb(251 65 74 / 50%)", "transparent"]) {
      const base = T3_CODE_DARK_THEME_COLORS;
      const tokens = themeColorsToFerryxTokens({ ...base, error: translucentError });
      const err = parseThemeColor(tokens["--destructive"])!;
      const overlay = parseThemeColor(tokens["--popover"])!;
      const compositedHex = `#${[0, 1, 2]
        .map((i) => Math.round(err[i] * err[3] + overlay[i] * (1 - err[3])).toString(16).padStart(2, "0"))
        .join("")}`;
      const fgHex = themeColorToHex(tokens["--destructive-foreground"])!;
      expect(contrastRatio(fgHex, compositedHex), `${translucentError}: ${fgHex} on ${compositedHex}`).toBeGreaterThanOrEqual(4.5);
    }

    const invertedPopover = themeColorsToFerryxTokens({
      ...T3_CODE_LIGHT_THEME_COLORS,
      canvas: "#ffffff",
      surface: "#fafafa",
      surfaceOverlay: "#111111",
    });
    const mutedHex = themeColorToHex(invertedPopover["--muted-foreground"])!;
    expect(contrastRatio(mutedHex, "#ffffff")).toBeGreaterThanOrEqual(4.5);
    expect(contrastRatio(mutedHex, "#fafafa")).toBeGreaterThanOrEqual(4.5);
  });

  it("logs curated theme contrast summary", () => {
    expect(summary.length).toBeGreaterThan(0);
    console.info(`[wcag-audit] curated themes\n  ${summary.join("\n  ")}`);
  });
});
