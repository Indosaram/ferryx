import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  APPEARANCE_SETTINGS_EVENT,
  loadAppearanceSettings,
} from "../lib/appearanceSettings";
import { SHORTCUTS, shortcutLabel } from "../lib/shortcuts";
import * as shortcutsModule from "../lib/shortcuts";
import { SIDEBAR_OPEN_STORAGE_KEY } from "../lib/storageKeys";
import { resetTerminalPreferencesCache, TERMINAL_SETTINGS_STORAGE_KEY } from "../lib/terminalSettings";
import { SettingsDialog } from "./SettingsDialog";

async function selectRadixOption(triggerLabel: string | RegExp, optionText: string | RegExp) {
  const trigger = screen.getByRole("combobox", { name: triggerLabel });
  fireEvent.pointerDown(trigger, { pointerId: 1, button: 0 });
  fireEvent.click(trigger);
  const option = await screen.findByRole("option", { name: optionText });
  fireEvent.click(option);
}

const native = vi.hoisted(() => ({
  getTerminalPreferences: vi.fn(),
  getNotificationPermissionStatus: vi.fn(),
  requestNotificationPermission: vi.fn(),
  probeNotificationDelivery: vi.fn(),
  openNotificationSystemSettings: vi.fn(),
  playNotificationSound: vi.fn(),
  pickNotificationAudio: vi.fn(),
  listRemoteDevices: vi.fn(),
  revokeRemoteDevice: vi.fn(),
  detectAgents: vi.fn(),
  getRemoteStatus: vi.fn(),
  enableRemoteGateway: vi.fn(),
  disableRemoteGateway: vi.fn(),
  getCliLauncherStatus: vi.fn(),
  installCliLauncher: vi.fn(),
}));

const browserNative = vi.hoisted(() => ({
  setBrowserZoom: vi.fn(),
  focusBrowser: vi.fn(),
  getBrowserState: vi.fn(),
  listBrowsers: vi.fn(),
  openExternalUrl: vi.fn(),
}));

vi.mock(import("../lib/browserTauri"), async (importOriginal) => {
  const actual = await importOriginal();
  return {
    ...actual,
    setBrowserZoom: browserNative.setBrowserZoom,
    focusBrowser: browserNative.focusBrowser,
    getBrowserState: browserNative.getBrowserState,
    listBrowsers: browserNative.listBrowsers,
    openExternalUrl: browserNative.openExternalUrl,
  };
});

vi.mock(import("../lib/tauri"), async (importOriginal) => {
  const actual = await importOriginal();
  return {
    ...actual,
    getTerminalPreferences: native.getTerminalPreferences,
    getNotificationPermissionStatus: native.getNotificationPermissionStatus,
    requestNotificationPermission: native.requestNotificationPermission,
    probeNotificationDelivery: native.probeNotificationDelivery,
    openNotificationSystemSettings: native.openNotificationSystemSettings,
    playNotificationSound: native.playNotificationSound,
    pickNotificationAudio: native.pickNotificationAudio,
    listRemoteDevices: native.listRemoteDevices,
    revokeRemoteDevice: native.revokeRemoteDevice,
    detectAgents: native.detectAgents,
    getRemoteStatus: native.getRemoteStatus,
    enableRemoteGateway: native.enableRemoteGateway,
    disableRemoteGateway: native.disableRemoteGateway,
    getCliLauncherStatus: native.getCliLauncherStatus,
    installCliLauncher: native.installCliLauncher,
  };
});
// The agent access group has its own tests and subscribes to backend events on mount.
vi.mock("./settings/BrowserAgentAccessGroup", () => ({ BrowserAgentAccessGroup: () => null }));
vi.mock("./settings/BrowserSyncGroup", () => ({ BrowserSyncGroup: () => null }));

