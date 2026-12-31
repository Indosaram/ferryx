import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { OPEN_SETTINGS_EVENT } from "../../../lib/browserExtensions";
import { desktopChatTargetFor, type DesktopChatIdentity } from "../../../lib/desktopChat";
import { BROWSER_CHAT_SESSION_AGENTS_STORAGE_KEY } from "../../../lib/storageKeys";
import { BROWSER_SESSION_WORKSPACE_ID, type SpawnTerminalResult, type TerminalSessionSummary } from "../../../lib/tauri";
import type { TerminalSession } from "../../../lib/types";
import { referenceDrafts } from "../../../remote/chat/referenceDraft";
import type { BrowserStoreTab } from "../../../state/browserStore";
import type { BrowserAgentActivity } from "./MahoAgentControl";
import { MahoBrowserChatPanel } from "./MahoBrowserChatPanel";

vi.mock("../../TerminalPane", () => ({
  TerminalPane: ({ session }: { session: TerminalSession }) => (
    <div data-testid="browser-chat-terminal-pane" data-session-id={session.id} />
  ),
}));

afterEach(() => {
  cleanup();
  window.localStorage.clear();
});

const sampleTab: BrowserStoreTab = {
  browserId: "tab-openci",
  spaceId: "space-default",
  url: "https://openci.network/docs",
  title: "OpenCI — Free CI beta for GitHub repositories",
  section: "today",
  order: 0,
  lastActiveAt: 1000,
};

function makeActivity(overrides: Partial<BrowserAgentActivity> = {}): BrowserAgentActivity {
  return {
    activeTasks: [],
    pendingApprovals: [],
    controlledBrowserIds: [],
    handoffRequests: [],
    badgeCount: 0,
    errorCode: null,
    busy: false,
    controllers: [],
    controllerLabelFor: () => null,
    controllerIdFor: () => null,
    taskStatusFor: () => "running",
    planeFor: () => "cli",
    receiptFor: () => null,
    stateFor: () => "disconnected",
    takeOver: vi.fn(async () => {}),
    doneHandoff: vi.fn(async () => {}),
    respondToHelp: vi.fn(async () => {}),
    revokeController: vi.fn(async () => {}),
    resolveApproval: vi.fn(async () => {}),
    ...overrides,
  };
}

const mockIdentity: DesktopChatIdentity = { hostId: "local-host", ownerId: "owner-1", epoch: "1" };

