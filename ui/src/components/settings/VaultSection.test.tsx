import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { VaultSection } from "./VaultSection";

const vault = vi.hoisted(() => ({
  listVaultSecrets: vi.fn(),
  getVaultHolder: vi.fn(),
  getVaultPolicy: vi.fn(),
  getVaultAudit: vi.fn(),
  listVaultDevices: vi.fn(),
  getVaultSyncStatus: vi.fn(),
  getVaultMcpRegistrations: vi.fn(),
}));

vi.mock("../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/vault")>()),
  listVaultSecrets: vault.listVaultSecrets,
  getVaultHolder: vault.getVaultHolder,
  getVaultPolicy: vault.getVaultPolicy,
  getVaultAudit: vault.getVaultAudit,
  listVaultDevices: vault.listVaultDevices,
  getVaultSyncStatus: vault.getVaultSyncStatus,
  getVaultMcpRegistrations: vault.getVaultMcpRegistrations,
}));

describe("VaultSection", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vault.listVaultSecrets.mockResolvedValue([]);
    vault.getVaultHolder.mockResolvedValue({ hostId: null, hosts: [] });
    vault.getVaultPolicy.mockResolvedValue({ toml: "", integrityOk: true });
    vault.getVaultAudit.mockResolvedValue([]);
    vault.listVaultDevices.mockResolvedValue([]);
    vault.getVaultSyncStatus.mockResolvedValue({ hosts: [] });
    vault.getVaultMcpRegistrations.mockResolvedValue([]);
  });
  afterEach(cleanup);

  it("offers every vault panel from its own settings section", async () => {
    render(<VaultSection />);
    const tablist = screen.getByRole("tablist", { name: "Vault sections" });
    const labels = Array.from(tablist.querySelectorAll("[role=tab]")).map((tab) => tab.textContent);
    expect(labels).toEqual(["Secrets", "Approvals", "Managers", "Policy", "Audit", "Devices", "Agent MCP"]);
    expect(await screen.findByTestId("vault-secrets-empty")).toBeInTheDocument();
  });

  it("opens on secrets and switches to the chosen panel", async () => {
    render(<VaultSection />);
    expect(await screen.findByTestId("vault-secrets-empty")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("tab", { name: "Agent MCP" }));

    expect(await screen.findByTestId("vault-mcp-section")).toBeInTheDocument();
    expect(screen.queryByTestId("vault-secrets-empty")).toBeNull();
  });

  it("shows the sync block inside the devices panel", async () => {
    render(<VaultSection />);
    fireEvent.click(screen.getByRole("tab", { name: "Devices" }));
    expect(await screen.findByTestId("vault-sync-block")).toBeInTheDocument();
  });

  it("is labelled by its own settings heading", async () => {
    render(<VaultSection />);
    expect((await screen.findAllByRole("heading", { name: "Vault" })).length).toBeGreaterThan(0);
  });
});
