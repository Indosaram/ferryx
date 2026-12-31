import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { DiagnosticsCard, GeneralSection, SoftwareUpdateCard } from "./GeneralSection";

const updater = vi.hoisted(() => ({
  applyStagedUpdate: vi.fn(),
  checkForUpdate: vi.fn(),
  downloadAndInstallUpdate: vi.fn(),
  getBackgroundUpdateDownload: vi.fn(() => false),
  getCurrentVersion: vi.fn(),
  getUpdateStatus: vi.fn(),
  getUpdateChannel: vi.fn(() => "stable"),
  setBackgroundUpdateDownload: vi.fn(),
  setUpdateChannel: vi.fn(),
  relaunchApp: vi.fn(),
  stageAvailableUpdate: vi.fn(),
  subscribeUpdateStatus: vi.fn(),
  updatesManagedExternally: vi.fn(),
}));

vi.mock("../../lib/updater", () => ({
  applyStagedUpdate: () => updater.applyStagedUpdate(),
  checkForUpdate: () => updater.checkForUpdate(),
  downloadAndInstallUpdate: () => updater.downloadAndInstallUpdate(),
  getBackgroundUpdateDownload: () => updater.getBackgroundUpdateDownload(),
  getCurrentVersion: () => updater.getCurrentVersion(),
  getUpdateStatus: () => updater.getUpdateStatus(),
  getUpdateChannel: () => updater.getUpdateChannel(),
  setBackgroundUpdateDownload: (enabled: unknown) => updater.setBackgroundUpdateDownload(enabled),
  setUpdateChannel: (channel: unknown) => updater.setUpdateChannel(channel),
  relaunchApp: () => updater.relaunchApp(),
  stageAvailableUpdate: () => updater.stageAvailableUpdate(),
  subscribeUpdateStatus: (listener: unknown) => updater.subscribeUpdateStatus(listener),
  updatesManagedExternally: () => updater.updatesManagedExternally(),
}));

const native = vi.hoisted(() => ({
  getCliLauncherStatus: vi.fn(),
  installCliLauncher: vi.fn(),
  getDaemonSupervisor: vi.fn(),
  setDaemonSupervisor: vi.fn(),
  exportDiagnostics: vi.fn(),
  revealPath: vi.fn(),
}));

vi.mock("../../lib/tauri", () => ({
  exportDiagnostics: native.exportDiagnostics,
  revealPath: native.revealPath,
  getCliLauncherStatus: native.getCliLauncherStatus,
  installCliLauncher: native.installCliLauncher,
  getDaemonSupervisor: native.getDaemonSupervisor,
  setDaemonSupervisor: native.setDaemonSupervisor,
}));

const WINDOWS_USER_AGENT =
  "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36 Edg/128.0.0.0";
const LINUX_USER_AGENT =
  "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Safari/605.1.15";
const MAC_USER_AGENT =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)";

/**
 * The updater reports one "externally managed" boolean for both the Microsoft Store and the
 * Linux distribution packages, so the card has to read the host platform to name the owner
 * that install actually has. These values are what the desktop webview reports per host.
 */
function stubHostPlatform(userAgent: string, platform: string) {
  Object.defineProperty(window.navigator, "userAgent", { value: userAgent, configurable: true });
  Object.defineProperty(window.navigator, "platform", { value: platform, configurable: true });
}

describe("SoftwareUpdateCard externally managed installs", () => {
  const originalUserAgent = window.navigator.userAgent;
  const originalPlatform = window.navigator.platform;

  beforeEach(() => {
    updater.getUpdateStatus.mockReturnValue({ state: "idle" });
    updater.subscribeUpdateStatus.mockReturnValue(() => undefined);
    updater.getCurrentVersion.mockResolvedValue("2026.924.1");
    updater.updatesManagedExternally.mockResolvedValue(true);
    native.getDaemonSupervisor.mockResolvedValue({ supported: false, enabled: false });
  });

  afterEach(() => {
    cleanup();
    stubHostPlatform(originalUserAgent, originalPlatform);
  });

  it("names the system package manager on a Linux package install, never the Microsoft Store", async () => {
    stubHostPlatform(LINUX_USER_AGENT, "Linux x86_64");

    render(<SoftwareUpdateCard />);

    const message = await screen.findByText(/Updates are managed by your system package manager\./);
    expect(message.textContent).toBe(
      "Current version 2026.924.1. Updates are managed by your system package manager.",
    );
    expect(message.textContent).not.toContain("Microsoft Store");
  });

  it("still names the Microsoft Store on a Windows Store install", async () => {
    stubHostPlatform(WINDOWS_USER_AGENT, "Win32");

    render(<SoftwareUpdateCard />);

    const message = await screen.findByText(/Updates are managed by the Microsoft Store\./);
    expect(message.textContent).toBe(
      "Current version 2026.924.1. Updates are managed by the Microsoft Store.",
    );
  });

  it("keeps a neutral message when the host platform cannot be determined", async () => {
    stubHostPlatform(MAC_USER_AGENT, "MacIntel");

    render(<SoftwareUpdateCard />);

    const message = await screen.findByText(/Updates for this install are managed outside the app\./);
    expect(message.textContent).not.toContain("Microsoft Store");
  });

  it("does not render auto-suspend setting row", () => {
    render(<GeneralSection />);
    expect(screen.queryByLabelText("Auto-suspend idle sessions")).toBeNull();
  });

  it("hides the background download switch when the install is managed externally", async () => {
    render(<GeneralSection />);

    await screen.findByText(/Updates are managed by the Microsoft Store\.|Updates are managed by your system package manager\.|Updates for this install are managed outside the app\./);
    expect(screen.queryByRole("switch", { name: "Download updates in background" })).toBeNull();
  });
});