describe("MahoBrowserChatPanel", () => {
  it("boots the dedicated ferryx-browser workspace, spawns an agent chat session, and renders the real chat pane", async () => {
    const ensureWorkspace = vi.fn(async () => ({
      workspaceId: BROWSER_SESSION_WORKSPACE_ID,
      cwd: "/app-data/browser-workspace",
    }));
    const listSessions = vi.fn<() => Promise<TerminalSessionSummary[]>>(async () => []);
    const spawnSession = vi.fn(async () => ({
      sessionId: "be-browser-1",
      daemonEpoch: "42",
      session: {
        sessionId: "be-browser-1",
        workspaceId: BROWSER_SESSION_WORKSPACE_ID,
        cwd: "/app-data/browser-workspace",
        cols: 120,
        rows: 36,
        running: true,
      },
    }) as SpawnTerminalResult);

    const renderedChat = vi.fn((args) => (
      <div data-testid="real-worktree-chat" data-workspace-id={args.session.workspaceId} data-backend-id={args.session.backendSessionId}>
        <button type="button" onClick={args.onShowTerminal}>Switch to terminal</button>
      </div>
    ));

    render(
      <MahoBrowserChatPanel
        tab={sampleTab}
        activity={makeActivity()}
        onClose={vi.fn()}
        defaultAgentId="claude"
        ensureWorkspace={ensureWorkspace}
        listSessions={listSessions}
        spawnSession={spawnSession}
        renderChatPane={renderedChat}
      />,
    );

    expect(await screen.findByTestId("real-worktree-chat")).toHaveAttribute("data-workspace-id", BROWSER_SESSION_WORKSPACE_ID);
    expect(screen.getByTestId("real-worktree-chat")).toHaveAttribute("data-backend-id", "be-browser-1");
    expect(ensureWorkspace).toHaveBeenCalledTimes(1);
    expect(spawnSession).toHaveBeenCalledWith(
      expect.objectContaining({
        workspaceId: BROWSER_SESSION_WORKSPACE_ID,
        cwd: "/app-data/browser-workspace",
        startup: expect.objectContaining({ kind: "agentLaunch", command: "claude" }),
      }),
    );

    // Toggling to terminal and back works seamlessly inside the browser chat drawer.
    fireEvent.click(screen.getByRole("button", { name: "Switch to terminal" }));
    expect(screen.getByTestId("browser-chat-terminal-pane")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Back to chat" }));
    expect(screen.getByTestId("real-worktree-chat")).toBeInTheDocument();
  });

  it("reuses an existing running ferryx-browser session without spawning a duplicate", async () => {
    const ensureWorkspace = vi.fn(async () => ({
      workspaceId: BROWSER_SESSION_WORKSPACE_ID,
      cwd: "/app-data/browser-workspace",
    }));
    const listSessions = vi.fn<() => Promise<TerminalSessionSummary[]>>(async () => [
      {
        sessionId: "be-existing-9",
        worktreePath: "/app-data/browser-workspace",
        daemonEpoch: "1",
        running: true,
      },
      {
        sessionId: "be-other-repo",
        worktreePath: "/code/unrelated",
        daemonEpoch: "1",
        running: true,
      },
    ]);
    const spawnSession = vi.fn();

    render(
      <MahoBrowserChatPanel
        tab={sampleTab}
        activity={makeActivity()}
        onClose={vi.fn()}
        ensureWorkspace={ensureWorkspace}
        listSessions={listSessions}
        spawnSession={spawnSession}
        renderChatPane={(args) => (
          <div data-testid="reused-chat" data-backend-id={args.session.backendSessionId} />
        )}
      />,
    );

    expect(await screen.findByTestId("reused-chat")).toHaveAttribute("data-backend-id", "be-existing-9");
    expect(spawnSession).not.toHaveBeenCalled();
  });

  it("delivers pendingPrompt enriched with page context into the worktree chat session", async () => {
    const submitChatMessage = vi.fn<
      (session: TerminalSession, identity: DesktopChatIdentity, text: string) => Promise<void>
    >(async () => {});
    const onHandled = vi.fn();
    const readContext = vi.fn(async () => ({
      browserId: sampleTab.browserId,
      url: sampleTab.url,
      title: sampleTab.title,
      text: "OpenCI documentation body",
      truncated: false,
      selection: "",
    }));

    render(
      <MahoBrowserChatPanel
        tab={sampleTab}
        activity={makeActivity()}
        pendingPrompt={{ id: 1, text: "Explain this CI setup" }}
        onPendingPromptHandled={onHandled}
        onClose={vi.fn()}
        ensureWorkspace={async () => ({
          workspaceId: BROWSER_SESSION_WORKSPACE_ID,
          cwd: "/app-data/browser-workspace",
        })}
        listSessions={async () => [
          {
            sessionId: "be-existing-1",
            worktreePath: "/app-data/browser-workspace",
            daemonEpoch: "1",
            running: true,
          },
        ]}
        readContext={readContext}
        resolveIdentity={async () => mockIdentity}
        submitChatMessage={submitChatMessage}
        renderChatPane={() => <div data-testid="chat-ready" />}
      />,
    );

    await waitFor(() => expect(submitChatMessage).toHaveBeenCalledTimes(1));
    expect(onHandled).toHaveBeenCalledTimes(1);
    const [, , delivered] = submitChatMessage.mock.calls[0]!;
    expect(delivered).toContain("Explain this CI setup");
    expect(delivered).toContain("OpenCI documentation body");
    expect(delivered).toContain("tab-openci");
  });

  it("writes selection prefill into the active session draft and shows Stop while agent controls the tab", async () => {
    const takeOver = vi.fn(async () => {});
    const onPrefillHandled = vi.fn();

    render(
      <MahoBrowserChatPanel
        tab={sampleTab}
        activity={makeActivity({ controlledBrowserIds: [sampleTab.browserId], takeOver })}
        prefill={{ id: 5, text: "Quote this snippet" }}
        onPrefillHandled={onPrefillHandled}
        onClose={vi.fn()}
        ensureWorkspace={async () => ({
          workspaceId: BROWSER_SESSION_WORKSPACE_ID,
          cwd: "/app-data/browser-workspace",
        })}
        listSessions={async () => [
          {
            sessionId: "be-existing-2",
            worktreePath: "/app-data/browser-workspace",
            daemonEpoch: "1",
            running: true,
          },
        ]}
        resolveIdentity={async () => mockIdentity}
        renderChatPane={() => <div data-testid="chat-ready" />}
      />,
    );

    await waitFor(() => expect(onPrefillHandled).toHaveBeenCalledTimes(1));
    const target = desktopChatTargetFor(
      {
        id: "browser-chat:be-existing-2",
        cwd: "/app-data/browser-workspace",
        workspaceId: BROWSER_SESSION_WORKSPACE_ID,
        worktree: null,
        backendSessionId: "be-existing-2",
        lifecycle: "working",
        daemonEpoch: "1",
      },
      mockIdentity,
    );
    expect(target).not.toBeNull();
    const draft = referenceDrafts.read(target!);
    expect(draft.text).toBe("Quote this snippet");

    fireEvent.click(screen.getByRole("button", { name: "Stop agent" }));
    expect(takeOver).toHaveBeenCalledWith(sampleTab.browserId);
  });

  it("surfaces listSessions failure with Retry instead of spawning a duplicate session", async () => {
    const ensureWorkspace = vi.fn(async () => ({
      workspaceId: BROWSER_SESSION_WORKSPACE_ID,
      cwd: "/app-data/browser-workspace",
    }));
    const listSessions = vi.fn<() => Promise<TerminalSessionSummary[]>>(async () => {
      throw new Error("daemon temporarily unavailable");
    });
    const spawnSession = vi.fn();

    render(
      <MahoBrowserChatPanel
        tab={sampleTab}
        activity={makeActivity()}
        onClose={vi.fn()}
        ensureWorkspace={ensureWorkspace}
        listSessions={listSessions}
        spawnSession={spawnSession}
      />,
    );

    const alertBox = await screen.findByTestId("maho-browser-chat-error");
    const alert = screen.getByRole("alert");
    expect(alertBox).toContainElement(alert);
    expect(alert.querySelector(":scope > span")).toHaveTextContent("Couldn't start browser workspace chat.");
    expect(alert.querySelector(":scope > span")).not.toHaveTextContent("daemon temporarily unavailable");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("daemon temporarily unavailable");
    expect(screen.getByTestId("error-detail").closest("details")).not.toHaveAttribute("open");
    expect(screen.getByRole("button", { name: "Retry" })).toBeInTheDocument();
    expect(spawnSession).not.toHaveBeenCalled();
  });

  it("delivers pendingPrompt reliably even when parent re-renders with new inline callbacks", async () => {
    let resolveContext!: (value: {
      browserId: string;
      url: string;
      title: string;
      text: string;
      truncated: boolean;
      selection: string;
    }) => void;
    const readContext = vi.fn(
      () =>
        new Promise<{
          browserId: string;
          url: string;
          title: string;
          text: string;
          truncated: boolean;
          selection: string;
        }>((resolve) => {
          resolveContext = resolve;
        }),
    );
    const submitChatMessage = vi.fn<
      (session: TerminalSession, identity: DesktopChatIdentity, text: string, signal?: AbortSignal) => Promise<void>
    >(async () => {});
    const onHandled = vi.fn();
    const ensureWorkspace = vi.fn(async () => ({
      workspaceId: BROWSER_SESSION_WORKSPACE_ID,
      cwd: "/app-data/browser-workspace",
    }));
    const listSessions = vi.fn<() => Promise<TerminalSessionSummary[]>>(async () => [
      {
        sessionId: "be-rerender-1",
        worktreePath: "/app-data/browser-workspace",
        daemonEpoch: "1",
        running: true,
      },
    ]);
    const prompt = { id: 9, text: "Summarize this page" };

    const { rerender } = render(
      <MahoBrowserChatPanel
        tab={sampleTab}
        activity={makeActivity()}
        pendingPrompt={prompt}
        onPendingPromptHandled={() => onHandled()}
        onClose={vi.fn()}
        ensureWorkspace={ensureWorkspace}
        listSessions={listSessions}
        readContext={readContext}
        resolveIdentity={async () => mockIdentity}
        submitChatMessage={submitChatMessage}
        renderChatPane={() => <div data-testid="chat-ready" />}
      />,
    );

    await waitFor(() => expect(readContext).toHaveBeenCalledTimes(1));

    // Re-render with fresh inline callback identities while context fetch is in flight.
    rerender(
      <MahoBrowserChatPanel
        tab={{ ...sampleTab }}
        activity={makeActivity()}
        pendingPrompt={prompt}
        onPendingPromptHandled={() => onHandled()}
        onClose={vi.fn()}
        ensureWorkspace={ensureWorkspace}
        listSessions={listSessions}
        readContext={readContext}
        resolveIdentity={async () => mockIdentity}
        submitChatMessage={submitChatMessage}
        renderChatPane={() => <div data-testid="chat-ready" />}
      />,
    );

    resolveContext({
      browserId: sampleTab.browserId,
      url: sampleTab.url,
      title: sampleTab.title,
      text: "Body text",
      truncated: false,
      selection: "",
    });

    await waitFor(() => expect(submitChatMessage).toHaveBeenCalledTimes(1));
    expect(onHandled).toHaveBeenCalledTimes(1);
  });

  it("persists spawned session agentType in localStorage across remounts", async () => {
    const ensureWorkspace = vi.fn(async () => ({
      workspaceId: BROWSER_SESSION_WORKSPACE_ID,
      cwd: "/app-data/browser-workspace",
    }));
    const listSessionsFirst = vi.fn<() => Promise<TerminalSessionSummary[]>>(async () => []);
    const spawnSession = vi.fn(async () => ({
      sessionId: "be-codex-77",
      daemonEpoch: "7",
      session: {
        sessionId: "be-codex-77",
        workspaceId: BROWSER_SESSION_WORKSPACE_ID,
        cwd: "/app-data/browser-workspace",
        cols: 120,
        rows: 36,
        running: true,
      },
    }) as SpawnTerminalResult);

    const firstRender = render(
      <MahoBrowserChatPanel
        tab={sampleTab}
        activity={makeActivity()}
        onClose={vi.fn()}
        defaultAgentId="codex"
        ensureWorkspace={ensureWorkspace}
        listSessions={listSessionsFirst}
        spawnSession={spawnSession}
        renderChatPane={(args) => (
          <div data-testid="persisted-chat" data-agent-type={args.agentType ?? ""} />
        )}
      />,
    );

    expect(await screen.findByTestId("persisted-chat")).toHaveAttribute("data-agent-type", "codex");
    const raw = window.localStorage.getItem(BROWSER_CHAT_SESSION_AGENTS_STORAGE_KEY);
    expect(raw ? JSON.parse(raw) : null).toEqual({ "be-codex-77": "codex" });
    firstRender.unmount();

    const listSessionsSecond = vi.fn<() => Promise<TerminalSessionSummary[]>>(async () => [
      {
        sessionId: "be-codex-77",
        worktreePath: "/app-data/browser-workspace",
        daemonEpoch: "7",
        running: true,
      },
    ]);
    const renderChatSecond = vi.fn((args) => (
      <div data-testid="remounted-chat" data-agent-type={args.agentType ?? ""} />
    ));

    render(
      <MahoBrowserChatPanel
        tab={sampleTab}
        activity={makeActivity()}
        onClose={vi.fn()}
        ensureWorkspace={vi.fn(async () => ({
          workspaceId: BROWSER_SESSION_WORKSPACE_ID,
          cwd: "/app-data/browser-workspace",
        }))}
        listSessions={listSessionsSecond}
        spawnSession={vi.fn()}
        renderChatPane={renderChatSecond}
      />,
    );

    expect(await screen.findByTestId("remounted-chat")).toHaveAttribute("data-agent-type", "codex");
    expect(renderChatSecond).toHaveBeenCalledWith(expect.objectContaining({ agentType: "codex" }));
  });

  it("shows empty state with Configure Agents and Retry when 0 chat agents are installed", async () => {
    const detectInstalledAgents = vi.fn(async (targets: Array<{ name: string; command: string }>) =>
      targets.map((target) => ({
        name: target.name,
        command: target.command,
        available: false,
        path: null,
        version: null,
      })),
    );
    const spawnSession = vi.fn();
    const settingsEvents: unknown[] = [];
    const onSettings = (event: Event) => settingsEvents.push((event as CustomEvent).detail);
    window.addEventListener(OPEN_SETTINGS_EVENT, onSettings);

    try {
      render(
        <MahoBrowserChatPanel
          tab={sampleTab}
          activity={makeActivity()}
          onClose={vi.fn()}
          detectInstalledAgents={detectInstalledAgents}
          ensureWorkspace={vi.fn(async () => ({
            workspaceId: BROWSER_SESSION_WORKSPACE_ID,
            cwd: "/app-data/browser-workspace",
          }))}
          listSessions={vi.fn(async () => [])}
          spawnSession={spawnSession}
        />,
      );

      const empty = await screen.findByTestId("maho-browser-chat-no-agents");
      expect(empty).toHaveTextContent("No AI coding agent found");
      expect(spawnSession).not.toHaveBeenCalled();

      fireEvent.click(screen.getByRole("button", { name: "Configure Agents" }));
      expect(settingsEvents).toEqual([{ section: "agents" }]);

      expect(screen.getByRole("button", { name: "Retry" })).toBeInTheDocument();
    } finally {
      window.removeEventListener(OPEN_SETTINGS_EVENT, onSettings);
    }
  });
});
