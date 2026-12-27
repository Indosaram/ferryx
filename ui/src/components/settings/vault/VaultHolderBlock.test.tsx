import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { VaultHolderBlock } from "./VaultHolderBlock";

const vault = vi.hoisted(() => ({
  getVaultHolder: vi.fn(),
  setVaultHolder: vi.fn(),
}));

vi.mock("../../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/vault")>()),
  getVaultHolder: vault.getVaultHolder,
  setVaultHolder: vault.setVaultHolder,
}));

describe("VaultHolderBlock", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vault.getVaultHolder.mockResolvedValue({
      hostId: null,
      hosts: [{ hostId: "host-studio", displayLabel: "Studio Mac", online: true }],
    });
    vault.setVaultHolder.mockImplementation(async (hostId: string | null) => ({
      hostId,
      hosts: [{ hostId: "host-studio", displayLabel: "Studio Mac", online: true }],
    }));
  });
  afterEach(cleanup);

  it("chooses a paired machine and clears it back to this machine", async () => {
    render(<VaultHolderBlock />);

    const select = await screen.findByTestId("vault-holder-select");
    fireEvent.change(select, { target: { value: "host-studio" } });

    await waitFor(() => expect(vault.setVaultHolder).toHaveBeenCalledWith("host-studio"));

    fireEvent.change(select, { target: { value: "" } });

    await waitFor(() => expect(vault.setVaultHolder).toHaveBeenCalledWith(null));
  });
});
