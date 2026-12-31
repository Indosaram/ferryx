import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const ipc = vi.hoisted(() => ({
  setTerminalAppearance: vi.fn(),
  setTerminalThemePalette: vi.fn(),
  setBrowserAppearance: vi.fn(),
}));

vi.mock("./tauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./tauri")>();
  return {
    ...actual,
    setTerminalAppearance: ipc.setTerminalAppearance,
    setTerminalThemePalette: ipc.setTerminalThemePalette,
  };
});

vi.mock("./browserTauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./browserTauri")>();
  return { ...actual, setBrowserAppearance: ipc.setBrowserAppearance };
});

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ onThemeChanged: async () => () => undefined }),
}));

const sonnerToast = vi.hoisted(() => vi.fn());
vi.mock("sonner", async (importOriginal) => {
  const actual = await importOriginal<typeof import("sonner")>();
  return { ...actual, toast: sonnerToast };
});

import { saveAppearanceSettings, resolveActiveTerminalPalette } from "./appearanceSettings";
import { createTerminalProfile } from "./terminalProfiles";
import {
  _flushSettingsRuntimeBridgeForTest,
  _resetSettingsRuntimeBridgeForTest,
  installSettingsRuntimeBridge,
} from "./settingsRuntimeBridge";
import {
  parseT3ThemeFile,
  TERMINAL_BODY_TEXT_MIN_CONTRAST,
  terminalPaletteContrastRatio,
} from "./themePalettes";

describe("browser appearance push", () => {
  beforeEach(() => {
    localStorage.clear();
    _resetSettingsRuntimeBridgeForTest();
    ipc.setTerminalAppearance.mockReset().mockResolvedValue(null);
    ipc.setBrowserAppearance.mockReset().mockResolvedValue(undefined);
    document.documentElement.removeAttribute("data-theme");
    document.documentElement.style.removeProperty("--background");
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    ipc.setTerminalThemePalette.mockReset().mockResolvedValue(null);
    sonnerToast.mockReset();
  });

  afterEach(() => {
    _resetSettingsRuntimeBridgeForTest();
    delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  });

  it("pushes the app theme once at install and once per real change", () => {
    saveAppearanceSettings({ theme: "dark" });
    document.documentElement.style.setProperty("--background", "#0a0a0a");
    installSettingsRuntimeBridge();
    expect(ipc.setBrowserAppearance.mock.calls).toEqual([[{ dark: true, system: false, background: "#0a0a0a" }]]);

    // Same resolved appearance and background: no second IPC.
    saveAppearanceSettings({ legacyCssDropped: true });
    expect(ipc.setBrowserAppearance).toHaveBeenCalledTimes(1);

    document.documentElement.style.setProperty("--background", "#ffffff");
    saveAppearanceSettings({ theme: "light" });
    expect(ipc.setBrowserAppearance.mock.calls).toEqual([
      [{ dark: true, system: false, background: "#0a0a0a" }],
      [{ dark: false, system: false, background: "#ffffff" }],
    ]);
  });

  it("sends a non-hex theme background as #rrggbb, the form every engine parses", () => {
    saveAppearanceSettings({ theme: "dark" });
    document.documentElement.style.setProperty("--background", "rgb(10, 20, 30)");
    installSettingsRuntimeBridge();
    expect(ipc.setBrowserAppearance.mock.calls[0]?.[0]).toMatchObject({ background: "#0a141e" });
  });

  it("marks the system theme so engines follow the OS instead of a pinned scheme", () => {
    saveAppearanceSettings({ theme: "system" });
    installSettingsRuntimeBridge();
    expect(ipc.setBrowserAppearance.mock.calls[0]?.[0]).toMatchObject({ system: true });

    saveAppearanceSettings({ theme: "dark" });
    expect(ipc.setBrowserAppearance.mock.calls.at(-1)?.[0]).toMatchObject({ dark: true, system: false });
  });

  it("re-pushes after a failed push", async () => {
    saveAppearanceSettings({ theme: "light" });
    ipc.setBrowserAppearance.mockRejectedValueOnce({ code: "INTERNAL", message: "down" });
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    try {
      installSettingsRuntimeBridge();
      await vi.waitFor(() => expect(warn).toHaveBeenCalled());
      saveAppearanceSettings({ legacyCssDropped: true });
      expect(ipc.setBrowserAppearance).toHaveBeenCalledTimes(2);
      expect(ipc.setBrowserAppearance.mock.calls[1]?.[0]).toMatchObject({ dark: false });
    } finally {
      warn.mockRestore();
    }
  });

  it("does not push outside the desktop shell", () => {
    delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    installSettingsRuntimeBridge();
    saveAppearanceSettings({ theme: "light" });
    expect(ipc.setBrowserAppearance).not.toHaveBeenCalled();
  });
});

