import { readFileSync } from "node:fs";
import { useState } from "react";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { computeAccessibleName } from "dom-accessibility-api";
import postcss from "postcss";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { CommandPalette } from "./components/CommandPalette";
import { AppearanceSection } from "./components/settings/AppearanceSection";
import { AppearanceChatPreview } from "./components/settings/AppearanceChatPreview";
import {
  applyAppearanceSettings, DEFAULT_APPEARANCE_SETTINGS,
  saveAppearanceSettings, useAppearanceSettings,
} from "./lib/appearanceSettings";
import { type ThemeDocumentV1 } from "./lib/themeDocument";
import { RemoteAppearanceButton, RemoteAppearanceSheet } from "./remote/appearance/RemoteAppearanceSheet";

beforeEach(() => { localStorage.setItem("ferryx.sidebar.showWorktrees", "true"); });

const source = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");
import { CURATED_THEMES, themeDefinitionToDocument } from "./lib/themePalettes";
const savedTheme: ThemeDocumentV1 = { version: 1, id: "audit-theme", name: "Audit theme", appearance: "dark", colors: { canvas: "#0a0a0a" } };
const interactive = 'button, input:not([type="hidden"]), select, textarea, a[href], summary, [role="button"], [role="combobox"], [contenteditable="true"], [tabindex]';
const injectedSheets = new Set<HTMLStyleElement>();
let originalRootAttributes: Array<[string, string]>;
let originalLocalStorageDescriptor: PropertyDescriptor | undefined;
let store: Storage;

/** jsdom on the Linux bun runtime exposes a `localStorage` descriptor whose getter
 * returns undefined. Install a deterministic in-memory Storage so both the product's
 * browserStorage() and this suite's own reset touch one real store per test.
 */
function createMemoryStorage(): Storage {
  const entries = new Map<string, string>();
  return {
    get length() { return entries.size; },
    clear: () => { entries.clear(); },
    getItem: (key: string) => entries.get(key) ?? null,
    key: (index: number) => Array.from(entries.keys())[index] ?? null,
    removeItem: (key: string) => { entries.delete(key); },
    setItem: (key: string, value: string) => { entries.set(key, String(value)); },
  };
}

function inject(css: string) {
  const sheet = document.createElement("style");
  sheet.textContent = css;
  document.head.appendChild(sheet);
  injectedSheets.add(sheet);
  return () => { sheet.remove(); injectedSheets.delete(sheet); };
}

function controls(root: HTMLElement) {
  return Array.from(root.querySelectorAll<HTMLElement>(interactive));
}

function isExposed(element: HTMLElement) {
  if (element.closest('[hidden], [inert], [aria-hidden="true"]')) return false;
  for (let node: HTMLElement | null = element; node; node = node.parentElement) {
    const style = getComputedStyle(node);
    if (style.display === "none" || style.visibility === "hidden") return false;
  }
  const details = element.closest("details:not([open])");
  return !details || element === details.querySelector("summary");
}

function tabStops(root: HTMLElement) {
  return controls(root).filter((element) => isExposed(element) && !element.matches(":disabled") && element.tabIndex >= 0);
}

function auditNames(root: HTMLElement) {
  const elements = controls(root).filter((element) => isExposed(element) && element.getAttribute("role") !== "dialog");
  expect(elements.length).toBeGreaterThan(0);
  for (const element of elements) {
    expect(computeAccessibleName(element).trim(), element.outerHTML).not.toBe("");
    if (!element.matches(":disabled")) expect(element.tabIndex, element.outerHTML).toBe(0);
    if (element.tagName === "BUTTON" && !element.textContent?.trim()) {
      expect(element.getAttribute("aria-label")?.trim(), element.outerHTML).toBeTruthy();
    }
  }
}

/** JSDOM has no browser Tab default action. Dispatch real key events first (so product
 * traps can cancel them), then emulate only the uncancelled sequential-focus default.
 * Positive tabindex is sorted as a browser would, not silently treated as DOM order.
 */
function tab(backwards = false) {
  const active = document.activeElement as HTMLElement;
  const event = new KeyboardEvent("keydown", { key: "Tab", shiftKey: backwards, bubbles: true, cancelable: true });
  act(() => {
    if (!active.dispatchEvent(event)) return;
    const ordered = tabStops(document.body).map((element, index) => ({ element, index }))
      .sort((a, b) => (a.element.tabIndex || Infinity) - (b.element.tabIndex || Infinity) || a.index - b.index)
      .map(({ element }) => element);
    const index = ordered.indexOf(active);
    const next = (index + (backwards ? -1 : 1) + ordered.length) % ordered.length;
    ordered[next]?.focus();
  });
}

