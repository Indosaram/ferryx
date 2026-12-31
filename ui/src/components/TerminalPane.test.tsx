import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import dagRunSampleJson from "../state/__fixtures__/dagRunSample.json";
import type { TerminalActivity } from "../lib/activity";
import { parseDagRunSnapshot } from "../lib/dagTypes";
import { resetSessionLifecycleForTests, setSessionSleeping } from "../lib/sessionLifecycle";
import { PROJECTS_STORAGE_KEY } from "../lib/storageKeys";
import type { TerminalSession } from "../lib/types";
import { pairedHostInventory } from "../lib/pairedHostInventory";
import { dagStore } from "../state/dagStore";
import { remoteHostStore } from "../state/remoteHostStore";
import { NativeTerminalPane } from "./NativeTerminalPane";
import { PANE_RECONNECT_RETRY_DELAYS_MS, TerminalPane } from "./TerminalPane";

const parsedDagSnapshot = parseDagRunSnapshot(dagRunSampleJson);
if (!parsedDagSnapshot) throw new TypeError("DAG test fixture is invalid");
const dagSnapshot = { ...parsedDagSnapshot, rootSessionId: "provider-dag-owner" };

const agentActivity: TerminalActivity = {
  state: "working",
  title: "omo",
  isAgent: true,
  agentType: "omo",
};

vi.mock("./NativeTerminalPane", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./NativeTerminalPane")>();
  return {
    ...actual,
    NativeTerminalPane: vi.fn(({ sessionId, session }) => (
      <div
        data-testid="native-terminal-pane"
        data-session-id={sessionId}
        data-backend-id={session?.backendSessionId}
      />
    )),
  };
});

const retryPaneRestore = vi.hoisted(() => vi.fn(async () => undefined));
vi.mock("../state/workspaceStore", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../state/workspaceStore")>()),
  retryLocalPaneRestore: retryPaneRestore,
}));

vi.mock("./TerminalSearchOverlay", () => ({
  TerminalSearchOverlay: vi.fn(({ sessionId, onClose }) => (
    <div data-testid="terminal-search-overlay" data-session-id={sessionId} onClick={onClose} />
  )),
}));

function createSession(id = "session-native"): TerminalSession {
  return {
    id,
    cwd: "/repo/main",
    workspaceId: "ws-main",
    worktree: { wsId: "ws-main", slug: "main" },
    backendSessionId: `backend-${id}`,
    lifecycle: "working",
  };
}

function createExitedSession(overrides: Partial<TerminalSession> = {}): TerminalSession {
  return {
    ...createSession("session-exited"),
    backendSessionId: null,
    lifecycle: "exited",
    agentType: "omo",
    providerSession: { key: "session_id", id: "provider-omo-1" },
    ...overrides,
  };
}

const PAIRED_WORKSPACE = "daemon:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";

/** Register the project a paired pane's workspace belongs to, as the app does on pairing. */
function seedPairedProject(): void {
  localStorage.setItem(
    PROJECTS_STORAGE_KEY,
    JSON.stringify([
      {
        workspaceId: PAIRED_WORKSPACE,
        remoteWorkspaceId: "project-remote-1",
        target: { kind: "pairedDaemon", hostId: "host-relay-1" },
      },
    ]),
  );
}