describe("terminal palette follows the t3code theme with a WCAG AA contrast floor", () => {
  function themeDoc(id: string, colors: Record<string, string>) {
    const parsed = parseT3ThemeFile({
      version: 1,
      id,
      name: id,
      appearance: "dark",
      colors,
    });
    if (!parsed.ok) throw new Error(JSON.stringify(parsed.errors));
    return parsed.doc;
  }

  beforeEach(() => {
    localStorage.clear();
    _resetSettingsRuntimeBridgeForTest();
    ipc.setTerminalAppearance.mockReset().mockResolvedValue(null);
    ipc.setTerminalThemePalette.mockReset().mockResolvedValue(null);
    ipc.setBrowserAppearance.mockReset().mockResolvedValue(undefined);
    sonnerToast.mockReset();
    document.documentElement.removeAttribute("data-theme");
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
  });

  afterEach(() => {
    _resetSettingsRuntimeBridgeForTest();
    delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  });

  it("pushes the active t3code theme's terminal palette to the native terminal", async () => {
    const doc = themeDoc("readable-theme", {
      canvas: "#101010",
      terminalBackground: "#101010",
      terminalForeground: "#e8e8e8",
      terminalCursor: "#e8e8e8",
      terminalSelection: "#304050",
    });
    saveAppearanceSettings({ customThemes: [doc], activeCustomThemeId: doc.id });
    installSettingsRuntimeBridge();
    await _flushSettingsRuntimeBridgeForTest();
    expect(ipc.setTerminalThemePalette.mock.calls.at(-1)?.[0]).toEqual({
      background: "#101010",
      foreground: "#e8e8e8",
      cursor: "#e8e8e8",
      selectionBackground: "#304050",
    });
    expect(sonnerToast).not.toHaveBeenCalled();
  });

  it("lifts the terminal text color to the 4.5:1 floor and warns when a theme is below it", async () => {
    const doc = themeDoc("low-contrast-theme", {
      canvas: "#101010",
      terminalBackground: "#101010",
      terminalForeground: "#3a3a3a",
      terminalCursor: "#e8e8e8",
      terminalSelection: "#304050",
    });
    const settings = saveAppearanceSettings({ customThemes: [doc], activeCustomThemeId: doc.id });
    const authored = resolveActiveTerminalPalette(settings)!;
    expect(terminalPaletteContrastRatio(authored)!).toBeLessThan(TERMINAL_BODY_TEXT_MIN_CONTRAST);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    try {
      installSettingsRuntimeBridge();
      await _flushSettingsRuntimeBridgeForTest();
      const pushed = ipc.setTerminalThemePalette.mock.calls.at(-1)?.[0];
      expect(pushed.background).toBe("#101010");
      expect(pushed.foreground).not.toBe("#3a3a3a");
      expect(terminalPaletteContrastRatio(pushed)!).toBeGreaterThanOrEqual(TERMINAL_BODY_TEXT_MIN_CONTRAST);
      expect(sonnerToast).toHaveBeenCalledTimes(1);
      expect(warn.mock.calls.some(([message]) =>
        typeof message === "string" && message.includes("WCAG AA 4.5:1"),
      )).toBe(true);
    } finally {
      warn.mockRestore();
    }
  });

  it("keeps a terminal profile's own colors untouched and never warns for them", async () => {
    const doc = themeDoc("profile-base-theme", {
      canvas: "#101010",
      terminalBackground: "#101010",
      terminalForeground: "#e8e8e8",
      terminalCursor: "#e8e8e8",
      terminalSelection: "#304050",
    });
    saveAppearanceSettings({ customThemes: [doc], activeCustomThemeId: doc.id });
    createTerminalProfile({
      name: "Mine",
      colors: { background: "#202020", foreground: "#404040", cursor: null, selectionBackground: null },
    });
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    try {
      installSettingsRuntimeBridge();
      await _flushSettingsRuntimeBridgeForTest();
      const pushed = ipc.setTerminalThemePalette.mock.calls.at(-1)?.[0];
      expect(pushed.background).toBe("#202020");
      expect(pushed.foreground).toBe("#404040");
      expect(sonnerToast).not.toHaveBeenCalled();
      expect(warn.mock.calls.some(([message]) =>
        typeof message === "string" && message.includes("WCAG AA"),
      )).toBe(false);
    } finally {
      warn.mockRestore();
    }
  });
});
