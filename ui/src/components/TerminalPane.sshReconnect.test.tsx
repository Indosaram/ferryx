import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { useReducer } from "react";
import { replaceExitedShellSession, clearShellReplacementInflightForTests } from "../lib/shellReplacement";
import { TERMINAL_UNCONFIRMED } from "../lib/recoveryReasonCopy";
import type { TerminalSession } from "../lib/types";
import { workspaceReducer, type WorkspaceState } from "../state/workspaceStore";
import { PANE_RECONNECT_RETRY_DELAYS_MS, TerminalPane } from "./TerminalPane";

vi.mock("./NativeTerminalPane", () => ({
  NativeTerminalPane: ({ session }: { session: TerminalSession }) => (
    <div data-testid="native-terminal" data-backend-id={session.backendSessionId} />
  ),
}));
vi.mock("./dag/DagPaneBadge", () => ({ DagPaneBadge: () => null }));

function connectedWorkspace(): WorkspaceState {
  return {
    workspaceId: "ssh:host-one:project",
    worktrees: [],
    activeWorktreePath: "/srv/project",
    sessions: {
      pane: {
        id: "pane",
        workspaceId: "ssh:host-one:project",
        cwd: "/srv/project",
        worktreePath: "/srv/project",
        worktree: null,
        backendSessionId: "stable-backend",
        lifecycle: "running",
        remoteConnectionState: "connected",
        remoteGeneration: 1,
        agentType: "claude",
        agentSessionId: "remote-agent-session",
        providerSession: { key: "session_id", id: "remote-agent-session" },
        daemonEpoch: "epoch-1",
        lastOutputSequence: "44",
      },
    },
    layout: {
      tabs: [{ id: "tab", sessionId: "pane", label: "SSH" }],
      activeTabId: "tab",
      primaryTabId: "tab",
      secondaryTabId: null,
      split: "none",
      layoutsByTabId: {
        tab: {
          root: { type: "leaf", leafId: "leaf" },
          activeLeafId: "leaf",
          expandedLeafId: null,
          sessionIdsByLeafId: { leaf: "pane" },
        },
      },
    },
    activityBySessionId: {
      pane: { state: "working", title: "Claude", isAgent: true, agentType: "claude" },
    },
  };
}

afterEach(() => {
  cleanup();
  clearShellReplacementInflightForTests();
});

