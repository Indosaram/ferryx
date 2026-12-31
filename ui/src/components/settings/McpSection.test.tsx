import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { MCP_UI_SETTINGS_STORAGE_KEY } from "../../lib/storageKeys";
import type { McpAuditEntry, McpClientSnippets, McpStatus } from "../../lib/tauri";

const mocks = vi.hoisted(() => ({
  getMcpStatus: vi.fn(),
  setMcpEnabled: vi.fn(),
  rotateMcpToken: vi.fn(),
  getMcpClientSnippets: vi.fn(),
  listMcpAudit: vi.fn(),
  clearMcpAudit: vi.fn(),
  copyTextToClipboard: vi.fn(),
}));

vi.mock("../../lib/tauri", () => ({
  getMcpStatus: mocks.getMcpStatus,
  setMcpEnabled: mocks.setMcpEnabled,
  rotateMcpToken: mocks.rotateMcpToken,
  getMcpClientSnippets: mocks.getMcpClientSnippets,
  listMcpAudit: mocks.listMcpAudit,
  clearMcpAudit: mocks.clearMcpAudit,
}));

vi.mock("../../lib/clipboard", () => ({
  copyTextToClipboard: mocks.copyTextToClipboard,
}));

import { McpSection } from "./McpSection";

const OFF_STATUS: McpStatus = {
  enabled: false,
  running: false,
  port: 3847,
  endpointUrl: null,
  tokenMasked: "",
  hasToken: false,
  lastError: null,
};

const RUNNING_STATUS: McpStatus = {
  enabled: true,
  running: true,
  port: 3847,
  endpointUrl: "http://127.0.0.1:3847/mcp",
  tokenMasked: "abcd...wxyz",
  hasToken: true,
  lastError: null,
};

const SNIPPETS: McpClientSnippets = {
  endpointUrl: "http://127.0.0.1:3847/mcp",
  claudeCode: '{"mcpServers":{"ferryx":{"type":"http","url":"http://127.0.0.1:3847/mcp"}}}',
  codex: '[mcp_servers.ferryx]\nurl = "http://127.0.0.1:3847/mcp"\n',
  cursor: '{"mcpServers":{"ferryx":{"url":"http://127.0.0.1:3847/mcp"}}}',
};

const AUDIT_ENTRIES: McpAuditEntry[] = [
  {
    id: "audit-1",
    timestampMs: 1_760_000_000_000,
    clientName: "claude-code",
    toolName: "ferryx_workspace_list",
    argumentsRedacted: { token: "[REDACTED]", workspaceId: "ws-1" },
    outcome: "success",
    durationMs: 12,
  },
];