describe("TerminalPane native routing contract", () => {
  it("offers no Retry on a pane whose agent its daemon can never resume", () => {
    render(<TerminalPane session={createExitedSession({ lastBackendSessionId: "lost-backend",
      continuity: { state: "failed", owned: true, reason: "agentNotResumable" } })} active={true} />);

    expect(screen.getByTestId("pane-restore-failed")).toHaveTextContent("This agent cannot be resumed automatically.");
    expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();
  });

  it("says beside a running terminal that it will not survive a crash, until it is saved", () => {
    const running = createSession("session-unsaved");
    const view = render(<TerminalPane active={true}
      session={{ ...running, continuity: { state: "none", owned: false, reason: "notSaved" } }} />);

    const notice = screen.getByTestId("pane-not-saved");
    expect(notice).toHaveTextContent("This terminal will not be restored after a crash.");
    // The terminal starts where the notice ends.
    expect(screen.getByTestId("terminal-native-viewport").style.top).toBe(notice.style.height);
    expect(screen.getByTestId("native-terminal-pane")).toBeInTheDocument();

    view.rerender(<TerminalPane active={true} session={{ ...running, continuity: { state: "none", owned: true } }} />);
    expect(screen.queryByTestId("pane-not-saved")).toBeNull();
    expect(parseFloat(screen.getByTestId("terminal-native-viewport").style.top)).toBe(0);
  });

  it("offers Retry on a pane its daemon could not restore and starts nothing itself", () => {
    const session = createExitedSession({ lastBackendSessionId: "lost-backend",
      continuity: { state: "failed", owned: true, reason: "spawnFailed" } });
    const onReconnect = vi.fn(async () => undefined);
    render(<TerminalPane session={session} active={true} onReconnect={onReconnect} />);

    expect(screen.getByTestId("pane-restore-failed")).toHaveTextContent("This terminal could not be started again.");
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(retryPaneRestore).toHaveBeenCalledWith("lost-backend");
    expect(onReconnect).not.toHaveBeenCalled();
  });

  it("puts the restore notice and Retry inside the single status bar, where Enter runs Retry only", async () => {
    retryPaneRestore.mockClear();
    let settle!: () => void;
    retryPaneRestore.mockImplementationOnce(() => new Promise<undefined>((resolve) => { settle = () => resolve(undefined); }));
    const onReconnect = vi.fn(async () => undefined);
    const onOpenNewShell = vi.fn(async () => undefined);
    render(<TerminalPane active={true} onReconnect={onReconnect} onOpenNewShell={onOpenNewShell}
      session={createExitedSession({ agentType: undefined, providerSession: undefined, lastBackendSessionId: "lost-backend",
        continuity: { state: "failed", owned: true, reason: "spawnFailed" } })} />);

    const bar = screen.getByTestId("terminal-pane-overlay");
    const retry = screen.getByRole("button", { name: "Retry" });
    expect(bar).toContainElement(screen.getByTestId("pane-restore-failed"));
    expect(bar).toContainElement(retry);
    expect(Array.from(screen.getByTestId("terminal-pane-surface").children)
      .filter((child) => child.matches(".top-0, [data-pane-status-edge='top']"))).toEqual([bar]);
    expect(bar.querySelector("button")).toBe(retry);

    const pressEnter = () => fireEvent.keyDown(screen.getByTestId("native-terminal-pane"), { key: "Enter" });
    pressEnter();
    expect(retryPaneRestore.mock.calls).toEqual([["lost-backend"]]);
    expect(retry).toBeDisabled();
    pressEnter();
    pressEnter();
    expect(retryPaneRestore).toHaveBeenCalledTimes(1);
    expect(onOpenNewShell).not.toHaveBeenCalled();
    expect(onReconnect).not.toHaveBeenCalled();
    await act(async () => settle());
  });

  it("automatically resumes a local conversation after confirmed process loss", () => {
    const session = createExitedSession({ recoveryState: { phase: "exited", reason: "absent" } });
    const onReconnect = vi.fn(async () => undefined);
    render(<TerminalPane session={session} active={true} onReconnect={onReconnect} />);
    expect(onReconnect).toHaveBeenCalledOnce();
  });

  it.each(["ssh:host:project", "daemon:host:project"])("automatically resumes a confirmed-gone conversation in %s", (workspaceId) => {
    const session = createExitedSession({ workspaceId, backendSessionId: "standby:session-exited",
      backendUnavailableReason: "remote_session_gone" });
    const onReconnect = vi.fn(async () => undefined);
    render(<TerminalPane session={session} active={true} onReconnect={onReconnect} />);
    expect(onReconnect).toHaveBeenCalledOnce();
  });

  it("does not automatically respawn again when a resume fails", async () => {
    const session = createExitedSession({ recoveryState: { phase: "exited", reason: "absent" } });
    let reject!: (reason: Error) => void;
    const pending = new Promise<void>((_, fail) => { reject = fail; });
    const onReconnect = vi.fn(() => pending);
    const { rerender } = render(<TerminalPane session={session} active={true} onReconnect={onReconnect} />);
    expect(onReconnect).toHaveBeenCalledOnce();
    await act(async () => { reject(new Error("Agent executable unavailable")); });
    rerender(<TerminalPane session={{ ...session, reconnectLifecycle: "failed" }} active={true} onReconnect={onReconnect} />);
    expect(onReconnect).toHaveBeenCalledOnce();
  });

  it.each([
    { name: "agent", overrides: {}, button: "Reconnect OMO session" },
    { name: "shell", overrides: { agentType: null, providerSession: null, backendUnavailableReason: "absent" }, button: "Open new shell" },
  ])("keeps the $name restart action usable when an automatically resumed session exits later", async ({ name, overrides, button }) => {
    const gone = createExitedSession({ ...overrides, recoveryState: { phase: "exited", reason: "absent" } });
    let resolve!: () => void;
    const resume = vi.fn(() => new Promise<void>((done) => { resolve = done; }));
    const props = name === "agent" ? { onReconnect: resume } : { onOpenNewShell: resume };
    const { rerender } = render(<TerminalPane session={gone} active={true} {...props} />);
    expect(resume).toHaveBeenCalledOnce();

    // The store rebinds the pane to its new backend before the resume promise settles.
    const resumed: TerminalSession = {
      ...gone, backendSessionId: "backend-resumed", backendUnavailableReason: undefined,
      recoveryState: undefined, lifecycle: "working",
    };
    rerender(<TerminalPane session={resumed} active={true} {...props} />);
    await act(async () => { resolve(); });
    rerender(<TerminalPane session={{ ...resumed, lifecycle: "exited" }} active={true} {...props} />);

    const restart = screen.getByRole("button", { name: button });
    expect(restart).toBeEnabled();
    fireEvent.click(restart);
    expect(resume).toHaveBeenCalledTimes(2);
  });

  it("starts the focused shell again after the daemon confirmed its session absent", () => {
    // A crash with no pre-boot proof ends here; the pane must not sit "exited" for good.
    const session = createExitedSession({ agentType: null, providerSession: null,
      backendUnavailableReason: "absent", recoveryState: { phase: "exited", reason: "absent" } });
    const onOpenNewShell = vi.fn(async () => undefined);
    const { rerender } = render(<TerminalPane session={session} active={false} onOpenNewShell={onOpenNewShell} />);
    expect(onOpenNewShell).not.toHaveBeenCalled();
    rerender(<TerminalPane session={session} active={true} onOpenNewShell={onOpenNewShell} />);
    expect(onOpenNewShell).toHaveBeenCalledOnce();
  });

  it("leaves a shell that exited by itself exited", () => {
    const session = createExitedSession({ agentType: null, providerSession: null,
      recoveryState: { phase: "exited", reason: null } });
    const onOpenNewShell = vi.fn(async () => undefined);
    render(<TerminalPane session={session} active={true} onOpenNewShell={onOpenNewShell} />);
    expect(onOpenNewShell).not.toHaveBeenCalled();
  });

  it("gives an agent pane with no conversation to resume its shell back", () => {
    const session = createExitedSession({ providerSession: null,
      backendUnavailableReason: "absent", recoveryState: { phase: "exited", reason: "absent" } });
    const onOpenNewShell = vi.fn(async () => undefined);
    const onReconnect = vi.fn(async () => undefined);
    render(<TerminalPane session={session} active={true} onOpenNewShell={onOpenNewShell} onReconnect={onReconnect} />);
    expect(onReconnect).not.toHaveBeenCalled();
    expect(onOpenNewShell).toHaveBeenCalledOnce();
  });

  it("does not resume a hidden or unconfirmed conversation", () => {
    const onReconnect = vi.fn(async () => undefined);
    const session = createExitedSession({ recoveryState: { phase: "recovering", reason: "unreachable" } });
    const { rerender } = render(<TerminalPane session={session} active={true} onReconnect={onReconnect} />);
    expect(onReconnect).not.toHaveBeenCalled();
    rerender(<TerminalPane session={{ ...session, recoveryState: { phase: "exited", reason: "absent" } }} active={false} onReconnect={onReconnect} />);
    expect(onReconnect).not.toHaveBeenCalled();
  });

  beforeEach(() => {
    dagStore.reset();
    resetSessionLifecycleForTests();
  });

  afterEach(() => {
    cleanup();
    resetSessionLifecycleForTests();
    vi.restoreAllMocks();
    localStorage.removeItem(PROJECTS_STORAGE_KEY);
  });

  it("mounts NativeTerminalPane for active and inactive states and conditionally renders search overlay", () => {
    const session = createSession();
    const onCloseSearch = vi.fn();
    const { rerender } = render(
      <TerminalPane
        session={session}
        active={true}
        searchOpen={false}
        onCloseSearch={onCloseSearch}
      />,
    );

    expect(screen.getByTestId("native-terminal-pane")).toBeInTheDocument();
    expect(screen.queryByTestId("terminal-search-overlay")).toBeNull();

    rerender(
      <TerminalPane
        session={session}
        active={false}
        searchOpen={true}
        onCloseSearch={onCloseSearch}
      />,
    );

    expect(screen.getByTestId("native-terminal-pane")).toBeInTheDocument();
    expect(screen.getByTestId("terminal-search-overlay")).toBeInTheDocument();
    expect(screen.getByTestId("terminal-search-overlay")).toHaveAttribute("data-session-id", "backend-session-native");
  });

  it("binds the floating DAG badge to the terminal worktree rather than its nested cwd", () => {
    dagStore.applySnapshot("/repo/worktree", {
      ...dagSnapshot,
      runId: "worktree-dag",
      status: "running",
    });
    const session: TerminalSession = {
      ...createSession(),
      providerSession: { key: "session_id", id: "provider-dag-owner" },
      cwd: "/repo/worktree/packages/ui",
      worktreePath: "/repo/worktree",
    };

    render(<TerminalPane session={session} active={true} activity={agentActivity} />);

    expect(screen.getByTestId("dag-pane-badge")).toBeInTheDocument();
  });

  it("keeps a sibling shell pane clean while its project has a running dag", () => {
    dagStore.applySnapshot("/repo/main", {
      ...dagSnapshot,
      runId: "main-dag-sibling",
      status: "running",
    });

    render(
      <TerminalPane
        session={createSession()}
        active={true}
        activity={{ ...agentActivity, isAgent: false, title: "zsh" }}
      />,
    );

    expect(screen.queryByTestId("dag-pane-badge")).not.toBeInTheDocument();
  });

  it("docks the exit notice along the pane edge instead of covering the pane", () => {
    const rect = vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 600, 40));
    render(<TerminalPane session={{ ...createSession(), lifecycle: "exited" }} active={true} onOpenNewShell={vi.fn()} />);
    const bar = screen.getByTestId("terminal-pane-overlay");
    const viewport = screen.getByTestId("terminal-native-viewport");
    expect(bar).toHaveAttribute("data-pane-status-bar", "docked");
    expect(bar).toHaveAttribute("data-pane-status-edge", "top");
    expect(bar).toHaveClass("inset-x-0", "border-b");
    expect(bar).not.toHaveClass("inset-0");
    expect(viewport).toHaveStyle({ top: "40px", bottom: "0px" });
    expect(screen.getByTestId("native-terminal-pane")).toBeInTheDocument();
    rect.mockRestore();
  });

  it("overlays the running DAG indicator without opaque top or bottom strips", () => {
    dagStore.applySnapshot("/repo/main", {
      ...dagSnapshot,
      runId: "main-dag-running",
      status: "running",
    });
    const session = createSession();
    session.providerSession = { key: "session_id", id: "provider-dag-owner" };

    render(<TerminalPane session={session} active={true} activity={agentActivity} />);

    const surface = screen.getByTestId("terminal-pane-surface");
    const badge = screen.getByTestId("dag-pane-badge");
    const nativePane = screen.getByTestId("native-terminal-pane");

    expect(surface).toContainElement(badge);
    expect(surface).toContainElement(nativePane);
    expect(badge.parentElement).toBe(surface);
    const viewport = screen.getByTestId("terminal-native-viewport");
    expect(nativePane.parentElement).toBe(viewport);
    expect(viewport.parentElement).toBe(surface);
    expect(viewport).toHaveStyle({ top: "0px" });
    expect(viewport).toHaveClass("absolute", "inset-x-0", "bottom-0");
    expect(nativePane).not.toContainElement(badge);

    expect(badge).toHaveClass("absolute");
    expect(badge).toHaveClass("bottom-0");
    expect(badge).toHaveClass("right-5");

    expect(screen.queryByTestId("terminal-pane-handle-backing")).toBeNull();
    expect(screen.queryByTestId("terminal-pane-bottom-backing")).toBeNull();
  });

  it("exposes role='dialog' on modal open so native terminal visibility mechanism yields the surface", () => {
    dagStore.applySnapshot("/repo/main", {
      ...dagSnapshot,
      runId: "main-dag-popover",
      status: "running",
    });
    const session = createSession();
    session.providerSession = { key: "session_id", id: "provider-dag-owner" };

    render(<TerminalPane session={session} active={true} activity={agentActivity} />);

    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.querySelector('[role="dialog"]')).toBeNull();

    const badgeButton = screen.getByTestId("dag-pane-badge-button");
    fireEvent.click(badgeButton);

    const modal = screen.getByRole("dialog", { name: /dag runs/i });
    expect(modal).toBeInTheDocument();
    expect(screen.getByTestId("dag-pane-modal")).toBe(modal);
    expect(document.querySelector('[role="dialog"]')).toBe(modal);

    // Closing the modal dismisses the dialog role
    const backdrop = screen.getByTestId("dag-pane-modal-backdrop");
    fireEvent.click(backdrop);
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.querySelector('[role="dialog"]')).toBeNull();
  });

  it("transparently resumes a sleeping standby shell when its pane receives focus", async () => {
    const standby = createExitedSession({
      id: "session-standby",
      backendSessionId: "standby:session-standby",
      agentType: null,
      providerSession: null,
      agentSessionId: null,
    });
    const onOpenNewShell = vi.fn().mockResolvedValue(undefined);
    setSessionSleeping(standby.id, true);
    render(<TerminalPane session={standby} active={true} onOpenNewShell={onOpenNewShell} />);

    await waitFor(() => expect(onOpenNewShell).toHaveBeenCalledWith("session-standby"));
    expect(onOpenNewShell).toHaveBeenCalledTimes(1);
  });

  it("does not spawn a sleeping standby shell in a hidden tab until it becomes active", async () => {
    const standby = createExitedSession({
      id: "session-standby-hidden",
      backendSessionId: "standby:session-standby-hidden",
      agentType: null,
      providerSession: null,
      agentSessionId: null,
    });
    const onOpenNewShell = vi.fn().mockResolvedValue(undefined);
    setSessionSleeping(standby.id, true);
    const view = render(<TerminalPane session={standby} active={false} onOpenNewShell={onOpenNewShell} />);

    expect(onOpenNewShell).not.toHaveBeenCalled();

    view.rerender(<TerminalPane session={standby} active={true} onOpenNewShell={onOpenNewShell} />);
    await waitFor(() => expect(onOpenNewShell).toHaveBeenCalledWith("session-standby-hidden"));
    expect(onOpenNewShell).toHaveBeenCalledTimes(1);
  });

  it("does not auto-start a sleeping paired shell whose project this machine has not registered", () => {
    // The pane is awake and focused, but there is no registered host/project to spawn against, so
    // starting it could only fail with AGENT_RESUME_INVALID.
    const standby = createExitedSession({
      id: "session-paired-standby",
      workspaceId: PAIRED_WORKSPACE,
      backendSessionId: "standby:session-paired-standby",
      agentType: null,
      providerSession: null,
      agentSessionId: null,
    });
    const onOpenNewShell = vi.fn().mockResolvedValue(undefined);
    setSessionSleeping(standby.id, true);
    render(<TerminalPane session={standby} active={true} onOpenNewShell={onOpenNewShell} />);

    expect(onOpenNewShell).not.toHaveBeenCalled();
    expect(screen.queryByText("Starting shell...")).toBeNull();
  });

  it("auto-starts a sleeping paired shell once its project is registered", () => {
    seedPairedProject();
    const standby = createExitedSession({
      id: "session-paired-registered",
      workspaceId: PAIRED_WORKSPACE,
      backendSessionId: "standby:session-paired-registered",
      agentType: null,
      providerSession: null,
      agentSessionId: null,
    });
    const onOpenNewShell = vi.fn().mockResolvedValue(undefined);
    setSessionSleeping(standby.id, true);
    render(<TerminalPane session={standby} active={true} onOpenNewShell={onOpenNewShell} />);

    expect(onOpenNewShell).toHaveBeenCalledWith("session-paired-registered");
  });

  it("shows a restored standby shell as starting while its shell spawns, never as Shell exited", () => {
    const standby = createExitedSession({
      id: "session-standby-starting",
      backendSessionId: "standby:session-standby-starting",
      agentType: null,
      providerSession: null,
      agentSessionId: null,
    });
    // The spawn never settles, so the pane stays in its starting state for the assertions.
    const onOpenNewShell = vi.fn(() => new Promise<void>(() => undefined));
    setSessionSleeping(standby.id, true);
    render(<TerminalPane session={standby} active={true} onOpenNewShell={onOpenNewShell} />);

    expect(onOpenNewShell).toHaveBeenCalledWith("session-standby-starting");
    expect(screen.getByText("Starting shell...")).toBeInTheDocument();
    expect(screen.queryByText(/^Shell exited/)).toBeNull();
    expect(screen.queryByRole("button", { name: "Open new shell" })).toBeNull();
  });

  it.each([
    { kind: "shell", agent: { agentType: null, providerSession: null }, title: "Shell ready", hint: "Starts when you select this pane.", starting: "Starting shell..." },
    { kind: "agent", agent: {}, title: "Session saved", hint: "Resumes when you select this pane.", starting: "Resuming session..." },
  ])("shows a lazily restored $kind beside the focused pane as waiting, not dead", ({ kind, agent, title, hint, starting }) => {
    const id = `session-lazy-${kind}`;
    const session = createExitedSession({ id, backendSessionId: `standby:${id}`, ...agent });
    // The start never settles, so the pane stays in its starting state for the assertions.
    const start = vi.fn(() => new Promise<void>(() => undefined));
    setSessionSleeping(id, true);
    const pane = (active: boolean) => <TerminalPane session={session} active={active} onOpenNewShell={start} onReconnect={start} />;
    const view = render(pane(false));

    expect(screen.getByRole("heading", { level: 2 })).toHaveTextContent(title);
    expect(screen.getByText(hint)).toBeInTheDocument();
    expect(start).not.toHaveBeenCalled();

    view.rerender(pane(true));
    expect(start).toHaveBeenCalledExactlyOnceWith(id);
    expect(screen.getByRole("heading", { level: 2 })).toHaveTextContent(starting);
    expect(screen.queryByText(hint)).toBeNull();
  });

  it("shows a pane its machine is restoring as in progress, with or without a terminal", () => {
    const continuity = { state: "restoring" as const, owned: true };
    const view = render(<TerminalPane session={{ ...createSession(), continuity }} active={true} />);
    const strip = screen.getByTestId("pane-restoring");
    expect(strip).toHaveTextContent("Restoring this terminal...");
    expect(strip.querySelector(".animate-spin")).not.toBeNull();

    view.rerender(<TerminalPane session={createExitedSession({ continuity })} active={true} />);
    const bar = screen.getByTestId("terminal-pane-overlay");
    expect(bar).toHaveAttribute("data-pane-state", "reconnecting");
    expect(screen.getByRole("heading", { level: 2 })).toHaveTextContent("Restoring this terminal...");
    expect(bar.querySelector(".animate-spin")).not.toBeNull();
    expect(screen.queryByText("Connection lost")).toBeNull();
  });

  it("shows a standby shell that nothing is starting as not running, with a way to start it", () => {
    const standby = createExitedSession({
      id: "session-standby-idle",
      backendSessionId: "standby:session-standby-idle",
      agentType: null,
      providerSession: null,
      agentSessionId: null,
    });
    // Not sleeping, so nothing starts it automatically.
    setSessionSleeping(standby.id, false);
    const onOpenNewShell = vi.fn(() => new Promise<void>(() => undefined));
    render(<TerminalPane session={standby} active={false} onOpenNewShell={onOpenNewShell} />);

    expect(screen.getByText("Shell not running")).toBeInTheDocument();
    expect(screen.queryByText(/^Shell exited/)).toBeNull();
    expect(onOpenNewShell).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Start shell" }));
    expect(onOpenNewShell).toHaveBeenCalledWith("session-standby-idle");
  });

  it("reports why a standby shell failed to start", async () => {
    const standby = createExitedSession({
      id: "session-standby-failed",
      backendSessionId: "standby:session-standby-failed",
      agentType: null,
      providerSession: null,
      agentSessionId: null,
    });
    const onOpenNewShell = vi.fn().mockRejectedValue(new Error("CWD does not exist: /repo/gone"));
    setSessionSleeping(standby.id, true);
    render(<TerminalPane session={standby} active={true} onOpenNewShell={onOpenNewShell} />);

    expect(await screen.findByText("Couldn't start shell")).toBeInTheDocument();
    expect(screen.getByText(/CWD does not exist: \/repo\/gone/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Start shell" })).toBeEnabled();
  });

  it("still reports Shell exited for a local shell whose backend is gone", () => {
    render(
      <TerminalPane
        session={createExitedSession({ agentType: null, providerSession: null })}
        active={true}
        onOpenNewShell={vi.fn()}
      />,
    );

    expect(screen.getByText("Shell exited, reason unknown")).toBeInTheDocument();
    expect(screen.queryByText("Not started yet")).toBeNull();
  });
  it.each([7, 37])("renders the failed shell exit code %s", (exitCode) => {
    render(
      <TerminalPane
        session={createExitedSession({ agentType: null, providerSession: null, exitCode })}
        active={true}
        onOpenNewShell={vi.fn()}
      />,
    );
    const displayedCodes = screen.getByRole("heading", { level: 2 }).textContent?.match(/\d+/g);
    expect(displayedCodes?.map(Number)).toEqual([exitCode]);
  });

  it.each([0, null])("does not show failure digits for exit code %s", (exitCode) => {
    render(
      <TerminalPane
        session={createExitedSession({ agentType: null, providerSession: null, exitCode })}
        active={true}
        onOpenNewShell={vi.fn()}
      />,
    );
    expect(screen.getByRole("heading", { level: 2 }).textContent?.match(/\d+/g)).toBeNull();
  });

  it.each([
    [{ kind: "normalExit" }, 7, "Shell exited on its own (code 7)"],
    [{ kind: "userClosed" }, 1, "Shell was closed"],
    [{ kind: "signalled", signal: 9 }, 1, "Shell was killed by SIGKILL (signal 9)"],
    [{ kind: "oomKilled" }, 1, "Shell was killed: out of memory"],
    [{ kind: "handover" }, null, "Shell exited after a Ferryx update, exit status lost"],
    [{ kind: "crashed" }, -1073741819, "Shell crashed (code 0xC0000005)"],
  ] as const)("names why the process ended: %o", (exitReason, exitCode, heading) => {
    // An agent pane too: its process is known to have ended, so its connection was not lost.
    for (const agent of [{ agentType: null, providerSession: null }, {}]) {
      const view = render(
        <TerminalPane
          session={createExitedSession({ ...agent, exitCode, exitReason })}
          active={true}
          onOpenNewShell={vi.fn()}
        />,
      );
      expect(screen.getByRole("heading", { level: 2 }).textContent).toBe(heading);
      view.unmount();
    }
  });

  it("calls reconnect once with the local session id and disables repeat activation while pending", () => {
    // Given: an exited Omo session with an authoritative provider reference.
    const onReconnect = vi.fn(() => new Promise<void>(() => undefined));
    render(<TerminalPane session={createExitedSession()} active={true} onReconnect={onReconnect} />);

    expect(screen.getByText("OMO", { exact: true })).toBeInTheDocument();
    expect(screen.getByRole("presentation")).toHaveAttribute("src", expect.stringContaining("svg"));

    // When: reconnect is activated by the keyboard-generated click contract, then clicked again.
    const button = screen.getByRole("button", { name: /Reconnect OMO session/i });
    fireEvent.click(button, { detail: 0 });
    fireEvent.click(button);

    // Then: one callback receives the frontend-local id and progress prevents repeats.
    expect(onReconnect).toHaveBeenCalledOnce();
    expect(onReconnect).toHaveBeenCalledWith("session-exited");
    expect(button).toBeDisabled();
    expect(button).toHaveAttribute("aria-busy", "true");
    expect(button).toHaveAccessibleName(/Reconnecting OMO session/i);
    expect(screen.getByText("Reconnecting...", { exact: true })).toBeInTheDocument();
  });

  it("renders deterministic conflict copy and never calls reconnect for a duplicate active claim", () => {
    // Given: another live pane owns the same normalized provider session.
    const exited = createExitedSession();
    const live = createExitedSession({
      id: "session-live-owner",
      backendSessionId: "backend-live-owner",
      lifecycle: "working",
    });
    const onReconnect = vi.fn();

    // When: the exited pane derives its reconnect affordance from both sessions.
    render(
      <TerminalPane
        session={exited}
        sessions={{ [exited.id]: exited, [live.id]: live }}
        active={true}
        onReconnect={onReconnect}
      />,
    );

    // Then: conflict copy explicitly identifies the other pane and no reconnect button exists.
    expect(screen.getByText("This session is already active in another pane (session-live-owner).")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Reconnect OMO session/i })).toBeNull();
    expect(onReconnect).not.toHaveBeenCalled();
  });

  it("renders deterministic unavailable copy for missing and unsupported agent references with no action", () => {
    // Given: exited panes that cannot produce a provider-native resume request.
    const { rerender } = render(
      <TerminalPane
        session={createExitedSession({ providerSession: null, agentSessionId: null })}
        active={true}
        onReconnect={vi.fn()}
      />,
    );

    // Then: a missing reference is distinguished from unsupported resume behavior and shows no action.
    expect(screen.getByText("Session reference unavailable.")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /reconnect/i })).toBeNull();
    rerender(
      <TerminalPane
        session={createExitedSession({ agentType: "unknown-agent" })}
        active={true}
        onReconnect={vi.fn()}
      />,
    );
    expect(screen.getByText(/sessions cannot be reconnected/i)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /reconnect/i })).toBeNull();
  });

  it("renders Open new shell button when an agent session cannot reconnect and onOpenNewShell is provided", () => {
    const onOpenNewShell = vi.fn();
    render(
      <TerminalPane
        session={createExitedSession({ agentType: "copilot", providerSession: null, agentSessionId: null })}
        active={true}
        onOpenNewShell={onOpenNewShell}
      />,
    );

    expect(screen.getByText("Session reference unavailable.")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /reconnect/i })).toBeNull();
    const openShellButton = screen.getByRole("button", { name: "Open new shell" });
    expect(openShellButton).toBeInTheDocument();
    fireEvent.click(openShellButton);
    expect(onOpenNewShell).toHaveBeenCalledWith("session-exited");
  });

  it("shows deterministic typed failure copy and exposes retry", () => {
    // Given: a reconnect attempt rejected an invalid provider reference.
    const onReconnect = vi.fn();
    render(
      <TerminalPane
        session={createExitedSession({
          reconnectLifecycle: "failed",
          reconnectError: { code: "AGENT_RESUME_INVALID", message: "backend wording is not UI copy" },
        })}
        active={true}
        onReconnect={onReconnect}
      />,
    );

    // When: retry is activated.
    expect(screen.getByText("This session has an invalid reconnect reference.")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /Retry OMO session/i }));

    // Then: retry targets the same frontend-local session.
    expect(onReconnect).toHaveBeenCalledOnce();
    expect(onReconnect).toHaveBeenCalledWith("session-exited");
  });

  it.each(["validating", "spawning", "binding"] as const)(
    "shows disabled reconnect progress while %s",
    (reconnectLifecycle) => {
      // Given: the reconnect transaction is in a non-idle phase.
      const onReconnect = vi.fn();
      render(
        <TerminalPane
          session={createExitedSession({ reconnectLifecycle })}
          active={true}
          onReconnect={onReconnect}
        />,
      );

      // Then: progress is announced and repeat activation is blocked.
      const button = screen.getByRole("button", { name: /Reconnecting OMO session/i });
      expect(button).toBeDisabled();
      expect(button).toHaveAttribute("aria-busy", "true");
      expect(screen.getByText("Reconnecting...", { exact: true })).toBeInTheDocument();
      fireEvent.click(button);
      expect(onReconnect).not.toHaveBeenCalled();
    },
  );

  it("never renders a reconnect surface over a live native terminal", () => {
    // Given: a live backend session that can paint a native surface.
    render(
      <TerminalPane
        session={{
          ...createSession(),
          agentType: "omo",
          providerSession: { key: "session_id", id: "provider-live" },
        }}
        active={true}
        onReconnect={vi.fn()}
      />,
    );

    // Then: the native pane remains and no disconnected action overlays it.
    expect(screen.getByTestId("native-terminal-pane")).toBeInTheDocument();
    expect(screen.queryByText("Connection lost")).toBeNull();
    expect(screen.queryByRole("button", { name: /reconnect/i })).toBeNull();
  });

  it("distinguishes an exited shell replacement from agent resume", () => {
    // Given: an ordinary shell whose backend exited.
    const onOpenNewShell = vi.fn();
    render(
      <TerminalPane
        session={createExitedSession({ agentType: null, providerSession: null })}
        active={true}
        onOpenNewShell={onOpenNewShell}
      />,
    );

    // When: the user explicitly requests a fresh shell using keyboard activation.
    fireEvent.click(screen.getByRole("button", { name: "Open new shell" }), { detail: 0 });

    // Then: the callback receives the local pane session id and resume is never implied.
    expect(onOpenNewShell).toHaveBeenCalledOnce();
    expect(onOpenNewShell).toHaveBeenCalledWith("session-exited");
    expect(screen.queryByRole("button", { name: /reconnect/i })).toBeNull();
    expect(screen.getByText("Shell exited, reason unknown")).toBeInTheDocument();
  });

  it("replaces an unknown stored backend failure on an exited shell pane with a plain sentence", () => {
    const onOpenNewShell = vi.fn();
    render(
      <TerminalPane
        session={createExitedSession({
          agentType: null,
          providerSession: null,
          backendUnavailableReason:
            "CWD does not exist: cwd|rtd info error: No such file or directory",
        })}
        active={true}
        onOpenNewShell={onOpenNewShell}
      />,
    );

    expect(screen.getByText("Shell exited, reason unknown")).toBeInTheDocument();
    expect(screen.getByText("Recovery stopped for an unexpected reason.")).toBeInTheDocument();
    expect(screen.queryByText(/CWD does not exist/)).toBeNull();
    expect(screen.getByRole("button", { name: /open new shell/i })).toBeInTheDocument();
  });

  it("keeps an exited shell action unavailable when the application did not wire replacement", () => {
    render(
      <TerminalPane
        session={createExitedSession({ agentType: null, providerSession: null })}
        active={true}
      />,
    );

    expect(screen.getByRole("button", { name: "Open new shell" })).toBeDisabled();
  });

  it("shows Session disconnected when session.agentType is null but session.providerSession is present", () => {
    render(
      <TerminalPane
        session={createExitedSession({
          agentType: null,
          providerSession: { key: "session_id", id: "omo-provider-1" },
        })}
        active={true}
      />,
    );

    expect(screen.getByText("Connection lost")).toBeInTheDocument();
    expect(screen.queryByText(/^Shell exited/)).toBeNull();
  });

  it("shows Session disconnected when session.agentType is null but activity identifies an agent", () => {
    render(
      <TerminalPane
        session={createExitedSession({
          agentType: null,
          providerSession: null,
        })}
        activity={{
          state: "done",
          title: "Claude turn",
          isAgent: true,
          agentType: "claude",
        }}
        active={true}
      />,
    );

    expect(screen.getByText("Connection lost")).toBeInTheDocument();
    expect(screen.getByText("Claude Code")).toBeInTheDocument();
    expect(screen.queryByText(/^Shell exited/)).toBeNull();
  });

  it("renders the exited shell overlay when lifecycle is exited even if backendSessionId is not null", () => {
    render(
      <TerminalPane
        session={{
          ...createSession("session-live-to-exited"),
          backendSessionId: "backend-still-set-after-kill",
          lifecycle: "exited",
        }}
        active={true}
      />,
    );

    expect(screen.getByText("Shell exited, reason unknown")).toBeInTheDocument();
  });

  it("renders retained recovery as a reconnecting spinner without declaring exit or offering manual retry", () => {
    const onRefreshSessionIdentity = vi.fn();
    const onOpenNewShell = vi.fn();
    render(
      <TerminalPane
        session={{
          ...createSession("session-recovering"),
          incarnation: "inc-live",
          recoveryState: { phase: "recovering", reason: "Owner daemon unavailable" },
        }}
        active={true}
        onRefreshSessionIdentity={onRefreshSessionIdentity}
        onOpenNewShell={onOpenNewShell}
      />,
    );

    expect(screen.getByText("Reconnecting...")).toBeInTheDocument();
    expect(screen.queryByText("Owner daemon unavailable")).toBeNull();
    expect(screen.queryByText(/^Shell exited/)).toBeNull();
    expect(screen.queryByRole("button", { name: "Retry session recovery" })).toBeNull();
    expect(onOpenNewShell).not.toHaveBeenCalled();
  });

  it("renders blocked recovery with retry only when the backend is still held", () => {
    const onOpenNewShell = vi.fn();
    render(
      <TerminalPane
        session={{
          ...createExitedSession({ backendSessionId: "backend-unknown", lifecycle: "working" }),
          recoveryState: { phase: "blocked", reason: "Authentication required" },
        }}
        active={true}
        onOpenNewShell={onOpenNewShell}
      />,
    );

    expect(screen.getByText("Session recovery blocked")).toBeInTheDocument();
    expect(screen.getByText("Recovery stopped for an unexpected reason.")).toBeInTheDocument();
    expect(screen.queryByText("Authentication required")).toBeNull();
    // The pane still holds a live backend id, so a replacement shell would be refused with
    // AGENT_RESUME_INVALID; the retry affordance stays and no dead new-shell button is painted.
    expect(screen.queryByRole("button", { name: "Open new shell" })).toBeNull();
    expect(onOpenNewShell).not.toHaveBeenCalled();
  });

  it("keeps SSH recovery outcomes ahead of stale remote transport state", () => {
    const session = {
      ...createSession("ssh-recovering"),
      workspaceId: "ssh:remote-host-1",
      recoveryState: { phase: "recovering" as const, reason: "Owner daemon unavailable" },
      remoteConnectionState: "disconnected" as const,
    };
    const onRefreshSessionIdentity = vi.fn();
    render(
      <TerminalPane
        session={session}
        active={true}
        onRefreshSessionIdentity={onRefreshSessionIdentity}
      />,
    );

    expect(screen.getByText("Reconnecting...")).toBeInTheDocument();
    expect(screen.queryByText("Owner daemon unavailable")).toBeNull();
    expect(screen.queryByRole("button", { name: "Retry session recovery" })).toBeNull();
  });

  it("renders Open new shell button for exited paired session when machineFeaturesEnabled is true", () => {
    remoteHostStore.setState(s => ({ ...s, nativeStatus: "ready", machineFeaturesEnabled: true }));
    seedPairedProject();
    const onOpenNewShell = vi.fn();
    const pairedSession: TerminalSession = {
      id: "paired-pane",
      workspaceId: "daemon:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
      cwd: "/remote/repo",
      worktree: null,
      backendSessionId: null,
      lifecycle: "exited",
    };
    render(
      <TerminalPane
        session={pairedSession}
        active={true}
        onOpenNewShell={onOpenNewShell}
      />,
    );

    expect(screen.queryByTestId("paired-terminal-unavailable")).toBeNull();
    expect(screen.getByTestId("terminal-pane-overlay")).toHaveAttribute("data-pane-state", "disconnected");
    expect(screen.getByTestId("terminal-pane-overlay")).toHaveAttribute("data-paired", "true");
    expect(screen.queryByText(/^Shell exited/)).toBeNull();
    const btn = screen.getByRole("button", { name: "Open new shell" });
    expect(btn).toBeInTheDocument();
    fireEvent.click(btn);
    expect(onOpenNewShell).toHaveBeenCalledWith("paired-pane");
    remoteHostStore.reset();
  });

  it("renders Paired terminal unavailable when machineFeaturesEnabled is false", () => {
    remoteHostStore.setState(s => ({ ...s, nativeStatus: "ready", machineFeaturesEnabled: false }));
    const pairedSession: TerminalSession = {
      id: "paired-pane",
      workspaceId: "daemon:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
      cwd: "/remote/repo",
      worktree: null,
      backendSessionId: null,
      lifecycle: "exited",
    };
    render(
      <TerminalPane
        session={pairedSession}
        active={true}
      />,
    );

    expect(screen.getByTestId("paired-terminal-unavailable")).toBeInTheDocument();
    remoteHostStore.reset();
  });

  it("offers the paired escape once machine features turn on while the pane stays mounted", () => {
    // Given: a mounted paired pane rendered while native paired support is still off.
    remoteHostStore.setState(s => ({ ...s, nativeStatus: "ready", machineFeaturesEnabled: false }));
    seedPairedProject();
    const pairedSession: TerminalSession = {
      id: "paired-pane",
      workspaceId: "daemon:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
      cwd: "/remote/repo",
      worktree: null,
      backendSessionId: null,
      lifecycle: "exited",
    };
    render(<TerminalPane session={pairedSession} active={true} onOpenNewShell={vi.fn()} />);
    expect(screen.getByTestId("paired-terminal-unavailable")).toBeInTheDocument();

    // When: the store flips machine features on without the pane re-rendering from its parent.
    act(() => {
      remoteHostStore.setState(s => ({ ...s, machineFeaturesEnabled: true }));
    });

    // Then: the pane follows the store and offers the replacement shell.
    expect(screen.queryByTestId("paired-terminal-unavailable")).toBeNull();
    expect(screen.getByRole("button", { name: "Open new shell" })).toBeEnabled();
    remoteHostStore.reset();
  });

  it("shows Reconnecting and auto-retries for a disconnected paired pane", async () => {
    vi.useFakeTimers();
    try {
      // Given: a paired pane that still owns its backend but whose process view exited.
      const onAutoReconnect = vi.fn().mockResolvedValue(undefined);
      const onReconnect = vi.fn();
      const onOpenNewShell = vi.fn();
      const pairedSession: TerminalSession = {
        ...createSession("paired-owned"),
        workspaceId: "daemon:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
        backendSessionId: "backend-paired-owned",
        lifecycle: "exited",
      };
      render(
        <TerminalPane
          session={pairedSession}
          active={true}
          onAutoReconnect={onAutoReconnect}
          onReconnect={onReconnect}
          onOpenNewShell={onOpenNewShell}
        />,
      );

      expect(screen.getByTestId("terminal-pane-overlay")).toHaveAttribute("data-paired", "true");
      expect(screen.getByTestId("terminal-pane-overlay")).toHaveAttribute("data-pane-state", "reconnecting");
      expect(screen.queryByText(/^Shell exited/)).toBeNull();
      expect(screen.getByRole("heading", { name: "Reconnecting..." })).toBeInTheDocument();
      expect(screen.queryByRole("button", { name: "Reconnect" })).toBeNull();

      await act(async () => {
        await vi.advanceTimersByTimeAsync(2_000);
      });
      expect(onAutoReconnect).toHaveBeenCalledExactlyOnceWith("paired-owned");
      expect(onReconnect).not.toHaveBeenCalled();
      expect(onOpenNewShell).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it("says it is reconnecting to the paired machine while a paired pane reconnects", () => {
    const pairedSession: TerminalSession = {
      ...createSession("paired-reconnecting"),
      workspaceId: "daemon:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
      backendSessionId: "backend-paired-reconnecting",
      remoteConnectionState: "reconnecting",
    };
    render(<TerminalPane session={pairedSession} active={true} />);

    expect(screen.getByTestId("terminal-pane-overlay")).toHaveAttribute("data-pane-state", "reconnecting");
    expect(screen.getByTestId("terminal-pane-overlay")).toHaveAttribute("data-paired", "true");
    expect(screen.getByRole("heading", { name: "Reconnecting..." })).toBeInTheDocument();
  });

  it("shows Reconnecting session... overlay when a local session is reconnecting", () => {
    const reconnectingSession: TerminalSession = {
      ...createSession("session-reconnecting"),
      remoteConnectionState: "reconnecting",
    };
    render(<TerminalPane session={reconnectingSession} active={true} />);

    expect(screen.getByText("Reconnecting...")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Open new shell" })).toBeNull();
  });

  it("offers Open new shell on a reconnecting local agent session without recovery state", async () => {
    const onOpenNewShell = vi.fn().mockResolvedValue(undefined);
    const reconnectingAgent: TerminalSession = {
      ...createSession("session-agent-reconnecting"),
      agentType: "omo",
      remoteConnectionState: "reconnecting",
    };
    render(<TerminalPane session={reconnectingAgent} active={true} onOpenNewShell={onOpenNewShell} />);

    expect(screen.getByRole("heading", { name: "Reconnecting..." })).toBeInTheDocument();
    const button = screen.getByRole("button", { name: "Open new shell" });
    expect(button).not.toBeDisabled();
    fireEvent.click(button);
    expect(onOpenNewShell).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Confirm replacing running session" }));
    await waitFor(() => expect(onOpenNewShell).toHaveBeenCalledWith("session-agent-reconnecting"));
    expect(onOpenNewShell).toHaveBeenCalledTimes(1);
  });

  it("offers Open new shell on a reconnecting local shell session without recovery state", async () => {
    const onOpenNewShell = vi.fn().mockResolvedValue(undefined);
    const reconnectingShell: TerminalSession = {
      ...createSession("session-shell-reconnecting"),
      remoteConnectionState: "reconnecting",
    };
    render(<TerminalPane session={reconnectingShell} active={true} onOpenNewShell={onOpenNewShell} />);

    expect(screen.getByRole("heading", { name: "Reconnecting..." })).toBeInTheDocument();
    const button = screen.getByRole("button", { name: "Open new shell" });
    expect(button).not.toBeDisabled();
    fireEvent.click(button);
    expect(onOpenNewShell).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Confirm replacing running session" }));
    await waitFor(() => expect(onOpenNewShell).toHaveBeenCalledWith("session-shell-reconnecting"));
    expect(onOpenNewShell).toHaveBeenCalledTimes(1);
  });

  it("offers Reconnect shell on an exited local session when backendSessionId is present and onReconnect is wired", () => {
    const onReconnect = vi.fn();
    const onOpenNewShell = vi.fn();
    const sessionWithBackend: TerminalSession = {
      ...createSession("session-recoverable"),
      backendSessionId: "backend-recoverable-pty",
      lifecycle: "exited",
    };
    render(
      <TerminalPane
        session={sessionWithBackend}
        active={true}
        onReconnect={onReconnect}
        onOpenNewShell={onOpenNewShell}
      />,
    );

    expect(screen.getByText("Shell exited, reason unknown")).toBeInTheDocument();
    const reconnectBtn = screen.getByRole("button", { name: "Reconnect" });
    expect(reconnectBtn).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Open new shell" })).toBeInTheDocument();

    fireEvent.click(reconnectBtn);
    expect(onReconnect).toHaveBeenCalledOnce();
    expect(onReconnect).toHaveBeenCalledWith("session-recoverable");
  });

  it("forwards onRefreshSessionIdentity to NativeTerminalPane", () => {
    const session = createSession();
    const onRefreshSessionIdentity = vi.fn();
    render(
      <TerminalPane
        session={session}
        active={true}
        onRefreshSessionIdentity={onRefreshSessionIdentity}
      />,
    );
    expect(vi.mocked(NativeTerminalPane).mock.calls[0]?.[0]).toEqual(
      expect.objectContaining({ onRefreshSessionIdentity }),
    );
  });

  describe.each([
    ["local", "ws-local"],
    ["ssh", "ssh:host-a"],
    ["paired", "daemon:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef"],
  ] as const)("parameterized %s recovery presentation under equivalent outcomes", (transport, workspaceId) => {
    it("renders blocked reason, corrective retry, and no dead new terminal escape", () => {
      const dispose = vi.fn();
      const onRefreshSessionIdentity = vi.fn().mockReturnValue(dispose);
      const onOpenNewShell = vi.fn();
      const blockedSession: TerminalSession = {
        ...createSession(`${transport}-blocked`),
        workspaceId,
        backendSessionId: `backend-${transport}-123`,
        incarnation: "inc-1",
        recoveryState: { phase: "blocked", reason: "Identity conflict detected" },
      };

      const { unmount } = render(
        <TerminalPane
          session={blockedSession}
          active={true}
          onRefreshSessionIdentity={onRefreshSessionIdentity}
          onOpenNewShell={onOpenNewShell}
        />,
      );

      expect(screen.getByText("Session recovery blocked")).toBeInTheDocument();
      expect(screen.getByRole("status")).toHaveTextContent("Recovery stopped for an unexpected reason.");
      expect(screen.queryByText("Identity conflict detected")).toBeNull();
      const retryBtn = screen.getByRole("button", { name: "Retry session recovery" });
      expect(retryBtn).toBeInTheDocument();
      // A blocked pane keeps its real backend session id, so replacement is never admissible:
      // painting the button would only produce AGENT_RESUME_INVALID.
      expect(screen.queryByRole("button", { name: "Open new shell" })).toBeNull();

      fireEvent.click(retryBtn);
      expect(onRefreshSessionIdentity).toHaveBeenCalledWith(`${transport}-blocked`, expect.any(Function));
      expect(dispose).not.toHaveBeenCalled();
      expect(onOpenNewShell).not.toHaveBeenCalled();

      // While in flight, Retry disables duplicate presses and signals busy state
      expect(retryBtn).toBeDisabled();
      expect(retryBtn).toHaveAttribute("aria-busy", "true");
      fireEvent.click(retryBtn);
      expect(onRefreshSessionIdentity).toHaveBeenCalledTimes(1);

      // Unmounting cleans up active admission subscription
      unmount();
      expect(dispose).toHaveBeenCalledTimes(1);
    });
  });

  it("renders blocked agent session without a dead new terminal escape or resume call", () => {
    const onRefreshSessionIdentity = vi.fn();
    const onOpenNewShell = vi.fn();
    const blockedAgent: TerminalSession = {
      ...createSession("agent-blocked"),
      backendSessionId: "backend-agent-999",
      agentType: "claude",
      providerSession: { key: "session_id", id: "agent-persisted" },
      recoveryState: { phase: "blocked", reason: "Agent authority revoked" },
    };

    render(
      <TerminalPane
        session={blockedAgent}
        active={true}
        onRefreshSessionIdentity={onRefreshSessionIdentity}
        onOpenNewShell={onOpenNewShell}
      />,
    );

    expect(screen.getByText("Session recovery blocked")).toBeInTheDocument();
    expect(screen.getByText("Recovery stopped for an unexpected reason.")).toBeInTheDocument();
    expect(screen.queryByText("Agent authority revoked")).toBeNull();
    expect(screen.queryByRole("button", { name: "Open new shell" })).toBeNull();
    expect(screen.getByRole("button", { name: "Retry session recovery" })).toBeInTheDocument();
    expect(onOpenNewShell).not.toHaveBeenCalled();
  });

  it("does not auto spawn or reconnect when sleeping session recoveryState is exited", () => {
    const onOpenNewShell = vi.fn();
    const onReconnect = vi.fn();
    const exitedRetainedSession: TerminalSession = {
      ...createExitedSession({
        id: "session-retained-exited",
        backendSessionId: "backend-retained-1",
        agentType: null,
        providerSession: null,
        agentSessionId: null,
      }),
      recoveryState: { phase: "exited", reason: null },
    };

    setSessionSleeping(exitedRetainedSession.id, true);
    render(
      <TerminalPane
        session={exitedRetainedSession}
        active={true}
        onOpenNewShell={onOpenNewShell}
        onReconnect={onReconnect}
      />,
    );

    expect(onOpenNewShell).not.toHaveBeenCalled();
    expect(onReconnect).not.toHaveBeenCalled();
    expect(screen.getByText("Shell exited, reason unknown")).toBeInTheDocument();
    const newShellBtn = screen.getByRole("button", { name: "Open new shell" });
    expect(newShellBtn).toBeInTheDocument();
    expect(newShellBtn).toBeEnabled();

    fireEvent.click(newShellBtn);
    expect(onOpenNewShell).toHaveBeenCalledWith("session-retained-exited");
  });

  it("does not auto reconnect an agent session when sleeping and recoveryState is exited", () => {
    const onOpenNewShell = vi.fn();
    const onReconnect = vi.fn();
    const exitedAgentSession: TerminalSession = {
      ...createExitedSession({
        id: "session-agent-exited",
        backendSessionId: "backend-agent-1",
        agentType: "omo",
        providerSession: { key: "session_id", id: "omo-1" },
      }),
      recoveryState: { phase: "exited", reason: null },
    };

    setSessionSleeping(exitedAgentSession.id, true);
    render(
      <TerminalPane
        session={exitedAgentSession}
        active={true}
        onOpenNewShell={onOpenNewShell}
        onReconnect={onReconnect}
      />,
    );

    expect(onOpenNewShell).not.toHaveBeenCalled();
    expect(onReconnect).not.toHaveBeenCalled();
    expect(screen.getByText("Connection lost")).toBeInTheDocument();
    const reconnectBtn = screen.getByRole("button", { name: /Reconnect/i });
    expect(reconnectBtn).toBeInTheDocument();
  });

  it("suppresses auto-spawn on transition into recoveryState exited even when sleeping and active", () => {
    const onOpenNewShell = vi.fn();
    const onReconnect = vi.fn();
    const baseSession: TerminalSession = {
      ...createExitedSession({
        id: "session-transition-exited",
        backendSessionId: "backend-transition-1",
        agentType: null,
        providerSession: null,
        agentSessionId: null,
      }),
      recoveryState: { phase: "recovering", reason: "Attempting reconnect" },
    };

    setSessionSleeping(baseSession.id, true);
    const { rerender } = render(
      <TerminalPane
        session={baseSession}
        active={true}
        onOpenNewShell={onOpenNewShell}
        onReconnect={onReconnect}
      />,
    );

    expect(onOpenNewShell).not.toHaveBeenCalled();
    expect(onReconnect).not.toHaveBeenCalled();

    // Transition recoveryState into exited while remaining sleeping and active
    rerender(
      <TerminalPane
        session={{
          ...baseSession,
          recoveryState: { phase: "exited", reason: null },
        }}
        active={true}
        onOpenNewShell={onOpenNewShell}
        onReconnect={onReconnect}
      />,
    );

    expect(onOpenNewShell).not.toHaveBeenCalled();
    expect(onReconnect).not.toHaveBeenCalled();
    expect(screen.getByText("Shell exited, reason unknown")).toBeInTheDocument();
    const newShellBtn = screen.getByRole("button", { name: "Open new shell" });
    expect(newShellBtn).toBeInTheDocument();
    expect(newShellBtn).toBeEnabled();
  });

  it("maps raw recovery block codes to readable copy and shows retry feedback on blocked recovery", () => {
    let report: ((res: import("../state/workspaceStore").LocalRecoveryAdmissionResult) => void) | null = null;
    const onRefreshSessionIdentity = vi.fn((_id, cb) => {
      report = cb;
      return () => undefined;
    });
    render(
      <TerminalPane
        session={{
          ...createSession("blocked-code"),
          recoveryState: { phase: "blocked", reason: "PAIRED_HOST_UNAUTHORIZED" },
        }}
        active={true}
        onRefreshSessionIdentity={onRefreshSessionIdentity}
      />,
    );

    const status = screen.getByRole("status");
    expect(status).not.toHaveTextContent("PAIRED_HOST_UNAUTHORIZED");
    expect(status).toHaveAttribute("title", "PAIRED_HOST_UNAUTHORIZED");

    const retry = screen.getByRole("button", { name: "Retry session recovery" });
    fireEvent.click(retry);
    expect(retry).toBeDisabled();
    expect(retry).toHaveAttribute("aria-busy", "true");

    act(() => {
      report?.({ kind: "blocked", reason: "PAIRED_HOST_UNAUTHORIZED" });
    });
    expect(retry).toBeEnabled();
    expect(status).toHaveTextContent(/Retry didn't reconnect/);
  });

  it("shows Reconnecting and auto-retries when a paired machine is unreachable, and keeps Machine settings when expired", async () => {
    vi.useFakeTimers();
    const refreshSpy = vi.spyOn(pairedHostInventory, "refresh").mockResolvedValue(undefined);
    remoteHostStore.setState(s => ({ ...s, nativeStatus: "ready", machineFeaturesEnabled: false }));
    const received: string[] = [];
    const listener = (e: Event) => received.push((e as CustomEvent<{ section: string }>).detail.section);
    window.addEventListener("ferryx:open-settings", listener);
    try {
      const baseSession: TerminalSession = {
        id: "paired-pane-actions",
        workspaceId: "daemon:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
        cwd: "/remote/repo",
        worktree: null,
        backendSessionId: null,
        lifecycle: "exited",
      };
      const { rerender } = render(<TerminalPane session={baseSession} active={true} />);
      expect(screen.getByTestId("paired-terminal-unavailable")).toHaveTextContent("Reconnecting...");
      expect(screen.queryByRole("button", { name: "Check again" })).toBeNull();
      expect(screen.queryByRole("button", { name: "Machine settings" })).toBeNull();

      await act(async () => {
        await vi.advanceTimersByTimeAsync(PANE_RECONNECT_RETRY_DELAYS_MS[0]);
      });
      expect(refreshSpy).toHaveBeenCalledTimes(1);

      rerender(<TerminalPane session={{ ...baseSession, remoteConnectionState: "expired" }} active={true} />);
      expect(screen.getByText("Remote session ended")).toBeInTheDocument();
      fireEvent.click(screen.getByRole("button", { name: "Machine settings" }));
      expect(received).toEqual(["remote"]);
    } finally {
      refreshSpy.mockRestore();
      window.removeEventListener("ferryx:open-settings", listener);
      remoteHostStore.reset();
      vi.useRealTimers();
    }
  });

  it("auto-respawns a plain SSH shell pane when the remote session is confirmed gone", () => {
    const session = createExitedSession({
      id: "ssh-shell-gone",
      workspaceId: "ssh:host:project",
      backendSessionId: "standby:ssh-shell-gone",
      agentType: null,
      providerSession: null,
      agentSessionId: null,
      backendUnavailableReason: "remote_session_gone",
    });
    const onOpenNewShell = vi.fn(async () => undefined);
    render(<TerminalPane session={session} active={true} onOpenNewShell={onOpenNewShell} />);
    expect(onOpenNewShell).toHaveBeenCalledExactlyOnceWith("ssh-shell-gone");
  });

  it("retries auto-resume on a remote-gone pane after transient outage errors and wakes on online", async () => {
    vi.useFakeTimers();
    try {
      seedPairedProject();
      const session = createExitedSession({
        id: "paired-agent-reboot",
        workspaceId: PAIRED_WORKSPACE,
        backendSessionId: "standby:paired-agent-reboot",
        backendUnavailableReason: "remote_session_gone",
      });
      let calls = 0;
      const onReconnect = vi.fn(async () => {
        calls += 1;
        if (calls < 3) {
          throw { code: "HOST_UNAVAILABLE", message: "Host is still rebooting" };
        }
      });

      render(<TerminalPane session={session} active={true} onReconnect={onReconnect} />);
      expect(onReconnect).toHaveBeenCalledTimes(1);

      // First failure schedules 2s backoff retry.
      await act(async () => {
        await Promise.resolve();
        await vi.advanceTimersByTimeAsync(2_000);
      });
      expect(onReconnect).toHaveBeenCalledTimes(2);

      // Second failure schedules 5s backoff, but window "online" wakes immediately.
      await act(async () => {
        await Promise.resolve();
        window.dispatchEvent(new Event("online"));
        await Promise.resolve();
      });
      expect(onReconnect).toHaveBeenCalledTimes(3);
    } finally {
      vi.useRealTimers();
    }
  });
});
