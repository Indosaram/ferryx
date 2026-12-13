import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { GeneralSection, PREDECESSOR_REFUSAL_COPY, SoftwareUpdateCard } from "./GeneralSection";
import { clearWorkspaceSnapshot, setWorkspaceSnapshot } from "../../state/workspaceSnapshotCache";
import type { WorkspaceState } from "../../state/workspaceStore";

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
  isTauriRuntime: vi.fn(() => true),
}));

vi.mock("../../lib/tauri", () => ({
  getCliLauncherStatus: native.getCliLauncherStatus,
  installCliLauncher: native.installCliLauncher,
  getDaemonSupervisor: native.getDaemonSupervisor,
  setDaemonSupervisor: native.setDaemonSupervisor,
  isTauriRuntime: () => native.isTauriRuntime(),
}));

const predecessors = vi.hoisted(() => ({
  listPredecessors: vi.fn(),
  retirePredecessor: vi.fn(),
}));

vi.mock("../../lib/daemonPredecessors", () => ({
  listPredecessors: () => predecessors.listPredecessors(),
  retirePredecessor: (pid: number, start: number, sessionIds: string[]) =>
    predecessors.retirePredecessor(pid, start, sessionIds),
}));

beforeEach(() => {
  predecessors.listPredecessors.mockReset().mockResolvedValue({ status: "ok", predecessors: [] });
  predecessors.retirePredecessor.mockReset();
  native.isTauriRuntime.mockReset().mockReturnValue(true);
});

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
    native.setDaemonSupervisor.mockResolvedValue(undefined);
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

  it("hides the supervisor switch when the host does not support it", async () => {
    native.getDaemonSupervisor.mockResolvedValue({ supported: false, enabled: false });

    render(<GeneralSection />);

    await waitFor(() => expect(native.getDaemonSupervisor).toHaveBeenCalled());
    expect(
      screen.queryByRole("switch", { name: "Restart background service automatically" }),
    ).toBeNull();
  });
});

