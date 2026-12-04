import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const native = vi.hoisted(() => ({
  invoke: vi.fn(async () => undefined),
  setTerminalAppearance: vi.fn(),
  saveFile: vi.fn<(fileName: string, text: string) => Promise<string>>(),
  themeListeners: [] as Array<(event: { payload: string }) => void>,
}));

vi.mock("@tauri-apps/api/core", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@tauri-apps/api/core")>();
  return { ...actual, invoke: native.invoke };
});

vi.mock("../../lib/tauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../lib/tauri")>();
  return { ...actual, setTerminalAppearance: native.setTerminalAppearance, saveSupervisorTranscriptFile: native.saveFile, isTauriRuntime: () => true };
});

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    onThemeChanged: async (callback: (event: { payload: string }) => void) => {
      native.themeListeners.push(callback);
      return () => {
        const index = native.themeListeners.indexOf(callback);
        if (index >= 0) native.themeListeners.splice(index, 1);
      };
    },
  }),
}));

import {
  _resetNativeOsThemeForTest,
  loadAppearanceSettings,
  applyAppearanceSettings,
  DEFAULT_APPEARANCE_SETTINGS,
  saveAppearanceSettings,
  useApplyAppearanceSettings,
} from "../../lib/appearanceSettings";
import {
  _resetSettingsRuntimeBridgeForTest,
  _flushSettingsRuntimeBridgeForTest,
  installSettingsRuntimeBridge,
} from "../../lib/settingsRuntimeBridge";
import { AppearanceSection } from "./AppearanceSection";
import { AppearanceChatPreview } from "./AppearanceChatPreview";
import { saveRenderMath } from "../../lib/paneChatPreferences";

type MediaStub = { matches: boolean; fire: () => void };

function stubColorScheme(prefersLight: boolean): MediaStub {
  const listeners: Array<() => void> = [];
  const stub: MediaStub = { matches: prefersLight, fire: () => listeners.forEach((listener) => listener()) };
  vi.stubGlobal("matchMedia", vi.fn().mockImplementation((query: string) => ({
    get matches() {
      return stub.matches;
    },
    media: query,
    addEventListener: (_event: string, cb: () => void) => listeners.push(cb),
    removeEventListener: (_event: string, cb: () => void) => {
      const index = listeners.indexOf(cb);
      if (index >= 0) listeners.splice(index, 1);
    },
  })));
  return stub;
}

/** What App renders: the hook that applies the theme, plus the settings section. */
function Harness() {
  useApplyAppearanceSettings();
  return <AppearanceSection />;
}

function fireOsTheme(payload: "light" | "dark") {
  act(() => {
    for (const listener of [...native.themeListeners]) listener({ payload });
  });
}

describe("AppearanceSection system theme", () => {
  beforeEach(() => {
    localStorage.clear();
    native.themeListeners.length = 0;
    native.setTerminalAppearance.mockReset();
    native.setTerminalAppearance.mockResolvedValue(null);
    _resetNativeOsThemeForTest();
    _resetSettingsRuntimeBridgeForTest();
    document.documentElement.removeAttribute("data-theme");
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
  });

  afterEach(() => {
    cleanup();
    _resetSettingsRuntimeBridgeForTest();
    delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    vi.unstubAllGlobals();
  });

  it("offers a System option that persists and follows prefers-color-scheme", async () => {
    const media = stubColorScheme(true);
    render(<Harness />);

    const trigger = screen.getByRole("combobox", { name: "Theme mode" });
    fireEvent.pointerDown(trigger, { pointerId: 1, button: 0 });
    fireEvent.click(trigger);
    fireEvent.click(await screen.findByRole("option", { name: "System (follow OS)" }));

    expect(loadAppearanceSettings().theme).toBe("system");
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(document.documentElement.dataset.themePreference).toBe("system");
    expect(screen.getByText(/Currently Light/)).toBeInTheDocument();

    media.matches = false;
    act(() => media.fire());
    expect(document.documentElement.dataset.theme).toBe("dark");
    expect(screen.getByText(/Currently Dark/)).toBeInTheDocument();
  });

  it("follows the native OS theme event even when the media query does not change", async () => {
    stubColorScheme(false);
    saveAppearanceSettings({ theme: "system" });
    render(<Harness />);
    expect(document.documentElement.dataset.theme).toBe("dark");
    expect(native.themeListeners.length).toBeGreaterThan(0);

    fireOsTheme("light");
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(screen.getByText(/Currently Light/)).toBeInTheDocument();

    fireOsTheme("dark");
    expect(document.documentElement.dataset.theme).toBe("dark");
    expect(screen.getByText(/Currently Dark/)).toBeInTheDocument();
  });

  it("switches the terminal to its light palette when the OS turns light", async () => {
    stubColorScheme(false);
    saveAppearanceSettings({ theme: "system" });
    installSettingsRuntimeBridge();
    expect(native.setTerminalAppearance).toHaveBeenLastCalledWith("dark");
    expect(native.themeListeners.length).toBeGreaterThan(0);

    await _flushSettingsRuntimeBridgeForTest();
    fireOsTheme("light");
    await _flushSettingsRuntimeBridgeForTest();
    expect(native.setTerminalAppearance).toHaveBeenLastCalledWith("light");
  });

  it("ignores OS theme events while a fixed theme is chosen", async () => {
    stubColorScheme(false);
    saveAppearanceSettings({ theme: "dark" });
    installSettingsRuntimeBridge();
    render(<Harness />);
    expect(native.themeListeners.length).toBeGreaterThan(0);

    fireOsTheme("light");
    expect(document.documentElement.dataset.theme).toBe("dark");
    expect(native.setTerminalAppearance).not.toHaveBeenCalledWith("light");
  });
});

