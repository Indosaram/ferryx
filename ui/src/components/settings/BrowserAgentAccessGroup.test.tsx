import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { BrowserAgentAccessGroup } from "./BrowserAgentAccessGroup";
import type { BrowserAgentOverview, BrowserMcpRegistration } from "../../lib/browserAgent";

const agent = vi.hoisted(() => ({
  getBrowserAgentOverview: vi.fn(),
  revokeBrowserAgent: vi.fn(),
  setBrowserAgentSettings: vi.fn(),
  onBrowserAgentApprovals: vi.fn(),
  getBrowserMcpRegistrations: vi.fn(),
  setBrowserMcpRegistration: vi.fn(),
}));

vi.mock("../../lib/browserAgent", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/browserAgent")>()),
  ...agent,
}));

const id = "0f8fad5b-d9cb-469f-a165-70867728950e";

function mcpBackend(rows: BrowserMcpRegistration[]) {
  agent.getBrowserMcpRegistrations.mockImplementation(async () => structuredClone(rows));
  agent.setBrowserMcpRegistration.mockImplementation(async (name: string, enabled: boolean) => {
    const row = rows.find((item) => item.agent === name);
    if (row) {
      row.enabled = enabled;
      row.state = enabled ? "enabled" : "disabled";
    }
    return { agent: name, enabled, state: enabled ? "enabled" : "disabled", configPath: "/home/u/.claude.json" };
  });
}

function backend(state: BrowserAgentOverview) {
  if (!agent.getBrowserMcpRegistrations.getMockImplementation()) mcpBackend([]);
  agent.getBrowserAgentOverview.mockImplementation(async () => structuredClone(state));
  agent.revokeBrowserAgent.mockImplementation(async (controllerId: string, origin?: string) => {
    state.controllers = state.controllers.flatMap((controller) => {
      if (controller.id !== controllerId) return [controller];
      if (origin === undefined) return [];
      return [{ ...controller, grants: controller.grants.filter((grant) => grant.origin !== origin) }];
    });
    return true;
  });
  agent.setBrowserAgentSettings.mockImplementation(async (settings: BrowserAgentOverview["settings"]) => {
    state.settings = settings;
  });
  agent.onBrowserAgentApprovals.mockImplementation(async () => () => undefined);
}

