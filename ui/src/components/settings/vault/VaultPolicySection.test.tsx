import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { VaultPolicySection } from "./VaultPolicySection";

const vault = vi.hoisted(() => ({
  getVaultPolicy: vi.fn(),
  applyVaultPolicy: vi.fn(),
}));

vi.mock("../../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/vault")>()),
  getVaultPolicy: vault.getVaultPolicy,
  applyVaultPolicy: vault.applyVaultPolicy,
}));

describe("VaultPolicySection", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vault.getVaultPolicy.mockResolvedValue({ toml: 'default = "ask"', integrityOk: true });
    vault.applyVaultPolicy.mockResolvedValue({ toml: 'default = "ask"', integrityOk: true });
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
    expect(warning).toHaveTextContent("bad_signature");
    expect(warning).toHaveTextContent("every request stays on ask");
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

  it("surfaces a rejected save by its code and keeps the edit", async () => {
    vault.applyVaultPolicy.mockRejectedValue({ code: "INVALID_POLICY", message: "schema rejected line 4" });
    render(<VaultPolicySection />);
    await vi.waitFor(() => expect(screen.getByTestId("vault-policy-editor")).toHaveValue('default = "ask"'));
    fireEvent.change(screen.getByTestId("vault-policy-editor"), { target: { value: "broken" } });
    fireEvent.click(screen.getByTestId("vault-policy-save"));
    expect(await screen.findByRole("alert")).toHaveTextContent("INVALID_POLICY");
    expect(screen.getByTestId("vault-policy-editor")).toHaveValue("broken");
    expect(screen.queryByTestId("vault-policy-saved")).toBeNull();
  });
});
