import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { chatBindingNotice } from "../lib/sessionLifecycle";
import type { LayoutState, TerminalSession } from "../lib/types";
import { normalizeLayout } from "../state/layout";
import type { PaneView } from "../state/paneTree";
import { TerminalSplitView, type RenderChatPane } from "./TerminalSplitView";

const terminalMounts = vi.hoisted(() => ({ count: 0 }));

vi.mock("./TerminalPane", async () => {
  const React = await import("react");
  return {
    TerminalPane: ({ session, active, inputActive }: { session: TerminalSession; active: boolean; inputActive: boolean }) => {
      React.useEffect(() => {
        terminalMounts.count += 1;
      }, []);
      return <div data-testid="terminal-pane" data-session-id={session.id} data-active={String(active)} data-input-active={String(inputActive)} />;
    },
  };
});

afterEach(() => {
  cleanup();
  terminalMounts.count = 0;
  vi.useRealTimers();
});

function agentSession(overrides: Partial<TerminalSession> = {}): TerminalSession {
  return {
    id: "session-1",
    cwd: "/repo",
    worktreePath: "/repo",
    workspaceId: "ws-main",
    worktree: { wsId: "ws-main", slug: "main" },
    backendSessionId: "backend-1",
    lifecycle: "working",
    agentType: "claude",
    ...overrides,
  };
}

function layout(view?: PaneView): LayoutState {
  return {
    tabs: [{ id: "tab-1", label: "Claude", sessionId: "session-1" }],
    activeTabId: "tab-1",
    layoutsByTabId: {
      "tab-1": {
        root: { type: "leaf", leafId: "leaf-1", ...(view ? { view } : {}) },
        activeLeafId: "leaf-1",
        expandedLeafId: null,
        sessionIdsByLeafId: { "leaf-1": "session-1" },
      },
    },
  };
}

const renderChatPane: RenderChatPane = ({ session, onShowTerminal }) => (
  <div data-testid="chat-pane" data-session-id={session.id}>
    <button type="button" onClick={onShowTerminal}>back</button>
  </div>
);

