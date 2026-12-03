import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

const themes = ["dark", "light"] as const;
const chatTokens = ["--chat-primary", "--chat-primary-foreground", "--chat-link", "--chat-code", "--chat-user-bubble"] as const;
const indexCss = readFileSync(resolve(process.cwd(), "src/index.css"), "utf8");
const runtimeCss = readFileSync(resolve(process.cwd(), "src/settings-runtime.css"), "utf8");

// Exercise shipped root rules in load order without Tailwind or component rules.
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

describe("chat theme root cascade", () => {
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

  it.each(themes)("computes the %s root palette with readable text and matching RGB companions", (theme) => {
    const style = probe(theme);
    expect(value(style, "--background")).toBe(theme === "light" ? "#f6f7f9" : "#0a0a0a");
    expect(value(style, "--chat-primary")).toBe(theme === "light" ? "#1d4ed8" : "#346bf1");
    expect(contrast(value(style, "--chat-primary-foreground"), value(style, "--chat-primary"))).toBeGreaterThanOrEqual(4.5);
    expect(contrast(value(style, "--chat-foreground"), value(style, "--chat-user-bubble"))).toBeGreaterThanOrEqual(4.5);
    for (const token of chatTokens) {
      expect(value(style, `${token}-rgb`).split(/\s+/).map(Number)).toEqual(channels(value(style, token)));
    }
  });

  it("restores both palettes when switching themes repeatedly", () => {
    const snapshot = (theme: string) => {
      const style = probe(theme);
      return chatTokens.map((token) => [value(style, token), value(style, `${token}-rgb`)]);
    };
    const dark = snapshot("dark");
    const light = snapshot("light");
    expect(light).not.toEqual(dark);
    expect(snapshot("dark")).toEqual(dark);
    expect(snapshot("light")).toEqual(light);
  });
});
