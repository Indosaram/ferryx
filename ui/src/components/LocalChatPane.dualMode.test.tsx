import type { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { LocalChatPane } from "./LocalChatPane";
import type { ComposerHarnessChoices } from "../remote/chat/composer/composerTypes";
import type { TerminalSession } from "../lib/types";

const api = vi.hoisted(() => ({
  identity: vi.fn(),
  stagingTransport: vi.fn(),
  lastDesktopProps: null as null | {
    headerActions?: ReactNode;
    banner?: ReactNode;
    harnessChoices?: ComposerHarnessChoices;
  },
}));

vi.mock("../lib/desktopChatIpc", () => ({
  desktopChatIdentity: api.identity,
  desktopChatIpcTransport: vi.fn(),
  desktopChatFileStagingTransport: api.stagingTransport,
}));

vi.mock("./DesktopChatPane", () => ({
  DesktopChatPane: (props: {
    headerActions?: ReactNode;
    banner?: ReactNode;
    harnessChoices?: ComposerHarnessChoices;
  }) => {
    api.lastDesktopProps = props;
    return (
      <div data-testid="desktop-chat-pane-harness">
        <div data-testid="header-actions-slot">{props.headerActions}</div>
        <div data-testid="banner-slot">{props.banner}</div>
        {props.harnessChoices?.others.map((other) => (
          <button
            key={other.id}
            type="button"
            data-testid={`composer-harness-${other.id}`}
            onClick={() => props.harnessChoices?.onOpen(other.id)}
          >
            {other.label}
          </button>
        ))}
      </div>
    );
  },
}));

const baseSession: TerminalSession = {
  id: "sess-dual",
  cwd: "/repo/.ferryx-worktrees/ws-1/dual-pane",
  worktreePath: "/repo/.ferryx-worktrees/ws-1/dual-pane",
  workspaceId: "ws-1",
  worktree: { wsId: "ws-1", slug: "dual-pane" },
  lifecycle: "working",
  backendSessionId: "be-dual",
  daemonEpoch: "1",
  ownerId: "owner-1",
  agentType: "claude",
  providerSession: { key: "session_id", id: "c18f-uuid-456" },
};

beforeEach(() => {
  api.lastDesktopProps = null;
  api.identity.mockResolvedValue({ hostId: "host", ownerId: "owner", epoch: "2" });
  api.stagingTransport.mockReturnValue({ stage: vi.fn(), cancel: vi.fn(), remove: vi.fn() });
});

afterEach(() => {
  cleanup();
});

describe("LocalChatPane dual-mode controls", () => {
  it("defaults to Terminal PTY, opens mid-thread switch confirmation in Structured mode, and drops to raw terminal with native --resume", async () => {
    const onShowTerminal = vi.fn();
    const onOpenSplitHarness = vi.fn();
    const onMidThreadSwitch = vi.fn();
    const onDropToRawTerminal = vi.fn();

    render(
      <LocalChatPane
        tabId="tab-1"
        leafId="leaf-1"
        active
        visible
        agentType="claude"
        session={baseSession}
        onShowTerminal={onShowTerminal}
        onMidThreadSwitch={onMidThreadSwitch}
        onDropToRawTerminal={onDropToRawTerminal}
        harnessChoices={{
          others: [{ id: "codex", label: "Codex" }],
          onOpen: onOpenSplitHarness,
        }}
        structuredUsage={{ inputTokens: 1200, outputTokens: 300, totalTokens: 1500, costUsd: 0.005 }}
        structuredRecentTurns={[
          { role: "user", text: "Implement dual-mode controls" },
          { role: "assistant", text: "Created PaneExecutionModeControls.tsx" },
        ]}
      />,
    );

    await screen.findByTestId("desktop-chat-pane-harness");

    // 1. Default mode is Terminal PTY (unchanged split behavior for harnessChoices).
    expect(screen.getByTestId("pane-mode-pty")).toHaveAttribute("aria-pressed", "true");
    expect(screen.queryByTestId("pane-drop-to-raw-terminal")).toBeNull();
    fireEvent.click(screen.getByTestId("composer-harness-codex"));
    expect(onOpenSplitHarness).toHaveBeenCalledWith("codex");
    expect(screen.queryByTestId("mid-thread-switch-confirm")).toBeNull();

    // 2. Toggle into Structured mode -> shows usage badge + Drop to raw terminal button.
    fireEvent.click(screen.getByTestId("pane-mode-structured"));
    expect(screen.getByTestId("pane-mode-structured")).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByTestId("pane-structured-usage")).toHaveTextContent("1.5k tok · $0.0050");
    expect(screen.getByTestId("pane-drop-to-raw-terminal")).toBeInTheDocument();

    // 3. One-click Drop to raw terminal returns exact cwd + agent id + native `claude --resume`.
    fireEvent.click(screen.getByTestId("pane-drop-to-raw-terminal"));
    expect(onDropToRawTerminal).toHaveBeenCalledWith(
      expect.objectContaining({
        cwd: "/repo/.ferryx-worktrees/ws-1/dual-pane",
        worktreeSlug: "dual-pane",
        agentId: "claude",
        conversationId: "c18f-uuid-456",
        resumeCommand: ["claude", "--resume", "c18f-uuid-456"],
        nativeResume: true,
      }),
    );
    expect(onShowTerminal).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId("pane-mode-pty")).toHaveAttribute("aria-pressed", "true");

    // 4. Re-enter Structured mode and switch harness mid-thread (Claude -> Codex) via confirmation.
    fireEvent.click(screen.getByTestId("pane-mode-structured"));
    fireEvent.click(screen.getByTestId("composer-harness-codex"));
    expect(screen.getByTestId("mid-thread-switch-confirm")).toBeInTheDocument();
    expect(
      (screen.getByTestId("mid-thread-handoff-summary") as HTMLTextAreaElement).value,
    ).toContain("Implement dual-mode controls");

    fireEvent.change(screen.getByTestId("mid-thread-switch-model-input"), {
      target: { value: "gpt-5.4" },
    });
    fireEvent.click(screen.getByTestId("mid-thread-switch-submit"));

    await waitFor(() => {
      expect(onMidThreadSwitch).toHaveBeenCalledWith(
        expect.objectContaining({
          fromHarness: "claude",
          toHarness: "codex",
          toModel: "gpt-5.4",
          handoffSummary: expect.stringContaining("Handoff from claude to codex"),
        }),
      );
    });
    await waitFor(() => {
      expect(screen.queryByTestId("mid-thread-switch-confirm")).toBeNull();
    });
  });
});