describe("TerminalSplitView pane chat view", () => {
  it("toggles view through onSetPaneView without remounting the terminal", () => {
    const onSetPaneView = vi.fn();
    const sessions = { "session-1": agentSession() };
    const props = { sessions, chatViewAvailable: true, onSetPaneView, renderChatPane };
    const { rerender } = render(<TerminalSplitView layout={layout()} {...props} />);

    expect(screen.queryByTestId("chat-pane")).toBeNull();
    fireEvent.click(screen.getByTestId("pane-view-toggle"));
    expect(onSetPaneView).toHaveBeenCalledWith("tab-1", "leaf-1", "chat");

    rerender(<TerminalSplitView layout={layout("chat")} {...props} />);
    expect(screen.getByTestId("chat-pane")).toBeInTheDocument();
    expect(screen.getByTestId("pane-chat-layer")).not.toHaveClass("pt-5");
    fireEvent.click(screen.getByTestId("pane-view-toggle"));
    expect(onSetPaneView).toHaveBeenLastCalledWith("tab-1", "leaf-1", "terminal");
    expect(screen.getByTestId("terminal-pane")).toHaveAttribute("data-active", "true");
    expect(screen.getByTestId("terminal-pane")).toHaveAttribute("data-input-active", "false");
    expect(screen.getByTestId("pane-terminal-layer")).toHaveClass("invisible");

    fireEvent.click(screen.getByRole("button", { name: "back" }));
    expect(onSetPaneView).toHaveBeenLastCalledWith("tab-1", "leaf-1", "terminal");

    rerender(<TerminalSplitView layout={layout()} {...props} />);
    expect(screen.queryByTestId("chat-pane")).toBeNull();
    expect(terminalMounts.count).toBe(1);
  });

  it("keeps an exited agent pane in chat view and lets it return to the terminal", () => {
    const onSetPaneView = vi.fn();
    render(
      <TerminalSplitView
        layout={layout("chat")}
        sessions={{ "session-1": agentSession({ lifecycle: "exited", backendSessionId: null, lastBackendSessionId: "backend-1" }) }}
        chatViewAvailable
        onSetPaneView={onSetPaneView}
        renderChatPane={renderChatPane}
      />,
    );
    expect(screen.getByTestId("chat-pane")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("pane-view-toggle"));
    expect(onSetPaneView).toHaveBeenCalledWith("tab-1", "leaf-1", "terminal");
  });

  it("forwards the pane's observed agent activity to renderChatPane, and null when there is none", () => {
    const seen: (string | null | undefined)[] = [];
    const props = {
      layout: layout("chat"),
      sessions: { "session-1": agentSession() },
      chatViewAvailable: true,
      renderChatPane: ((args) => {
        seen.push(args.activityState);
        return <div data-testid="chat-pane" />;
      }) satisfies RenderChatPane,
    };
    const { rerender } = render(<TerminalSplitView {...props} />);
    expect(seen[seen.length - 1]).toBeNull();

    for (const state of ["working", "waiting", "done"] as const) {
      rerender(
        <TerminalSplitView {...props} activityBySessionId={{ "session-1": { state, title: "Claude", isAgent: true } }} />,
      );
      expect(seen[seen.length - 1]).toBe(state);
    }
  });

  it.each([
    ["done", "working", "working"],
    ["working", "unread", "done"],
  ] as const)("a pane this device reads as %s, reported %s by its daemon, is %s to the chat", (state, group, expected) => {
    let seen: string | null | undefined;
    render(
      <TerminalSplitView
        layout={layout("chat")}
        sessions={{ "session-1": agentSession() }}
        chatViewAvailable
        renderChatPane={(args) => {
          seen = args.activityState;
          return <div data-testid="chat-pane" />;
        }}
        activityBySessionId={{ "session-1": { state, title: "Maho", isAgent: true, attention: { group } } }}
      />,
    );
    expect(seen).toBe(expected);
  });

  it("forwards workspace/branch/PR metadata and file handlers to renderChatPane", () => {
    const seenArgs: Parameters<RenderChatPane>[0][] = [];
    const onOpenChatFile = vi.fn();
    const onOpenChatExternal = vi.fn();
    const session = agentSession();
    render(
      <TerminalSplitView
        layout={layout("chat")}
        sessions={{ "session-1": session }}
        chatViewAvailable
        chatWorkspaceLabel="ferryx"
        chatBranchName="feat/chat-parity"
        chatPrBadge={{ number: 12, state: "open" }}
        onOpenChatFile={onOpenChatFile}
        onOpenChatExternal={onOpenChatExternal}
        renderChatPane={(args) => {
          seenArgs.push(args);
          return <div data-testid="chat-pane" />;
        }}
      />,
    );
    expect(seenArgs).toHaveLength(1);
    expect(seenArgs[0]).toMatchObject({
      workspaceLabel: "ferryx",
      branchName: "feat/chat-parity",
      prBadge: { number: 12, state: "open" },
      onOpenExternal: onOpenChatExternal,
    });
    seenArgs[0]?.onOpenFile?.("src/main.rs", 42);
    expect(onOpenChatFile).toHaveBeenCalledWith(session, "leaf-1", "src/main.rs", 42);
  });

  it("offers the other installed chat agents, each opening beside the pane", () => {
    const seen: Parameters<RenderChatPane>[0][] = [];
    const onSplitChat = vi.fn();
    const agent = (name: string, available = true) => ({ name, command: name, args: "", available });
    render(
      <TerminalSplitView
        layout={layout("chat")}
        sessions={{ "session-1": agentSession() }}
        chatViewAvailable
        agents={[agent("claude"), agent("codex"), agent("omo", false), agent("aider")]}
        onSplitChat={onSplitChat}
        renderChatPane={(args) => {
          seen.push(args);
          return <div data-testid="chat-pane" />;
        }}
      />,
    );
    const choices = seen[seen.length - 1]?.harnessChoices;
    expect(choices?.others).toEqual([{ id: "codex", label: "Codex" }]);
    choices?.onOpen("codex");
    expect(onSplitChat).toHaveBeenCalledWith("tab-1", "horizontal", expect.objectContaining({ name: "codex" }));
  });

  it("does not offer chat for non-agent panes, gated hosts, or without a chat renderer", () => {
    const onSetPaneView = vi.fn();
    const { rerender } = render(
      <TerminalSplitView
        layout={layout()}
        sessions={{ "session-1": agentSession({ agentType: null }) }}
        chatViewAvailable
        onSetPaneView={onSetPaneView}
        renderChatPane={renderChatPane}
      />,
    );
    expect(screen.queryByTestId("pane-view-toggle")).toBeNull();

    rerender(
      <TerminalSplitView
        layout={layout()}
        sessions={{ "session-1": agentSession() }}
        chatViewAvailable={false}
        onSetPaneView={onSetPaneView}
        renderChatPane={renderChatPane}
      />,
    );
    expect(screen.queryByTestId("pane-view-toggle")).toBeNull();

    rerender(
      <TerminalSplitView
        layout={layout("chat")}
        sessions={{ "session-1": agentSession() }}
        chatViewAvailable
        onSetPaneView={onSetPaneView}
      />,
    );
    expect(screen.queryByTestId("chat-pane")).toBeNull();
    expect(screen.queryByTestId("pane-view-toggle")).toBeNull();
    expect(screen.getByTestId("pane-terminal-layer")).not.toHaveClass("invisible");
  });

  it("renders a persisted chat pane after the disk round trip and layout normalization", () => {
    const persisted = JSON.parse(JSON.stringify(layout("chat"))) as LayoutState;
    const restored = normalizeLayout(persisted);

    render(
      <TerminalSplitView
        layout={restored}
        sessions={{ "session-1": agentSession() }}
        chatViewAvailable
        renderChatPane={renderChatPane}
      />,
    );

    expect(screen.getByTestId("chat-pane")).toHaveAttribute("data-session-id", "session-1");
    expect(screen.getByTestId("pane-terminal-layer")).toHaveClass("invisible");
  });
});

