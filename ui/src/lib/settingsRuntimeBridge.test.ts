import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const ipc = vi.hoisted(() => ({
  setTerminalAppearance: vi.fn(),
  setBrowserAppearance: vi.fn(),
}));

vi.mock("./tauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./tauri")>();
  return { ...actual, setTerminalAppearance: ipc.setTerminalAppearance };
});

vi.mock("./browserTauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./browserTauri")>();
  return { ...actual, setBrowserAppearance: ipc.setBrowserAppearance };
});

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ onThemeChanged: async () => () => undefined }),
}));

import { saveAppearanceSettings } from "./appearanceSettings";
import { _resetSettingsRuntimeBridgeForTest, installSettingsRuntimeBridge } from "./settingsRuntimeBridge";

describe("browser appearance push", () => {
  beforeEach(() => {
    localStorage.clear();
    _resetSettingsRuntimeBridgeForTest();
    ipc.setTerminalAppearance.mockReset().mockResolvedValue(null);
    ipc.setBrowserAppearance.mockReset().mockResolvedValue(undefined);
    document.documentElement.removeAttribute("data-theme");
    document.documentElement.style.removeProperty("--background");
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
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
    saveAppearanceSettings({ density: "comfortable" });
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
      saveAppearanceSettings({ density: "comfortable" });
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
