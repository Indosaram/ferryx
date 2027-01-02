import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { VaultPolicySection } from "./VaultPolicySection";

const vault = vi.hoisted(() => ({
  getVaultPolicy: vi.fn(),
  applyVaultPolicy: vi.fn(),
  getVaultPolicySyncStatus: vi.fn(),
}));

vi.mock("../../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/vault")>()),
  getVaultPolicy: vault.getVaultPolicy,
  applyVaultPolicy: vault.applyVaultPolicy,
  getVaultPolicySyncStatus: vault.getVaultPolicySyncStatus,
}));

describe("VaultPolicySection", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vault.getVaultPolicy.mockResolvedValue({ toml: 'default = "ask"', integrityOk: true });
    vault.applyVaultPolicy.mockResolvedValue({ toml: 'default = "ask"', integrityOk: true });
    vault.getVaultPolicySyncStatus.mockResolvedValue({ status: "synced" });
  });
  afterEach(cleanup);

  it("loads the stored policy into the editor", async () => {
    render(<VaultPolicySection />);
    await vi.waitFor(() => expect(screen.getByTestId("vault-policy-editor")).toHaveValue('default = "ask"'));
    expect(screen.queryByTestId("vault-policy-integrity")).toBeNull();
  });

  it("warns about a store that failed its signature check", async () => {
    vault.getVaultPolicy.mockResolvedValue({ toml: "", integrity: "bad_signature", integrityOk: false });
    render(<VaultPolicySection />);
    const warning = await screen.findByTestId("vault-policy-integrity");
    expect(warning).toHaveTextContent("The stored policy failed its signature check.");
    expect(warning).toHaveTextContent("every request stays on ask");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("bad_signature");
  });

  it("saves the edited policy and confirms it", async () => {
    render(<VaultPolicySection />);
    await vi.waitFor(() => expect(screen.getByTestId("vault-policy-editor")).toHaveValue('default = "ask"'));
    fireEvent.change(screen.getByTestId("vault-policy-editor"), { target: { value: 'default = "allow"' } });
    fireEvent.click(screen.getByTestId("vault-policy-save"));
    await vi.waitFor(() =>
      expect(vault.applyVaultPolicy).toHaveBeenCalledWith('default = "allow"'),
    );
    expect(await screen.findByTestId("vault-policy-saved")).toBeInTheDocument();
  });

  it("surfaces a rejected save with plain text and keeps the edit", async () => {
    vault.applyVaultPolicy.mockRejectedValue({ code: "INVALID_POLICY", message: "schema rejected line 4" });
    render(<VaultPolicySection />);
    await vi.waitFor(() => expect(screen.getByTestId("vault-policy-editor")).toHaveValue('default = "ask"'));
    fireEvent.change(screen.getByTestId("vault-policy-editor"), { target: { value: "broken" } });
    fireEvent.click(screen.getByTestId("vault-policy-save"));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Couldn't save the policy because it has a syntax or rule error.",
    );
    expect(screen.getByTestId("error-detail")).toHaveTextContent("INVALID_POLICY");
    expect(screen.getByTestId("vault-policy-editor")).toHaveValue("broken");
    expect(screen.queryByTestId("vault-policy-saved")).toBeNull();
  });

  it("shows sync status, concurrent stricter-wins merge notice, and refused-signer alert", async () => {
    vault.getVaultPolicySyncStatus.mockResolvedValue({
      status: "refused",
      rev: "rev-merged-1",
      lastMerge: {
        mergedAtMs: Date.now() - 10_000,
        tightenedRules: [
          "claude* / * / tag:prod / exec: action allow -> deny",
          "codex* / * / * / http: ttl 1h -> 5m",
        ],
        peerDeviceId: "dev-studio",
        peerDeviceName: "Studio Mac",
      },
      lastRefusal: {
        code: "POLICY_UNTRUSTED_SIGNER",
        plainMessage: "Refused a policy update signed by a removed or unrecognized device.",
        signerDeviceId: "dev-revoked-99",
        atMs: Date.now() - 2_000,
      },
    });

    render(<VaultPolicySection />);

    expect(await screen.findByTestId("vault-policy-sync-status")).toHaveTextContent("refused");
    const refusal = screen.getByTestId("vault-policy-refusal");
    expect(refusal).toHaveTextContent("removed or unrecognized device");
    expect(refusal).toHaveTextContent("dev-revoked-99");
    expect(refusal).toHaveTextContent("POLICY_UNTRUSTED_SIGNER");

    const merge = screen.getByTestId("vault-policy-merge-notice");
    expect(merge).toHaveTextContent("stricter rules winning");
    expect(merge).toHaveTextContent("Studio Mac");
    const tightened = screen.getByTestId("vault-policy-tightened-rules");
    expect(tightened).toHaveTextContent("claude* / * / tag:prod / exec: action allow -> deny");
    expect(tightened).toHaveTextContent("codex* / * / * / http: ttl 1h -> 5m");
  });
});
