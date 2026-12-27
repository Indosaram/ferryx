import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { BrowserSyncGroup } from "./BrowserSyncGroup";

const sync = vi.hoisted(() => ({
  getBrowserSyncStatus: vi.fn(),
  getBrowserSyncDevices: vi.fn(),
  getSyncedDeviceTabs: vi.fn(),
  enableBrowserSync: vi.fn(),
  disableBrowserSync: vi.fn(),
  recoverBrowserSync: vi.fn(),
  resetBrowserSyncKey: vi.fn(),
  getBrowserSyncRecoverySecret: vi.fn(),
  syncBrowserNow: vi.fn(),
  removeBrowserSyncDevice: vi.fn(),
  onBrowserSyncChanged: vi.fn(),
}));

const vault = vi.hoisted(() => ({
  getRemoveMachineConfirmText: vi.fn(),
  removeSyncedMachine: vi.fn(),
}));

vi.mock("../../lib/browserSync", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/browserSync")>()),
  ...sync,
}));

vi.mock("../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/vault")>()),
  ...vault,
}));

const openUrl = vi.hoisted(() => vi.fn());
vi.mock("../../lib/browserExtensions", () => ({ openBrowserUrlInNewTab: openUrl }));
vi.mock("../../lib/clipboard", () => ({ copyTextToClipboard: vi.fn().mockResolvedValue(true) }));

const signedOut = {
  signedIn: false,
  enabled: false,
  hasKey: false,
  accountId: "",
  deviceId: "",
  deviceName: "",
  lastSyncAt: null,
  lastError: null,
};
const enabled = { ...signedOut, signedIn: true, enabled: true, hasKey: true, accountId: "u", deviceId: "dev-a", deviceName: "Laptop", lastSyncAt: 1 };
const meta = {
  accountId: "u",
  keyId: "k",
  cursor: 3,
  usedBytes: 2048,
  recordCount: 3,
  quotaBytes: 64 * 1024 * 1024,
  quotaRecords: 100000,
  devices: [
    { deviceId: "dev-a", name: "Laptop", createdAt: 1, lastSeenAt: 1 },
    { deviceId: "dev-b", name: "Desktop", createdAt: 1, lastSeenAt: 1 },
  ],
};

