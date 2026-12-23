import "@testing-library/jest-dom/vitest";
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { useState } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  applyAppearanceSettings,
  clearThemeDraftPreview,
  getThemeDraftPreview,
  setThemeDraftPreview,
  setPublishedEnvironmentThemes,
  DEFAULT_APPEARANCE_SETTINGS,
  loadAppearanceSettings,
  saveAppearanceSettings,
  useApplyAppearanceSettings,
} from "../lib/appearanceSettings";
import { APPEARANCE_SETTINGS_STORAGE_KEY } from "../lib/storageKeys";
import { parseThemeColor } from "../lib/themeDocument";
import { RemoteAppearanceButton, RemoteAppearanceSheet } from "./appearance/RemoteAppearanceSheet";
import { RemoteApp } from "./RemoteApp";

vi.mock("./RemoteTerminal", () => ({ RemoteTerminal: () => <div /> }));

function Surface() {
  useApplyAppearanceSettings();
  const [open, setOpen] = useState(false);
  return <>
    <RemoteAppearanceButton open={open} onOpen={() => setOpen(true)} />
    <div data-chat-scope><button type="button">Chat action</button></div>
    <RemoteAppearanceSheet open={open} onOpenChange={setOpen} />
  </>;
}

function openAppearance() {
  fireEvent.click(screen.getByRole("button", { name: "Appearance" }));
  return screen.getByRole("dialog", { name: "Appearance" });
}

const savedTheme = {
  version: 1 as const, id: "remote-light", name: "Remote light", appearance: "light" as const,
  colors: { canvas: "#ffffff" },
};

