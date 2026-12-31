import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { REMOVE_MACHINE_CONFIRM_TEXT, type VaultSyncHost, type VaultSyncStatus } from "../../../lib/vault";
import { VaultDevicesSection } from "./VaultDevicesSection";

const vault = vi.hoisted(() => ({
  listVaultDevices: vi.fn(),
  removeVaultDevice: vi.fn(),
  removeSyncedMachine: vi.fn(),
  setVaultAccountSync: vi.fn(),
  getVaultSyncStatus: vi.fn(),
  syncVaultNow: vi.fn(),
  getVaultHolder: vi.fn(),
  setVaultHolder: vi.fn(),
}));

vi.mock("../../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/vault")>()),
  listVaultDevices: vault.listVaultDevices,
  removeVaultDevice: vault.removeVaultDevice,
  removeSyncedMachine: vault.removeSyncedMachine,
  setVaultAccountSync: vault.setVaultAccountSync,
  getVaultSyncStatus: vault.getVaultSyncStatus,
  syncVaultNow: vault.syncVaultNow,
  getVaultHolder: vault.getVaultHolder,
  setVaultHolder: vault.setVaultHolder,
}));

const laptop = { deviceId: "dev-laptop", name: "MacBook" };

const studioHost: VaultSyncHost = {
  hostId: "host-studio",
  displayLabel: "Studio Mac",
  online: true,
  enrolled: true,
  hostDeviceId: "dev-host-studio",
  lastSyncAt: null,
  lastError: null,
};

function host(overrides: Partial<VaultSyncHost> = {}): VaultSyncHost {
  return { ...studioHost, ...overrides };
}

function syncStatus(hosts: Array<Partial<VaultSyncHost>>): VaultSyncStatus {
  return { hosts: hosts.map(host) };
}