describe("DiagnosticsCard", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  afterEach(() => {
    cleanup();
  });

  it("exports one bundle per click and shows where it and the logs are", async () => {
    const bundle = {
      path: "/Users/test/Downloads/ferryx-diagnostics-20261231T120000Z.zip",
      logsDir: "/Users/test/.ferryx/logs",
    };
    native.exportDiagnostics.mockResolvedValue(bundle);
    native.revealPath.mockResolvedValue(undefined);

    render(<DiagnosticsCard />);
    fireEvent.click(screen.getByRole("button", { name: "Export diagnostics" }));

    const status = await screen.findByRole("status");
    expect(status).toHaveTextContent(bundle.path);
    expect(status).toHaveTextContent(bundle.logsDir);
    expect(native.exportDiagnostics).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: "Show in folder" }));
    await waitFor(() => expect(native.revealPath).toHaveBeenCalledWith(bundle.path));
  });

  it("reports a failed export and lets the user try again", async () => {
    native.exportDiagnostics.mockRejectedValue({ code: "IO_ERROR", message: "disk full" });

    render(<DiagnosticsCard />);
    fireEvent.click(screen.getByRole("button", { name: "Export diagnostics" }));

    expect(await screen.findByRole("alert")).toBeInTheDocument();
    expect(screen.queryByRole("status")).toBeNull();
    expect(screen.getByRole("button", { name: "Export diagnostics" })).toBeEnabled();
  });
});

describe("SoftwareUpdateCard background download preference", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    updater.getUpdateStatus.mockReturnValue({ state: "idle" });
    updater.subscribeUpdateStatus.mockReturnValue(() => undefined);
    updater.getCurrentVersion.mockResolvedValue("2026.924.1");
    updater.updatesManagedExternally.mockResolvedValue(false);
    updater.getBackgroundUpdateDownload.mockReturnValue(false);
    native.getDaemonSupervisor.mockResolvedValue({ supported: false, enabled: false });
  });

  afterEach(() => {
    cleanup();
  });

  it("persists the switch and offers a restart once an update is staged", async () => {
    render(<SoftwareUpdateCard />);

    const toggle = await screen.findByRole("switch", { name: "Download updates in background" });
    expect(toggle).not.toBeChecked();

    fireEvent.click(toggle);

    expect(updater.setBackgroundUpdateDownload).toHaveBeenCalledExactlyOnceWith(true);
  });

  it("reports a staged download and restarts into it on demand", async () => {
    updater.getUpdateStatus.mockReturnValue({
      state: "staged",
      version: "2026.924.1",
      downloadProgress: 1,
    });
    render(<SoftwareUpdateCard />);

    const status = await screen.findByTestId("settings-update-status");
    expect(status).toHaveTextContent("Version 2026.924.1 is downloaded and ready to restart.");
    expect(screen.getByRole("button", { name: /check for updates/i })).toBeDisabled();
    expect(screen.queryByRole("button", { name: /install and relaunch/i })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Restart to update" }));

    expect(updater.applyStagedUpdate).toHaveBeenCalledTimes(1);
    expect(updater.downloadAndInstallUpdate).not.toHaveBeenCalled();
  });
});

describe("GeneralSection background service supervisor", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    updater.getUpdateStatus.mockReturnValue({ state: "idle" });
    updater.subscribeUpdateStatus.mockReturnValue(() => undefined);
    updater.getCurrentVersion.mockResolvedValue("2026.924.1");
    updater.updatesManagedExternally.mockResolvedValue(false);
    native.getCliLauncherStatus.mockResolvedValue({ isSupported: false, isInstalled: false });
    native.setDaemonSupervisor.mockResolvedValue({ supported: true, enabled: false });
  });

  afterEach(() => {
    cleanup();
  });

  it("supervisor switch calls uninstall when turned off", async () => {
    native.getDaemonSupervisor.mockResolvedValue({ supported: true, enabled: true });

    render(<GeneralSection />);

    const toggle = await screen.findByRole("switch", {
      name: "Restart background service automatically",
    });
    expect(toggle).toBeChecked();

    fireEvent.click(toggle);

    await waitFor(() => expect(native.setDaemonSupervisor).toHaveBeenCalledWith(false));
    expect(native.setDaemonSupervisor).toHaveBeenCalledTimes(1);
  });

  it("shows the start-after-restart state even without a supervisor switch", async () => {
    native.getDaemonSupervisor.mockResolvedValue({
      supported: false,
      enabled: false,
      boot: {
        state: "never",
        summary: "will not start by itself",
        reason: "linger is off",
        fix: "sudo loginctl enable-linger dev",
      },
    });

    render(<GeneralSection />);

    const status = await screen.findByTestId("daemon-boot-start");
    expect(status).toHaveAttribute("data-state", "never");
    expect(screen.getByText("sudo loginctl enable-linger dev")).toBeInTheDocument();
  });

  it("hides the supervisor switch when the host does not support it", async () => {
    native.getDaemonSupervisor.mockResolvedValue({ supported: false, enabled: false });

    render(<GeneralSection />);

    await waitFor(() => expect(native.getDaemonSupervisor).toHaveBeenCalled());
    expect(
      screen.queryByRole("switch", { name: "Restart background service automatically" }),
    ).toBeNull();
  });
});
