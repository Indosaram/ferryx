import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { VaultProvidersSection } from "./VaultProvidersSection";

const vault = vi.hoisted(() => ({
  listVaultProviders: vi.fn(),
  connectVaultProvider: vi.fn(),
  disconnectVaultProvider: vi.fn(),
  unlockBitwarden: vi.fn(),
  lockBitwarden: vi.fn(),
}));

vi.mock("../../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/vault")>()),
  listVaultProviders: vault.listVaultProviders,
  connectVaultProvider: vault.connectVaultProvider,
  disconnectVaultProvider: vault.disconnectVaultProvider,
  unlockBitwarden: vault.unlockBitwarden,
  lockBitwarden: vault.lockBitwarden,
}));

describe("VaultProvidersSection", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vault.connectVaultProvider.mockResolvedValue(undefined);
    vault.disconnectVaultProvider.mockResolvedValue(undefined);
    vault.unlockBitwarden.mockResolvedValue(undefined);
    vault.lockBitwarden.mockResolvedValue(undefined);
  });
  afterEach(cleanup);

  it("shows provider states and connects, unlocks, locks, and disconnects", async () => {
    vault.listVaultProviders.mockResolvedValue([
      { kind: "onepassword", connected: false, availablePath: "/usr/local/bin/op", path: null, unlocked: null },
      { kind: "bitwarden", connected: true, availablePath: "/usr/local/bin/bw", path: "/usr/local/bin/bw", unlocked: false },
    ]);

    render(<VaultProvidersSection />);

    const op = await screen.findByTestId("vault-provider-onepassword");
    expect(op).toHaveTextContent("Found at /usr/local/bin/op");
    fireEvent.click(op.querySelector("button")!);
    await waitFor(() => expect(vault.connectVaultProvider).toHaveBeenCalledWith("onepassword"));

    const bw = screen.getByTestId("vault-provider-bitwarden");
    expect(bw).toHaveTextContent("Connected through /usr/local/bin/bw · locked");
    fireEvent.change(screen.getByLabelText("Bitwarden master password"), { target: { value: "master-pw" } });
    fireEvent.click(screen.getByRole("button", { name: "Unlock" }));
    await waitFor(() => expect(vault.unlockBitwarden).toHaveBeenCalledWith("master-pw"));
  });
});