describe("VaultDevicesSection", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vault.getVaultHolder.mockResolvedValue({ hostId: null, hosts: [] });
    vault.listVaultDevices.mockResolvedValue([laptop]);
    vault.removeVaultDevice.mockResolvedValue({ rotatedItems: [] });
    vault.removeSyncedMachine.mockResolvedValue({
      targetDeviceId: laptop.deviceId,
      step: "done",
      locallyRevoked: true,
      rotationPending: false,
      recoverySecretChanged: true,
      confirmText: REMOVE_MACHINE_CONFIRM_TEXT,
      rotatedItems: [],
      revokedPrincipals: [],
    });
    vault.setVaultAccountSync.mockResolvedValue({ enabled: true });
    vault.getVaultSyncStatus.mockResolvedValue(syncStatus([{ lastSyncAt: Date.now() - 5_000 }]));
    vault.syncVaultNow.mockResolvedValue({ ok: true });
  });
  afterEach(cleanup);

  it("shows the unified confirmation warning and names the items to rotate when a device is removed", async () => {
    vault.removeSyncedMachine.mockResolvedValue({
      targetDeviceId: laptop.deviceId,
      step: "done",
      locallyRevoked: true,
      rotationPending: false,
      recoverySecretChanged: true,
      confirmText: REMOVE_MACHINE_CONFIRM_TEXT,
      rotatedItems: [
        ["item-1", "OpenAI"],
        ["item-2", "Stripe"],
      ],
      revokedPrincipals: [],
    });
    render(<VaultDevicesSection />);
    fireEvent.click(await screen.findByTestId("vault-device-remove"));
    expect(screen.getByTestId("vault-device-remove-confirm-text")).toHaveTextContent(
      REMOVE_MACHINE_CONFIRM_TEXT,
    );
    expect(vault.removeSyncedMachine).not.toHaveBeenCalled();

    fireEvent.click(screen.getByTestId("vault-device-remove-confirm"));
    const note = await screen.findByTestId("vault-device-note");
    expect(note).toHaveTextContent("Rotate 2 item(s)");
    expect(note).toHaveTextContent("OpenAI, Stripe");
  });

  it("falls back to legacy removeVaultDevice when daemon returns DAEMON_UPGRADE_REQUIRED", async () => {
    vault.removeSyncedMachine.mockRejectedValueOnce({
      code: "DAEMON_UPGRADE_REQUIRED",
      message: "upgrade required",
    });
    vault.removeVaultDevice.mockResolvedValueOnce({
      rotatedItems: [{ id: "item-1", title: "OpenAI" }],
    });
    render(<VaultDevicesSection />);
    fireEvent.click(await screen.findByTestId("vault-device-remove"));
    fireEvent.click(screen.getByTestId("vault-device-remove-confirm"));
    const note = await screen.findByTestId("vault-device-note");
    expect(vault.removeVaultDevice).toHaveBeenCalledWith(laptop.deviceId);
    expect(note).toHaveTextContent("OpenAI");
  });

  it("says plainly that removal stops future decryption when nothing needs rotating", async () => {
    render(<VaultDevicesSection />);
    fireEvent.click(await screen.findByTestId("vault-device-remove"));
    fireEvent.click(screen.getByTestId("vault-device-remove-confirm"));
    expect(await screen.findByTestId("vault-device-note")).toHaveTextContent("cannot decrypt anything written from now on");
  });

  it("shows a plain failure and offers a retry when a build lacks device sync", async () => {
    vault.listVaultDevices.mockRejectedValue({ code: "METHOD_NOT_AVAILABLE", message: "method is not available" });
    render(<VaultDevicesSection />);
    await vi.waitFor(() =>
      expect(screen.getByTestId("vault-devices-unloaded")).toHaveTextContent(
        "This version of Ferryx doesn't support device sync yet.",
      ),
    );
    expect(screen.getByTestId("error-detail")).toHaveTextContent("METHOD_NOT_AVAILABLE");
    expect(screen.getByTestId("vault-devices-retry")).toBeInTheDocument();
  });

  it("reports a plain removal failure and keeps the code in Details", async () => {
    vault.removeSyncedMachine.mockRejectedValue({ code: "BROKER_BUSY", message: "another broker owns the lock" });
    render(<VaultDevicesSection />);
    fireEvent.click(await screen.findByTestId("vault-device-remove"));
    fireEvent.click(screen.getByTestId("vault-device-remove-confirm"));
    expect(await screen.findByRole("alert")).toHaveTextContent("The vault is busy with another operation.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("BROKER_BUSY");
  });

  it("no longer asks the owner to compare a join code", async () => {
    render(<VaultDevicesSection />);
    await screen.findByTestId("vault-device-row");
    expect(screen.queryByTestId("vault-sas-code")).toBeNull();
    expect(screen.queryByTestId("vault-sas-confirm")).toBeNull();
    expect(screen.queryByTestId("vault-join-approve")).toBeNull();
  });

  it("shows a paired host as synced with a relative time", async () => {
    render(<VaultDevicesSection />);
    const state = await screen.findByTestId("vault-sync-host-state");
    expect(state).toHaveTextContent(/^Synced just now$/);
    expect(screen.getByTestId("vault-sync-host")).toHaveAttribute("data-state", "synced");
  });

  it("says an online host that has not enrolled yet is enrolling", async () => {
    vault.getVaultSyncStatus.mockResolvedValue(syncStatus([{ enrolled: false, hostDeviceId: null }]));
    render(<VaultDevicesSection />);
    expect(await screen.findByTestId("vault-sync-host-state")).toHaveTextContent("Enrolling...");
  });

  it("says an unreachable host is offline rather than showing an error", async () => {
    vault.getVaultSyncStatus.mockResolvedValue(syncStatus([{ online: false }]));
    render(<VaultDevicesSection />);
    expect(await screen.findByTestId("vault-sync-host-state")).toHaveTextContent("Offline");
    expect(screen.getByTestId("vault-sync-host")).toHaveAttribute("data-state", "offline");
  });

  it("puts a host error code into plain words the owner can act on", async () => {
    vault.getVaultSyncStatus.mockResolvedValue(syncStatus([{ lastError: "DEVICE_REMOVED" }]));
    render(<VaultDevicesSection />);
    expect(await screen.findByTestId("vault-sync-host-state")).toHaveTextContent(
      "Sync stopped: this vault removed that machine's device.",
    );
  });

  it("maps an unexpected sync code to a plain sentence and keeps the code in Details", async () => {
    vault.getVaultSyncStatus.mockResolvedValue(syncStatus([{ lastError: "RELAY_UNREACHABLE" }]));
    render(<VaultDevicesSection />);
    const state = await screen.findByTestId("vault-sync-host-state");
    expect(state).toHaveTextContent("Couldn't sync with that computer. Couldn't reach the relay.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("RELAY_UNREACHABLE");
  });

  it("says how to get a paired machine when there is none", async () => {
    vault.getVaultSyncStatus.mockResolvedValue(syncStatus([]));
    render(<VaultDevicesSection />);
    expect(await screen.findByTestId("vault-sync-empty")).toHaveTextContent(
      "No paired machines. Pair a machine in Settings > Remote and its vault joins automatically.",
    );
  });

  it("syncs on demand and re-reads the host state afterwards", async () => {
    render(<VaultDevicesSection />);
    await screen.findByTestId("vault-sync-host-state");
    vault.getVaultSyncStatus.mockResolvedValue(syncStatus([{ lastSyncAt: Date.now() - 5_000 }]));

    fireEvent.click(screen.getByTestId("vault-sync-now"));

    await vi.waitFor(() => expect(vault.syncVaultNow).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(vault.getVaultSyncStatus).toHaveBeenCalledTimes(2));
  });

  it("re-reads the host state every 10 seconds while the section is open", async () => {
    // Time is the behavior here: the sync state is polled, not pushed.
    let unmount: () => void = () => undefined;
    vi.useFakeTimers();
    try {
      await act(async () => {
        unmount = render(<VaultDevicesSection />).unmount;
      });
      expect(vault.getVaultSyncStatus).toHaveBeenCalledTimes(1);

      await act(async () => {
        vi.advanceTimersByTime(9_999);
      });
      expect(vault.getVaultSyncStatus).toHaveBeenCalledTimes(1);

      await act(async () => {
        vi.advanceTimersByTime(1);
      });
      expect(vault.getVaultSyncStatus).toHaveBeenCalledTimes(2);
    } finally {
      // Unmount under the fake clock so the section clears its own interval.
      unmount();
      vi.useRealTimers();
    }
  });

  it("reports a plain sync failure and keeps the button usable", async () => {
    vault.syncVaultNow.mockRejectedValue({ code: "VAULT_LOCKED", message: "broker is busy" });
    render(<VaultDevicesSection />);
    fireEvent.click(await screen.findByTestId("vault-sync-now"));
    expect(await screen.findByRole("alert")).toHaveTextContent("The vault is busy with another operation.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("VAULT_LOCKED: broker is busy");
    await vi.waitFor(() => expect(screen.getByTestId("vault-sync-now")).toBeEnabled());
  });

  it("shows a reconnecting spinner instead of an error when sync polling loses touch with the service", async () => {
    vault.getVaultSyncStatus.mockRejectedValue({ code: "DAEMON_UNAVAILABLE", message: "socket closed" });
    render(<VaultDevicesSection />);
    expect(await screen.findByTestId("supervisor-reconnecting")).toHaveTextContent("Reconnecting…");
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("lets agents here use the vault of a paired machine", async () => {
    const hosts = [{ hostId: "host-studio", displayLabel: "Studio Mac", online: true }];
    vault.getVaultHolder.mockResolvedValue({ hostId: null, hosts });
    vault.setVaultHolder.mockResolvedValue({ hostId: "host-studio", hosts });
    render(<VaultDevicesSection />);
    const select = await screen.findByTestId("vault-holder-select");
    expect(select).toHaveValue("");
    fireEvent.change(select, { target: { value: "host-studio" } });
    await vi.waitFor(() => expect(vault.setVaultHolder).toHaveBeenCalledWith("host-studio"));
    await vi.waitFor(() => expect(screen.getByTestId("vault-holder-select")).toHaveValue("host-studio"));
  });

  it("renders per-machine sync health with routes, pending items, plain errors, accountSync toggle, rotationPending, and policy notices", async () => {
    const now = Date.now();
    vault.getVaultSyncStatus.mockResolvedValue({
      hosts: [],
      accountSyncEnabled: true,
      rotationPending: true,
      pendingRotationDeviceId: "dev-old-laptop",
      accountLastSync: now - 10_000,
      accountPendingCount: 3,
      confirmText: REMOVE_MACHINE_CONFIRM_TEXT,
      policySync: {
        status: "refused",
        lastMerge: {
          mergedAtMs: now - 30_000,
          tightenedRules: ["claude* / * / tag:prod / exec: action allow -> deny"],
          peerDeviceId: "dev-linux",
          peerDeviceName: "Linux Workstation",
        },
        lastRefusal: {
          code: "POLICY_UNTRUSTED_SIGNER",
          plainMessage: "Refused a policy update signed by a removed or unrecognized device.",
          signerDeviceId: "dev-old-laptop",
          atMs: now - 5_000,
        },
      },
      devices: [
        {
          deviceId: "dev-studio",
          name: "Studio Mac",
          hostId: "host-studio",
          lastSync: now - 4_000,
          route: "both",
          pendingCount: 0,
          lastError: null,
        },
        {
          deviceId: "dev-linux",
          name: "Linux Workstation",
          lastSync: now - 120_000,
          route: "account",
          pendingCount: 3,
          lastError: null,
        },
        {
          deviceId: "dev-mini",
          name: "Mac Mini",
          hostId: "host-mini",
          lastSync: null,
          route: "direct",
          pendingCount: 2,
          lastError: "TIMEOUT",
          plainError: "Sync timed out waiting for that machine to respond.",
        },
        {
          deviceId: "dev-travel",
          name: "Travel Air",
          lastSync: null,
          route: "none",
          pendingCount: 1,
          lastError: null,
        },
      ],
    });

    render(<VaultDevicesSection />);

    const rows = await screen.findAllByTestId("vault-sync-host");
    expect(rows).toHaveLength(4);

    const routes = screen.getAllByTestId("vault-sync-route").map((el) => el.textContent);
    expect(routes).toEqual(["Direct + Account", "Account", "Direct", "Offline"]);

    const pending = screen.getAllByTestId("vault-sync-pending").map((el) => el.textContent);
    expect(pending).toEqual(["Up to date", "3 pending", "2 pending", "1 pending"]);

    const states = screen.getAllByTestId("vault-sync-host-state").map((el) => el.textContent);
    expect(states[0]).toMatch(/^Synced just now$/);
    expect(states[1]).toMatch(/^Synced 2m ago$/);
    expect(states[2]).toContain("Sync timed out waiting for that machine to respond.");
    expect(states[3]).toBe("Offline");

    // rotationPending warning banner
    expect(screen.getByTestId("vault-rotation-pending")).toHaveTextContent("dev-old-laptop");

    // Policy sync refusal alert & concurrent stricter-merge notice
    expect(screen.getByTestId("vault-sync-policy-refusal")).toHaveTextContent(
      "Refused a policy update signed by a removed or unrecognized device.",
    );
    expect(screen.getByTestId("vault-sync-policy-merge")).toHaveTextContent("stricter rules winning");
    expect(screen.getByTestId("vault-sync-policy-merge")).toHaveTextContent("action allow -> deny");

    // vault.accountSync toggle calls setVaultAccountSync
    const toggle = screen.getByTestId("vault-account-sync-toggle");
    expect(toggle).toHaveAttribute("data-state", "checked");
    fireEvent.click(toggle);
    await vi.waitFor(() => expect(vault.setVaultAccountSync).toHaveBeenCalledWith(false));
  });

  it("uses unified machine removal when accountSyncEnabled is true and reports pending rotation", async () => {
    vault.getVaultSyncStatus.mockResolvedValue({
      hosts: [],
      accountSyncEnabled: true,
      rotationPending: false,
      confirmText: REMOVE_MACHINE_CONFIRM_TEXT,
      devices: [],
    });
    vault.removeSyncedMachine.mockResolvedValueOnce({
      targetDeviceId: laptop.deviceId,
      step: "rotateSyncKey",
      locallyRevoked: true,
      rotationPending: true,
      recoverySecretChanged: false,
      confirmText: REMOVE_MACHINE_CONFIRM_TEXT,
      rotatedItems: [["item-1", "Stripe"]],
      revokedPrincipals: [],
    });

    render(<VaultDevicesSection />);
    await screen.findByTestId("vault-account-sync-toggle");

    fireEvent.click(await screen.findByTestId("vault-device-remove"));
    expect(screen.getByTestId("vault-device-remove-confirm-text")).toHaveTextContent(
      REMOVE_MACHINE_CONFIRM_TEXT,
    );
    fireEvent.click(screen.getByTestId("vault-device-remove-confirm"));

    await vi.waitFor(() =>
      expect(vault.removeSyncedMachine).toHaveBeenCalledWith(laptop.deviceId),
    );
    const note = await screen.findByTestId("vault-device-note");
    expect(note).toHaveTextContent("Rotate 1 item(s)");
    expect(note).toHaveTextContent("Stripe");
    expect(note).toHaveTextContent("key rotation is pending");
  });
});