describe("McpSection", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    window.localStorage.clear();
    mocks.getMcpStatus.mockResolvedValue(OFF_STATUS);
    mocks.setMcpEnabled.mockResolvedValue(RUNNING_STATUS);
    mocks.rotateMcpToken.mockResolvedValue({
      token: "fresh-64-char-token-value",
      endpointUrl: "http://127.0.0.1:3847/mcp",
    });
    mocks.getMcpClientSnippets.mockResolvedValue(SNIPPETS);
    mocks.listMcpAudit.mockResolvedValue(AUDIT_ENTRIES);
    mocks.clearMcpAudit.mockResolvedValue(undefined);
    mocks.copyTextToClipboard.mockResolvedValue(true);
  });

  it("renders default OFF state and toggles server ON", async () => {
    render(<McpSection />);

    expect(await screen.findByText("Off")).toBeTruthy();
    const toggle = screen.getByRole("switch", { name: "Enable built-in MCP server" });
    await waitFor(() => {
      expect(toggle).not.toBeDisabled();
    });
    expect(toggle.getAttribute("aria-checked")).toBe("false");

    fireEvent.click(toggle);

    await waitFor(() => {
      expect(mocks.setMcpEnabled).toHaveBeenCalledWith(true);
    });
    expect(await screen.findByText("Running")).toBeTruthy();
    expect(screen.getByText("http://127.0.0.1:3847/mcp")).toBeTruthy();
  });

  it("shows accessible error alert and keeps switch OFF when enable fails", async () => {
    mocks.setMcpEnabled.mockRejectedValueOnce(new Error("Port already in use"));
    render(<McpSection />);

    const toggle = await screen.findByRole("switch", { name: "Enable built-in MCP server" });
    fireEvent.click(toggle);

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("Couldn't turn on the MCP server.");
    expect(screen.getByTestId("error-detail").textContent).toBe("Port already in use");
    expect(toggle.getAttribute("aria-checked")).toBe("false");
  });

  it("rotates token after confirmation, reveals it once, and copies it", async () => {
    mocks.getMcpStatus.mockResolvedValue(RUNNING_STATUS);
    render(<McpSection />);

    expect(await screen.findByTestId("mcp-token-value")).toBeTruthy();
    expect(screen.getByTestId("mcp-token-value").textContent).toBe("abcd...wxyz");

    fireEvent.click(screen.getByRole("button", { name: "Rotate token" }));
    fireEvent.click(screen.getByRole("button", { name: "Confirm rotate" }));

    await waitFor(() => {
      expect(mocks.rotateMcpToken).toHaveBeenCalledTimes(1);
    });
    expect(screen.getByTestId("mcp-token-value").textContent).toBe("fresh-64-char-token-value");

    fireEvent.click(screen.getByRole("button", { name: "Copy token" }));
    await waitFor(() => {
      expect(mocks.copyTextToClipboard).toHaveBeenCalledWith("fresh-64-char-token-value");
    });
    expect(await screen.findByText("Token copied.")).toBeTruthy();
  });

  it("switches snippet tabs, persists choice, and handles copy failure honestly", async () => {
    mocks.copyTextToClipboard.mockResolvedValueOnce(false);
    render(<McpSection />);

    await screen.findByTestId("mcp-snippet-code");
    expect(screen.getByTestId("mcp-snippet-code").textContent).toContain('"type":"http"');

    fireEvent.click(screen.getByRole("tab", { name: "Codex" }));
    expect(screen.getByTestId("mcp-snippet-code").textContent).toContain("[mcp_servers.ferryx]");
    expect(window.localStorage.getItem(MCP_UI_SETTINGS_STORAGE_KEY)).toBe(JSON.stringify({ snippetTab: "codex" }));

    fireEvent.click(screen.getByRole("button", { name: "Copy snippet" }));
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("Could not copy to clipboard.");
  });

  it("masks the token in every snippet until shown, and copies the full snippet", async () => {
    const header = '"Authorization": "Bearer full-secret-token"';
    mocks.getMcpStatus.mockResolvedValue(RUNNING_STATUS);
    mocks.getMcpClientSnippets.mockResolvedValue({ ...SNIPPETS, claudeCode: header, codex: header, cursor: header });
    render(<McpSection />);

    const showToken = await screen.findByRole("button", { name: "Show token" });
    for (const name of ["Codex", "Cursor", "Claude Code"]) {
      fireEvent.click(screen.getByRole("tab", { name }));
      expect(screen.getByTestId("mcp-snippet-code").textContent).not.toContain("full-secret-token");
    }
    fireEvent.click(screen.getByRole("button", { name: "Copy snippet" }));
    expect(mocks.copyTextToClipboard).toHaveBeenCalledWith(header);

    fireEvent.click(showToken);
    expect(screen.getByTestId("mcp-snippet-code").textContent).toBe(header);
    fireEvent.click(screen.getByRole("button", { name: "Hide token" }));
    expect(screen.getByTestId("mcp-snippet-code").textContent).not.toContain("full-secret-token");
  });

  it("renders redacted audit log entries and clears them", async () => {
    render(<McpSection />);

    expect(await screen.findByText("ferryx_workspace_list")).toBeTruthy();
    expect(screen.getByText(/\[REDACTED\]/)).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "Clear" }));
    await waitFor(() => {
      expect(mocks.clearMcpAudit).toHaveBeenCalledTimes(1);
    });
    expect(await screen.findByText("No MCP tool calls recorded yet.")).toBeTruthy();
  });

  it("shows non-fatal warning and keeps updated status when snippet refresh fails after toggle", async () => {
    mocks.getMcpClientSnippets
      .mockResolvedValueOnce(SNIPPETS)
      .mockRejectedValueOnce(new Error("Snippet refresh failed"));
    render(<McpSection />);

    const toggle = await screen.findByRole("switch", { name: "Enable built-in MCP server" });
    fireEvent.click(toggle);

    expect(await screen.findByText("Running")).toBeTruthy();
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("MCP server updated, but failed to refresh client snippets.");
  });

  it("keeps full token horizontally scrollable and manages inline rotate confirmation focus", async () => {
    mocks.getMcpStatus.mockResolvedValue(RUNNING_STATUS);
    render(<McpSection />);

    const tokenEl = await screen.findByTestId("mcp-token-value");
    expect(tokenEl.className).toContain("overflow-x-auto");
    expect(tokenEl.className).toContain("whitespace-nowrap");
    expect(tokenEl.className).not.toContain("truncate");

    const rotateBtn = screen.getByRole("button", { name: "Rotate token" });
    fireEvent.click(rotateBtn);
    const cancelBtn = screen.getByRole("button", { name: "Cancel" });
    expect(document.activeElement).toBe(cancelBtn);

    fireEvent.click(cancelBtn);
    await waitFor(() => {
      expect(document.activeElement).toBe(screen.getByRole("button", { name: "Rotate token" }));
    });
  });

  it("exposes full redacted audit arguments in title tooltip", async () => {
    render(<McpSection />);

    const argsEl = await screen.findByText(/\[REDACTED\]/);
    expect(argsEl.getAttribute("title")).toBe(JSON.stringify(AUDIT_ENTRIES[0].argumentsRedacted, null, 2));
  });
});