afterEach(cleanup);
beforeEach(() => {
  localStorage.clear();
  resetTerminalPreferencesCache();
  native.getTerminalPreferences.mockReset();
  native.getTerminalPreferences.mockResolvedValue({
    fontFamily: "Noto Sans KR",
    macosOptionAsAlt: true,
    source: "ghostty",
    status: "imported",
    sourcePath: "/Users/test/.config/ghostty/config",
  });
  native.getNotificationPermissionStatus.mockReset();
  native.getNotificationPermissionStatus.mockResolvedValue({
    platform: "macos",
    supported: true,
    authorization: "authorized",
    alertsEnabled: true,
    soundsEnabled: true,
    requested: true,
    authoritative: true,
    canOpenSettings: true,
  });
  native.requestNotificationPermission.mockReset();
  native.requestNotificationPermission.mockResolvedValue({
    granted: true,
    status: {},
  });
  native.probeNotificationDelivery.mockReset();
  native.probeNotificationDelivery.mockResolvedValue({
    outcome: "submitted",
    status: {},
    testSubmitted: true,
  });
  native.getCliLauncherStatus.mockReset();
  native.getCliLauncherStatus.mockResolvedValue({
    launcherPath: "/Users/test/.local/bin/ferryx",
    isInstalled: true,
    isSymlink: true,
    currentTarget: null,
    activeExecutable: "/Applications/Ferryx.app/Contents/MacOS/ferryx",
    isSupported: true,
  });
  native.installCliLauncher.mockReset();
  native.openNotificationSystemSettings.mockReset();
  native.openNotificationSystemSettings.mockResolvedValue({ opened: true });
  native.playNotificationSound.mockReset();
  native.playNotificationSound.mockResolvedValue({ played: true });
  native.pickNotificationAudio.mockReset();
  native.pickNotificationAudio.mockResolvedValue({
    path: "/custom/bell.mp3",
    displayName: "bell.mp3",
    extension: "mp3",
    sizeBytes: 1024,
  });
  native.listRemoteDevices.mockReset();
  native.listRemoteDevices.mockResolvedValue([
    {
      id: "device-1",
      name: "iPhone 15 Pro",
      permission: "control",
      createdAt: 1700000000000,
      lastSeenAt: 1700000500000,
      revoked: false,
    },
    {
      id: "device-2",
      name: "Pixel 8",
      permission: "view",
      createdAt: 1690000000000,
      lastSeenAt: 1690000500000,
      revoked: false,
    },
  ]);
  native.revokeRemoteDevice.mockReset();
  native.revokeRemoteDevice.mockResolvedValue(true);
  const disabledRemoteStatus = {
    enabled: false,
    mode: "off" as const,
    port: 43821,
    boundAddress: null,
    localIp: null,
  };
  native.getRemoteStatus.mockReset();
  native.getRemoteStatus.mockResolvedValue(disabledRemoteStatus);
  native.enableRemoteGateway.mockReset();
  native.enableRemoteGateway.mockImplementation(async (request?: { mode?: string }) => {
    const enabledStatus = {
      ...disabledRemoteStatus,
      enabled: true,
      mode: request?.mode ?? "localNetwork",
      boundAddress: "0.0.0.0:43821",
      localIp: "10.0.0.8",
    };
    native.getRemoteStatus.mockResolvedValue(enabledStatus);
    return enabledStatus;
  });
  native.disableRemoteGateway.mockReset();
  native.disableRemoteGateway.mockResolvedValue(disabledRemoteStatus);
  native.detectAgents.mockReset();
  native.detectAgents.mockResolvedValue([
    { name: "claude", available: true },
    { name: "codex", available: false },
    { name: "agy", available: false },
    { name: "opencode", available: true },
    { name: "aider", available: false },
    { name: "cursor-agent", available: false },
    { name: "droid", available: false },
    { name: "crush", available: false },
  ]);
  browserNative.setBrowserZoom.mockReset();
  browserNative.setBrowserZoom.mockResolvedValue(1.25);
  browserNative.listBrowsers.mockReset();
  browserNative.listBrowsers.mockResolvedValue([
    {
      browserId: "b-1",
      webviewLabel: "webview-1",
      url: "http://localhost:3000",
      title: "Local App",
      visible: true,
    },
  ]);
  browserNative.focusBrowser.mockReset();
  browserNative.focusBrowser.mockResolvedValue(undefined);
});

