import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { OPEN_SETTINGS_EVENT } from "../lib/browserExtensions";
import type { TerminalSession } from "../lib/types";
import { OUTAGE_NOTICE_GRACE_MS, PANE_RECONNECT_RETRY_DELAYS_MS, TerminalPane } from "./TerminalPane";

vi.mock("./NativeTerminalPane", () => ({
  NativeTerminalPane: ({ session }: { session: TerminalSession }) => (
    <div data-testid="native-terminal" data-backend-id={session.backendSessionId} tabIndex={-1} />
  ),
}));
vi.mock("./dag/DagPaneBadge", () => ({ DagPaneBadge: () => null }));

function sshSession(overrides: Partial<TerminalSession> = {}): TerminalSession {
  return {
    id: "pane",
    workspaceId: "ssh:host-one:project",
    cwd: "/srv/project",
    worktreePath: "/srv/project",
    worktree: null,
    backendSessionId: "stable-backend",
    lifecycle: "running",
    remoteConnectionState: "connected",
    remoteGeneration: 1,
    ...overrides,
  } as TerminalSession;
}

describe("TerminalPane docked status bar", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 600, 36));
  });
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
  });

  it("keeps a reconnect blip off screen and docks it at the top after the grace window", () => {
    render(<TerminalPane session={sshSession({ remoteConnectionState: "reconnecting" })} active />);
    const bar = screen.getByTestId("terminal-pane-overlay");
    const viewport = screen.getByTestId("terminal-native-viewport");

    expect(bar).toHaveAttribute("data-pane-status-bar", "pending");
    expect(bar).toHaveClass("sr-only");
    expect(viewport).toHaveStyle({ top: "0px", bottom: "0px" });

    act(() => { vi.advanceTimersByTime(OUTAGE_NOTICE_GRACE_MS); });

    expect(bar).toHaveAttribute("data-pane-status-bar", "docked");
    expect(bar).toHaveAttribute("data-pane-status-edge", "top");
    expect(bar).not.toHaveClass("sr-only");
    expect(viewport).toHaveStyle({ top: "36px", bottom: "0px" });
  });

  it("never shows a reconnect that recovers inside the grace window", () => {
    const view = render(<TerminalPane session={sshSession({ remoteConnectionState: "reconnecting" })} active />);
    act(() => { vi.advanceTimersByTime(OUTAGE_NOTICE_GRACE_MS - 1); });
    view.rerender(<TerminalPane session={sshSession({ remoteConnectionState: "connected", remoteGeneration: 2 })} active />);
    act(() => { vi.advanceTimersByTime(OUTAGE_NOTICE_GRACE_MS); });

    expect(screen.queryByTestId("terminal-pane-overlay")).toBeNull();
    expect(screen.getByTestId("terminal-native-viewport")).toHaveStyle({ top: "0px", bottom: "0px" });
  });

  it("stops the outage clock while the page is hidden and catches up when it is shown", () => {
    const setVisibility = (state: DocumentVisibilityState) => {
      Object.defineProperty(document, "visibilityState", { configurable: true, get: () => state });
      document.dispatchEvent(new Event("visibilitychange"));
    };
    try {
      render(
        <TerminalPane
          session={sshSession({
            remoteConnectionState: "disconnected",
            recoveryState: { phase: "blocked", reason: "PAIRED_HOST_UNAUTHORIZED" },
          })}
          active
        />,
      );
      const elapsed = screen.getByTestId("terminal-pane-outage-elapsed");
      act(() => { vi.advanceTimersByTime(2000); });
      expect(elapsed).toHaveTextContent("down 2s");

      act(() => setVisibility("hidden"));
      act(() => { vi.advanceTimersByTime(5000); });
      expect(elapsed).toHaveTextContent("down 2s");

      act(() => setVisibility("visible"));
      expect(elapsed).toHaveTextContent("down 7s");
    } finally {
      setVisibility("visible");
    }
  });

  it("says what an SSH computer's refusal can mean and leads to its settings", () => {
    const opened = vi.fn();
    window.addEventListener(OPEN_SETTINGS_EVENT, opened);
    try {
      render(<TerminalPane
        session={sshSession({ remoteConnectionState: "disconnected", recoveryState: { phase: "blocked", reason: "auth_revoked" } })}
        active
        onRefreshSessionIdentity={vi.fn()}
      />);
      expect(screen.getByText(/security key changed/)).toBeInTheDocument();
      fireEvent.click(screen.getByRole("button", { name: "Open machine settings" }));
      expect((opened.mock.calls[0][0] as CustomEvent).detail).toMatchObject({ section: "remote" });
    } finally {
      window.removeEventListener(OPEN_SETTINGS_EVENT, opened);
    }
  });

  it("docks a recoverable disconnect at the top immediately as reconnecting without Enter shortcut", () => {
    const onAutoReconnect = vi.fn();
    const onReconnect = vi.fn();
    render(
      <TerminalPane
        session={sshSession({ remoteConnectionState: "disconnected" })}
        active
        onAutoReconnect={onAutoReconnect}
        onReconnect={onReconnect}
      />,
    );
    const bar = screen.getByTestId("terminal-pane-overlay");

    expect(bar).toHaveAttribute("data-pane-status-edge", "top");
    expect(bar).not.toHaveAttribute("aria-keyshortcuts");
    expect(bar).toHaveTextContent("Reconnecting...");
    expect(bar.querySelector("time")).toBeNull();

    fireEvent.keyDown(screen.getByTestId("native-terminal"), { key: "Enter" });
    expect(onAutoReconnect).not.toHaveBeenCalled();
    expect(onReconnect).not.toHaveBeenCalled();

    act(() => { vi.advanceTimersByTime(PANE_RECONNECT_RETRY_DELAYS_MS[0]); });
    expect(onAutoReconnect).toHaveBeenCalledWith("pane");
    expect(onReconnect).not.toHaveBeenCalled();
  });

  it("keeps a final exit docked on the same top edge with its exit time, and Enter opens a new shell", () => {
    vi.setSystemTime(new Date(2026, 10, 11, 14, 2));
    const onOpenNewShell = vi.fn();
    render(
      <TerminalPane
        session={{ ...sshSession({ workspaceId: "ws-local" }), lifecycle: "exited", exitCode: 1 }}
        active
        onOpenNewShell={onOpenNewShell}
      />,
    );
    const bar = screen.getByTestId("terminal-pane-overlay");
    expect(bar).toHaveAttribute("data-pane-status-edge", "top");
    expect(screen.getByTestId("terminal-native-viewport")).toHaveStyle({ top: "36px", bottom: "0px" });
    expect(bar.querySelector("time")).toHaveAttribute("datetime", new Date(2026, 10, 11, 14, 2).toISOString());

    fireEvent.keyDown(screen.getByTestId("native-terminal"), { key: "Enter", shiftKey: true });
    expect(onOpenNewShell).not.toHaveBeenCalled();
    fireEvent.keyDown(screen.getByTestId("native-terminal"), { key: "Enter" });
    expect(onOpenNewShell).toHaveBeenCalledWith("pane");
  });

  it("leaves Enter to an inactive pane's owner", () => {
    const onOpenNewShell = vi.fn();
    render(
      <TerminalPane
        session={{ ...sshSession({ workspaceId: "ws-local" }), lifecycle: "exited" }}
        active={false}
        onOpenNewShell={onOpenNewShell}
      />,
    );
    fireEvent.keyDown(screen.getByTestId("native-terminal"), { key: "Enter" });
    expect(onOpenNewShell).not.toHaveBeenCalled();
  });

  it("updates action availability reactively without installing a MutationObserver on the status bar", () => {
    const OriginalMutationObserver = globalThis.MutationObserver;
    const observedTargets: Node[] = [];
    class RecordingMutationObserver {
      observe(target: Node) {
        observedTargets.push(target);
      }
      disconnect() {}
      takeRecords(): MutationRecord[] {
        return [];
      }
    }
    vi.stubGlobal("MutationObserver", RecordingMutationObserver);
    try {
      const exited = { ...sshSession({ workspaceId: "ws-local" }), lifecycle: "exited" as const };
      const view = render(<TerminalPane session={exited} active />);
      const bar = screen.getByTestId("terminal-pane-overlay");

      expect(observedTargets).toHaveLength(0);
      expect(bar).not.toHaveAttribute("aria-keyshortcuts");

      view.rerender(<TerminalPane session={exited} active onOpenNewShell={vi.fn()} />);
      expect(bar).toHaveAttribute("aria-keyshortcuts", "Enter");
      expect(observedTargets).toHaveLength(0);

      view.rerender(<TerminalPane session={exited} active />);
      expect(bar).not.toHaveAttribute("aria-keyshortcuts");
      expect(observedTargets).toHaveLength(0);
    } finally {
      vi.stubGlobal("MutationObserver", OriginalMutationObserver);
    }
  });

  it("tracks docked status bar height changes through ResizeObserver", () => {
    const OriginalResizeObserver = globalThis.ResizeObserver;
    let resizeCallback: ResizeObserverCallback | null = null;
    class ManualResizeObserver {
      constructor(cb: ResizeObserverCallback) {
        resizeCallback = cb;
      }
      observe() {}
      unobserve() {}
      disconnect() {}
    }
    vi.stubGlobal("ResizeObserver", ManualResizeObserver);
    const rectSpy = vi.spyOn(HTMLElement.prototype, "getBoundingClientRect");
    try {
      rectSpy.mockReturnValue(new DOMRect(0, 0, 600, 36));
      render(<TerminalPane session={sshSession({ remoteConnectionState: "disconnected" })} active onReconnect={vi.fn()} />);
      const viewport = screen.getByTestId("terminal-native-viewport");
      expect(viewport).toHaveStyle({ top: "36px", bottom: "0px" });

      rectSpy.mockReturnValue(new DOMRect(0, 0, 600, 52));
      act(() => {
        resizeCallback?.([], {} as ResizeObserver);
      });
      expect(viewport).toHaveStyle({ top: "52px", bottom: "0px" });
    } finally {
      vi.stubGlobal("ResizeObserver", OriginalResizeObserver);
    }
  });

  it("holds the status bar off screen during a brief disconnect of a previously live paired pane", () => {
    const onAutoReconnect = vi.fn();
    const onReconnect = vi.fn();
    const pairedLive = sshSession({
      workspaceId: "daemon:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
      backendSessionId: "daemon-session:pro-1",
      remoteConnectionState: "connected",
      remoteGeneration: 1,
    });
    const view = render(<TerminalPane session={pairedLive} active onAutoReconnect={onAutoReconnect} onReconnect={onReconnect} />);
    expect(screen.queryByTestId("terminal-pane-overlay")).toBeNull();

    // Brief disconnect within grace window leaves viewport top unchanged (no SIGWINCH) and does not intercept Enter.
    view.rerender(
      <TerminalPane
        session={{
          ...pairedLive,
          remoteConnectionState: "disconnected",
          remoteGeneration: 0,
          remoteFailure: { kind: "disconnected", message: "OWNER_UNAVAILABLE" },
        }}
        active
        onAutoReconnect={onAutoReconnect}
        onReconnect={onReconnect}
      />,
    );
    const bar = screen.getByTestId("terminal-pane-overlay");
    const viewport = screen.getByTestId("terminal-native-viewport");
    expect(bar).toHaveAttribute("data-pane-status-bar", "pending");
    expect(bar).toHaveClass("sr-only");
    expect(bar).not.toHaveAttribute("aria-keyshortcuts");
    expect(viewport).toHaveStyle({ top: "0px", bottom: "0px" });
    fireEvent.keyDown(screen.getByTestId("native-terminal"), { key: "Enter" });
    expect(onAutoReconnect).not.toHaveBeenCalled();
    expect(onReconnect).not.toHaveBeenCalled();

    // Recovery inside the grace window clears the notice without ever docking.
    act(() => { vi.advanceTimersByTime(OUTAGE_NOTICE_GRACE_MS - 1); });
    view.rerender(
      <TerminalPane
        session={{ ...pairedLive, remoteConnectionState: "connected", remoteGeneration: 2 }}
        active
        onAutoReconnect={onAutoReconnect}
        onReconnect={onReconnect}
      />,
    );
    expect(screen.queryByTestId("terminal-pane-overlay")).toBeNull();
    expect(viewport).toHaveStyle({ top: "0px", bottom: "0px" });

    // A disconnect that outlives the grace window docks at the top as reconnecting and auto-retries.
    view.rerender(
      <TerminalPane
        session={{ ...pairedLive, remoteConnectionState: "disconnected", remoteGeneration: 0 }}
        active
        onAutoReconnect={onAutoReconnect}
        onReconnect={onReconnect}
      />,
    );
    expect(screen.getByTestId("terminal-pane-overlay")).toHaveAttribute("data-pane-status-bar", "pending");
    act(() => { vi.advanceTimersByTime(OUTAGE_NOTICE_GRACE_MS); });
    const dockedBar = screen.getByTestId("terminal-pane-overlay");
    expect(dockedBar).toHaveAttribute("data-pane-status-bar", "docked");
    expect(dockedBar).not.toHaveAttribute("aria-keyshortcuts");
    expect(viewport).toHaveStyle({ top: "36px", bottom: "0px" });

    fireEvent.keyDown(screen.getByTestId("native-terminal"), { key: "Enter" });
    expect(onAutoReconnect).not.toHaveBeenCalled();
    expect(onReconnect).not.toHaveBeenCalled();

    act(() => { vi.advanceTimersByTime(PANE_RECONNECT_RETRY_DELAYS_MS[0] - OUTAGE_NOTICE_GRACE_MS); });
    expect(onAutoReconnect).toHaveBeenCalledExactlyOnceWith("pane");
    expect(onReconnect).not.toHaveBeenCalled();

    // Once already docked, transitioning through blocked back to disconnected does not re-hide the bar.
    view.rerender(
      <TerminalPane
        session={{
          ...pairedLive,
          remoteConnectionState: "disconnected",
          recoveryState: { phase: "blocked", reason: "PAIRED_HOST_UNAUTHORIZED" },
        }}
        active
        onRefreshSessionIdentity={vi.fn()}
      />,
    );
    expect(screen.getByTestId("terminal-pane-overlay")).toHaveAttribute("data-pane-status-bar", "docked");
    view.rerender(
      <TerminalPane
        session={{ ...pairedLive, remoteConnectionState: "disconnected", recoveryState: null }}
        active
        onAutoReconnect={onAutoReconnect}
        onReconnect={onReconnect}
      />,
    );
    expect(screen.getByTestId("terminal-pane-overlay")).toHaveAttribute("data-pane-status-bar", "docked");
    expect(viewport).toHaveStyle({ top: "36px", bottom: "0px" });
  });

  it("holds the grace window for a daemon-session paired proxy hosted in an ssh workspace", () => {
    const proxiedSsh = sshSession({
      workspaceId: "ssh:host-one:project",
      backendSessionId: "daemon-session:ssh-proxy-1",
      remoteConnectionState: "connected",
      remoteGeneration: 1,
    });
    const view = render(<TerminalPane session={proxiedSsh} active onReconnect={vi.fn()} />);
    view.rerender(
      <TerminalPane
        session={{ ...proxiedSsh, remoteConnectionState: "disconnected", remoteGeneration: 0 }}
        active
        onReconnect={vi.fn()}
      />,
    );
    expect(screen.getByTestId("terminal-pane-overlay")).toHaveAttribute("data-pane-status-bar", "pending");
    expect(screen.getByTestId("terminal-native-viewport")).toHaveStyle({ top: "0px", bottom: "0px" });
    act(() => { vi.advanceTimersByTime(OUTAGE_NOTICE_GRACE_MS); });
    expect(screen.getByTestId("terminal-pane-overlay")).toHaveAttribute("data-pane-status-bar", "docked");
    expect(screen.getByTestId("terminal-native-viewport")).toHaveStyle({ top: "36px", bottom: "0px" });
  });

  it("still docks an initially disconnected or permanently blocked paired pane immediately", () => {
    const pairedBase = sshSession({
      workspaceId: "daemon:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
      backendSessionId: "daemon-session:pro-2",
    });
    const view = render(
      <TerminalPane
        session={{ ...pairedBase, remoteConnectionState: "disconnected" }}
        active
        onReconnect={vi.fn()}
      />,
    );
    expect(screen.getByTestId("terminal-pane-overlay")).toHaveAttribute("data-pane-status-bar", "docked");
    expect(screen.getByTestId("terminal-native-viewport")).toHaveStyle({ top: "36px", bottom: "0px" });

    // A live paired pane that becomes permanently blocked also docks immediately.
    view.rerender(
      <TerminalPane
        session={{ ...pairedBase, remoteConnectionState: "connected" }}
        active
        onReconnect={vi.fn()}
      />,
    );
    view.rerender(
      <TerminalPane
        session={{
          ...pairedBase,
          remoteConnectionState: "disconnected",
          recoveryState: { phase: "blocked", reason: "PAIRED_HOST_UNAUTHORIZED" },
        }}
        active
        onRefreshSessionIdentity={vi.fn()}
      />,
    );
    expect(screen.getByTestId("terminal-pane-overlay")).toHaveAttribute("data-pane-status-bar", "docked");
    expect(screen.getByTestId("terminal-native-viewport")).toHaveStyle({ top: "36px", bottom: "0px" });
  });

  function heldPane(failure: Partial<NonNullable<TerminalSession["remoteFailure"]>>, overrides: Partial<TerminalSession> = {}) {
    return sshSession({
      workspaceId: `daemon:${"a".repeat(64)}`,
      backendSessionId: "daemon-session:pro-3",
      remoteConnectionState: "disconnected",
      recoveryState: { phase: "blocked", reason: "CONTROL_CONFLICT" },
      remoteFailure: { kind: "disconnected", message: "CONTROL_CONFLICT", ...failure },
      ...overrides,
    });
  }

  // An SSH pane learns of the refusal from its connection state alone, and its recovery is paused.
  const heldSsh = { workspaceId: "ssh:host-one:project", recoveryState: null, remoteAutoRetryPaused: true };

  it.each([
    ["shell", {}], ["agent", { agentType: "claude" }], ["SSH shell", heldSsh], ["SSH agent", { ...heldSsh, agentType: "claude" }],
  ] as const)("names who holds a paired %s pane and takes it over with one press", (_kind, overrides) => {
    const onRefresh = vi.fn((..._args: unknown[]) => () => undefined);
    const view = render(
      <TerminalPane session={heldPane({ holder: "Studio", takeover: true }, overrides)} active onRefreshSessionIdentity={onRefresh} onOpenNewShell={vi.fn()} />,
    );
    const bar = screen.getByTestId("terminal-pane-overlay");
    expect(screen.getByRole("heading")).toHaveTextContent("Open on Studio");
    expect(bar).not.toHaveTextContent(/connection|recovery|down /i);
    expect(screen.getAllByRole("button")).toEqual([screen.getByRole("button", { name: "Use here" })]);
    expect(screen.getByTestId("native-terminal")).toBeInTheDocument();

    // Enter typed for the shell the moment it was taken must not take it back.
    fireEvent.keyDown(screen.getByTestId("native-terminal"), { key: "Enter" });
    expect(onRefresh).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "Use here" }));
    fireEvent.click(screen.getByRole("button", { name: "Use here" }));
    expect(onRefresh).toHaveBeenCalledTimes(1);
    expect(onRefresh).toHaveBeenCalledWith("pane", expect.any(Function), undefined, true);

    view.rerender(<TerminalPane session={heldPane({ takeover: true }, overrides)} active onRefreshSessionIdentity={onRefresh} />);
    expect(screen.getByRole("heading")).toHaveTextContent("Open on another device");
    expect(onRefresh).toHaveBeenCalledTimes(1);
  });

  it("shows an SSH pane whose end its machine recorded as ended, not as held or disconnected", () => {
    render(<TerminalPane session={heldPane({ holder: "Studio", takeover: true }, { ...heldSsh, lifecycle: "exited",
      remoteFailure: null, continuity: { state: "none", owned: true, reason: "endedByOwner" } })}
      active onReconnect={vi.fn()} onRefreshSessionIdentity={vi.fn()} onOpenNewShell={vi.fn()} />);
    expect(screen.getByRole("heading")).toHaveTextContent("Remote session ended");
    expect(screen.getAllByRole("button")).toEqual([screen.getByRole("button", { name: "Open new shell" })]);
  });

  it.each([
    ["spawnFailed", "This terminal could not be started again."],
    ["processSurvived", "The previous process of this terminal is still running."],
  ])("says an SSH pane its machine could not restore was not restored, and why (%s)", (reason, notice) => {
    render(<TerminalPane session={heldPane({}, { ...heldSsh, lifecycle: "exited", remoteConnectionState: "expired",
      continuity: { state: "failed", owned: true, reason } })} active onOpenNewShell={vi.fn()} />);
    expect(screen.getByRole("heading")).toHaveTextContent("Session can't be restored");
    expect(screen.getByTestId("pane-restore-failed")).toHaveTextContent(notice);
    expect(screen.queryByText(/no longer running|another device/i)).toBeNull();
    expect(screen.getAllByRole("button")).toEqual([screen.getByRole("button", { name: "Open new shell" })]);
  });

  it("keeps the ordinary block for a machine that offers no takeover, and says so plainly for an SSH target", () => {
    const onRefresh = vi.fn((..._args: unknown[]) => () => undefined);
    const view = render(<TerminalPane session={heldPane({})} active onRefreshSessionIdentity={onRefresh} />);
    expect(screen.queryByRole("button", { name: "Use here" })).toBeNull();
    expect(screen.getByRole("heading")).toHaveTextContent("Session recovery blocked");
    fireEvent.click(screen.getByRole("button", { name: "Retry session recovery" }));
    expect(onRefresh.mock.calls).toEqual([["pane", expect.any(Function)]]);

    view.rerender(
      <TerminalPane session={heldPane({}, heldSsh)} active onReconnect={vi.fn()} onOpenNewShell={vi.fn()} onRefreshSessionIdentity={onRefresh} />,
    );
    expect(screen.getByRole("heading")).toHaveTextContent("Open on another device");
    expect(screen.getByTestId("terminal-pane-overlay")).not.toHaveTextContent(/connection|down /i);
    expect(screen.getAllByRole("button")).toEqual([screen.getByRole("button", { name: "Retry session recovery" })]);
  });

  it.each([["fits beside the button", 4, ""], ["would take a line of its own", 40, "none"]] as const)(
    "shows the Enter hint only where it %s", (_where, top, display) => {
      vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
        return this.tagName === "KBD" ? new DOMRect(0, top, 30, 16) : new DOMRect(0, 0, 600, 36);
      });
      render(
        <TerminalPane
          session={{ ...sshSession({ workspaceId: "ws-local" }), lifecycle: "exited" }}
          active
          onOpenNewShell={vi.fn()}
        />,
      );
      expect(screen.getByText("Enter").style.display).toBe(display);
    },
  );
});