function auditFocusOrder(root: HTMLElement) {
  const expected = tabStops(root);
  expect(expected.length).toBeGreaterThan(0);
  for (const element of expected) expect(element.tabIndex, element.outerHTML).toBe(0);
  act(() => expected[0].focus());
  expect(document.activeElement).toBe(expected[0]);
  for (const element of expected.slice(1)) {
    tab();
    expect(document.activeElement).toBe(element);
  }
  for (const element of expected.slice(0, -1).reverse()) {
    tab(true);
    expect(document.activeElement).toBe(element);
  }
}

function RemoteHarness() {
  const [open, setOpen] = useState(false);
  return <>
    <RemoteAppearanceButton open={open} onOpen={() => setOpen(true)} />
    <button type="button">Outside sheet</button>
    <RemoteAppearanceSheet open={open} onOpenChange={setOpen} />
  </>;
}

function PaletteHarness() {
  const appearance = useAppearanceSettings();
  const [open, setOpen] = useState(false);
  return <>
    <button type="button" onClick={() => setOpen(true)}>Open palette</button>
    <button type="button">Outside palette</button>
    <CommandPalette open={open} worktrees={[]} tabs={[]} appearance={{ ...appearance, onOpen: vi.fn() }}
      onSelectWorktree={vi.fn()} onSelectTab={vi.fn()} onClose={() => setOpen(false)} />
  </>;
}

beforeEach(() => {
  originalRootAttributes = Array.from(document.documentElement.attributes, ({ name, value }) => [name, value]);
  originalLocalStorageDescriptor = Object.getOwnPropertyDescriptor(window, "localStorage");
  store = createMemoryStorage();
  Object.defineProperty(window, "localStorage", { value: store, configurable: true, writable: true });
  store.clear();
  saveAppearanceSettings({ ...DEFAULT_APPEARANCE_SETTINGS, customThemes: [savedTheme], activeCustomThemeId: savedTheme.id });
});

afterEach(() => {
  cleanup();
  applyAppearanceSettings(DEFAULT_APPEARANCE_SETTINGS);
  for (const sheet of injectedSheets) sheet.remove();
  injectedSheets.clear();
  for (const attribute of Array.from(document.documentElement.attributes)) document.documentElement.removeAttribute(attribute.name);
  for (const [name, value] of originalRootAttributes) document.documentElement.setAttribute(name, value);
  store.clear();
  if (originalLocalStorageDescriptor) Object.defineProperty(window, "localStorage", originalLocalStorageDescriptor);
  else Reflect.deleteProperty(window, "localStorage");
});