describe("RemoteApp appearance", () => {
  beforeEach(() => {
    localStorage.clear();
    clearThemeDraftPreview();
    setPublishedEnvironmentThemes([]);
    vi.stubGlobal("matchMedia", (query: string) => ({
      matches: false, media: query, addEventListener: vi.fn(), removeEventListener: vi.fn(),
    }));
  });

  afterEach(() => {
    cleanup();
    applyAppearanceSettings(DEFAULT_APPEARANCE_SETTINGS);
    localStorage.clear();
    vi.unstubAllGlobals();
  });

  it("opens Appearance from the phone overflow sheet", async () => {
    localStorage.setItem("ferryx_remote_token", "test-token");
    vi.stubGlobal("WebSocket", class {
      close = vi.fn();
      onmessage = null;
    });
    vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input instanceof Request ? input.url : input);
      const body = url.includes("/api/v1/socket-ticket")
        ? { ticket: "appearance-ticket", expiresAt: 9999999999 }
        : { activeContext: { workspaceId: "ferryx", worktreeSlug: "main", activeTabId: "tab-1",
          activeTerminal: { sessionId: "sess-1", title: "Shell", running: true },
          terminalTabs: [{ id: "tab-1", sessionId: "sess-1", label: "Shell", agentType: "shell" }] } };
      return { ok: true, status: 200, json: async () => body, text: async () => JSON.stringify(body) } as Response;
    }));
    render(<RemoteApp />);
    await screen.findByTestId("mobile-top-bar");
    // The phone top bar has no room for it beside its own actions; it lives under More actions.
    expect(screen.queryByRole("button", { name: "Appearance" })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "More actions" }));
    fireEvent.click(await screen.findByTestId("overflow-action-appearance"));
    expect(await screen.findByRole("dialog", { name: "Appearance" })).toBeInTheDocument();
  });

  it("selects light immediately and restores it after remount from the canonical storage key", () => {
    const first = render(<Surface />);
    openAppearance();
    fireEvent.change(screen.getByRole("combobox", { name: "Theme" }), { target: { value: "light" } });
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(JSON.parse(localStorage.getItem(APPEARANCE_SETTINGS_STORAGE_KEY)!).theme).toBe("light");
    first.unmount();
    document.documentElement.dataset.theme = "dark";
    render(<Surface />);
    expect(document.documentElement.dataset.theme).toBe("light");
  });

  it("offers three theme modes without legacy appearance controls and uses touch-sized controls", () => {
    render(<Surface />);
    expect(screen.getByRole("button", { name: "Appearance" })).toHaveClass("size-11");
    const dialog = openAppearance();
    const theme = screen.getByRole("combobox", { name: "Theme" });
    expect(Array.from(theme.querySelectorAll("option"), (option) => option.value)).toEqual(["dark", "light", "system"]);
    expect(theme).toHaveClass("min-h-11");
    for (const control of dialog.querySelectorAll("button, input, select, textarea")) {
      expect(control.classList.contains("min-h-11") || control.classList.contains("size-11") || control.closest("[class*='[&_button]:min-h-11']")).toBeTruthy();
    }
    expect(screen.queryByLabelText(/accent|density|render math|custom css/i)).not.toBeInTheDocument();
    expect(screen.queryByRole("checkbox")).not.toBeInTheDocument();
  });

  it("applies the same saved token and effective base as the shared desktop applier and cycles out of it", () => {
    saveAppearanceSettings({ theme: "dark", customThemes: [savedTheme], themeHalves: { light: "remote-light", dark: "dark" } });
    render(<Surface />);
    openAppearance();
    setThemeDraftPreview({ ...savedTheme, id: "draft" });
    fireEvent.click(screen.getByRole("button", { name: "Remote light" }));
    expect(getThemeDraftPreview()).toBeNull();
    expect(loadAppearanceSettings().themeHalves).toBeUndefined();
    const remoteBackground = document.documentElement.style.getPropertyValue("--background");
    expect(parseThemeColor(remoteBackground)).toEqual([255, 255, 255, 1]);
    expect(document.documentElement.dataset.theme).toBe("light");
    const desktopRoot = document.createElement("div");
    applyAppearanceSettings(loadAppearanceSettings(), desktopRoot);
    expect(desktopRoot.style.getPropertyValue("--background")).toBe(remoteBackground);
    fireEvent.click(screen.getByRole("button", { name: "Cycle theme" }));
    expect(loadAppearanceSettings().activeCustomThemeId).toBeNull();
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(document.documentElement.style.getPropertyValue("--background")).toBe("");
  });

  it("shows retained corrupt-storage diagnostics while booting into the default theme", () => {
    localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, "{broken");
    render(<Surface />);
    expect(document.documentElement.dataset.theme).toBe("charcoal");
    openAppearance();
    expect(screen.getByRole("alert")).toBeInTheDocument();
    expect(localStorage.getItem(APPEARANCE_SETTINGS_STORAGE_KEY)).toBe("{broken");
  });

  it("selects curated and environment themes, clears halves, and resets to defaults", () => {
    saveAppearanceSettings({ customThemes: [savedTheme], themeHalves: { light: "remote-light", dark: "dark" } });
    setPublishedEnvironmentThemes([{ doc: { ...savedTheme, id: "environment", name: "Environment light" }, hasBackground: false }]);
    render(<Surface />);
    openAppearance();
    const curatedButtons = within(screen.getByRole("region", { name: "Curated T3 Code themes" })).getAllByRole("button");
    const curated = curatedButtons.find((button) => button.textContent?.includes("T3 Chat"))!;
    setThemeDraftPreview(savedTheme);
    fireEvent.click(curated);
    expect(loadAppearanceSettings().activeCustomThemeId).toBe("t3-chat");
    expect(loadAppearanceSettings().themeHalves).toBeUndefined();
    expect(getThemeDraftPreview()).toBeNull();
    fireEvent.click(curatedButtons.find((button) => button.textContent?.includes("Default"))!);
    expect(loadAppearanceSettings().activeCustomThemeId).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Environment light" }));
    expect(loadAppearanceSettings().activeCustomThemeId).toBe("environment");
    setThemeDraftPreview(savedTheme);
    fireEvent.click(screen.getByRole("button", { name: "Reset to default theme" }));
    expect(loadAppearanceSettings()).toEqual(DEFAULT_APPEARANCE_SETTINGS);
    expect(getThemeDraftPreview()).toBeNull();
  });

  it("dismisses the migrated legacy CSS notice", () => {
    saveAppearanceSettings({ legacyCssDropped: true });
    render(<Surface />);
    openAppearance();
    fireEvent.click(screen.getByRole("button", { name: "Dismiss legacy CSS notice" }));
    expect(loadAppearanceSettings().legacyCssDropped).toBeFalsy();
    expect(screen.queryByRole("button", { name: "Dismiss legacy CSS notice" })).not.toBeInTheDocument();
  });

  it("installs from the shared store and imports through the shared collision-aware dialog", async () => {
    vi.stubGlobal("fetch", vi.fn(async (url: string) => ({
      ok: true, status: 200,
      json: async () => url.includes("theme-dates") ? { "touch-store.json": 1 } : {
        name: "Touch store", appearance: "dark", canvas: "#112233", accent: "#557799",
      },
    })));
    saveAppearanceSettings({ themeHalves: { light: "light", dark: "dark" } });
    render(<Surface />);
    openAppearance();
    const installReady = screen.findByRole("button", { name: "Install" });
    fireEvent.click(screen.getByRole("button", { name: "Browse" }));
    fireEvent.click(await installReady);
    const installed = loadAppearanceSettings().customThemes[0];
    expect(installed.name).toBe("Touch store");
    expect(loadAppearanceSettings().activeCustomThemeId).toBe(installed.id);
    expect(loadAppearanceSettings().themeHalves).toBeUndefined();
    expect(getThemeDraftPreview()).toBeNull();
    expect(screen.getByRole("region", { name: "Installed themes" })).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Import T3 / VS Code" }));
    const dialog = screen.getByRole("dialog", { name: "Import T3 Code or VS Code theme" });
    fireEvent.change(within(dialog).getByRole("textbox", { name: "Paste theme JSON or VS Code JSONC" }), { target: { value: JSON.stringify({ name: "Touch store", appearance: "dark", canvas: "#223344", accent: "#668899" }) } });
    expect(within(dialog).getByRole("button", { name: "Choose file" })).toBeInTheDocument();
    for (const control of dialog.querySelectorAll("button, textarea")) {
      expect(parseFloat(getComputedStyle(control).minHeight)).toBeGreaterThanOrEqual(44);
    }
    fireEvent.click(within(dialog).getByRole("button", { name: "Keep both" }));
    expect(loadAppearanceSettings().customThemes).toHaveLength(2);
    expect(loadAppearanceSettings().activeCustomThemeId).toBe(`${installed.id}-2`);
    expect(loadAppearanceSettings().themeHalves).toBeUndefined();
    expect(screen.getByRole("dialog", { name: "Appearance" })).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Import T3 / VS Code" }));
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    expect(screen.queryByRole("dialog", { name: "Import T3 Code or VS Code theme" })).not.toBeInTheDocument();
    expect(screen.getByRole("dialog", { name: "Appearance" })).toBeInTheDocument();
  });
});