describe("BrowserAgentAccessGroup", () => {
  beforeEach(() => vi.resetAllMocks());
  afterEach(cleanup);

  it("lists paired controllers with their sites and revokes one site", async () => {
    backend({
      settings: { requirePairing: true },
      pending: [],
      controllers: [
        {
          id,
          label: "qa-a",
          revoked: false,
          grants: [{ origin: "http://127.0.0.1:18761", scopes: ["read", "interact"], persistent: true }],
        },
        { id: "gone", label: "old", revoked: true, grants: [] },
      ],
    });
    render(<BrowserAgentAccessGroup />);
    expect(await screen.findByText("qa-a")).toBeInTheDocument();
    expect(screen.queryByText("old")).toBeNull();
    expect(screen.getByText(/read pages, click and type, kept/)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Revoke http://127.0.0.1:18761 for qa-a" }));
    await vi.waitFor(() => expect(agent.revokeBrowserAgent).toHaveBeenCalledWith(id, "http://127.0.0.1:18761"));
    expect(await screen.findByText("No sites allowed.")).toBeInTheDocument();
  });

  it("calls out domain and all-sites grants and revokes them by their canonical target", async () => {
    backend({
      settings: { requirePairing: true },
      pending: [],
      controllers: [
        {
          id,
          label: "qa-a",
          revoked: false,
          grants: [
            { origin: "*", breadth: "allSites", scopes: ["read", "eval"], persistent: false },
            { origin: "https://*.example.com:443", breadth: "domain", scopes: ["interact"], persistent: true },
            { origin: "https://docs.test:443", breadth: "exact", scopes: ["read"], persistent: false },
          ],
        },
      ],
    });
    render(<BrowserAgentAccessGroup />);
    const rows = await screen.findAllByTestId("browser-agent-grant");
    expect(rows.map((row) => row.getAttribute("data-risk"))).toEqual(["evalAll", "broad", "normal"]);
    expect(rows[0]).toHaveTextContent(/All sites/);
    expect(rows[0]).toHaveTextContent(/every website/);
    expect(rows[0]).toHaveTextContent(/Can run scripts on every website you open/);
    expect(rows[1]).toHaveTextContent(/Domain/);
    expect(rows[1]).toHaveTextContent(/example\.com and all its subdomains/);
    expect(rows[2]).toHaveTextContent("https://docs.test");
    expect(rows[2]).not.toHaveTextContent(/All sites|Domain/);
    fireEvent.click(screen.getByRole("button", { name: "Revoke every website for qa-a" }));
    await vi.waitFor(() => expect(agent.revokeBrowserAgent).toHaveBeenCalledWith(id, "*"));
    fireEvent.click(await screen.findByRole("button", { name: "Revoke example.com and all its subdomains for qa-a" }));
    await vi.waitFor(() => expect(agent.revokeBrowserAgent).toHaveBeenCalledWith(id, "https://*.example.com:443"));
    await vi.waitFor(() => expect(screen.getAllByTestId("browser-agent-grant")).toHaveLength(1));
  });

  it("registers the browser MCP server for an agent and leaves a user entry alone", async () => {
    mcpBackend([
      { agent: "claude", enabled: false, supported: true, state: "disabled", configPath: "/home/u/.claude.json" },
      { agent: "codex", enabled: false, supported: true, state: "user-modified", configPath: "/home/u/.codex/config.toml" },
      { agent: "cursor", enabled: false, supported: false, state: "disabled" },
    ]);
    backend({ settings: { requirePairing: true }, pending: [], controllers: [] });
    render(<BrowserAgentAccessGroup />);
    const rows = await screen.findAllByTestId("browser-mcp-row");
    expect(rows).toHaveLength(2);
    expect(rows[1]).toHaveTextContent(/left alone/);
    expect(screen.queryByRole("button", { name: "Register browser MCP for codex" })).toBeNull();
    expect(screen.getByTestId("browser-mcp-registration")).toHaveTextContent(/controllers\s+pair/);
    fireEvent.click(screen.getByRole("button", { name: "Register browser MCP for claude" }));
    await vi.waitFor(() => expect(agent.setBrowserMcpRegistration).toHaveBeenCalledWith("claude", true));
    fireEvent.click(await screen.findByRole("button", { name: "Unregister browser MCP for claude" }));
    await vi.waitFor(() => expect(agent.setBrowserMcpRegistration).toHaveBeenCalledWith("claude", false));
  });

  it("removes a browser MCP entry an older build left and still offers to register", async () => {
    mcpBackend([
      { agent: "mhc", enabled: false, supported: true, state: "disabled", legacyConfigPath: "/home/u/.maho/agent/mcp.json" },
    ]);
    backend({ settings: { requirePairing: true }, pending: [], controllers: [] });
    render(<BrowserAgentAccessGroup />);
    fireEvent.click(await screen.findByRole("button", { name: "Remove the old browser MCP entry for mhc" }));
    await vi.waitFor(() => expect(agent.setBrowserMcpRegistration).toHaveBeenCalledWith("mhc", false));
    expect(screen.getByRole("button", { name: "Register browser MCP for mhc" })).toBeInTheDocument();
    // The backend still lists the entry, so its file could not be written.
    expect(await screen.findByRole("alert")).toHaveTextContent("/home/u/.maho/agent/mcp.json");
    expect(screen.getByRole("button", { name: "Remove the old browser MCP entry for mhc" })).toBeInTheDocument();
  });

  it("removes a controller", async () => {
    backend({ settings: { requirePairing: true }, pending: [], controllers: [{ id, label: "qa-a", revoked: false, grants: [] }] });
    render(<BrowserAgentAccessGroup />);
    fireEvent.click(await screen.findByRole("button", { name: "Remove qa-a" }));
    await vi.waitFor(() => expect(agent.revokeBrowserAgent).toHaveBeenCalledWith(id));
    expect(await screen.findByTestId("browser-agent-none")).toBeInTheDocument();
  });

  it("switches the pairing requirement", async () => {
    backend({ settings: { requirePairing: true }, pending: [], controllers: [] });
    render(<BrowserAgentAccessGroup />);
    const toggle = await screen.findByRole("switch", { name: "Require paired agents" });
    await vi.waitFor(() => expect(toggle).toBeEnabled());
    expect(toggle).toHaveAttribute("aria-checked", "true");
    fireEvent.click(toggle);
    await vi.waitFor(() => expect(agent.setBrowserAgentSettings).toHaveBeenCalledWith({ requirePairing: false }));
    await vi.waitFor(() => expect(toggle).toHaveAttribute("aria-checked", "false"));
  });
});
