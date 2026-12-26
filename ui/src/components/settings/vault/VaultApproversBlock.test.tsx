import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { VaultApproversBlock } from "./VaultApproversBlock";

const vault = vi.hoisted(() => ({
  listVaultApprovers: vi.fn(),
  listVaultApproverRequests: vi.fn(),
  acceptVaultApprover: vi.fn(),
  dismissVaultApprover: vi.fn(),
  removeVaultApprover: vi.fn(),
  onVaultApproverRequests: vi.fn(),
}));

vi.mock("../../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/vault")>()),
  listVaultApprovers: vault.listVaultApprovers,
  listVaultApproverRequests: vault.listVaultApproverRequests,
  acceptVaultApprover: vault.acceptVaultApprover,
  dismissVaultApprover: vault.dismissVaultApprover,
  removeVaultApprover: vault.removeVaultApprover,
  onVaultApproverRequests: vault.onVaultApproverRequests,
}));

describe("VaultApproversBlock", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vault.onVaultApproverRequests.mockResolvedValue(() => undefined);
    vault.listVaultApprovers.mockResolvedValue([]);
    vault.listVaultApproverRequests.mockResolvedValue([]);
    vault.acceptVaultApprover.mockResolvedValue(undefined);
    vault.dismissVaultApprover.mockResolvedValue(undefined);
    vault.removeVaultApprover.mockResolvedValue(undefined);
  });
  afterEach(cleanup);

  it("shows the verification code for a pending phone and accepts it", async () => {
    vault.listVaultApproverRequests.mockResolvedValue([
      { id: "req-1", label: "iPhone 16", code: "482-910" },
    ]);

    render(<VaultApproversBlock />);

    expect(await screen.findByText(/Its screen must show 482-910/)).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("vault-approver-accept"));

    await waitFor(() => expect(vault.acceptVaultApprover).toHaveBeenCalledWith("req-1"));
  });

  it("dismisses a pending phone request", async () => {
    vault.listVaultApproverRequests.mockResolvedValue([
      { id: "req-2", label: "Pixel 9", code: "111-222" },
    ]);

    render(<VaultApproversBlock />);
    const dismiss = await screen.findByRole("button", { name: "Dismiss" });
    fireEvent.click(dismiss);

    await waitFor(() => expect(vault.dismissVaultApprover).toHaveBeenCalledWith("req-2"));
  });

  it("removes an accepted phone", async () => {
    vault.listVaultApprovers.mockResolvedValue([{ id: "ph-1", label: "iPhone 16" }]);

    render(<VaultApproversBlock />);
    const remove = await screen.findByTestId("vault-approver-remove");
    fireEvent.click(remove);

    await waitFor(() => expect(vault.removeVaultApprover).toHaveBeenCalledWith("ph-1"));
  });
});