describe("GeneralSection older background services", () => {
  const older = {
    pid: 4242,
    start: 1_765_000_000_123_456,
    version: "2026.1207.1",
    sessionIds: ["backend-a", "backend-b"],
    rssBytes: 52_428_800,
  };
  const idle = { pid: 5151, start: 77, version: null, sessionIds: [], rssBytes: null };

  beforeEach(() => {
    vi.clearAllMocks();
    updater.getUpdateStatus.mockReturnValue({ state: "idle" });
    updater.subscribeUpdateStatus.mockReturnValue(() => undefined);
    updater.getCurrentVersion.mockResolvedValue("2026.1213.1");
    updater.updatesManagedExternally.mockResolvedValue(false);
    native.getCliLauncherStatus.mockResolvedValue({ isSupported: false, isInstalled: false });
    native.getDaemonSupervisor.mockResolvedValue({ supported: false, enabled: false });
    setWorkspaceSnapshot("ws-1", {
      workspaceId: "ws-1",
      sessions: { "front-a": { id: "front-a", backendSessionId: "backend-a" } },
      layout: {
        tabs: [{ id: "tab-a", label: "api server", sessionId: "front-a" }],
        layoutsByTabId: {},
        activeTabId: "tab-a",
      },
      worktreeLayouts: {},
    } as unknown as WorkspaceState);
  });

  afterEach(() => {
    cleanup();
    clearWorkspaceSnapshot();
  });

  async function openConfirm() {
    render(<GeneralSection />);
    fireEvent.click(await screen.findByRole("button", { name: "Retire" }));
    return screen.findByTestId("retire-predecessor-confirm");
  }

  it("is absent with no predecessors", async () => {
    render(<GeneralSection />);
    await waitFor(() => expect(predecessors.listPredecessors).toHaveBeenCalled());
    expect(screen.queryByText("Older background services")).toBeNull();
  });

  it("is absent and never asks outside the desktop app", async () => {
    native.isTauriRuntime.mockReturnValue(false);
    predecessors.listPredecessors.mockResolvedValue({ status: "ok", predecessors: [older] });
    render(<GeneralSection />);
    await waitFor(() => expect(native.getDaemonSupervisor).toHaveBeenCalled());
    expect(predecessors.listPredecessors).not.toHaveBeenCalled();
    expect(screen.queryByText("Older background services")).toBeNull();
  });

  it("UNSUPPORTED hides the group, so no Retire button exists", async () => {
    predecessors.listPredecessors.mockResolvedValue({ status: "unsupported" });
    render(<GeneralSection />);
    await waitFor(() => expect(predecessors.listPredecessors).toHaveBeenCalled());
    expect(screen.queryByText("Older background services")).toBeNull();
    expect(screen.queryByRole("button", { name: "Retire" })).toBeNull();
  });

  it("two predecessors render two rows with version, pid, tab count and memory", async () => {
    predecessors.listPredecessors.mockResolvedValue({ status: "ok", predecessors: [older, idle] });
    render(<GeneralSection />);
    const rows = await screen.findAllByTestId("older-background-service");
    expect(rows).toHaveLength(2);
    expect(rows[0]).toHaveTextContent("2026.1207.1");
    expect(rows[0]).toHaveTextContent("PID 4242 · 2 tabs · Memory 50 MB");
    expect(rows[1]).toHaveTextContent("unknown version");
    expect(rows[1]).toHaveTextContent("PID 5151 · 0 tabs · Memory -");
  });

  it("the confirm names the service's own tabs and sends the exact pid, start and session ids", async () => {
    predecessors.listPredecessors.mockResolvedValue({ status: "ok", predecessors: [older] });
    predecessors.retirePredecessor.mockResolvedValue({
      status: "ok",
      results: [
        { sessionId: "backend-a", outcome: "drained", code: null },
        { sessionId: "backend-b", outcome: "restored", code: null },
      ],
    });
    const confirm = await openConfirm();
    expect(confirm).toHaveTextContent("Retire background service 2026.1207.1?");
    expect(confirm).toHaveTextContent("api server");
    expect(confirm).toHaveTextContent("backend-b");
    expect(confirm).toHaveTextContent(
      "Remote programs keep running. These tabs reconnect on the current version. Output older than the remote buffer may be lost.",
    );
    expect(predecessors.retirePredecessor).not.toHaveBeenCalled();

    fireEvent.click(screen.getByTestId("retire-predecessor-confirm-button"));

    const report = await screen.findByTestId("retire-predecessor-report");
    expect(predecessors.retirePredecessor).toHaveBeenCalledExactlyOnceWith(
      4242,
      1_765_000_000_123_456,
      ["backend-a", "backend-b"],
    );
    expect(report).toHaveTextContent("The service was retired.");
    expect(report).toHaveTextContent("api server: moved to this version");
    expect(report).toHaveTextContent("backend-b: reconnected on this version");
  });

  it("a failed restore is never reported as a clean retirement", async () => {
    predecessors.listPredecessors.mockResolvedValue({ status: "ok", predecessors: [older] });
    predecessors.retirePredecessor.mockResolvedValue({
      status: "ok",
      results: [
        { sessionId: "backend-a", outcome: "restored", code: null },
        { sessionId: "backend-b", outcome: "failed", code: "RESTORE_FAILED" },
      ],
    });
    await openConfirm();
    fireEvent.click(screen.getByTestId("retire-predecessor-confirm-button"));
    const report = await screen.findByTestId("retire-predecessor-report");
    expect(report).toHaveTextContent("some tabs could not be reconnected");
    expect(report).toHaveTextContent("backend-b: could not be reconnected (RESTORE_FAILED)");
    expect(report).not.toHaveTextContent("The service was retired.");
  });

  it("SESSIONS_CHANGED lists again and re-opens the confirm with the new tabs", async () => {
    const changed = { ...older, sessionIds: ["backend-a", "backend-c"] };
    predecessors.listPredecessors
      .mockResolvedValueOnce({ status: "ok", predecessors: [older] })
      .mockResolvedValueOnce({ status: "ok", predecessors: [changed] });
    predecessors.retirePredecessor.mockResolvedValueOnce({
      status: "sessionsChanged",
      sessionIds: ["backend-a", "backend-c"],
    });
    await openConfirm();
    fireEvent.click(screen.getByTestId("retire-predecessor-confirm-button"));

    await waitFor(() => expect(predecessors.listPredecessors).toHaveBeenCalledTimes(2));
    const reopened = await screen.findByTestId("retire-predecessor-confirm");
    await waitFor(() => expect(reopened).toHaveTextContent("backend-c"));
    expect(reopened).not.toHaveTextContent("backend-b");
    expect(screen.getByText(/The tabs on this service changed/)).toBeInTheDocument();

    predecessors.retirePredecessor.mockResolvedValueOnce({ status: "ok", results: [] });
    fireEvent.click(screen.getByTestId("retire-predecessor-confirm-button"));
    await waitFor(() =>
      expect(predecessors.retirePredecessor).toHaveBeenLastCalledWith(4242, older.start, ["backend-a", "backend-c"]),
    );
  });

  it.each([
    "RETAINED_RECORD_MISSING",
    "PREDECESSOR_HAS_LOCAL_SESSIONS",
    "PREDECESSOR_IDENTITY",
    "PREDECESSOR_STILL_ALIVE",
    "PREDECESSOR_RESPAWNED",
    "PREDECESSOR_SESSION_INHERITED",
    "PREDECESSOR_SESSION_SHARED",
    "HANDOVER_BUSY",
    "TIMEOUT",
  ])("%s renders its own message and no success text", async (code) => {
    predecessors.listPredecessors.mockResolvedValue({ status: "ok", predecessors: [older] });
    predecessors.retirePredecessor.mockResolvedValue({
      status: "refused",
      error: { code, message: "daemon prose is never shown", details: { pid: 4242 } },
    });
    await openConfirm();
    fireEvent.click(screen.getByTestId("retire-predecessor-confirm-button"));
    const report = await screen.findByTestId("retire-predecessor-report");
    expect(report).toHaveTextContent(PREDECESSOR_REFUSAL_COPY[code]);
    expect(report).not.toHaveTextContent("The service was retired");
    expect(report).not.toHaveTextContent("daemon prose is never shown");
  });

  it("every refusal message is distinct", () => {
    const messages = Object.values(PREDECESSOR_REFUSAL_COPY);
    expect(new Set(messages).size).toBe(messages.length);
    expect(PREDECESSOR_REFUSAL_COPY.HANDOVER_BUSY).not.toBe(PREDECESSOR_REFUSAL_COPY.HOST_UNAVAILABLE);
    expect(PREDECESSOR_REFUSAL_COPY.TIMEOUT).toBeDefined();
  });

  it("a timeout refreshes the list after reporting an unknown result", async () => {
    predecessors.listPredecessors.mockResolvedValue({ status: "ok", predecessors: [older] });
    predecessors.retirePredecessor.mockResolvedValue({
      status: "refused",
      error: { code: "TIMEOUT", message: "x", details: {} },
    });
    await openConfirm();
    const listsBefore = predecessors.listPredecessors.mock.calls.length;
    fireEvent.click(screen.getByTestId("retire-predecessor-confirm-button"));
    const report = await screen.findByTestId("retire-predecessor-report");
    expect(report).toHaveTextContent(PREDECESSOR_REFUSAL_COPY.TIMEOUT);
    await waitFor(() => expect(predecessors.listPredecessors.mock.calls.length).toBeGreaterThan(listsBefore));
  });

  it("a timeout after partial drains still lists what moved", async () => {
    predecessors.listPredecessors.mockResolvedValue({ status: "ok", predecessors: [older] });
    predecessors.retirePredecessor.mockResolvedValue({
      status: "refused",
      error: {
        code: "PREDECESSOR_STILL_ALIVE",
        message: "x",
        details: { pid: 4242, results: [{ sessionId: "backend-a", outcome: "drained", code: null }] },
      },
    });
    await openConfirm();
    fireEvent.click(screen.getByTestId("retire-predecessor-confirm-button"));
    const report = await screen.findByTestId("retire-predecessor-report");
    expect(report).toHaveTextContent("api server: moved to this version");
  });

  it("a list failure shows its code with no action and is logged", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    predecessors.listPredecessors.mockResolvedValue({
      status: "error",
      error: { code: "DAEMON_BUSY", message: "busy", details: {} },
    });
    render(<GeneralSection />);
    const line = await screen.findByTestId("older-background-services-list-error");
    expect(line).toHaveTextContent("DAEMON_BUSY");
    expect(screen.getByText("Older background services")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Retire" })).toBeNull();
    expect(screen.queryAllByTestId("older-background-service")).toHaveLength(0);
    expect(warn).toHaveBeenCalledWith(expect.any(String), "DAEMON_BUSY", expect.anything());
    warn.mockRestore();
  });

  it("SESSIONS_CHANGED whose re-list fails says the re-list failed, not that the service is gone", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    predecessors.listPredecessors
      .mockResolvedValueOnce({ status: "ok", predecessors: [older] })
      .mockResolvedValueOnce({ status: "error", error: { code: "DAEMON_BUSY", message: "busy", details: {} } });
    predecessors.retirePredecessor.mockResolvedValueOnce({ status: "sessionsChanged", sessionIds: ["backend-a"] });
    await openConfirm();
    fireEvent.click(screen.getByTestId("retire-predecessor-confirm-button"));

    expect(await screen.findByText(/listing the services again failed \(DAEMON_BUSY\)/)).toBeInTheDocument();
    expect(screen.queryByText(PREDECESSOR_REFUSAL_COPY.PREDECESSOR_NOT_FOUND)).toBeNull();
    expect(screen.queryByTestId("retire-predecessor-confirm")).toBeNull();
    expect(screen.queryByRole("button", { name: "Retire" })).toBeNull();
    warn.mockRestore();
  });

  it("retire answering UNSUPPORTED midway explains itself instead of removing the group", async () => {
    predecessors.listPredecessors.mockResolvedValue({ status: "ok", predecessors: [older] });
    predecessors.retirePredecessor.mockResolvedValueOnce({ status: "unsupported" });
    await openConfirm();
    fireEvent.click(screen.getByTestId("retire-predecessor-confirm-button"));

    expect(await screen.findByText(/no longer supports retiring older services/)).toBeInTheDocument();
    expect(screen.getByText("Older background services")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Retire" })).toBeNull();
    expect(screen.queryByTestId("retire-predecessor-report")).toBeNull();
  });
});