describe("BrowserSyncGroup", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    sync.onBrowserSyncChanged.mockResolvedValue(() => {});
    sync.getBrowserSyncDevices.mockResolvedValue(meta);
    sync.getSyncedDeviceTabs.mockResolvedValue([]);
    vault.getRemoveMachineConfirmText.mockResolvedValue(
      "Removing this machine revokes its vault and browser sync access, rotates your account sync key, and changes your recovery secret. Any edits the removed machine has not uploaded will be lost.",
    );
  });
  afterEach(cleanup);

  it("asks a signed-out user to sign in first", async () => {
    sync.getBrowserSyncStatus.mockResolvedValue(signedOut);
    render(<BrowserSyncGroup />);
    expect(await screen.findByTestId("sync-signed-out")).toBeInTheDocument();
    expect(screen.queryByTestId("sync-enable")).toBeNull();
  });

  it("turns sync on with the device name and shows the recovery secret once", async () => {
    sync.getBrowserSyncStatus.mockResolvedValueOnce({ ...signedOut, signedIn: true }).mockResolvedValue(enabled);
    sync.enableBrowserSync.mockResolvedValue({ outcome: "created", recoverySecret: "FXS1-ABCDE" });
    render(<BrowserSyncGroup />);
    fireEvent.change(await screen.findByTestId("sync-device-name"), { target: { value: "Laptop" } });
    fireEvent.click(screen.getByTestId("sync-enable"));
    expect(await screen.findByTestId("sync-recovery-secret")).toHaveTextContent("FXS1-ABCDE");
    expect(sync.enableBrowserSync).toHaveBeenCalledWith("Laptop");
    fireEvent.click(screen.getByTestId("sync-secret-done"));
    expect(screen.queryByTestId("sync-recovery-secret")).toBeNull();
  });

  it("lists devices with their open tabs, opens a tab, confirms unified removal, and reports recovery secret change", async () => {
    sync.getBrowserSyncStatus.mockResolvedValue(enabled);
    sync.getSyncedDeviceTabs.mockResolvedValue([
      {
        deviceId: "dev-b",
        deviceName: "Desktop",
        updatedAt: 1,
        spaces: [{ id: "s", name: "Work", color: "#fff", tabs: [{ url: "https://tab.example/", title: "Tab", section: "today" }] }],
      },
    ]);
    vault.removeSyncedMachine.mockResolvedValue({
      targetDeviceId: "dev-b",
      step: "done",
      rotationPending: false,
      recoverySecretChanged: true,
      rotatedItems: [],
      revokedPrincipals: [],
      confirmText: "confirm",
    });
    render(<BrowserSyncGroup />);
    expect(await screen.findAllByTestId("sync-device")).toHaveLength(2);
    expect(screen.getAllByTestId("sync-device-remove")).toHaveLength(1);
    fireEvent.click(screen.getByTestId("sync-remote-tab"));
    expect(openUrl).toHaveBeenCalledWith("https://tab.example/");
    fireEvent.click(screen.getByTestId("sync-device-remove"));
    expect(vault.removeSyncedMachine).not.toHaveBeenCalled();
    expect(await screen.findByTestId("sync-device-remove-confirm-text")).toHaveTextContent(
      /not uploaded will be lost/i,
    );
    fireEvent.click(screen.getByTestId("sync-device-remove-confirm"));
    await vi.waitFor(() => expect(vault.removeSyncedMachine).toHaveBeenCalledWith("dev-b"));
    expect(await screen.findByTestId("sync-removal-notice")).toHaveTextContent(/recovery secret changed/i);
  });

  it("shows pending key rotation notice when unified removal finishes offline", async () => {
    sync.getBrowserSyncStatus.mockResolvedValue(enabled);
    vault.removeSyncedMachine.mockResolvedValue({
      targetDeviceId: "dev-b",
      step: "rotateSyncKey",
      rotationPending: true,
      recoverySecretChanged: false,
      rotatedItems: [],
      revokedPrincipals: [],
      confirmText: "confirm",
    });
    render(<BrowserSyncGroup />);
    fireEvent.click(await screen.findByTestId("sync-device-remove"));
    fireEvent.click(await screen.findByTestId("sync-device-remove-confirm"));
    await vi.waitFor(() => expect(vault.removeSyncedMachine).toHaveBeenCalledWith("dev-b"));
    expect(await screen.findByTestId("sync-removal-notice")).toHaveTextContent(/rotation is still pending/i);
  });

  it("offers the recovery secret when this device has no key and explains a bad secret", async () => {
    sync.getBrowserSyncStatus.mockResolvedValue({ ...enabled, hasKey: false });
    sync.recoverBrowserSync.mockRejectedValue({ code: "SYNC_RECOVERY_MISMATCH", message: "mismatch" });
    render(<BrowserSyncGroup />);
    fireEvent.change(await screen.findByTestId("sync-secret-input"), { target: { value: "FXS1-OLD" } });
    fireEvent.click(screen.getByTestId("sync-recover"));
    expect(await screen.findByTestId("sync-error")).toHaveTextContent(/older or different sync key/);
    expect(sync.recoverBrowserSync).toHaveBeenCalledWith("FXS1-OLD");
    expect(screen.getByTestId("sync-now")).toBeDisabled();
  });

  it("turns sync off only after confirming, optionally deleting server data", async () => {
    sync.getBrowserSyncStatus.mockResolvedValue(enabled);
    sync.disableBrowserSync.mockResolvedValue(undefined);
    render(<BrowserSyncGroup />);
    fireEvent.click(await screen.findByTestId("sync-disable"));
    expect(sync.disableBrowserSync).not.toHaveBeenCalled();
    fireEvent.click(screen.getByTestId("sync-delete-server-data"));
    fireEvent.click(screen.getByTestId("sync-confirm-yes"));
    await vi.waitFor(() => expect(sync.disableBrowserSync).toHaveBeenCalledWith(true));
  });

  it("shows the last sync error in plain words", async () => {
    sync.getBrowserSyncStatus.mockResolvedValue({ ...enabled, lastError: { code: "SYNC_QUOTA_EXCEEDED", message: "full", at: 1 } });
    render(<BrowserSyncGroup />);
    expect(await screen.findByText(/storage for this account is full/)).toBeInTheDocument();
  });

  it("shows recovery secret input when daemon reports needsKey before enabling", async () => {
    sync.getBrowserSyncStatus.mockResolvedValue({
      ...signedOut,
      signedIn: true,
      enabled: false,
      hasKey: false,
      state: "needsKey",
    });
    sync.recoverBrowserSync.mockResolvedValue(undefined);
    render(<BrowserSyncGroup />);
    fireEvent.change(await screen.findByTestId("sync-secret-input"), { target: { value: "FXS1-AUTOJOIN" } });
    fireEvent.click(screen.getByTestId("sync-recover"));
    await vi.waitFor(() => expect(sync.recoverBrowserSync).toHaveBeenCalledWith("FXS1-AUTOJOIN"));
  });

  it("surfaces accountMismatch state and lets the user switch sync to the current account or turn off sync", async () => {
    sync.getBrowserSyncStatus.mockResolvedValue({
      ...enabled,
      state: "accountMismatch",
      previousAccountId: "old-acct",
    });
    sync.enableBrowserSync.mockResolvedValue({ outcome: "created", recoverySecret: "FXS1-SWITCHED" });
    sync.disableBrowserSync.mockResolvedValue(undefined);
    render(<BrowserSyncGroup />);
    expect(await screen.findByTestId("sync-account-mismatch")).toHaveTextContent(/different account/);
    fireEvent.click(screen.getByTestId("sync-adopt-account"));
    await vi.waitFor(() => expect(sync.enableBrowserSync).toHaveBeenCalledWith("Laptop", true));
    expect(await screen.findByTestId("sync-recovery-secret")).toHaveTextContent("FXS1-SWITCHED");
    fireEvent.click(screen.getByTestId("sync-disconnect-account"));
    await vi.waitFor(() => expect(sync.disableBrowserSync).toHaveBeenCalledWith(false));
  });

  it("surfaces pausedOldApp state and disables Sync now", async () => {
    sync.getBrowserSyncStatus.mockResolvedValue({
      ...enabled,
      state: "pausedOldApp",
      pausedByOldApp: true,
    });
    render(<BrowserSyncGroup />);
    expect(await screen.findByTestId("sync-paused-old-app")).toHaveTextContent(/older Ferryx app/);
    expect(screen.getByTestId("sync-now")).toBeDisabled();
  });

  it("falls back to removeBrowserSyncDevice when an older daemon returns DAEMON_UPGRADE_REQUIRED", async () => {
    sync.getBrowserSyncStatus.mockResolvedValue(enabled);
    vault.removeSyncedMachine.mockRejectedValueOnce({ code: "DAEMON_UPGRADE_REQUIRED", message: "upgrade" });
    sync.removeBrowserSyncDevice.mockResolvedValueOnce(undefined);
    render(<BrowserSyncGroup />);
    fireEvent.click(await screen.findByTestId("sync-device-remove"));
    fireEvent.click(screen.getByTestId("sync-device-remove-confirm"));
    await vi.waitFor(() => expect(sync.removeBrowserSyncDevice).toHaveBeenCalledWith("dev-b"));
  });
});