describe("SettingsDialog", () => {
  it("is a full-view original-Orca-style nav/detail surface", () => {
    render(<SettingsDialog open onClose={vi.fn()} />);

    expect(screen.getByRole("dialog", { name: "Settings" })).toHaveAttribute("aria-modal", "false");
    expect(screen.getByTestId("settings-nav")).toHaveClass("w-[280px]");
    expect(screen.getByRole("button", { name: "Back to app" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Account" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "General" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Appearance" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Terminal" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Keyboard Shortcuts" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Vault" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Browser" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Notifications" })).toBeInTheDocument();
    // Account group leads the left navigation above Workspace.
    const navHeadings = within(screen.getByTestId("settings-nav"))
      .getAllByRole("heading")
      .map((heading) => heading.textContent);
    expect(navHeadings[0]).toBe("Account");
  });

  it("navigates to the Account section at the top of the sidebar and shows sign-in controls", () => {
    render(<SettingsDialog open onClose={vi.fn()} />);

    fireEvent.click(screen.getByRole("button", { name: "Account" }));

    expect(screen.getByRole("region", { name: "Account" })).toBeInTheDocument();
    expect(screen.getByLabelText(/Email Address/i)).toBeInTheDocument();
  });

  it("keeps settings labels out of a select-all like native app chrome", () => {
    render(<SettingsDialog open onClose={vi.fn()} />);

    expect(screen.getByTestId("settings-content")).not.toHaveClass("selectable");
    expect(screen.getByTestId("settings-content").closest(".selectable")).toBeNull();
  });

  it("navigates to the Vault section and renders the vault panels there", async () => {
    render(<SettingsDialog open onClose={vi.fn()} />);

    fireEvent.click(screen.getByRole("button", { name: "Vault" }));

    expect(screen.getByRole("region", { name: "Vault" })).toBeInTheDocument();
    expect(screen.getByRole("tablist", { name: "Vault sections" })).toBeInTheDocument();
    // The first vault panel settles on its own, so the section is usable straight away.
    expect(await screen.findByTestId("vault-secrets-empty")).toBeInTheDocument();
  });

  it("keeps the saved browser logins in the Browser section, not the vault", () => {
    render(<SettingsDialog open onClose={vi.fn()} />);

    fireEvent.click(screen.getByRole("button", { name: "Browser" }));

    expect(screen.getByRole("region", { name: "Browser" })).toBeInTheDocument();
    expect(screen.queryByRole("tablist", { name: "Vault sections" })).toBeNull();
  });

  it("persists confirm before closing a tab checkbox in General settings", () => {
    render(<SettingsDialog open onClose={vi.fn()} />);
    expect(screen.getByRole("button", { name: "General" })).toBeInTheDocument();

    const checkbox = screen.getByLabelText("Confirm before closing a tab");
    expect(checkbox).toBeChecked();

    fireEvent.click(checkbox);
    expect(checkbox).not.toBeChecked();
    expect(localStorage.getItem("ferryx.settings.general")).toContain('"confirmCloseTab":false');
  });

  it("moves the Ferryx CLI launcher card into the General section", async () => {
    render(<SettingsDialog open onClose={vi.fn()} />);
    expect(screen.getByRole("button", { name: "General" })).toBeInTheDocument();
    expect(await screen.findByText("Ferryx CLI")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Browser" }));
    expect(screen.queryByText("Ferryx CLI")).not.toBeInTheDocument();
  });

  it("hides the POSIX CLI instructions when the launcher is unsupported on this platform", async () => {
    native.getCliLauncherStatus.mockResolvedValue({
      launcherPath: "",
      isInstalled: false,
      isSymlink: false,
      currentTarget: null,
      activeExecutable: "C:\\Program Files\\Ferryx\\ferryx.exe",
      isSupported: false,
    });

    render(<SettingsDialog open onClose={vi.fn()} />);

    expect(
      await screen.findByText("Available in the Ferryx desktop app on Unix-like systems."),
    ).toBeInTheDocument();
    expect(screen.queryByText(/does not alter shell profiles or PATH/i)).not.toBeInTheDocument();
    expect(screen.queryByText(/Launcher location/i)).not.toBeInTheDocument();
    expect(screen.queryAllByText(/~\/\.local\/bin/)).toHaveLength(0);
  });

  it("keeps the POSIX CLI instructions when the launcher is supported", async () => {
    render(<SettingsDialog open onClose={vi.fn()} />);

    expect(await screen.findByText(/does not alter shell profiles or PATH/i)).toBeInTheDocument();
    expect(screen.getByText(/Launcher location/i)).toBeInTheDocument();
    expect(screen.getByText("/Users/test/.local/bin/ferryx")).toBeInTheDocument();
    expect(
      screen.queryByText("Available in the Ferryx desktop app on Unix-like systems."),
    ).not.toBeInTheDocument();
  });

  it("persists the show-sidebar-on-startup toggle", () => {
    render(<SettingsDialog open onClose={vi.fn()} />);
    expect(screen.getByRole("button", { name: "General" })).toBeInTheDocument();

    const checkbox = screen.getByLabelText("Show sidebar on startup");
    expect(checkbox).toBeChecked();

    fireEvent.click(checkbox);
    expect(checkbox).not.toBeChecked();
    expect(localStorage.getItem(SIDEBAR_OPEN_STORAGE_KEY)).toBe("false");

    fireEvent.click(checkbox);
    expect(checkbox).toBeChecked();
    expect(localStorage.getItem(SIDEBAR_OPEN_STORAGE_KEY)).toBe("true");
  });

  it("fetches Ghostty preferences and shows the effective terminal value/source", async () => {
    vi.spyOn(shortcutsModule, "isMacShortcutPlatform").mockReturnValue(true);
    render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Terminal" }));

    await waitFor(() => expect(native.getTerminalPreferences).toHaveBeenCalled());
    expect(screen.getByLabelText("Font family")).toHaveValue("Noto Sans KR");
    expect(screen.getByText(/Ghostty · Imported/i)).toBeInTheDocument();
    expect(screen.getByText("/Users/test/.config/ghostty/config")).toBeInTheDocument();
    expect(screen.getByLabelText("macOS Option as Alt")).toBeChecked();
  });

  it("persists explicit local terminal overrides above Ghostty", async () => {
    render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Terminal" }));
    await waitFor(() => expect(native.getTerminalPreferences).toHaveBeenCalled());

    const fontFamilyInput = screen.getByLabelText("Font family");
    fireEvent.change(fontFamilyInput, { target: { value: "JetBrains Mono" } });
    fireEvent.blur(fontFamilyInput);
    const fontSizeInput = screen.getByLabelText("Font size");
    fireEvent.change(fontSizeInput, { target: { value: "17" } });
    fireEvent.blur(fontSizeInput);

    expect(JSON.parse(localStorage.getItem(TERMINAL_SETTINGS_STORAGE_KEY)!)).toMatchObject({
      fontFamily: "JetBrains Mono",
      fontSize: 17,
    });
    expect(screen.getByText("Local override")).toBeInTheDocument();
  });

  it("labels a font-size-only override as a local override and clears it with Use imported", async () => {
    render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Terminal" }));
    await waitFor(() => expect(native.getTerminalPreferences).toHaveBeenCalled());

    const sizeInput = screen.getByLabelText("Font size");
    fireEvent.change(sizeInput, { target: { value: "18" } });
    fireEvent.blur(sizeInput);

    expect(screen.getByText("Local override")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: /Use imported/i }));

    expect(JSON.parse(localStorage.getItem(TERMINAL_SETTINGS_STORAGE_KEY)!)).toMatchObject({
      fontFamily: null,
      fontSize: null,
      macosOptionAsAlt: null,
    });
    await waitFor(() => expect(screen.getByText(/Ghostty · Imported/i)).toBeInTheDocument());
  });

  it.each([true, false])("shows the registered shortcuts for isMac=%s in the dedicated Keyboard Shortcuts section", (isMac) => {
    vi.spyOn(shortcutsModule, "isMacShortcutPlatform").mockReturnValue(isMac);
    render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Keyboard Shortcuts" }));

    for (const shortcut of SHORTCUTS) {
      const titleEl = screen.getByText(shortcut.title);
      expect(titleEl).toBeInTheDocument();
      const row = titleEl.closest(".min-h-10") ?? (titleEl.parentElement?.parentElement as HTMLElement);
      expect(row).not.toBeNull();
      // An action with no default chord (the global summon hotkey) is shown as "Unbound".
      const label = shortcutLabel(shortcut.id, isMac, {}, isMac ? "default" : "terminal-first");
      expect(within(row as HTMLElement).getByText(label || "Unbound")).toBeInTheDocument();
    }
    expect(screen.getByRole("region", { name: "Keyboard Shortcuts" })).toBeInTheDocument();
  });

  it("navigates to Notifications section and displays toggles, permission status, volume slider, and test button", async () => {
    render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Notifications" }));

    await waitFor(() => expect(native.getNotificationPermissionStatus).toHaveBeenCalled());

    expect(screen.getByRole("region", { name: "Notifications" })).toBeInTheDocument();
    expect(screen.getByLabelText(/Enable Notifications/i)).toBeInTheDocument();
    expect(screen.getByRole("slider")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Send Test Notification/i })).toBeInTheDocument();
    expect(screen.getByTestId("notification-permission-status")).toHaveAttribute("data-permission-state", "authorized");
    expect(screen.getByText("Granted")).toBeInTheDocument();
  });

  it("toggles Enable Notifications and updates state and localStorage", async () => {
    render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Notifications" }));
    await waitFor(() => expect(native.getNotificationPermissionStatus).toHaveBeenCalled());

    const toggle = screen.getByRole("switch", { name: /Enable Notifications/i });
    expect(toggle).toBeChecked();
    fireEvent.click(toggle);

    expect(toggle).not.toBeChecked();
    const storedValues = Object.values(localStorage);
    expect(storedValues.some((val) => val.includes(`"enabled":false`))).toBe(true);
  });

  it("triggers probeNotificationDelivery when clicking Send Test Notification", async () => {
    render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Notifications" }));
    await waitFor(() => expect(native.getNotificationPermissionStatus).toHaveBeenCalled());

    const testButton = screen.getByRole("button", { name: /Send Test Notification/i });
    fireEvent.click(testButton);

    await waitFor(() => expect(native.probeNotificationDelivery).toHaveBeenCalled());
  });

  it("picks custom sound and triggers pickNotificationAudio", async () => {
    render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Notifications" }));
    await waitFor(() => expect(native.getNotificationPermissionStatus).toHaveBeenCalled());

    await selectRadixOption("Notification Sound", /custom audio file/i);

    const pickButton = await screen.findByRole("button", { name: /choose|\bbrowse\b|pick|custom/i });
    fireEvent.click(pickButton);

    await waitFor(() => expect(native.pickNotificationAudio).toHaveBeenCalled());
    await waitFor(() => {
      expect(
        screen.queryByText(/bell\.mp3/i) || screen.queryByDisplayValue(/bell\.mp3|\/custom\/bell\.mp3/i)
      ).toBeInTheDocument();
    });
  });

  it("detects an intentionally injected duplicate appearance control in General", () => {
    render(<SettingsDialog open onClose={vi.fn()} />);
    const general = screen.getByRole("region", { name: "General" });
    const duplicate = document.createElement("button");
    duplicate.setAttribute("aria-label", "Theme mode");
    general.appendChild(duplicate);
    try {
      expect(() => expect(screen.queryByLabelText("Theme mode")).not.toBeInTheDocument()).toThrow();
    } finally { duplicate.remove(); }
  });

  it("keeps General free of the duplicate appearance summary", () => {
    render(<SettingsDialog open onClose={vi.fn()} />);

    expect(screen.queryByText(/local desktop/i)).not.toBeInTheDocument();
    expect(screen.queryByText("Color scheme")).not.toBeInTheDocument();
    expect(screen.queryByText("Density")).not.toBeInTheDocument();
  });

  it("navigates to Appearance section, renders controls, and persists changes to localStorage", async () => {
    const { unmount } = render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Appearance" }));

    expect(screen.getByRole("region", { name: "Appearance" })).toBeInTheDocument();
    expect(screen.getByRole("combobox", { name: "Theme mode" })).toHaveTextContent(/dark/i);
    expect(screen.queryByRole("combobox", { name: "Accent color" })).not.toBeInTheDocument();

    await selectRadixOption("Theme mode", /light/i);

    const stored = JSON.parse(localStorage.getItem("ferryx.settings.appearance")!);
    expect(stored).toEqual(expect.objectContaining({
      theme: "light",
    }));

    unmount();
    render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Appearance" }));
    expect(screen.getByRole("combobox", { name: "Theme mode" })).toHaveTextContent(/light/i);

    fireEvent.click(screen.getByRole("button", { name: "Reset to defaults" }));
    expect(screen.getByRole("combobox", { name: "Theme mode" })).toHaveTextContent(/dark/i);
    expect(localStorage.getItem("ferryx.settings.appearance")).toBeNull();
  });

  it("keeps math in Chat rather than Appearance and persists the chat preference", () => {
    render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Appearance" }));
    expect(screen.queryByRole("checkbox", { name: "Render math in chat" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Chat" }));
    const math = screen.getByRole("checkbox", { name: "Render math in chat" });
    expect(math).toBeChecked();
    fireEvent.click(math);
    expect(math).not.toBeChecked();
    expect(JSON.parse(localStorage.getItem("ferryx.settings.appearance") ?? "{}")).not.toHaveProperty("renderMath");
  });

  it("navigates to Browser section, changes search engine and zoom, and persists to localStorage", async () => {
    const { unmount } = render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Browser" }));

    expect(screen.getByRole("region", { name: "Browser" })).toBeInTheDocument();
    expect(screen.getByRole("combobox", { name: "Default search engine" })).toHaveTextContent(/duckduckgo/i);
    expect(screen.getByRole("combobox", { name: "Default zoom level" })).toHaveTextContent(/100%/i);
    const restoreToggle = screen.getByRole("switch", { name: "Restore tabs on launch" });
    // Restoring tabs on launch is the default; the user turns it off here.
    expect(restoreToggle).toBeChecked();

    await selectRadixOption("Default search engine", /google/i);
    await selectRadixOption("Default zoom level", /125%/i);
    fireEvent.click(restoreToggle);

    const stored = JSON.parse(localStorage.getItem("ferryx.settings.browser")!);
    expect(stored).toEqual({
      searchEngine: "google",
      defaultZoom: 125,
      restoreTabsOnLaunch: false,
    });

    unmount();
    render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Browser" }));
    expect(screen.getByRole("combobox", { name: "Default search engine" })).toHaveTextContent(/google/i);
    expect(screen.getByRole("combobox", { name: "Default zoom level" })).toHaveTextContent(/125%/i);
    expect(screen.getByRole("switch", { name: "Restore tabs on launch" })).not.toBeChecked();

    fireEvent.click(screen.getByRole("button", { name: "Reset to defaults" }));
    expect(screen.getByRole("combobox", { name: "Default search engine" })).toHaveTextContent(/duckduckgo/i);
    expect(screen.getByRole("combobox", { name: "Default zoom level" })).toHaveTextContent(/100%/i);
    expect(screen.getByRole("switch", { name: "Restore tabs on launch" })).toBeChecked();
    expect(localStorage.getItem("ferryx.settings.browser")).toBeNull();
  });

  it("navigates to Remote > This machine tab, renders paired devices, and revokes device on confirmation", async () => {
    render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Remote" }));
    fireEvent.click(screen.getByRole("tab", { name: "This machine" }));

    await waitFor(() => expect(native.listRemoteDevices).toHaveBeenCalled());

    expect(screen.getByText("iPhone 15 Pro")).toBeInTheDocument();
    expect(screen.getByText("Pixel 8")).toBeInTheDocument();
    expect(screen.queryByTestId("rd-host-trusted-devices")).toBeNull();

    const revokeBtn = screen.getByRole("button", { name: "Revoke device iPhone 15 Pro" });
    fireEvent.click(revokeBtn);

    const confirmBtn = screen.getByRole("button", { name: "Confirm revoke iPhone 15 Pro" });
    fireEvent.click(confirmBtn);

    await waitFor(() => {
      expect(native.revokeRemoteDevice).toHaveBeenCalledWith("device-1");
    });
  });

  it("navigates to Browser section and applies zoom to active browsers using setBrowserZoom", async () => {
    render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Browser" }));

    await waitFor(() => expect(browserNative.listBrowsers).toHaveBeenCalled());

    await selectRadixOption("Default zoom level", /125%/i);

    await waitFor(() => {
      expect(browserNative.setBrowserZoom).toHaveBeenCalledWith("b-1", 1.25);
    });
  });

  it("navigates to Agents section, displays detected agents, configures default agent and overrides", async () => {
    render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Agents" }));

    await waitFor(() => expect(native.detectAgents).toHaveBeenCalled());

    expect(screen.getByText("2 detected")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Toggle Claude configuration" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Toggle Opencode configuration" })).toBeInTheDocument();

    // Default agent selection
    await selectRadixOption("Default Agent", "Claude");

    let stored = JSON.parse(localStorage.getItem("ferryx.agents.v1")!);
    expect(stored.defaultAgentId).toBe("claude");

    // Toggle enabled checkbox
    const claudeToggle = screen.getByRole("switch", { name: "Enable Claude" });
    expect(claudeToggle).toBeChecked();
    fireEvent.click(claudeToggle);
    expect(claudeToggle).not.toBeChecked();

    stored = JSON.parse(localStorage.getItem("ferryx.agents.v1")!);
    expect(stored.overrides.claude.enabled).toBe(false);

    // Expand configuration and edit command & arguments
    fireEvent.click(screen.getByRole("button", { name: "Toggle Claude configuration" }));

    const cmdInput = screen.getByLabelText("Claude command");
    const argsInput = screen.getByLabelText("Claude arguments");

    fireEvent.change(cmdInput, { target: { value: "claude-custom" } });
    fireEvent.blur(cmdInput);
    fireEvent.change(argsInput, { target: { value: "--dangerously-skip-permissions" } });
    fireEvent.blur(argsInput);

    stored = JSON.parse(localStorage.getItem("ferryx.agents.v1")!);
    expect(stored.overrides.claude.command).toBe("claude-custom");
    expect(stored.overrides.claude.args).toBe("--dangerously-skip-permissions");

    // Refresh button. The preceding override edits retrigger detection, and the
    // button stays disabled while that run is in flight.
    await waitFor(() => expect(screen.getByRole("button", { name: /Refresh/i })).toBeEnabled());
    native.detectAgents.mockClear();
    fireEvent.click(screen.getByRole("button", { name: /Refresh/i }));
    await waitFor(() => expect(native.detectAgents).toHaveBeenCalled());
  });

  it("persists Appearance through the appearanceSettings API across remount", async () => {
    const events: unknown[] = [];
    const listener = (event: Event) => {
      events.push((event as CustomEvent).detail);
    };
    window.addEventListener(APPEARANCE_SETTINGS_EVENT, listener);

    try {
      const { unmount } = render(<SettingsDialog open onClose={vi.fn()} />);
      fireEvent.click(screen.getByRole("button", { name: "Appearance" }));

      await selectRadixOption("Theme mode", /light/i);

      expect(loadAppearanceSettings()).toEqual(expect.objectContaining({
        theme: "light",
      }));
      expect(events.at(-1)).toEqual(expect.objectContaining({
        theme: "light",
      }));

      unmount();
      render(<SettingsDialog open onClose={vi.fn()} />);
      fireEvent.click(screen.getByRole("button", { name: "Appearance" }));
      expect(screen.getByRole("combobox", { name: "Theme mode" })).toHaveTextContent(/light/i);
    } finally {
      window.removeEventListener(APPEARANCE_SETTINGS_EVENT, listener);
    }
  });

  it("states that authorized devices reconnect while Remote remains enabled", async () => {
    native.getRemoteStatus.mockResolvedValue({
      enabled: true,
      mode: "localNetwork",
      port: 43821,
      boundAddress: "0.0.0.0:43821",
      localIp: "10.0.0.8",
    });
    render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Remote" }));
    fireEvent.click(screen.getByRole("tab", { name: "This machine" }));

    const remote = screen.getByRole("region", { name: "Remote Access" });
    await waitFor(() => expect(screen.getByRole("switch", { name: "Remote Access" })).toBeChecked());
    expect(remote).toHaveTextContent(/authorized devices reconnect automatically while this stays on/i);
    expect(screen.queryByRole("button", { name: /generate qr|regenerate/i })).toBeNull();
  });

  it("describes Default Agent as first in the New Tab list with a Default label, not auto-launch", async () => {
    render(<SettingsDialog open onClose={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Agents" }));
    await waitFor(() => expect(native.detectAgents).toHaveBeenCalled());

    const defaultAgentTrigger = screen.getByRole("combobox", { name: "Default Agent" });
    expect(defaultAgentTrigger).toHaveTextContent("Auto");

    fireEvent.pointerDown(defaultAgentTrigger, { pointerId: 1, button: 0 });
    fireEvent.click(defaultAgentTrigger);
    expect(await screen.findByRole("option", { name: "Auto" })).toBeInTheDocument();
    expect(screen.getByRole("option", { name: "None" })).toBeInTheDocument();
    expect(screen.getByRole("option", { name: "Claude" })).toBeInTheDocument();
    fireEvent.keyDown(defaultAgentTrigger, { key: "Escape" });

    const agents = screen.getByRole("region", { name: "Agents" });
    expect(agents).toHaveTextContent(/New Tab/i);
    expect(agents).toHaveTextContent(/Default label/i);
    expect(agents).toHaveTextContent(/enabled and available/i);
    expect(agents).toHaveTextContent(/does not auto-launch/i);
    expect(agents).toHaveTextContent(/clicking a listed agent still launches that agent/i);
    expect(agents).toHaveTextContent(/unavailable, disabled, or missing/i);
    expect(agents).toHaveTextContent(/natural agent order/i);
    expect(agents).not.toHaveTextContent(/New Terminal/i);
    expect(agents).not.toHaveTextContent(/default agent action/i);
    expect(screen.queryByText(/launched by default/i)).not.toBeInTheDocument();
  });

  it("does not expose Quick Commands navigation or section", () => {
    render(<SettingsDialog open onClose={vi.fn()} />);

    expect(screen.queryByRole("button", { name: "Quick Commands" })).not.toBeInTheDocument();
    expect(screen.queryByRole("region", { name: "Quick Commands" })).not.toBeInTheDocument();
    expect(screen.queryByLabelText("Enable quick commands")).not.toBeInTheDocument();
  });

  it("does not offer a Workspace section, which the sidebar already owns", () => {
    render(<SettingsDialog open onClose={vi.fn()} />);

    const nav = screen.getByTestId("settings-nav");
    expect(within(nav).queryByRole("button", { name: "Workspace" })).toBeNull();
    expect(within(nav).queryByRole("heading", { name: "Workspace" })).not.toBeNull();
    expect(screen.queryByText("Registered Projects")).toBeNull();
  });

  it("renders a non-empty General overview that does not duplicate Appearance controls", () => {
    render(<SettingsDialog open onClose={vi.fn()} />);

    const overview = screen.getByTestId("settings-general-overview");
    expect(overview).toBeInTheDocument();
    expect(screen.getByLabelText("Confirm before closing a tab")).toBeInTheDocument();
    expect(screen.getByLabelText("Show sidebar on startup")).toBeInTheDocument();
    expect(screen.getByText("Software Update")).toBeInTheDocument();
    expect(screen.getByRole("region", { name: "General" })).toBeInTheDocument();
    expect(screen.queryByLabelText("Theme mode")).not.toBeInTheDocument();
    expect(screen.queryByText("Color scheme")).not.toBeInTheDocument();
    expect(screen.queryByText("Density")).not.toBeInTheDocument();
  });

  describe("F-settings-03: deferred hooks when closed", () => {
    it("does not invoke useTerminalSettings or register listeners when open=false", () => {
      native.getTerminalPreferences.mockClear();
      const addEventListenerSpy = vi.spyOn(window, "addEventListener");
      addEventListenerSpy.mockClear();

      render(<SettingsDialog open={false} onClose={vi.fn()} />);

      expect(native.getTerminalPreferences).not.toHaveBeenCalled();
      const registeredTerminalListeners = addEventListenerSpy.mock.calls.filter(
        ([event]) => event === "orca:terminal-settings" || event === "keydown",
      );
      expect(registeredTerminalListeners).toHaveLength(0);

      addEventListenerSpy.mockRestore();
    });

    it("source structure gates useTerminalSettings behind open check via inner component", () => {
      const fs = require("node:fs");
      const path = require("node:path");
      const source = fs.readFileSync(path.resolve(__dirname, "./SettingsDialog.tsx"), "utf8");

      expect(source).toMatch(/export function SettingsDialog\([\s\S]*?\)\s*\{[\s\S]*?if\s*\(!(?:open|props\.open)\)\s*return null;/);
      expect(source).toMatch(/function SettingsDialogBody[\s\S]*?useTerminalSettings\(\)/);
    });
  });
});
