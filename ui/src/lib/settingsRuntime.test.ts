import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { createElement } from "react";

import { act, render } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

const terminalIpc = vi.hoisted(() => ({
  setTerminalAppearance: vi.fn(),
}));

vi.mock("./tauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./tauri")>();
  return { ...actual, setTerminalAppearance: terminalIpc.setTerminalAppearance };
});

// The desktop-shell cases subscribe to the native window theme event; no event fires here.
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ onThemeChanged: async () => () => undefined }),
}));

import {
  APPEARANCE_SETTINGS_EVENT,
  applyAppearanceSettings,
  loadAppearanceSettings,
  loadAppearanceSettingsState,
  resetAppearanceSettings,
  saveAppearanceSettings,
  useApplyAppearanceSettings,
  type AppearanceSettingsState,
} from "./appearanceSettings";
import {
  loadBrowserSettings,
  normalizeBrowserAddress,
  resetBrowserSettings,
  saveBrowserSettings,
} from "./browserSettings";
import {
  _resetSettingsRuntimeBridgeForTest,
  installSettingsRuntimeBridge,
} from "./settingsRuntimeBridge";
import { TERMINAL_BACKGROUND_STORAGE_KEY } from "./terminalSettings";
import { APPEARANCE_SETTINGS_STORAGE_KEY, APPEARANCE_SETTINGS_LEGACY_BACKUP_KEY } from "./storageKeys";
import { loadRenderMath, PANE_CHAT_RENDER_MATH_STORAGE_KEY } from "./paneChatPreferences";
import { parseT3ThemeFile } from "./themePalettes";
import { parseThemeColor } from "./themeDocument";