describe("SSH reconnect after daemon exit", () => {
  it("does not replace an SSH process through the exited-shell path", async () => {
    const connected = connectedWorkspace();
    const state = workspaceReducer(connected, {
      type: "SESSION_LIFECYCLE",
      backendSessionId: "stable-backend",
      lifecycle: "exited",
    });
    const spawn = vi.fn();
    const dispatch = vi.fn();

    const result = await replaceExitedShellSession("pane", {
      getSessions: () => state.sessions,
      dispatch,
      spawn,
      createRequestId: () => "ssh-retry",
    }).then(() => ({ rejected: false }), () => ({ rejected: true }));

    expect(spawn).not.toHaveBeenCalled();
    expect(dispatch).not.toHaveBeenCalled();
    expect(result.rejected).toBe(true);
    expect(state.layout).toBe(connected.layout);
  });

  it.each([null, { key: "session_id", id: "remote-provider" } as const])(
    "auto-retries SSH reconnect with capped backoff and no Reconnect button independently of provider reference %j",
    async (providerSession) => {
      vi.useFakeTimers();
      try {
        // Given: a disconnected SSH pane, whether or not the remote agent supplied a reference.
        const session: TerminalSession = {
          ...connectedWorkspace().sessions.pane,
          remoteConnectionState: "disconnected",
          providerSession,
        };
        const completion = new EventTarget();
        const pending = new Promise<void>((resolve) => {
          completion.addEventListener("complete", () => resolve(), { once: true });
        });
        const onAutoReconnect = vi.fn().mockImplementationOnce(() => pending).mockResolvedValue(undefined);
        const onReconnect = vi.fn();
        const onOpenNewShell = vi.fn();
        render(
          <TerminalPane
            session={session}
            active
            onAutoReconnect={onAutoReconnect}
            onReconnect={onReconnect}
            onOpenNewShell={onOpenNewShell}
          />,
        );

        // Then: only Reconnecting... is shown with no Reconnect button.
        expect(screen.getByRole("region")).toHaveTextContent("Reconnecting...");
        expect(screen.queryByRole("button", { name: "Reconnect" })).toBeNull();

        // When: the first backoff elapses, only the auto-reconnect reattachment path runs once.
        await act(async () => {
          await vi.advanceTimersByTimeAsync(PANE_RECONNECT_RETRY_DELAYS_MS[0]);
        });
        expect(onAutoReconnect).toHaveBeenCalledExactlyOnceWith("pane");
        expect(onReconnect).not.toHaveBeenCalled();
        expect(onOpenNewShell).not.toHaveBeenCalled();

        await act(async () => {
          completion.dispatchEvent(new Event("complete"));
          await pending;
        });

        // Next retry waits for the second capped-backoff delay.
        await act(async () => {
          await vi.advanceTimersByTimeAsync(PANE_RECONNECT_RETRY_DELAYS_MS[1]);
        });
        expect(onAutoReconnect).toHaveBeenCalledTimes(2);
        expect(onReconnect).not.toHaveBeenCalled();
        expect(onOpenNewShell).not.toHaveBeenCalled();
      } finally {
        vi.useRealTimers();
      }
    },
  );

  it("shows reconnecting state and auto-recovers without button activation", () => {
    // Given: an SSH session in automatic reconnecting state.
    const reconnectingSession: TerminalSession = {
      ...connectedWorkspace().sessions.pane,
      remoteConnectionState: "reconnecting",
    };
    const { rerender } = render(<TerminalPane session={reconnectingSession} active />);

    // Then: overlay is visible with spinner and title, without requiring button activation.
    expect(screen.getByRole("region")).toHaveTextContent("Reconnecting...");
    expect(screen.queryByRole("button", { name: "Reconnect" })).toBeNull();

    // When: reconnection succeeds and remote state transitions back to connected.
    const recoveredSession: TerminalSession = {
      ...reconnectingSession,
      remoteConnectionState: "connected",
    };
    rerender(<TerminalPane session={recoveredSession} active />);

    // Then: overlay disappears automatically.
    expect(screen.queryByTestId("terminal-pane-overlay")).toBeNull();
    expect(screen.getByTestId("native-terminal")).toHaveAttribute("data-backend-id", "stable-backend");
  });

  it("keeps retrying a disconnected SSH pane silently after a failed attempt until it reconnects", async () => {
    vi.useFakeTimers();
    try {
      // Given: reconnecting fails with a structured error, then succeeds.
      const failure = { code: "IO_ERROR", message: "SSH host is unreachable", details: {} };
      let shouldFail = true;

      function Harness() {
        const [state, dispatch] = useReducer(workspaceReducer, {
          ...connectedWorkspace(),
          sessions: {
            pane: {
              ...connectedWorkspace().sessions.pane,
              remoteConnectionState: "disconnected",
            },
          },
        });

        const handleReconnect = async (_sessionId: string) => {
          if (shouldFail) {
            shouldFail = false;
            throw failure;
          }
          dispatch({
            type: "SESSION_REMOTE_STATUS",
            status: {
              sessionId: "stable-backend",
              state: "connected",
              generation: 2,
              failure: null,
              replayGap: null,
            },
          });
        };

        return <TerminalPane session={state.sessions.pane} active onAutoReconnect={handleReconnect} />;
      }

      render(<Harness />);

      // When: first auto-retry fails.
      await act(async () => {
        await vi.advanceTimersByTimeAsync(PANE_RECONNECT_RETRY_DELAYS_MS[0]);
      });

      // Then: raw error text is never shown, Reconnecting... remains, and no Reconnect button is shown.
      expect(screen.queryByRole("alert")).toBeNull();
      expect(screen.queryByText(failure.message)).toBeNull();
      expect(screen.getByRole("region")).toHaveTextContent("Reconnecting...");
      expect(screen.queryByRole("button", { name: "Reconnect" })).toBeNull();

      // When: second auto-retry runs on capped backoff.
      await act(async () => {
        await vi.advanceTimersByTimeAsync(PANE_RECONNECT_RETRY_DELAYS_MS[1]);
      });

      // Then: reattachment succeeds and overlay disappears without minting a replacement backend.
      expect(screen.queryByTestId("terminal-pane-overlay")).toBeNull();
      expect(screen.getByTestId("native-terminal")).toHaveAttribute("data-backend-id", "stable-backend");
    } finally {
      vi.useRealTimers();
    }
  });

  it("never calls onReconnect or onOpenNewShell from the automatic reconnect timer", async () => {
    vi.useFakeTimers();
    try {
      const disconnectedSession: TerminalSession = {
        ...connectedWorkspace().sessions.pane,
        remoteConnectionState: "disconnected",
      };
      const onReconnect = vi.fn().mockResolvedValue(undefined);
      const onOpenNewShell = vi.fn().mockResolvedValue(undefined);

      const { rerender } = render(
        <TerminalPane
          session={disconnectedSession}
          active
          onReconnect={onReconnect}
          onOpenNewShell={onOpenNewShell}
        />,
      );

      await act(async () => {
        await vi.advanceTimersByTimeAsync(PANE_RECONNECT_RETRY_DELAYS_MS[0] + PANE_RECONNECT_RETRY_DELAYS_MS[1]);
      });
      expect(onReconnect).not.toHaveBeenCalled();
      expect(onOpenNewShell).not.toHaveBeenCalled();

      const onAutoReconnect = vi.fn().mockResolvedValue(undefined);
      rerender(
        <TerminalPane
          session={disconnectedSession}
          active
          onAutoReconnect={onAutoReconnect}
          onReconnect={onReconnect}
          onOpenNewShell={onOpenNewShell}
        />,
      );

      await act(async () => {
        await vi.advanceTimersByTimeAsync(PANE_RECONNECT_RETRY_DELAYS_MS[0]);
      });
      expect(onAutoReconnect).toHaveBeenCalledExactlyOnceWith("pane");
      expect(onReconnect).not.toHaveBeenCalled();
      expect(onOpenNewShell).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it("shows remote session expired when the remote process has exited", () => {
    const expiredSession: TerminalSession = {
      ...connectedWorkspace().sessions.pane,
      remoteConnectionState: "expired",
      remoteFailure: { kind: "missing", message: "Target not found on remote helper" },
    };
    render(<TerminalPane session={expiredSession} active />);

    expect(screen.getByText("Remote session ended")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Reconnect" })).toBeNull();
  });

  it("shows Reconnecting and auto-retries when the queried service does not know the session", async () => {
    vi.useFakeTimers();
    try {
      const missingSession: TerminalSession = {
        ...connectedWorkspace().sessions.pane,
        remoteConnectionState: "missing",
      };
      const onAutoReconnect = vi.fn().mockResolvedValue(undefined);
      const onReconnect = vi.fn();
      render(<TerminalPane session={missingSession} active onAutoReconnect={onAutoReconnect} onReconnect={onReconnect} />);

      expect(screen.queryByText("Remote session ended")).toBeNull();
      expect(screen.getByRole("region")).toHaveTextContent("Reconnecting...");
      expect(screen.queryByRole("button", { name: "Reconnect" })).toBeNull();

      await act(async () => {
        await vi.advanceTimersByTimeAsync(PANE_RECONNECT_RETRY_DELAYS_MS[0]);
      });
      expect(onAutoReconnect).toHaveBeenCalledExactlyOnceWith("pane");
      expect(onReconnect).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it.each(["disconnected", "reconnecting"] as const)(
    "keeps showing Reconnecting and auto-retrying when remoteAutoRetryPaused is set (%s)",
    async (remoteConnectionState) => {
      vi.useFakeTimers();
      try {
        function Harness({ onAutoReconnect }: { onAutoReconnect: (sessionId: string) => void }) {
          const [state, dispatch] = useReducer(workspaceReducer, {
            ...connectedWorkspace(),
            sessions: {
              pane: { ...connectedWorkspace().sessions.pane, remoteConnectionState, remoteAutoRetryPaused: true },
            },
          });
          const handleReconnect = async (sessionId: string) => {
            onAutoReconnect(sessionId);
            dispatch({
              type: "SESSION_REMOTE_STATUS",
              status: { sessionId: "stable-backend", state: "connected", generation: 2, failure: null, replayGap: null },
            });
          };
          return <TerminalPane session={state.sessions.pane} active onAutoReconnect={handleReconnect} />;
        }
        const onAutoReconnect = vi.fn();
        render(<Harness onAutoReconnect={onAutoReconnect} />);

        expect(screen.getByText("Reconnecting...")).toBeInTheDocument();
        expect(screen.queryByRole("button", { name: "Reconnect" })).toBeNull();

        await act(async () => {
          await vi.advanceTimersByTimeAsync(PANE_RECONNECT_RETRY_DELAYS_MS[0]);
        });

        expect(onAutoReconnect).toHaveBeenCalledExactlyOnceWith("pane");
        expect(screen.queryByTestId("terminal-pane-overlay")).toBeNull();
      } finally {
        vi.useRealTimers();
      }
    },
  );

  it.each([
    ["expired", { remoteConnectionState: "expired" }],
    ["legacyLost", { remoteConnectionState: "legacyLost" }],
    ["reconnecting", { remoteConnectionState: "reconnecting" }],
    ["disconnected", { remoteConnectionState: "disconnected" }],
  ] as const)("offers an Open new shell escape from the %s SSH overlay", async (_state, overrides) => {
    // Given: an SSH pane stuck in a remote state whose own reconnect may never settle.
    const session: TerminalSession = { ...connectedWorkspace().sessions.pane, ...overrides };
    const onOpenNewShell = vi.fn().mockResolvedValue(undefined);
    render(<TerminalPane session={session} active onReconnect={vi.fn()} onOpenNewShell={onOpenNewShell} />);

    // When: the user takes the escape (recoverable states ask for confirmation first).
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Open new shell" }));
    });
    if (_state === "reconnecting" || _state === "disconnected") {
      expect(onOpenNewShell).not.toHaveBeenCalled();
      expect(screen.getByTestId("terminal-pane-replace-confirm")).toBeInTheDocument();
      await act(async () => {
        fireEvent.click(screen.getByRole("button", { name: "Confirm replacing running session" }));
      });
    }

    // Then: a replacement shell is requested for this pane.
    expect(onOpenNewShell).toHaveBeenCalledExactlyOnceWith("pane");
  });

  it("offers one Retry, not an endless spinner, for a pane whose terminal nobody could confirm", async () => {
    const onOpenNewShell = vi.fn();
    const session: TerminalSession = { ...connectedWorkspace().sessions.pane, backendSessionId: null, lifecycle: "exited",
      agentType: null, agentSessionId: null, providerSession: null, remoteConnectionState: "disconnected",
      recoveryState: { phase: "startFailed", reason: TERMINAL_UNCONFIRMED } };
    render(<TerminalPane session={session} active onOpenNewShell={onOpenNewShell} />);
    expect(screen.getByRole("region", { name: "Terminal not open" })).not.toHaveTextContent("Reconnecting");
    expect(screen.queryByRole("button", { name: "Open new shell" })).toBeNull();
    expect(onOpenNewShell).not.toHaveBeenCalled();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Retry" })); });
    expect(onOpenNewShell).toHaveBeenCalledExactlyOnceWith("pane");
  });

  it("offers a new shell, on purpose, once the server could not start the pane's terminal again", async () => {
    const session: TerminalSession = { ...connectedWorkspace().sessions.pane, backendSessionId: null, lifecycle: "exited",
      agentType: null, agentSessionId: null, providerSession: null, remoteConnectionState: "disconnected",
      recoveryState: { phase: "startFailed", reason: "SPAWN_FAILED" } };
    const onOpenNewShell = vi.fn()
      .mockRejectedValueOnce({ code: "TERMINAL_HELD", message: "This terminal could not be started again." })
      .mockResolvedValueOnce(undefined);
    render(<TerminalPane session={session} active onOpenNewShell={onOpenNewShell} />);
    expect(screen.queryByRole("button", { name: "Start a new shell" })).toBeNull();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Retry" })); });
    expect(screen.getByRole("alert")).toHaveTextContent("could not be started again");
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Start a new shell" })); });
    expect(onOpenNewShell.mock.calls).toEqual([["pane"], ["pane", { startNew: true }]]);
    expect(screen.queryByRole("button", { name: "Start a new shell" })).toBeNull();
  });

  it("reports a failed SSH start once, as a start failure, and Retry starts the pane", async () => {
    const spawn = vi.fn()
      .mockRejectedValueOnce({ code: "SSH_NODE_INSTALL_FAILED", message: "raw", details: { stage: "download" } })
      .mockResolvedValueOnce({ sessionId: "ssh-started", session: { cwd: "/srv/project" }, daemonEpoch: "epoch-1" });
    function Harness() {
      const [state, dispatch] = useReducer(workspaceReducer, connectedWorkspace(), (base) => workspaceReducer({
        ...base,
        sessions: {
          pane: {
            ...base.sessions.pane,
            backendSessionId: null,
            agentType: null,
            agentSessionId: null,
            providerSession: null,
          },
        },
        activityBySessionId: {},
      }, {
        type: "SESSION_BACKEND_UNAVAILABLE",
        sessionId: "pane",
        backendSessionId: null,
        spawnFailed: true,
        reason: "First failure",
      }));
      const openNewShell = (sessionId: string) =>
        replaceExitedShellSession(sessionId, { getSessions: () => state.sessions, dispatch, spawn }).then(() => undefined);
      return <TerminalPane session={state.sessions.pane} active onOpenNewShell={openNewShell} />;
    }
    render(<Harness />);

    const bar = screen.getByRole("region", { name: "Couldn't start remote session" });
    expect(bar.textContent?.match(/Recovery stopped for an unexpected reason\./g)).toHaveLength(1);
    expect(bar).not.toHaveTextContent("First failure");
    expect(bar).not.toHaveTextContent(/exited/i);

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    });
    expect(screen.getByRole("alert")).toHaveTextContent("couldn't download Ferryx");
    expect(screen.queryByText("Recovery stopped for an unexpected reason.")).toBeNull();

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    });
    expect(spawn).toHaveBeenCalledTimes(2);
    expect(screen.queryByTestId("terminal-pane-overlay")).toBeNull();
    expect(screen.getByTestId("native-terminal")).toHaveAttribute("data-backend-id", "ssh-started");
  });

  it("replaces a disconnected SSH pane through replaceExitedShellSession and clears auto-retry pause", async () => {
    const spawn = vi.fn().mockResolvedValue({
      sessionId: "ssh-replacement",
      session: { cwd: "/srv/project", incarnation: "inc-2" },
      daemonEpoch: "epoch-2",
    });
    function Harness() {
      const [state, dispatch] = useReducer(workspaceReducer, connectedWorkspace(), (base): WorkspaceState => ({
        ...base,
        sessions: {
          pane: {
            ...base.sessions.pane,
            remoteConnectionState: "disconnected",
            remoteAutoRetryPaused: true,
          },
        },
      }));
      const handleOpenNewShell = (sessionId: string) =>
        replaceExitedShellSession(
          sessionId,
          { getSessions: () => state.sessions, dispatch, spawn, createRequestId: () => "ssh-escape" },
          { clearAgent: Boolean(state.sessions[sessionId]?.agentType), allowSshEscape: true },
        ).then(() => undefined);
      return <TerminalPane session={state.sessions.pane} active onReconnect={vi.fn()} onOpenNewShell={handleOpenNewShell} />;
    }

    render(<Harness />);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Open new shell" }));
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Confirm replacing running session" }));
    });

    expect(spawn).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ workspaceId: "ssh:host-one:project" }));
    expect(screen.queryByTestId("terminal-pane-overlay")).toBeNull();
    expect(screen.getByTestId("native-terminal")).toHaveAttribute("data-backend-id", "ssh-replacement");
  });

  it("still rejects replacing a local agent with a fresh shell", async () => {
    const session: TerminalSession = {
      ...connectedWorkspace().sessions.pane,
      workspaceId: "local",
      backendSessionId: null,
      lifecycle: "exited" as const,
    };
    const spawn = vi.fn();
    await expect(replaceExitedShellSession("pane", {
      getSessions: () => ({ pane: session }),
      dispatch: vi.fn(),
      spawn,
    })).rejects.toMatchObject({ code: "AGENT_RESUME_INVALID" });
    expect(spawn).not.toHaveBeenCalled();
  });
});