describe("appearance accessibility audit", () => {
  it("names desktop theme library and import controls in DOM focus order", () => {
    const { container } = render(<AppearanceSection />);
    auditNames(container);
    auditFocusOrder(container);
    fireEvent.click(screen.getByRole("button", { name: "Import T3 / VS Code" }));
    const dialog = screen.getByRole("dialog");
    auditNames(dialog);
    auditFocusOrder(dialog);
    expect(screen.getByLabelText("Choose theme JSON or VS Code theme file")).toBeInTheDocument();
  });

  it("names inline rename controls and retains their DOM focus order", () => {
    const { container } = render(<AppearanceSection />);
    fireEvent.click(screen.getByRole("button", { name: "Rename Audit theme" }));
    expect(screen.getByRole("textbox", { name: "Name for Audit theme" })).toBeInTheDocument();
    auditNames(container);
    auditFocusOrder(container);
  });

  it("keeps the real chat preview inert and motionless rather than adding keyboard stops", () => {
    render(<AppearanceChatPreview />);
    const preview = screen.getByTestId("appearance-chat-preview");
    expect(preview.querySelector('[role="group"][inert]')).not.toBeNull();
    expect(tabStops(preview)).toHaveLength(0);
    // JSDOM MathML nodes lack .style (CSSStyleDeclaration); check every HTML element, which covers .katex and .katex-html.
    for (const element of [preview, ...preview.querySelectorAll("*")].filter((node): node is HTMLElement => node instanceof HTMLElement)) {
      expect(getComputedStyle(element).animation).toMatch(/^none\b/);
      expect(getComputedStyle(element).transition).toMatch(/^none\b/);
    }
    // Inert sample controls are not exposed, but must still be named if made interactive later.
    for (const element of controls(preview).filter((element) => element.tagName !== "DIV")) {
      expect(computeAccessibleName(element).trim(), element.outerHTML).not.toBe("");
    }
  });

  it("names remote controls and traverses them in DOM order", () => {
    render(<RemoteHarness />);
    const trigger = screen.getByRole("button", { name: "Appearance" });
    expect(trigger).toHaveAttribute("aria-label", "Appearance");
    fireEvent.click(trigger);
    const dialog = screen.getByRole("dialog", { name: "Appearance" });
    auditNames(dialog);
    auditFocusOrder(dialog);
  });

  it("traps remote sheet focus in both directions and restores the invoking control on Escape", () => {
    render(<RemoteHarness />);
    const trigger = screen.getByRole("button", { name: "Appearance" });
    act(() => trigger.focus());
    fireEvent.click(trigger);
    const dialog = screen.getByRole("dialog", { name: "Appearance" });
    const stops = tabStops(dialog);
    expect(document.activeElement).toBe(stops[0]);
    tab(true);
    expect(document.activeElement).toBe(stops.at(-1));
    tab();
    expect(document.activeElement).toBe(stops[0]);
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    // Drive the real exit completion event; never wait for a timing fallback.
    fireEvent.animationEnd(dialog);
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(document.activeElement).toBe(trigger);
  });

  it("keeps remote sheet hit areas at least 44px, including the math label target", () => {
    // Tailwind v3 spacing: numeric n = n * 0.25rem, at a 16px root; `px` = 1px.
    const spacing = (value: string) => value === "px" ? 1
      : /^\d+(?:\.\d+)?$/.test(value) ? Number(value) * 4
      : /^\[\d+(?:\.\d+)?(?:px|rem)\]$/.test(value)
        ? parseFloat(value.slice(1)) * (value.endsWith("rem]") ? 16 : 1) : 0;
    const lineHeights: Record<string, number> = { xs: 16, sm: 20, base: 24, lg: 28, xl: 28, "2xl": 32 };
    const verticalArea = (element: HTMLElement) => {
      let minimum = 0;
      let height: number | undefined;
      let padding = 0;
      let lineHeight = 0;
      for (const token of element.className.split(/\s+/)) {
        if (token.startsWith("min-h-")) minimum = Math.max(minimum, spacing(token.slice(6)));
        else if (token.startsWith("h-")) height = spacing(token.slice(2));
        else if (token.startsWith("size-")) height = spacing(token.slice(5));
        else if (token.startsWith("py-")) padding = spacing(token.slice(3)) * 2;
        else if (token.startsWith("text-")) lineHeight = lineHeights[token.slice(5)] ?? lineHeight;
        // px-* is horizontal padding, so never increases the vertical hit area.
      }
      // Tailwind uses border-box: padding adds to content only without an explicit height.
      // Tailwind arbitrary descendant variants on the remote wrapper apply to
      // nested shared desktop controls, not only controls with min-h inline.
      for (let parent = element.parentElement; parent; parent = parent.parentElement) {
        if ([...parent.classList].some(token => token.startsWith("[&_" + element.tagName.toLowerCase() + "]:min-h-")
          && spacing(token.split(":min-h-")[1]) >= 44)) minimum = Math.max(minimum, 44);
      }
      return Math.max(minimum, height ?? lineHeight + padding);
    };

    render(<RemoteHarness />);
    fireEvent.click(screen.getByRole("button", { name: "Appearance" }));
    const dialog = screen.getByRole("dialog", { name: "Appearance" });
    for (const control of tabStops(dialog)) {
      const label = control.matches('input[type="checkbox"]') ? control.closest("label") : null;
      const area = Math.max(verticalArea(control), label ? verticalArea(label) : 0);
      expect(area, control.outerHTML).toBeGreaterThanOrEqual(44);
      if (label) expect(verticalArea(label), label.outerHTML).toBeGreaterThanOrEqual(44);
    }
  });

  it("names palette search, close and all appearance command rows in DOM focus order", () => {
    render(<PaletteHarness />);
    fireEvent.click(screen.getByRole("button", { name: "Open palette" }));
    const dialog = screen.getByRole("dialog", { name: "Command palette" });
    expect(dialog.querySelectorAll('[data-command-id^="appearance."]')).toHaveLength(3);
    auditNames(dialog);
    auditFocusOrder(dialog);
  });

  it("traps palette focus and restores the opener when dismissed", () => {
    render(<PaletteHarness />);
    const trigger = screen.getByRole("button", { name: "Open palette" });
    act(() => trigger.focus());
    fireEvent.click(trigger);
    const stops = tabStops(screen.getByRole("dialog", { name: "Command palette" }));
    expect(document.activeElement).toBe(stops[0]);
    tab(true);
    expect(document.activeElement).toBe(stops.at(-1));
    tab();
    expect(document.activeElement).toBe(stops[0]);
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(document.activeElement).toBe(trigger);
  });
});