describe("appearance storage migration", () => {
  it("saves, loads and applies a canonical one-character theme id", () => {
    const parsed = parseT3ThemeFile({ version: 1, id: "x", name: "Short", appearance: "dark", colors: { canvas: "#123456" } });
    if (!parsed.ok) throw new Error(JSON.stringify(parsed.errors));
    saveAppearanceSettings({ customThemes: [parsed.doc], activeCustomThemeId: "x" });
    const loaded = loadAppearanceSettingsState();
    expect(loaded.invalidThemes).toEqual([]);
    expect(loaded.settings.activeCustomThemeId).toBe("x");
    applyAppearanceSettings(loaded.settings);
    expect(parseThemeColor(document.documentElement.style.getPropertyValue("--background"))).toEqual([18, 52, 86, 1]);
    applyAppearanceSettings(resetAppearanceSettings());
  });

  it("applies a migrated 64-character legacy theme without promoting chat CSS", () => {
    const id = "a".repeat(64);
    localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify({ activeCustomThemeId: id, customThemes: [{ version: 1, id, name: "Long legacy", base: "dark", tokens: { "--background": "#123456" }, css: ".msg{}" }] }));
    const loaded = loadAppearanceSettingsState();
    expect(loaded.invalidThemes).toEqual([]);
    expect(loaded.settings.legacyCssDropped).toBe(true);
    expect(loaded.settings.customThemes[0].css).toBeUndefined();
    applyAppearanceSettings(loaded.settings);
    expect(document.documentElement.style.getPropertyValue("--background")).toBe("#123456");
    expect(document.querySelector("style[data-custom-theme-css]")).toBeNull();
    applyAppearanceSettings(resetAppearanceSettings());
  });

  const legacy64CharWithChatCss = { version: 1, id: "a".repeat(64), name: "Legacy theme", base: "dark", tokens: { "--background": "#123456" }, css: ".msg{}", cssScope: "chat" };
  const invalidV2Theme = { version: 2, id: "invalid", appearance: "dark", colors: { canvas: "red" } };
  const legacyJson = JSON.stringify({ theme: "charcoal", accentColor: "rose", density: "comfortable", renderMath: false, customCss: ".msg{}", themeHalves: { dark: "charcoal", light: "t3-chat" }, customThemes: [legacy64CharWithChatCss, invalidV2Theme] }, null, 2);

  it("backs up verbatim, migrates math first, drops chat CSS and preserves invalid entries idempotently", () => {
    localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, legacyJson);
    const first = loadAppearanceSettingsState();
    expect(first.settings).toMatchObject({ theme: "dark", themeHalves: { dark: "dark", light: "t3-chat" }, legacyCssDropped: true });
    expect(first.settings.customThemes[0]).toMatchObject({ id: "a".repeat(64), appearance: "dark", tokens: { "--background": "#123456" } });
    expect(first.settings.customThemes[0].css).toBeUndefined();
    expect(first.invalidThemes[0].raw).toEqual(invalidV2Theme);
    expect(localStorage.getItem(APPEARANCE_SETTINGS_LEGACY_BACKUP_KEY)).toBe(legacyJson);
    expect(loadRenderMath()).toBe(false);
    const stored = localStorage.getItem(APPEARANCE_SETTINGS_STORAGE_KEY);
    expect(JSON.parse(stored!)).not.toHaveProperty("renderMath");
    const second = loadAppearanceSettingsState();
    expect(second.settings.customThemes).toEqual(first.settings.customThemes);
    expect(second.invalidThemes).toEqual(first.invalidThemes);
    expect(second.settings.legacyCssDropped).toBe(true);
    expect(localStorage.getItem(APPEARANCE_SETTINGS_STORAGE_KEY)).toBe(stored);
    saveAppearanceSettings({ theme: "light" });
    expect(localStorage.getItem(APPEARANCE_SETTINGS_LEGACY_BACKUP_KEY)).toBe(legacyJson);
  });

  it("gives the new math key precedence and retains app CSS", () => {
    localStorage.setItem(PANE_CHAT_RENDER_MATH_STORAGE_KEY, "true");
    localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify({ renderMath: false, customThemes: [{ ...legacy64CharWithChatCss, cssScope: "app" }] }));
    expect(loadAppearanceSettings().customThemes[0].css).toBe(".msg{}");
    expect(loadRenderMath()).toBe(true);
  });

  it.each(["t3-chat", "grove", "ocean", "ember", "iris"])("resolves curated %s without allowing user shadowing", id => {
    localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify({ activeCustomThemeId: id, customThemes: [{ ...legacy64CharWithChatCss, id }] }));
    const loaded = loadAppearanceSettingsState();
    expect(loaded.settings.activeCustomThemeId).toBe(id);
    expect(loaded.settings.customThemes).toEqual([]);
    expect(loaded.invalidThemes).toHaveLength(1);
  });

  it("leaves malformed input intact", () => {
    localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, "{broken");
    expect(loadAppearanceSettingsState()).toMatchObject({ settings: { theme: "dark" }, invalidThemes: [{ raw: "{broken" }] });
    expect(localStorage.getItem(APPEARANCE_SETTINGS_STORAGE_KEY)).toBe("{broken");
  });

  it("does not rewrite when backup fails under quota or read-only storage", () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const store = { getItem: (key: string) => key === APPEARANCE_SETTINGS_STORAGE_KEY ? legacyJson : null, setItem: vi.fn(() => { throw new Error("quota"); }) } as unknown as Storage;
    expect(loadAppearanceSettingsState(store).settings.customThemes).toHaveLength(1);
    expect(loadRenderMath(store)).toBe(false);
    expect(store.setItem).not.toHaveBeenCalledWith(APPEARANCE_SETTINGS_STORAGE_KEY, expect.anything());
    const unreadable = { getItem: () => { throw new Error("read-only"); } } as unknown as Storage;
    expect(loadAppearanceSettingsState(unreadable).settings.theme).toBe("dark");
    warn.mockRestore();
  });
});

beforeEach(() => {
  localStorage.clear();
  terminalIpc.setTerminalAppearance.mockReset();
  terminalIpc.setTerminalAppearance.mockResolvedValue(null);
  document.documentElement.removeAttribute("data-theme");
  document.documentElement.removeAttribute("data-accent");
  document.documentElement.removeAttribute("data-density");
});

