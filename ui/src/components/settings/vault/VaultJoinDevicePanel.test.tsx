import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { VaultJoinDevicePanel } from "./VaultJoinDevicePanel";

const vault = vi.hoisted(() => ({
  listVaultPairedJoinHosts: vi.fn(),
  beginPairedVaultJoin: vi.fn(),
  confirmPairedVaultJoin: vi.fn(),
  cancelVaultJoin: vi.fn(),
  confirmVaultJoin: vi.fn(),
}));

vi.mock("../../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/vault")>()),
  listVaultPairedJoinHosts: vault.listVaultPairedJoinHosts,
  beginPairedVaultJoin: vault.beginPairedVaultJoin,
  confirmPairedVaultJoin: vault.confirmPairedVaultJoin,
  cancelVaultJoin: vault.cancelVaultJoin,
  confirmVaultJoin: vault.confirmVaultJoin,
}));

/** A value that must never reach the DOM, even if a payload carried it by mistake. */
const LEAKED_BEARER = "fxb_secret_machine_bearer_0123456789";

const host = {
  hostId: "host-studio",
  displayLabel: "Studio Mac",
  generation: "3",
  status: "online",
  relayOrigin: "https://relay.example",
  bearer: LEAKED_BEARER,
  token: LEAKED_BEARER,
};
const parked = { deviceId: "dev-phone", name: "iPhone", sasCode: "412908", hostId: "host-studio" };

const pendingState = { pending: parked, hosts: [host] };
const idleState = { pending: null, hosts: [host] };

function expectNoBearerInDom() {
  const html = document.body.innerHTML;
  expect(html).not.toContain(LEAKED_BEARER);
  expect(html).not.toMatch(/bearer/i);
}

describe("VaultJoinDevicePanel", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vault.listVaultPairedJoinHosts.mockResolvedValue(pendingState);
    vault.beginPairedVaultJoin.mockResolvedValue({ ...parked, bearer: LEAKED_BEARER });
    vault.confirmPairedVaultJoin.mockResolvedValue({
      sasCode: "412908",
      hostDeviceId: "dev-studio",
      pulledItems: 4,
      pushedBatches: 1,
    });
    vault.cancelVaultJoin.mockResolvedValue(undefined);
  });
  afterEach(cleanup);

  it("shows the code this device derived, formatted in two groups", async () => {
    render(<VaultJoinDevicePanel />);
    expect(await screen.findByTestId("vault-join-code")).toHaveTextContent("412-908");
  });

  it("names the device being joined", async () => {
    render(<VaultJoinDevicePanel />);
    expect(await screen.findByTestId("vault-join-pending")).toHaveTextContent("iPhone");
  });

  it("begins a join against the selected paired host and shows the derived code", async () => {
    vault.listVaultPairedJoinHosts.mockResolvedValue(idleState);
    render(<VaultJoinDevicePanel />);
    fireEvent.change(await screen.findByTestId("vault-join-device-name"), { target: { value: "iPhone" } });
    fireEvent.click(screen.getByTestId("vault-join-begin-btn"));
    expect(await screen.findByTestId("vault-join-code")).toHaveTextContent("412-908");
    expect(vault.beginPairedVaultJoin).toHaveBeenCalledWith("host-studio", "iPhone");
    expectNoBearerInDom();
  });

  it("keeps confirm disabled until the codes are confirmed to match and the host code is typed", async () => {
    render(<VaultJoinDevicePanel />);
    const confirm = await screen.findByTestId("vault-join-confirm");
    expect(confirm).toBeDisabled();

    fireEvent.click(screen.getByTestId("vault-join-sas-confirm"));
    expect(confirm).toBeDisabled();

    fireEvent.click(screen.getByTestId("vault-join-sas-confirm"));
    fireEvent.change(screen.getByTestId("vault-join-typed-sas"), { target: { value: "412-908" } });
    expect(confirm).toBeDisabled();

    fireEvent.click(screen.getByTestId("vault-join-sas-confirm"));
    expect(confirm).toBeEnabled();
    expect(vault.confirmPairedVaultJoin).not.toHaveBeenCalled();
  });

  it("confirms in-app through the daemon-proxied op, never the bearer-taking confirm", async () => {
    vault.listVaultPairedJoinHosts.mockResolvedValueOnce(pendingState).mockResolvedValue(idleState);
    render(<VaultJoinDevicePanel />);
    fireEvent.change(await screen.findByTestId("vault-join-typed-sas"), { target: { value: "412-908" } });
    fireEvent.click(screen.getByTestId("vault-join-sas-confirm"));
    fireEvent.click(screen.getByTestId("vault-join-confirm"));

    expect(await screen.findByRole("status")).toHaveTextContent("Joined dev-studio");
    expect(vault.confirmPairedVaultJoin).toHaveBeenCalledWith("host-studio", "412-908");
    expect(vault.confirmVaultJoin).not.toHaveBeenCalled();
    expect(screen.queryByTestId("vault-join-code")).toBeNull();
    expectNoBearerInDom();
  });

  it("never renders a host bearer or token", async () => {
    render(<VaultJoinDevicePanel />);
    await screen.findByTestId("vault-join-pending");
    expectNoBearerInDom();
  });

  it("explains that no paired host is available and offers a refresh", async () => {
    vault.listVaultPairedJoinHosts.mockResolvedValue({ pending: null, hosts: [] });
    render(<VaultJoinDevicePanel />);
    expect(await screen.findByTestId("vault-join-refresh")).toBeInTheDocument();
    expect(screen.queryByTestId("vault-join-begin-btn")).toBeNull();
    expect(screen.queryByTestId("vault-join-code")).toBeNull();
  });

  it("cancels the pending join and returns to the begin state", async () => {
    render(<VaultJoinDevicePanel />);
    fireEvent.click(await screen.findByTestId("vault-join-cancel"));
    expect(await screen.findByTestId("vault-join-begin")).toBeInTheDocument();
    expect(screen.queryByTestId("vault-join-code")).toBeNull();
    expect(vault.cancelVaultJoin).toHaveBeenCalledTimes(1);
    expect(vault.confirmPairedVaultJoin).not.toHaveBeenCalled();
  });

  it("reports a structured failure by its code", async () => {
    vault.listVaultPairedJoinHosts.mockRejectedValue({ code: "BROKER_UNAVAILABLE", message: "not serving" });
    render(<VaultJoinDevicePanel />);
    expect(await screen.findByRole("alert")).toHaveTextContent("BROKER_UNAVAILABLE");
  });
});