// Independent WCAG sRGB calculation: do not reuse the validator being audited.
function luminance(value: string) {
  let channels: number[];
  const oklch = /^oklch\(([\d.]+) ([\d.]+) ([\d.]+)\)$/.exec(value);
  if (oklch) {
    const [, l, c, h] = oklch.map(Number);
    const a = c * Math.cos(h * Math.PI / 180), b = c * Math.sin(h * Math.PI / 180);
    const L = (l + .3963377774*a + .2158037573*b)**3;
    const M = (l - .1055613458*a - .0638541728*b)**3;
    const S = (l - .0894841775*a - 1.291485548*b)**3;
    const rgb = [4.0767416621*L - 3.3077115913*M + .2309699292*S,
      -1.2684380046*L + 2.6097574011*M - .3413193965*S,
      -.0041960863*L - .7034186147*M + 1.707614701*S].map(v => Math.min(1, Math.max(0, v)));
    return .2126*rgb[0] + .7152*rgb[1] + .0722*rgb[2];
  }
  if (/^#[\da-f]{6}$/i.test(value)) channels = [1, 3, 5].map((offset) => parseInt(value.slice(offset, offset + 2), 16));
  else if (/^#[\da-f]{3}$/i.test(value)) channels = [...value.slice(1)].map((channel) => parseInt(channel + channel, 16));
  else {
    const match = /^rgb\(\s*([\d.]+)[,\s]+([\d.]+)[,\s]+([\d.]+)\s*\)$/i.exec(value);
    expect(match, `Expected an opaque computed colour, received ${value}`).not.toBeNull();
    channels = match!.slice(1).map(Number);
  }
  const linear = channels.map((channel) => {
    const s = channel / 255;
    return s <= .04045 ? s / 12.92 : ((s + .055) / 1.055) ** 2.4;
  });
  return .2126 * linear[0] + .7152 * linear[1] + .0722 * linear[2];
}

const matrix = (["dark", "light"] as const).flatMap(theme => [
  { theme, id: null as string | null }, ...CURATED_THEMES.map(doc => ({ theme, id: doc.id })),
]);

function auditContrast(fg: string, bg: string, label: string) {
  const a = luminance(fg), b = luminance(bg);
  expect((Math.max(a, b) + .05) / (Math.min(a, b) + .05), label).toBeGreaterThanOrEqual(4.5);
}

function injectPaletteStyles() {
  // JSDOM cannot parse Tailwind directives. Retain actual top-level palette rules,
  // selectors, declarations and cascade order; do not substitute fixture colours.
  const palette = postcss.parse(source("./index.css"));
  const rules: string[] = [];
  palette.each((node) => {
    if (node.type === "rule" && node.selector.startsWith(":root")) rules.push(node.toString());
  });
  return inject(rules.join("\n") + "\n" + source("./settings-runtime.css"));
}

describe("appearance AA contrast enforcement", () => {
  it.each(matrix)("measures semantic computed colour pairs for $theme / $id", ({ theme, id }) => {
    const remove = injectPaletteStyles();
    try {
      applyAppearanceSettings({ ...DEFAULT_APPEARANCE_SETTINGS, theme, activeCustomThemeId: id, customThemes: CURATED_THEMES.map((definition) => themeDefinitionToDocument(definition)) });
      const computed = getComputedStyle(document.documentElement);
      for (const [foreground, background] of [
        ["--chat-primary-foreground", "--chat-primary"],
        ["--chat-foreground", "--chat-surface"],
        ["--chat-foreground", "--chat-user-bubble"],
        // --chat-screen is the shipped canvas token (there is no --chat-background).
        ["--chat-foreground", "--chat-screen"],
        ["--destructive-foreground", "--destructive"],
      ]) {
        const fg = computed.getPropertyValue(foreground).trim();
        const bg = computed.getPropertyValue(background).trim();
        expect(fg, foreground).not.toBe("");
        expect(bg, background).not.toBe("");
        auditContrast(fg, bg, `${theme}/${id}: ${foreground} on ${background}`);
      }
    } finally { remove(); }
  });

  it("rejects intentionally injected low contrast with the same WCAG audit", () => {
    expect(() => auditContrast("#777777", "#888888", "injected violation")).toThrow();
  });
});