describe("settings runtime contracts", () => {
  it("persists and applies appearance theme, accent, and density", () => {
    const next = saveAppearanceSettings({ theme: "light", accentColor: "emerald", density: "comfortable" });
    const stored = loadAppearanceSettings();
    expect(stored.theme).toBe("light");
    expect(stored.accentColor).toBe("emerald");
    expect(stored.density).toBe("comfortable");

    applyAppearanceSettings(next);
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(document.documentElement.dataset.accent).toBe("emerald");
    expect(document.documentElement.dataset.density).toBe("comfortable");
    expect(document.documentElement.style.colorScheme).toBe("light");

    resetAppearanceSettings();
    expect(loadAppearanceSettings()).toMatchObject({ theme: "dark", accentColor: "default", density: "compact" });
  });

  it("applies live appearance updates when useApplyAppearanceSettings is mounted", () => {
    function AppearanceWatcher() {
      useApplyAppearanceSettings();
      return null;
    }
    const { unmount } = render(createElement(AppearanceWatcher));

    act(() => {
      saveAppearanceSettings({ theme: "light", accentColor: "emerald", density: "comfortable" });
    });

    expect(document.documentElement.dataset.theme).toBe("light");
    expect(document.documentElement.dataset.accent).toBe("emerald");
    expect(document.documentElement.dataset.density).toBe("comfortable");
    expect(document.documentElement.style.colorScheme).toBe("light");

    unmount();
  });

  it("wires useApplyAppearanceSettings into the App root component", () => {
    const appSource = readFileSync(resolve(__dirname, "../App.tsx"), "utf8");
    expect(appSource).toMatch(/useApplyAppearanceSettings\(\)/);
  });

  it("does not perform DOM text patching or arbitrary div scans in settingsRuntimeBridge", () => {
    const bridgeSource = readFileSync(resolve(__dirname, "./settingsRuntimeBridge.ts"), "utf8");
    expect(bridgeSource).not.toContain(".textContent =");
    expect(bridgeSource).not.toContain('querySelectorAll("div")');
    expect(bridgeSource).not.toContain('querySelectorAll("h2")');
  });

  it("reapplies persisted appearance through the runtime bridge after remount", () => {
    saveAppearanceSettings({ theme: "light", accentColor: "blue", density: "comfortable" });
    applyAppearanceSettings(loadAppearanceSettings());
    expect(document.documentElement.dataset.theme).toBe("light");

    document.documentElement.removeAttribute("data-theme");
    document.documentElement.removeAttribute("data-accent");
    document.documentElement.removeAttribute("data-density");

    _resetSettingsRuntimeBridgeForTest();
    installSettingsRuntimeBridge();

    const stored = loadAppearanceSettings();
    expect(stored.theme).toBe("light");
    expect(stored.accentColor).toBe("blue");
    expect(stored.density).toBe("comfortable");
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(document.documentElement.dataset.accent).toBe("blue");
    expect(document.documentElement.dataset.density).toBe("comfortable");
  });

  it("dispatches appearance changes in the same webview", () => {
    let detail: unknown;
    const listener = (event: Event) => {
      detail = (event as CustomEvent).detail;
    };
    window.addEventListener(APPEARANCE_SETTINGS_EVENT, listener, { once: true });
    saveAppearanceSettings({ accentColor: "rose" });
    expect(detail).toMatchObject({ accentColor: "rose" });
  });

  it("uses the configured search provider for address-bar queries", () => {
    saveBrowserSettings({ searchEngine: "brave" });
    expect(normalizeBrowserAddress("rust tauri settings")).toBe(
      "https://search.brave.com/search?q=rust%20tauri%20settings",
    );
    expect(normalizeBrowserAddress("localhost:5173")).toBe("http://localhost:5173");
    expect(normalizeBrowserAddress("example.com/docs")).toBe("https://example.com/docs");
    expect(normalizeBrowserAddress("https://example.com")).toBe("https://example.com");
  });

  it("persists browser zoom and restore preference and resets them", () => {
    saveBrowserSettings({ defaultZoom: 125, restoreTabsOnLaunch: true });
    saveBrowserSettings({ restoreTabsOnLaunch: false });
    expect(loadBrowserSettings()).toMatchObject({ defaultZoom: 125, restoreTabsOnLaunch: false });
    resetBrowserSettings();
    expect(loadBrowserSettings()).toMatchObject({ defaultZoom: 100, restoreTabsOnLaunch: true });
  });

  describe("installSettingsRuntimeBridge", () => {
    beforeEach(() => {
      _resetSettingsRuntimeBridgeForTest();
    });

    it("does not attach a document-wide subtree MutationObserver on documentElement", () => {
      const observeSpy = vi.spyOn(MutationObserver.prototype, "observe");
      installSettingsRuntimeBridge();
      expect(observeSpy).not.toHaveBeenCalledWith(
        document.documentElement,
        expect.objectContaining({ subtree: true }),
      );
    });

    it("re-applies system appearance when OS color scheme flips", () => {
      saveAppearanceSettings({ theme: "system" });
      let mediaCallback: (() => void) | undefined;
      const matchMediaMock = vi.fn().mockImplementation((query: string) => ({
        matches: true,
        media: query,
        addEventListener: (_event: string, cb: () => void) => {
          mediaCallback = cb;
        },
        removeEventListener: vi.fn(),
      }));
      vi.stubGlobal("matchMedia", matchMediaMock);

      installSettingsRuntimeBridge();
      expect(document.documentElement.dataset.theme).toBe("light");

      matchMediaMock.mockImplementation((query: string) => ({
        matches: false,
        media: query,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      }));

      mediaCallback?.();
      expect(document.documentElement.dataset.theme).toBe("dark");

      vi.unstubAllGlobals();
    });

    describe("terminal appearance push (desktop shell)", () => {
      type MediaStub = { matches: boolean; fire: () => void };

      function stubColorScheme(prefersLight: boolean): MediaStub {
        const listeners: Array<() => void> = [];
        const stub: MediaStub = {
          matches: prefersLight,
          fire: () => listeners.forEach((listener) => listener()),
        };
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

      beforeEach(() => {
        (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
        document.documentElement.style.removeProperty("--terminal");
        return () => {
          delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
          _resetSettingsRuntimeBridgeForTest();
          vi.unstubAllGlobals();
        };
      });

      it("pushes light to the terminal when the OS flips to light under system theme", async () => {
        saveAppearanceSettings({ theme: "system" });
        const media = stubColorScheme(false);
        installSettingsRuntimeBridge();
        expect(terminalIpc.setTerminalAppearance).toHaveBeenLastCalledWith("dark");

        terminalIpc.setTerminalAppearance.mockResolvedValue({ theme: { background: "#fafafa" } });
        media.matches = true;
        media.fire();

        expect(document.documentElement.dataset.theme).toBe("light");
        expect(terminalIpc.setTerminalAppearance).toHaveBeenLastCalledWith("light");
        await terminalIpc.setTerminalAppearance.mock.results.at(-1)!.value;
        expect(document.documentElement.style.getPropertyValue("--terminal")).toBe("#fafafa");
        expect(localStorage.getItem(TERMINAL_BACKGROUND_STORAGE_KEY)).toBe("#fafafa");
      });

      it("does not push when theme is dark and the OS flips", () => {
        saveAppearanceSettings({ theme: "dark" });
        const media = stubColorScheme(false);
        installSettingsRuntimeBridge();
        expect(terminalIpc.setTerminalAppearance).toHaveBeenCalledTimes(1);
        expect(terminalIpc.setTerminalAppearance).toHaveBeenLastCalledWith("dark");

        media.matches = true;
        media.fire();

        expect(terminalIpc.setTerminalAppearance).toHaveBeenCalledTimes(1);
      });

      it("charcoal resolves to dark", () => {
        saveAppearanceSettings({ theme: "light" });
        stubColorScheme(true);
        installSettingsRuntimeBridge();
        expect(terminalIpc.setTerminalAppearance).toHaveBeenLastCalledWith("light");

        saveAppearanceSettings({ theme: "charcoal" });

        expect(terminalIpc.setTerminalAppearance).toHaveBeenLastCalledWith("dark");
      });

      it("pushes each effective custom base once and returns to charcoal as dark", () => {
        stubColorScheme(false);
        installSettingsRuntimeBridge();
        const customThemes = [
          { version: 1 as const, id: "custom-light", name: "Light", base: "light" as const, tokens: {} },
          { version: 1 as const, id: "custom-dark", name: "Dark", base: "dark" as const, tokens: {} },
        ];
        function AppearanceWatcher() {
          useApplyAppearanceSettings();
          return null;
        }
        const watcher = render(createElement(AppearanceWatcher));
        act(() => {
          saveAppearanceSettings({ customThemes, activeCustomThemeId: "custom-light" });
        });
        expect(document.documentElement.dataset.theme).toBe("light");
        expect(terminalIpc.setTerminalAppearance.mock.calls).toEqual([["dark"], ["light"]]);

        watcher.rerender(createElement(AppearanceWatcher));
        act(() => {
          saveAppearanceSettings({ accentColor: "rose", density: "comfortable", renderMath: false });
          saveAppearanceSettings({ customCss: "p { color: red }" });
          saveBrowserSettings({ defaultZoom: 125 });
        });
        expect(terminalIpc.setTerminalAppearance.mock.calls).toEqual([["dark"], ["light"]]);

        act(() => { saveAppearanceSettings({ activeCustomThemeId: "custom-dark" }); });
        expect(terminalIpc.setTerminalAppearance.mock.calls).toEqual([["dark"], ["light"], ["dark"]]);
        act(() => { saveAppearanceSettings({ activeCustomThemeId: "custom-light" }); });
        act(() => { saveAppearanceSettings({ activeCustomThemeId: null, theme: "charcoal" }); });
        expect(terminalIpc.setTerminalAppearance.mock.calls).toEqual([
          ["dark"], ["light"], ["dark"], ["light"], ["dark"],
        ]);
        watcher.unmount();
      });

      it("uses the default dark base when a direct appearance event has a theme missing its base", () => {
        stubColorScheme(false);
        saveAppearanceSettings({ theme: "light" });
        installSettingsRuntimeBridge();
        const settings = {
          ...loadAppearanceSettings(),
          theme: "charcoal",
          activeCustomThemeId: "missing-base",
          customThemes: [{ version: 1, id: "missing-base", name: "Missing base", tokens: {} }],
        } as unknown as AppearanceSettingsState;
        window.dispatchEvent(new CustomEvent(APPEARANCE_SETTINGS_EVENT, { detail: settings }));
        expect(document.documentElement.dataset.theme).toBe("charcoal");
        expect(terminalIpc.setTerminalAppearance.mock.calls).toEqual([["light"], ["dark"]]);
        window.dispatchEvent(new CustomEvent(APPEARANCE_SETTINGS_EVENT, { detail: settings }));
        expect(terminalIpc.setTerminalAppearance.mock.calls).toEqual([["light"], ["dark"]]);
      });

      it("keeps a custom base when the built-in system preference follows an OS flip", () => {
        const media = stubColorScheme(false);
        saveAppearanceSettings({
          theme: "system",
          customThemes: [{ version: 1, id: "custom-light", name: "Light", base: "light", tokens: {} }],
          activeCustomThemeId: "custom-light",
        });
        installSettingsRuntimeBridge();
        media.matches = true;
        media.fire();
        media.matches = false;
        media.fire();
        expect(document.documentElement.dataset.theme).toBe("light");
        expect(terminalIpc.setTerminalAppearance.mock.calls).toEqual([["light"]]);
      });

      it("keeps the UI working when the terminal appearance push rejects", async () => {
        const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
        terminalIpc.setTerminalAppearance.mockRejectedValue(new Error("daemon unavailable"));
        saveAppearanceSettings({ theme: "system" });
        const media = stubColorScheme(false);
        installSettingsRuntimeBridge();
        await terminalIpc.setTerminalAppearance.mock.results.at(-1)!.value.catch(() => undefined);
        expect(warn).toHaveBeenCalledTimes(1);

        media.matches = true;
        media.fire();

        expect(document.documentElement.dataset.theme).toBe("light");
        expect(terminalIpc.setTerminalAppearance).toHaveBeenLastCalledWith("light");
        await terminalIpc.setTerminalAppearance.mock.results.at(-1)!.value.catch(() => undefined);
        expect(warn).toHaveBeenCalledTimes(2);
        warn.mockRestore();
      });

      it("never pushes outside the desktop shell", () => {
        delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
        saveAppearanceSettings({ theme: "system" });
        const media = stubColorScheme(false);
        installSettingsRuntimeBridge();
        media.matches = true;
        media.fire();
        saveAppearanceSettings({ theme: "light" });

        expect(terminalIpc.setTerminalAppearance).not.toHaveBeenCalled();
      });
    });
  });
});