describe("TerminalSplitView remote pane chat binding", () => {
  const pairedWorkspace = `daemon:${"a".repeat(64)}`;
  const remote = { chatViewAvailable: true, chatRemoteProject: true, remoteHostLabel: "Host A", renderChatPane };
  const pairedSession = (overrides: Partial<TerminalSession> = {}) =>
    agentSession({ workspaceId: pairedWorkspace, worktree: { wsId: "remote-project", slug: "main" }, ...overrides });
  const notice = () => screen.queryByTestId("pane-chat-notice");

  it("offers chat on a daemon-proxied pane of a paired project and renders it", () => {
    const onSetPaneView = vi.fn();
    const sessions = { "session-1": pairedSession({ backendSessionId: "daemon-session:x" }) };
    const { rerender } = render(<TerminalSplitView layout={layout()} sessions={sessions} onSetPaneView={onSetPaneView} {...remote} />);

    fireEvent.click(screen.getByTestId("pane-view-toggle"));
    expect(onSetPaneView).toHaveBeenCalledWith("tab-1", "leaf-1", "chat");

    rerender(<TerminalSplitView layout={layout("chat")} sessions={sessions} onSetPaneView={onSetPaneView} {...remote} />);
    expect(screen.getByTestId("chat-pane")).toHaveAttribute("data-session-id", "session-1");
    expect(screen.getByTestId("pane-terminal-layer")).toHaveClass("invisible");
    expect(notice()).toBeNull();
  });

  it.each([
    ["a paired project's non-proxy pane", pairedWorkspace, "backend-1"],
    ["an SSH pane restored onto its old remote helper", "ssh:remote", "ssh-legacy-1"],
  ])("keeps %s on its terminal with its notice", (_label, workspaceId, backendSessionId) => {
    const onSetPaneView = vi.fn();
    const sessions = { "session-1": pairedSession({ workspaceId, backendSessionId }) };
    const { rerender } = render(<TerminalSplitView layout={layout()} sessions={sessions} onSetPaneView={onSetPaneView} {...remote} />);
    expect(screen.queryByTestId("pane-view-toggle")).toBeNull();
    expect(notice()).toBeNull();

    rerender(<TerminalSplitView layout={layout("chat")} sessions={sessions} onSetPaneView={onSetPaneView} {...remote} />);
    expect(screen.queryByTestId("chat-pane")).toBeNull();
    expect(screen.queryByTestId("pane-view-toggle")).toBeNull();
    expect(screen.getByTestId("pane-terminal-layer")).not.toHaveClass("invisible");
    expect(screen.getByTestId("terminal-pane")).toHaveAttribute("data-input-active", "true");
    expect(notice()).toHaveAttribute("data-chat-binding", "legacy");
    expect(notice()).toHaveTextContent(chatBindingNotice("legacy", "Host A"));
    expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "View terminal" }));
    expect(onSetPaneView).toHaveBeenCalledWith("tab-1", "leaf-1", "terminal");
  });

  it.each([null, "standby:session-1"])("shows a pane bound to %s as connecting, then chat once it binds to its daemon", (backendSessionId) => {
    const { rerender } = render(
      <TerminalSplitView layout={layout("chat")} sessions={{ "session-1": pairedSession({ backendSessionId, lifecycle: "starting" }) }} {...remote} />,
    );
    expect(notice()).toHaveAttribute("data-chat-binding", "connecting");
    expect(notice()).toHaveTextContent("Connecting chat to Host A...");
    expect(notice()).not.toHaveTextContent("Reopen this pane");
    expect(screen.queryByTestId("chat-pane")).toBeNull();
    expect(screen.getByTestId("pane-terminal-layer")).not.toHaveClass("invisible");

    rerender(
      <TerminalSplitView layout={layout("chat")} sessions={{ "session-1": pairedSession({ backendSessionId: "daemon-session:x" }) }} {...remote} />,
    );
    expect(notice()).toBeNull();
    expect(screen.getByTestId("chat-pane")).toBeInTheDocument();
    expect(terminalMounts.count).toBe(1);
  });

  it("reports a pane still unbound after 30 seconds and restarts the wait on Retry", () => {
    vi.useFakeTimers();
    const onReconnectAgentSession = vi.fn();
    const sessions = { "session-1": pairedSession({ backendSessionId: null, lifecycle: "starting" }) };
    render(<TerminalSplitView layout={layout("chat")} sessions={sessions} onReconnectAgentSession={onReconnectAgentSession} {...remote} />);

    act(() => { vi.advanceTimersByTime(29_999); });
    expect(notice()).toHaveAttribute("data-chat-binding", "connecting");
    act(() => { vi.advanceTimersByTime(1); });
    expect(notice()).toHaveAttribute("data-chat-binding", "failed");
    expect(notice()).toHaveTextContent("Could not connect chat to Host A.");
    expect(screen.getByTestId("pane-terminal-layer")).not.toHaveClass("invisible");

    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    // A slow pane only gets a fresh wait; nothing failed that a reconnect would restart.
    expect(onReconnectAgentSession).not.toHaveBeenCalled();
    expect(notice()).toHaveAttribute("data-chat-binding", "connecting");
    act(() => { vi.advanceTimersByTime(29_999); });
    expect(notice()).toHaveAttribute("data-chat-binding", "connecting");
    act(() => { vi.advanceTimersByTime(1); });
    expect(notice()).toHaveAttribute("data-chat-binding", "failed");
  });

  it("reports a pane whose spawn failed at once and reconnects it on Retry", () => {
    vi.useFakeTimers();
    const onReconnectAgentSession = vi.fn();
    const sessions = { "session-1": pairedSession({ backendSessionId: null, lifecycle: "exited", backendUnavailableReason: "spawn refused" }) };
    render(<TerminalSplitView layout={layout("chat")} sessions={sessions} onReconnectAgentSession={onReconnectAgentSession} {...remote} />);

    expect(notice()).toHaveAttribute("data-chat-binding", "failed");
    expect(notice()).toHaveTextContent("Could not connect chat to Host A.");
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(onReconnectAgentSession).toHaveBeenCalledWith("session-1");
  });

  it("starts a fresh wait when a bound pane loses its binding after an earlier timeout", () => {
    vi.useFakeTimers();
    const unbound = { "session-1": pairedSession({ backendSessionId: null, lifecycle: "starting" }) };
    const bound = { "session-1": pairedSession({ backendSessionId: "daemon-session:x" }) };
    const { rerender } = render(<TerminalSplitView layout={layout("chat")} sessions={unbound} {...remote} />);
    act(() => { vi.advanceTimersByTime(30_000); });
    expect(notice()).toHaveAttribute("data-chat-binding", "failed");

    rerender(<TerminalSplitView layout={layout("chat")} sessions={bound} {...remote} />);
    expect(screen.getByTestId("chat-pane")).toBeInTheDocument();

    rerender(<TerminalSplitView layout={layout("chat")} sessions={unbound} {...remote} />);
    expect(screen.queryByTestId("chat-pane")).toBeNull();
    expect(notice()).toHaveAttribute("data-chat-binding", "connecting");
    act(() => { vi.advanceTimersByTime(29_999); });
    expect(notice()).toHaveAttribute("data-chat-binding", "connecting");
  });

  it("leaves local panes alone when the project is local", () => {
    render(
      <TerminalSplitView
        layout={layout("chat")}
        sessions={{ "session-1": agentSession({ backendSessionId: null, lifecycle: "starting" }) }}
        chatViewAvailable
        chatRemoteProject={false}
        renderChatPane={renderChatPane}
      />,
    );
    expect(screen.getByTestId("chat-pane")).toBeInTheDocument();
    expect(notice()).toBeNull();
  });
});
