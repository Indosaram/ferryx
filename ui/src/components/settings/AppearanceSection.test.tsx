import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const services = vi.hoisted(() => ({ load: vi.fn(), save: vi.fn(), css: vi.fn(() => true) }));
vi.mock("../../lib/t3ThemeStore", async (original) => ({
  ...await original<typeof import("../../lib/t3ThemeStore")>(), loadT3StoreCatalog: services.load,
}));
vi.mock("../../lib/themeCss", async (original) => ({
  ...await original<typeof import("../../lib/themeCss")>(), supportsThemeCss: services.css,
}));
vi.mock("../../lib/tauri", async (original) => ({
  ...await original<typeof import("../../lib/tauri")>(), isTauriRuntime: () => true,
  saveSupervisorTranscriptFile: services.save,
}));
import {
  clearThemeDraftPreview, DEFAULT_APPEARANCE_SETTINGS, getThemeDraftPreview,
  loadAppearanceSettings, saveAppearanceSettings, setPublishedEnvironmentThemes, setThemeDraftPreview,
} from "../../lib/appearanceSettings";
import { getStandardThemeColors, themeDefinitionToDocument } from "../../lib/themePalettes";
import { APPEARANCE_SETTINGS_STORAGE_KEY } from "../../lib/storageKeys";
import { _resetThemeBackgroundStoreForTest } from "../../lib/themeBackgroundStore";
import { AppearanceSection } from "./AppearanceSection";

