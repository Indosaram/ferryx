import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { VaultGrantsSection } from "./VaultGrantsSection";

const vault = vi.hoisted(() => ({
  listVaultGrants: vi.fn(),
  listVaultSecrets: vi.fn(),
  createVaultGrant: vi.fn(),
  revokeVaultGrant: vi.fn(),
  listVaultApprovers: vi.fn(),
  listVaultApproverRequests: vi.fn(),
  onVaultApproverRequests: vi.fn(),
}));

vi.mock("../../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/vault")>()),
  listVaultGrants: vault.listVaultGrants,
  listVaultSecrets: vault.listVaultSecrets,
  createVaultGrant: vault.createVaultGrant,
  revokeVaultGrant: vault.revokeVaultGrant,
  listVaultApprovers: vault.listVaultApprovers,
  listVaultApproverRequests: vault.listVaultApproverRequests,
  onVaultApproverRequests: vault.onVaultApproverRequests,
}));

describe("VaultGrantsSection", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vault.onVaultApproverRequests.mockResolvedValue(() => undefined);
    vault.listVaultApprovers.mockResolvedValue([]);
    vault.listVaultApproverRequests.mockResolvedValue([]);
    vault.listVaultSecrets.mockResolvedValue([{ id: "item-1", kind: "api_key", title: "OpenAI", tags: [], version: 1 }]);
    vault.listVaultGrants.mockResolvedValue([
      {
        id: "gr-1",
        itemId: "item-1",
        principal: "claude-code",
        purpose: { kind: "http", hostAllow: ["api.openai.com"], headerName: "Authorization" },
        usesLeft: 5,
        expiresAt: 1_800_000_000,
      },
    ]);
    vault.revokeVaultGrant.mockResolvedValue(undefined);
  });
  afterEach(cleanup);

  it("lists active grants and revokes a grant", async () => {
    render(<VaultGrantsSection />);

    expect(await screen.findByTestId("vault-grant-row")).toHaveTextContent("OpenAI");
    fireEvent.click(screen.getByTestId("vault-grant-revoke"));

    await waitFor(() => expect(vault.revokeVaultGrant).toHaveBeenCalledWith("gr-1"));
  });
});
