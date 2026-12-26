import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { VaultSyncHost } from "../../../lib/vault";
import { VaultDevicesSection } from "./VaultDevicesSection";

const vault = vi.hoisted(() => ({
  listVaultDevices: vi.fn(),
  removeVaultDevice: vi.fn(),
  getVaultSyncStatus: vi.fn(),
  syncVaultNow: vi.fn(),
  getVaultHolder: vi.fn(),
  setVaultHolder: vi.fn(),
}));

vi.mock("../../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/vault")>()),
  listVaultDevices: vault.listVaultDevices,
  removeVaultDevice: vault.removeVaultDevice,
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

function syncStatus(hosts: Array<Partial<VaultSyncHost>>) {
  return { hosts: hosts.map(host) };
}

describe("VaultDevicesSection", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vault.getVaultHolder.mockResolvedValue({ hostId: null, hosts: [] });
    vault.listVaultDevices.mockResolvedValue([laptop]);
    vault.removeVaultDevice.mockResolvedValue({ rotatedItems: [] });
    vault.getVaultSyncStatus.mockResolvedValue(syncStatus([{ lastSyncAt: Date.now() - 5_000 }]));
    vault.syncVaultNow.mockResolvedValue({ ok: true });
  });
  afterEach(cleanup);

  it("names the items to rotate when a device is removed", async () => {
    vault.removeVaultDevice.mockResolvedValue({
      rotatedItems: [
        { id: "item-1", title: "OpenAI" },
        { id: "item-2", title: "Stripe" },
      ],
    });
    render(<VaultDevicesSection />);
    fireEvent.click(await screen.findByTestId("vault-device-remove"));
    const note = await screen.findByTestId("vault-device-note");
    expect(note).toHaveTextContent("Rotate 2 item(s)");
    expect(note).toHaveTextContent("OpenAI, Stripe");
  });

  it("says plainly that removal stops future decryption when nothing needs rotating", async () => {
    render(<VaultDevicesSection />);
    fireEvent.click(await screen.findByTestId("vault-device-remove"));
    expect(await screen.findByTestId("vault-device-note")).toHaveTextContent("cannot decrypt anything written from now on");
  });

  it("shows the structured failure and offers a retry when a build lacks device sync", async () => {
    vault.listVaultDevices.mockRejectedValue({ code: "METHOD_NOT_AVAILABLE", message: "method is not available" });
    render(<VaultDevicesSection />);
    await vi.waitFor(() =>
      expect(screen.getByTestId("vault-devices-unloaded")).toHaveTextContent("METHOD_NOT_AVAILABLE"),
    );
    expect(screen.getByTestId("vault-devices-retry")).toBeInTheDocument();
  });

  it("reports a removal failure by its structured code", async () => {
    vault.removeVaultDevice.mockRejectedValue({ code: "BROKER_BUSY", message: "another broker owns the lock" });
    render(<VaultDevicesSection />);
    fireEvent.click(await screen.findByTestId("vault-device-remove"));
    expect(await screen.findByRole("alert")).toHaveTextContent("BROKER_BUSY");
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

  it("keeps an unexpected sync code as the code itself", async () => {
    vault.getVaultSyncStatus.mockResolvedValue(syncStatus([{ lastError: "RELAY_UNREACHABLE" }]));
    render(<VaultDevicesSection />);
    expect(await screen.findByTestId("vault-sync-host-state")).toHaveTextContent("RELAY_UNREACHABLE");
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

  it("reports a sync failure by its structured code and keeps the button usable", async () => {
    vault.syncVaultNow.mockRejectedValue({ code: "VAULT_LOCKED", message: "broker is busy" });
    render(<VaultDevicesSection />);
    fireEvent.click(await screen.findByTestId("vault-sync-now"));
    expect(await screen.findByRole("alert")).toHaveTextContent("VAULT_LOCKED: broker is busy");
    await vi.waitFor(() => expect(screen.getByTestId("vault-sync-now")).toBeEnabled());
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
});
