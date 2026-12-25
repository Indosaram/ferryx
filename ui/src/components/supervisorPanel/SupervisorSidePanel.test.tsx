import { act, cleanup, fireEvent, render, renderHook, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { createSupervisorChatClient } from "../../lib/supervisorChat";
import { createFakeChatTransport } from "../../lib/supervisorChatFake";
import {
  SUPERVISOR_SIDE_PANEL_STORAGE_KEY,
  SupervisorSidePanel,
  useSupervisorSidePanelOpen,
} from "./SupervisorSidePanel";

beforeEach(() => {
  window.localStorage.clear();
});

afterEach(() => {
  cleanup();
  window.localStorage.clear();
  vi.unstubAllGlobals();
});

describe("SupervisorSidePanel", () => {
  it("hydrates safely as closed, then restores ferryx.supervisor.sidePanelOpen on >=1024px desktop", () => {
    window.localStorage.setItem(SUPERVISOR_SIDE_PANEL_STORAGE_KEY, "true");
    vi.stubGlobal(
      "matchMedia",
      vi.fn((query: string) => ({ matches: query.includes("min-width: 1024px") })),
    );

    const { result } = renderHook(() => useSupervisorSidePanelOpen());
    expect(result.current[0]).toBe(true);

    act(() => {
      result.current[1](false);
    });
    expect(result.current[0]).toBe(false);
    expect(window.localStorage.getItem(SUPERVISOR_SIDE_PANEL_STORAGE_KEY)).toBe("false");
  });

  it("renders a push drawer at >=1024px with Activity, Memory, and Harnesses & MCP tabs (including desktop MCP CRUD)", async () => {
    const fake = createFakeChatTransport({ kind: "desktop" });
    fake.state.harnesses = [
      {
        id: "h-claude",
        name: "Claude Code",
        kind: "claude_code",
        command: "claude",
        args: [],
        defaultModel: "claude-opus-5",
        byok: { provider: "anthropic", envVar: "ANTHROPIC_API_KEY", configured: true },
        permissionMode: "supervised",
        enabled: true,
        available: true,
        createdAt: "2026-12-25T00:00:00Z",
        updatedAt: "2026-12-25T00:00:00Z",
      },
    ];
    const client = createSupervisorChatClient(fake);

    render(
      <SupervisorSidePanel
        open
        onOpenChange={vi.fn()}
        client={client}
        containerWidth={1280}
        activityContent={<div data-testid="custom-activity-item">Active work item</div>}
      />,
    );

    const panel = screen.getByTestId("supervisor-details");
    expect(panel).toHaveAttribute("data-layout", "push");
    expect(within(panel).getByTestId("custom-activity-item")).toBeInTheDocument();

    // Switch to Memory tab
    fireEvent.click(within(panel).getByTestId("supervisor-side-panel-tab-memory"));
    expect(await within(panel).findByTestId("synced-memory-drawer")).toBeInTheDocument();

    // Switch to Harnesses & MCP tab and add + delete an MCP server
    fireEvent.click(within(panel).getByTestId("supervisor-side-panel-tab-harnesses"));
    expect(await within(panel).findByTestId("phone-chat-harness")).toHaveTextContent("Claude Code");
    expect(await within(panel).findByTestId("supervisor-mcp-empty")).toBeInTheDocument();

    fireEvent.click(within(panel).getByTestId("supervisor-mcp-add-toggle"));
    const form = within(panel).getByTestId("supervisor-mcp-form");
    fireEvent.change(within(form).getByPlaceholderText("linear"), { target: { value: "linear" } });
    fireEvent.change(within(form).getByPlaceholderText("https://mcp.example.com"), {
      target: { value: "https://mcp.linear.app" },
    });
    fireEvent.click(within(form).getByTestId("supervisor-mcp-submit"));

    const serverRow = await within(panel).findByTestId("supervisor-mcp-server");
    expect(serverRow).toHaveTextContent("linear");
    expect(serverRow).toHaveTextContent("https://mcp.linear.app");

    fireEvent.click(within(serverRow).getByTestId("supervisor-mcp-delete"));
    await waitFor(() => expect(within(panel).queryByTestId("supervisor-mcp-server")).toBeNull());
  });

  it("renders a MobileSheet overlay below 1024px with inert isolation, Escape close, focus restore, and read-only phone MCP view", async () => {
    const fake = createFakeChatTransport({ kind: "phone" });
    fake.state.mcpServers = [
      {
        id: "mcp-1",
        name: "github",
        url: "https://mcp.github.example",
        authScheme: "api_key",
        byokEnvVar: "FERRYX_MCP_GH",
        discoveryUrl: null,
        enabled: true,
        createdAt: "2026-12-25T00:00:00Z",
        updatedAt: "2026-12-25T00:00:00Z",
      },
    ];
    const client = createSupervisorChatClient(fake);
    const onOpenChange = vi.fn();

    const { rerender } = render(
      <div>
        <button type="button" data-testid="trigger">
          Open
        </button>
        <SupervisorSidePanel
          open={false}
          onOpenChange={onOpenChange}
          defaultTab="harnesses"
          client={client}
          containerWidth={768}
        />
      </div>,
    );

    const trigger = screen.getByTestId("trigger");
    trigger.focus();

    rerender(
      <div>
        <button type="button" data-testid="trigger">
          Open
        </button>
        <SupervisorSidePanel
          open={true}
          onOpenChange={onOpenChange}
          defaultTab="harnesses"
          client={client}
          containerWidth={768}
        />
      </div>,
    );

    const sheet = await screen.findByTestId("supervisor-details");
    expect(within(sheet).getByRole("dialog")).toHaveAttribute("aria-modal", "true");
    // Background trigger is isolated with inert while sheet is open.
    expect(trigger).toHaveAttribute("inert");
    // Phone MCP list is strictly read-only (no add/delete buttons, no inputs).
    expect(await within(sheet).findByTestId("supervisor-mcp-server")).toHaveTextContent("github");
    expect(within(sheet).queryByTestId("supervisor-mcp-add-toggle")).toBeNull();
    expect(within(sheet).queryByTestId("supervisor-mcp-delete")).toBeNull();

    // Pressing Escape requests close.
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onOpenChange).toHaveBeenCalledWith(false);

    // Closing removes inert and restores focus to the trigger.
    rerender(
      <div>
        <button type="button" data-testid="trigger">
          Open
        </button>
        <SupervisorSidePanel
          open={false}
          onOpenChange={onOpenChange}
          defaultTab="harnesses"
          client={client}
          containerWidth={768}
        />
      </div>,
    );
    expect(trigger).not.toHaveAttribute("inert");
    expect(document.activeElement).toBe(trigger);
  });
});
