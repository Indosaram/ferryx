import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { VaultDevicesSection } from "./VaultDevicesSection";

const vault = vi.hoisted(() => ({
  listVaultDevices: vi.fn(),
  listVaultDeviceJoins: vi.fn(),
  approveVaultDeviceJoin: vi.fn(),
  removeVaultDevice: vi.fn(),
}));

vi.mock("../../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/vault")>()),
  listVaultDevices: vault.listVaultDevices,
  listVaultDeviceJoins: vault.listVaultDeviceJoins,
  approveVaultDeviceJoin: vault.approveVaultDeviceJoin,
  removeVaultDevice: vault.removeVaultDevice,
}));

const laptop = { deviceId: "dev-laptop", name: "MacBook" };
const join = { deviceId: "dev-phone", name: "iPhone", sasCode: "412-908" };

describe("VaultDevicesSection", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vault.listVaultDevices.mockResolvedValue([laptop]);
    vault.listVaultDeviceJoins.mockResolvedValue([join]);
    vault.approveVaultDeviceJoin.mockResolvedValue({ deviceId: "dev-phone", name: "iPhone" });
    vault.removeVaultDevice.mockResolvedValue({ rotatedItems: [] });
  });
  afterEach(cleanup);

  it("shows the SAS the user has to compare", async () => {
    render(<VaultDevicesSection />);
    expect(await screen.findByTestId("vault-sas-code")).toHaveTextContent("412-908");
  });

  it("formats a raw six-digit SAS as two groups of three", async () => {
    vault.listVaultDeviceJoins.mockResolvedValue([{ ...join, sasCode: "412908" }]);
    render(<VaultDevicesSection />);
    expect(await screen.findByTestId("vault-sas-code")).toHaveTextContent("412-908");
  });

  it("refuses to approve a join until both codes are confirmed and the code is entered", async () => {
    render(<VaultDevicesSection />);
    const approve = await screen.findByTestId("vault-join-approve");
    expect(approve).toBeDisabled();
    fireEvent.click(approve);
    expect(vault.approveVaultDeviceJoin).not.toHaveBeenCalled();

    fireEvent.click(screen.getByTestId("vault-sas-confirm"));
    expect(screen.getByTestId("vault-join-approve")).toBeDisabled();
    fireEvent.change(screen.getByTestId("vault-sas-typed"), { target: { value: "412-908" } });
    await vi.waitFor(() => expect(screen.getByTestId("vault-join-approve")).toBeEnabled());
    fireEvent.click(screen.getByTestId("vault-join-approve"));
    await vi.waitFor(() =>
      expect(vault.approveVaultDeviceJoin).toHaveBeenCalledWith("dev-phone", "412-908"),
    );
  });

  it("sends what the user typed, so a wrong code cannot be approved by echoing the display", async () => {
    render(<VaultDevicesSection />);
    fireEvent.change(await screen.findByTestId("vault-sas-typed"), {
      target: { value: "000-000" },
    });
    fireEvent.click(screen.getByTestId("vault-sas-confirm"));
    const approve = screen.getByTestId("vault-join-approve");
    await vi.waitFor(() => expect(approve).toBeEnabled());
    fireEvent.click(approve);
    await vi.waitFor(() =>
      expect(vault.approveVaultDeviceJoin).toHaveBeenCalledWith("dev-phone", "000-000"),
    );
  });

  it("moves an approved join into the paired list", async () => {
    render(<VaultDevicesSection />);
    fireEvent.change(await screen.findByTestId("vault-sas-typed"), {
      target: { value: "412-908" },
    });
    fireEvent.click(screen.getByTestId("vault-sas-confirm"));
    const approve = screen.getByTestId("vault-join-approve");
    await vi.waitFor(() => expect(approve).toBeEnabled());
    fireEvent.click(approve);
    await vi.waitFor(() => expect(screen.queryByTestId("vault-sas-code")).toBeNull());
    expect(screen.getAllByTestId("vault-device-row")).toHaveLength(2);
  });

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
});