function theme(id = "sample", name = "Sample") {
  return themeDefinitionToDocument({ id, label: name, appearance: "dark", colors: getStandardThemeColors("dark"), variants: { light: getStandardThemeColors("light") } });
}
async function chooseMode(name: string) {
  const trigger = screen.getByRole("combobox", { name: "Theme mode" });
  fireEvent.pointerDown(trigger, { pointerId: 1, button: 0 });
  fireEvent.click(trigger);
  fireEvent.click(await screen.findByRole("option", { name }));
}
describe("AppearanceSection T3Code themes", () => {
  beforeEach(() => {
    localStorage.clear();
    services.css.mockReturnValue(true);
    services.save.mockReset().mockResolvedValue("saved");
    services.load.mockReset().mockResolvedValue({ ok: true, skipped: 0, themes: [{
      id: "sample", name: "Sample", author: "Ada", description: null, base: "dark", addedAt: 0,
      sourcePath: "sample", swatches: [], doc: theme(),
    }] });
    setPublishedEnvironmentThemes([]);
  });
  afterEach(() => {
    cleanup();
    clearThemeDraftPreview();
    setPublishedEnvironmentThemes([]);
    vi.unstubAllGlobals();
    _resetThemeBackgroundStoreForTest();
  });
  it("has one mode selector, a real inert five-row preview, and no legacy controls", async () => {
    const { container } = render(<AppearanceSection />);
    expect(screen.getAllByRole("combobox")).toHaveLength(1);
    for (const [label, value] of [["System (follow OS)", "system"], ["Light", "light"], ["Dark", "dark"]]) {
      await chooseMode(label);
      expect(loadAppearanceSettings().theme).toBe(value);
    }
    expect(container.querySelectorAll("[data-preview-row]")).toHaveLength(5);
    expect(screen.getByRole("group", { name: "Chat appearance sample" }).hasAttribute("inert")).toBe(true);
    for (const label of ["Accent color", "Interface density", "Use charcoal", "Theme JSON", "Search VS Code themes (OpenVSX)", "Render math in chat", "Custom CSS...", "Export active theme", "Import theme...", "Import pasted JSON", "New theme from current appearance"]) {
      expect(screen.queryByRole("button", { name: label })).toBeNull();
      expect(screen.queryByLabelText(label, { exact: true })).toBeNull();
    }
    expect(screen.getByRole("button", { name: "Create theme" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Import T3 / VS Code" }));
    expect(await screen.findByRole("dialog")).toBeTruthy();
  });
  it("activates curated, environment and installed themes and clears draft and halves", () => {
    const doc = theme();
    saveAppearanceSettings({ customThemes: [doc], themeHalves: { light: "sample" } });
    setPublishedEnvironmentThemes([{ doc: theme("environment", "Environment"), hasBackground: true }]);
    render(<AppearanceSection />);
    for (const name of ["T3 Chat", "Grove", "Ocean", "Ember", "Iris"]) {
      expect(screen.getByRole("button", { name: `Use ${name} (light)` })).toBeTruthy();
      expect(screen.getByRole("button", { name: `Use ${name} (dark)` })).toBeTruthy();
    }
    for (const [label, id] of [["Grove Light & Dark", "grove"], ["Use Environment", "environment"], ["Use Sample", "sample"]]) {
      act(() => setThemeDraftPreview(doc));
      fireEvent.click(screen.getByRole("button", { name: label }));
      expect(loadAppearanceSettings().activeCustomThemeId).toBe(id);
      expect(loadAppearanceSettings().themeHalves).toBeUndefined();
      expect(getThemeDraftPreview()).toBeNull();
    }
    fireEvent.click(screen.getByRole("button", { name: "Default Light & Dark" }));
    expect(loadAppearanceSettings().activeCustomThemeId).toBeNull();
    expect(screen.getByText("Environment themes")).toBeTruthy();
    expect(screen.getByRole("list", { name: "Installed themes" })).toBeTruthy();
  });
  it("adjusts glass opacity and contrast controls and resets them", () => {
    render(<AppearanceSection />);
    const glass = screen.getByRole("slider", { name: "Glass opacity" });
    const contrast = screen.getByRole("slider", { name: "Contrast" });
    fireEvent.change(glass, { target: { value: "65" } });
    fireEvent.change(contrast, { target: { value: "140" } });
    expect(loadAppearanceSettings().glassOpacity).toBe(65);
    expect(loadAppearanceSettings().appearanceContrast).toBe(140);
    fireEvent.click(screen.getByRole("button", { name: "Reset glass opacity" }));
    fireEvent.click(screen.getByRole("button", { name: "Reset contrast" }));
    expect(loadAppearanceSettings().glassOpacity).toBeUndefined();
    expect(loadAppearanceSettings().appearanceContrast).toBeUndefined();
  });
  it("offers wallpaper export for an inactive theme whose image is only on disk", async () => {
    type Request = { result?: unknown; onsuccess?: () => void };
    const answer = (result: unknown) => {
      const request: Request = { result };
      queueMicrotask(() => request.onsuccess?.());
      return request;
    };
    const objectStore = () => ({ getAllKeys: () => answer(["sample"]) });
    vi.stubGlobal("indexedDB", { open: () => answer({ transaction: () => ({ objectStore }) }) });
    saveAppearanceSettings({ customThemes: [theme(), theme("plain", "Plain")], activeCustomThemeId: "plain" });
    render(<AppearanceSection />);
    expect(await screen.findByRole("button", { name: "Export Sample wallpaper" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Export Plain wallpaper" })).toBeNull();
  });
  it("dismisses migration notice, reports unsupported CSS, and retains invalid JSON", () => {
    localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify({ ...DEFAULT_APPEARANCE_SETTINGS,
      legacyCssDropped: true, invalidThemes: [{ raw: { broken: true }, errors: [{ path: "id", message: "Invalid identifier" }] }],
    }));
    services.css.mockReturnValue(false);
    render(<AppearanceSection />);
    expect(screen.getByText("ferryx.settings.appearance.legacyBackup")).toBeTruthy();
    expect(screen.getByText(/constructable stylesheets/)).toBeTruthy();
    expect(screen.getByRole("alert").textContent).toContain("id: Invalid identifier");
    expect(screen.getByText("Original theme data").closest("details")!.textContent).toContain('"broken": true');
    fireEvent.click(screen.getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByRole("button", { name: "Dismiss" })).toBeNull();
    expect(loadAppearanceSettings().legacyCssDropped).not.toBe(true);
  });
  it("installs from the real store, passes Active/Installed badges, exports T3 and resets", async () => {
    saveAppearanceSettings({ customThemes: [theme("grove", "Grove")], activeCustomThemeId: "grove" });
    render(<AppearanceSection />);
    fireEvent.click(screen.getByRole("button", { name: "Browse" }));
    await screen.findByText("Sample");
    fireEvent.click(screen.getByRole("button", { name: "Install" }));
    expect(loadAppearanceSettings().activeCustomThemeId).toBe("sample");
    expect(screen.getByText("Active", { exact: true })).toBeTruthy();
    expect(screen.getByText("Installed and activated Sample.")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Export as T3 Code JSON" }));
    expect(services.save).toHaveBeenCalledTimes(1);
    const [filename, text] = services.save.mock.calls[0];
    expect(filename).toBe("sample.t3-theme.json");
    expect(JSON.parse(text)).toMatchObject({ version: 1, id: "sample", name: "Sample", appearance: "dark" });
    act(() => setThemeDraftPreview(theme()));
    fireEvent.click(screen.getByRole("button", { name: "Reset to defaults" }));
    expect(loadAppearanceSettings()).toEqual(DEFAULT_APPEARANCE_SETTINGS);
    expect(getThemeDraftPreview()).toBeNull();
  });
  it.each(["installed", "environment"])("duplicates a 48-character %s theme with valid bounded id and name", (source) => {
    const doc = theme("a".repeat(48), "N".repeat(48));
    if (source === "installed") saveAppearanceSettings({ customThemes: [doc] });
    else setPublishedEnvironmentThemes([{ doc, hasBackground: false }]);
    render(<AppearanceSection />);
    fireEvent.click(screen.getByRole("button", { name: `Duplicate ${doc.name}` }));
    fireEvent.click(screen.getByRole("button", { name: "Save theme" }));
    const copy = loadAppearanceSettings().customThemes.find(row => row.id !== doc.id)!;
    expect(copy.id).toMatch(/^[a-z0-9][a-z0-9-]{0,47}$/);
    expect(copy.name.length).toBeLessThanOrEqual(48);
  });
  it("rejects oversized and empty renames, accepts 48 characters, and deletes the theme", () => {
    saveAppearanceSettings({ customThemes: [theme()], activeCustomThemeId: "sample" });
    render(<AppearanceSection />);
    fireEvent.click(screen.getByRole("button", { name: "Rename Sample" }));
    for (const name of ["x".repeat(49), "  "]) {
      fireEvent.change(screen.getByRole("textbox", { name: "Name for Sample" }), { target: { value: name } });
      fireEvent.click(screen.getByRole("button", { name: "Save name" }));
      expect(loadAppearanceSettings().customThemes[0].name).toBe("Sample");
      expect(screen.getByRole("alert")).toBeTruthy();
    }
    const name = "x".repeat(48);
    fireEvent.change(screen.getByRole("textbox", { name: "Name for Sample" }), { target: { value: name } });
    fireEvent.click(screen.getByRole("button", { name: "Save name" }));
    expect(loadAppearanceSettings().customThemes[0].name).toBe(name);
    fireEvent.click(screen.getByRole("button", { name: `Delete ${name}` }));
    expect(loadAppearanceSettings().customThemes).toEqual([]);
    expect(loadAppearanceSettings().activeCustomThemeId).toBeNull();
  });
});
