import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

const themes = ["dark", "light"] as const;
const brandTokens = ["--chat-primary", "--chat-primary-foreground", "--chat-link", "--chat-code"] as const;
const chatBrandAndBubbleTokens = [...brandTokens, "--chat-user-bubble"] as const;
// Vitest runs with cwd = ui/, so resolve from there; import.meta.url is not a
// file: URL under the jsdom transform and throws before any test runs.
const indexCss = readFileSync(resolve(process.cwd(), "src/index.css"), "utf8");
const runtimeCss = readFileSync(resolve(process.cwd(), "src/settings-runtime.css"), "utf8");

// Mount the shipped root rules, not a parallel palette fixture. Exclude font/import
// and Tailwind directives that need Vite processing, and component rules that do
// not participate in the root token cascade.
function rootRules(css: string): string {
  return css.replace(/\/\*[\s\S]*?\*\//g, "").match(/:root(?:\[[^\]]+\])*\s*\{[^}]*\}/g)?.join("\n") ?? "";
}

function probe(theme: string): CSSStyleDeclaration {
  document.documentElement.dataset.theme = theme;
  return getComputedStyle(document.documentElement);
}

function value(style: CSSStyleDeclaration, name: string): string {
  return style.getPropertyValue(name).trim().toLowerCase();
}

function channels(hex: string): number[] {
  expect(hex).toMatch(/^#[0-9a-f]{6}$/);
  return [1, 3, 5].map((offset) => Number.parseInt(hex.slice(offset, offset + 2), 16));
}

function luminance(hex: string): number {
  const [r, g, b] = channels(hex).map((part) => {
    const channel = part / 255;
    return channel <= 0.04045 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

function contrast(a: string, b: string): number {
  const hi = Math.max(luminance(a), luminance(b));
  const lo = Math.min(luminance(a), luminance(b));
  return (hi + 0.05) / (lo + 0.05);
}

describe("chat palette root cascade", () => {
  let stylesheet: HTMLStyleElement;
  let previousTheme: string | undefined;

  beforeEach(() => {
    previousTheme = document.documentElement.dataset.theme;
    stylesheet = document.createElement("style");
    stylesheet.textContent = `${rootRules(indexCss)}\n${rootRules(runtimeCss)}`;
    document.head.append(stylesheet);
  });

  afterEach(() => {
    stylesheet.remove();
    if (previousTheme === undefined) delete document.documentElement.dataset.theme;
    else document.documentElement.dataset.theme = previousTheme;
  });

  describe.each(themes)("%s theme", (theme) => {
    it("preserves the shipped brand primary and keeps every brand RGB companion in sync", () => {
      const style = probe(theme);
      expect(value(style, "--chat-primary")).toBe(theme === "light" ? "#1d4ed8" : "#346bf1");
      expect(contrast(value(style, "--chat-primary-foreground"), value(style, "--chat-primary"))).toBeGreaterThanOrEqual(4.5);
      for (const token of chatBrandAndBubbleTokens) {
        expect(value(style, `${token}-rgb`).split(/\s+/).map(Number)).toEqual(channels(value(style, token)));
      }
    });
  });

  it("preserves the default primary in the charcoal palette", () => {
    expect(value(probe("charcoal"), "--chat-primary")).toBe("#346bf1");
  });
});