// Use the shipped palette declarations, not a second set of preview colours.
const previewRootCss = ["index.css", "settings-runtime.css"].map((file) =>
  readFileSync(resolve(process.cwd(), "src", file), "utf8")
    .replace(/\/\*[\s\S]*?\*\//g, "")
    .match(/:root(?:\[[^\]]+\])*\s*\{[^}]*\}/g)?.join("\n") ?? "",
).join("\n");

describe("AppearanceSection live chat preview", () => {
  let stylesheet: HTMLStyleElement;

  beforeEach(() => {
    native.invoke.mockClear();
    localStorage.clear();
    saveRenderMath(true);
    stubColorScheme(false);
    _resetNativeOsThemeForTest();
    stylesheet = document.createElement("style");
    stylesheet.textContent = previewRootCss;
    document.head.append(stylesheet);
  });

  afterEach(() => {
    cleanup();
    applyAppearanceSettings(DEFAULT_APPEARANCE_SETTINGS);
    stylesheet.remove();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("renders five named rows with real message, math, markdown, tool and composer samples", async () => {
    // Commit first so ChatProseMarkdown's effect starts its lazy import before
    // we await that same module. Rendering inside the async act deferred the
    // effect until after the import await, leaving the first render as raw TeX.
    render(<AppearanceSection />);
    await act(async () => {
      await import("../../remote/chat/chatMath");
    });
    const preview = screen.getByTestId("appearance-chat-preview");
    expect([...preview.querySelectorAll("[data-preview-row]")].map((row) => row.getAttribute("aria-label"))).toEqual([
      "User bubble", "Assistant prose with math", "Code block", "Inline code", "Tool and status",
    ]);
    expect(within(preview).getByTestId("user-message-bubble")).toBeInTheDocument();
    const katex = preview.querySelector('[data-preview-row="assistant"] .katex');
    expect(katex).not.toBeNull();
    expect(katex!.querySelector('math annotation[encoding="application/x-tex"]')?.textContent).toBe("A = \\pi r^2");
    expect(katex!.querySelector(".katex-html .msupsub")).not.toBeNull();
    expect(preview.querySelector("pre code")).not.toBeNull();
    expect(preview.querySelector('[data-preview-row="inline-code"] code')).not.toBeNull();
    expect(within(preview).getByRole("button", { name: /Read appearance settings/ })).toHaveAttribute("aria-expanded", "false");
    expect(within(preview).getByTestId("held-message-appearance-preview")).toBeInTheDocument();
    expect(getComputedStyle(within(preview).getByTestId("chat-composer-held")).display).toBe("flex");
    expect(within(preview).getByPlaceholderText("Ask the agent...")).toHaveValue("");
    expect(within(preview).getByRole("group", { name: "Chat appearance sample" })).toHaveAttribute("inert");
    expect(preview.querySelector('[data-testid="mobile-chat-workspace"]')).toBeNull();
  });

  it.each(["dark", "light"] as const)("changes curated themes on the same preview in %s mode without IPC", (theme) => {
    stubColorScheme(theme === "light");
    saveAppearanceSettings({ theme });
    render(<Harness />);
    const preview = screen.getByTestId("appearance-chat-preview");
    fireEvent.click(screen.getByRole("button", { name: `Use Grove (${theme})` }));
    expect(screen.getByTestId("appearance-chat-preview")).toBe(preview);
    expect(loadAppearanceSettings().activeCustomThemeId).toBe("grove");
    expect(document.documentElement.dataset.customTheme).toBe("grove");
    expect(document.documentElement.dataset.theme).toBe(theme);
    expect(native.invoke).not.toHaveBeenCalled();
  });

  it("disables animation and transitions, including under reduced motion", () => {
    vi.stubGlobal("matchMedia", vi.fn((query: string) => ({ matches: query.includes("prefers-reduced-motion"),
      media: query, addEventListener: vi.fn(), removeEventListener: vi.fn() })));
    render(<AppearanceChatPreview />);
    const preview = screen.getByTestId("appearance-chat-preview");
    for (const element of [preview, ...preview.querySelectorAll("svg, button, textarea")]) {
      expect(getComputedStyle(element).animation).toBe("none");
      expect(getComputedStyle(element).transition).toBe("none");
    }
    expect(preview.querySelector(".animate-spin, .work-shimmer-text")).toBeNull();
  });
});
