import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { VaultMcpSection } from "./VaultMcpSection";

const vault = vi.hoisted(() => ({
  getVaultMcpRegistrations: vi.fn(),
  installDetectedVaultMcpRegistrations: vi.fn(),
  setVaultMcpRegistration: vi.fn(),
}));

vi.mock("../../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/vault")>()),
  getVaultMcpRegistrations: vault.getVaultMcpRegistrations,
  installDetectedVaultMcpRegistrations: vault.installDetectedVaultMcpRegistrations,
  setVaultMcpRegistration: vault.setVaultMcpRegistration,
}));

describe("VaultMcpSection", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    let rows = [
      { agent: "claude", enabled: false, supported: true },
      { agent: "codex", enabled: true, supported: true },
      { agent: "cursor", enabled: false, supported: false },
    ];
    vault.getVaultMcpRegistrations.mockImplementation(async () => rows);
    vault.setVaultMcpRegistration.mockImplementation(async (agent: string, enabled: boolean) => {
      rows = rows.map((row) => (row.agent === agent ? { ...row, enabled } : row));
      return { agent, enabled, supported: true };
    });
  });
  afterEach(cleanup);

  it("renders only the supported agents as switches", async () => {
    render(<VaultMcpSection />);
    expect(await screen.findAllByTestId("vault-mcp-row")).toHaveLength(3);
    expect(screen.getByTestId("vault-mcp-switch-claude")).toBeInTheDocument();
    expect(screen.getByTestId("vault-mcp-switch-codex")).toBeInTheDocument();
    expect(screen.queryByTestId("vault-mcp-switch-cursor")).toBeNull();
  });

  it("says why an unsupported agent has no control", async () => {
    render(<VaultMcpSection />);
    await screen.findAllByTestId("vault-mcp-row");
    const cursor = screen.getAllByTestId("vault-mcp-row").find((row) => row.textContent?.includes("cursor"));
    expect(cursor).toHaveTextContent("no MCP support");
  });

  it("enables registration for one agent only", async () => {
    render(<VaultMcpSection />);
    fireEvent.click(await screen.findByTestId("vault-mcp-switch-claude"));
    await vi.waitFor(() => expect(vault.setVaultMcpRegistration).toHaveBeenCalledWith("claude", true));
    await vi.waitFor(() => expect(screen.getByTestId("vault-mcp-switch-claude")).toHaveAttribute("data-state", "checked"));
    expect(vault.setVaultMcpRegistration).toHaveBeenCalledTimes(1);
  });

  it("turns a registration off from its on state", async () => {
    render(<VaultMcpSection />);
    fireEvent.click(await screen.findByTestId("vault-mcp-switch-codex"));
    await vi.waitFor(() => expect(vault.setVaultMcpRegistration).toHaveBeenCalledWith("codex", false));
    await vi.waitFor(() => expect(screen.getByTestId("vault-mcp-switch-codex")).toHaveAttribute("data-state", "unchecked"));
  });

  it("offers to remove an entry an older build left while the switch stays off", async () => {
    vault.getVaultMcpRegistrations
      .mockResolvedValueOnce([{ agent: "mhc", enabled: false, supported: true, legacyConfigPath: "/home/u/.maho/agent/mcp.json" }])
      .mockResolvedValue([{ agent: "mhc", enabled: false, supported: true }]);
    render(<VaultMcpSection />);
    const remove = await screen.findByRole("button", { name: "Remove the old mhc entry" });
    expect(screen.getByTestId("vault-mcp-switch-mhc")).toHaveAttribute("data-state", "unchecked");
    expect(screen.getByTestId("vault-mcp-row")).toHaveTextContent("/home/u/.maho/agent/mcp.json");
    fireEvent.click(remove);
    await vi.waitFor(() => expect(vault.setVaultMcpRegistration).toHaveBeenCalledWith("mhc", false));
    await vi.waitFor(() => expect(screen.queryByRole("button", { name: "Remove the old mhc entry" })).toBeNull());
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("keeps the old entry on screen and says so when it could not be removed", async () => {
    vault.getVaultMcpRegistrations.mockResolvedValue([
      { agent: "mhc", enabled: false, supported: true, legacyConfigPath: "/home/u/.maho/agent/mcp.json" },
    ]);
    render(<VaultMcpSection />);
    fireEvent.click(await screen.findByRole("button", { name: "Remove the old mhc entry" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("/home/u/.maho/agent/mcp.json");
    expect(screen.getByRole("button", { name: "Remove the old mhc entry" })).toBeInTheDocument();
  });

  it("reports a plain registration failure and keeps the old state", async () => {
    vault.setVaultMcpRegistration.mockRejectedValue({ code: "CONFIG_UNPARSABLE", message: "claude config is not valid JSON" });
    render(<VaultMcpSection />);
    fireEvent.click(await screen.findByTestId("vault-mcp-switch-claude"));
    expect(await screen.findByRole("alert")).toHaveTextContent("Couldn't read that agent's configuration file.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("CONFIG_UNPARSABLE");
    expect(screen.getByTestId("vault-mcp-switch-claude")).toHaveAttribute("data-state", "unchecked");
  });

  it("shows a plain failure and offers a retry when registration is unavailable", async () => {
    vault.getVaultMcpRegistrations.mockRejectedValue({ code: "METHOD_NOT_AVAILABLE", message: "method is not available" });
    render(<VaultMcpSection />);
    await vi.waitFor(() =>
      expect(screen.getByTestId("vault-mcp-unloaded")).toHaveTextContent(
        "This version of Ferryx doesn't support agent registration yet.",
      ),
    );
    expect(screen.getByTestId("error-detail")).toHaveTextContent("METHOD_NOT_AVAILABLE");
    expect(screen.getByTestId("vault-mcp-retry")).toBeInTheDocument();
  });

  it("installs ferryx-vault for detected agents via the one-button action", async () => {
    vault.installDetectedVaultMcpRegistrations.mockResolvedValue({
      registrations: [
        { agent: "claude", enabled: true, supported: true },
        { agent: "codex", enabled: true, supported: true },
        { agent: "cursor", enabled: false, supported: false },
      ],
      installed: ["claude"],
      alreadyEnabled: ["codex"],
      failed: [],
    });
    render(<VaultMcpSection />);
    fireEvent.click(await screen.findByTestId("vault-mcp-install-detected"));
    await vi.waitFor(() => expect(vault.installDetectedVaultMcpRegistrations).toHaveBeenCalledTimes(1));
    expect(await screen.findByTestId("vault-mcp-notice")).toHaveTextContent("Installed ferryx-vault for: claude.");
    expect(screen.getByTestId("vault-mcp-switch-claude")).toHaveAttribute("data-state", "checked");
  });
});
