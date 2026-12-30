import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

const pairedOwner = vi.hoisted(() => ({ capabilities: vi.fn(async () => ({})), projects: vi.fn(), sessions: vi.fn() }));
vi.mock("../lib/pairedDaemonProject", async (importOriginal) => ({
  ...await importOriginal<typeof import("../lib/pairedDaemonProject")>(),
  createPairedDaemonProjectAdapter: () => pairedOwner,
}));

import type { PaneContinuity, RegisteredProject, TerminalSession, TerminalSessionSummary, Worktree } from "../lib/types";
import { listPairedProjectWorktrees } from "./pairedProjectWorktrees";
import { remoteHostStore } from "./remoteHostStore";
import { clearWorkspaceSnapshot, setWorkspaceSnapshot } from "./workspaceSnapshotCache";
import { useWorkspaceRuntime, type WorkspaceRuntimeServices } from "./workspaceRuntime";
import { localRecoveryBlockReason, useWorkspaceStore, workspaceReducer, type WorkspaceServices, type WorkspaceState } from "./workspaceStore";

const alpha: Worktree = {
  path: "/repo/alpha",
  head: "aaa",
  branch: "refs/heads/ferryx/ws/alpha",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

const beta: Worktree = {
  path: "/repo/beta",
  head: "bbb",
  branch: "refs/heads/ferryx/ws/beta",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

function stateWithVisibleTab(
  worktreePath: string,
  options: { activeWorktreePath: string | null; backendSessionId?: string },
): WorkspaceState {
  return {
    worktrees: [alpha, beta],
    activeWorktreePath: options.activeWorktreePath,
    sessions: {
      "session-live": {
        id: "session-live",
        cwd: worktreePath,
        worktreePath,
        workspaceId: "default",
        worktree: { wsId: "ws", slug: "live" },
        backendSessionId: options.backendSessionId ?? "backend-live",
        lifecycle: "running",
      },
    },
    layout: {
      tabs: [{ id: "tab-live", label: "live", sessionId: "session-live" }],
      activeTabId: "tab-live",
      layoutsByTabId: {
        "tab-live": {
          root: { type: "leaf", leafId: "leaf-live" },
          activeLeafId: "leaf-live",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-live": "session-live" },
        },
      },
    },
    worktreeLayouts: {},
    unreadTabIds: {},
    unreadWorktreePaths: {},
    activityBySessionId: {},
  } as unknown as WorkspaceState;
}

const tabIds = (state: WorkspaceState) => state.layout.tabs.map((tab) => tab.id);
const parkedTabIds = (state: WorkspaceState, path: string) =>
  state.worktreeLayouts?.[path]?.tabs.map((tab) => tab.id);

describe("clicking a worktree never destroys the panes on screen", () => {
  it("keeps the visible tabs when the clicked worktree owns them but the active row is gone", () => {
    const state = stateWithVisibleTab(alpha.path, { activeWorktreePath: null });

    const next = workspaceReducer(state, { type: "SELECT_WORKTREE", path: alpha.path });

    expect(tabIds(next)).toEqual(["tab-live"]);
    expect(next.activeWorktreePath).toBe(alpha.path);
    expect(next.sessions["session-live"]).toBe(state.sessions["session-live"]);
  });

  it("parks the visible tabs under their own worktree so switching back restores them", () => {
    const state = stateWithVisibleTab(alpha.path, { activeWorktreePath: null });

    const switched = workspaceReducer(state, { type: "SELECT_WORKTREE", path: beta.path });
    expect(tabIds(switched)).toEqual([]);
    expect(switched.activeWorktreePath).toBe(beta.path);
    expect(parkedTabIds(switched, alpha.path)).toEqual(["tab-live"]);

    const back = workspaceReducer(switched, { type: "SELECT_WORKTREE", path: alpha.path });
    expect(tabIds(back)).toEqual(["tab-live"]);
    expect(back.activeWorktreePath).toBe(alpha.path);
  });

  it("never parks the outgoing layout under the worktree it is switching to", () => {
    const state = stateWithVisibleTab(beta.path, { activeWorktreePath: null });

    const next = workspaceReducer(state, { type: "SELECT_WORKTREE", path: beta.path });

    expect(tabIds(next)).toEqual(["tab-live"]);
    expect(next.worktreeLayouts?.[beta.path]).toBeUndefined();
  });
});

describe("a worktree refresh never destroys a session the daemon still runs", () => {
  it("keeps the session and its tab when the listing no longer names its worktree", () => {
    const state = stateWithVisibleTab(alpha.path, { activeWorktreePath: alpha.path });

    const next = workspaceReducer(state, {
      type: "SET_WORKTREES",
      worktrees: [beta],
      retainedSessionIds: ["backend-live"],
    });

    expect(next.sessions["session-live"]).toBe(state.sessions["session-live"]);
    expect(tabIds(next)).toEqual(["tab-live"]);
    expect(next.activeWorktreePath).toBe(alpha.path);
  });

  it("prunes a session the daemon no longer runs", () => {
    const state = stateWithVisibleTab(alpha.path, { activeWorktreePath: alpha.path });

    const next = workspaceReducer(state, {
      type: "SET_WORKTREES",
      worktrees: [beta],
      retainedSessionIds: [],
    });

    expect(next.sessions["session-live"]).toBeUndefined();
    expect(tabIds(next)).toEqual([]);
    expect(next.activeWorktreePath).toBe(beta.path);
  });

  it("keeps a parked layout whose tab is still running", () => {
    const state = stateWithVisibleTab(alpha.path, { activeWorktreePath: null });
    const parked: WorkspaceState = {
      ...state,
      layout: {
        tabs: [],
        activeTabId: null,
        layoutsByTabId: {},
      } as unknown as WorkspaceState["layout"],
      worktreeLayouts: { [alpha.path]: state.layout },
    };

    const next = workspaceReducer(parked, {
      type: "SET_WORKTREES",
      worktrees: [beta],
      retainedSessionIds: ["backend-live"],
    });

    expect(parkedTabIds(next, alpha.path)).toEqual(["tab-live"]);
    expect(next.sessions["session-live"]).toBeDefined();
  });
});

describe("worktree sync edge cases", () => {
  it("keeps parked layouts keyed by a raw Windows path", () => {
    const win: Worktree = { ...alpha, path: "C:\\Users\\dev\\Repo" };
    const state = stateWithVisibleTab(win.path, { activeWorktreePath: null });
    const parked = {
      ...state,
      layout: { tabs: [], activeTabId: null, layoutsByTabId: {} } as unknown as WorkspaceState["layout"],
      worktreeLayouts: { [win.path]: state.layout },
      activeWorktreePath: beta.path,
    } as unknown as WorkspaceState;

    const next = workspaceReducer(parked, { type: "SET_WORKTREES", worktrees: [win, beta], retainedSessionIds: [] });

    expect(parkedTabIds(next, win.path)).toEqual(["tab-live"]);
  });

  it("skips pruning and closing when the live inventory cannot be read", async () => {
    const closeTerminal = vi.fn(async () => undefined);
    const services: WorkspaceServices = {
      ensureTerminalEvents: vi.fn(async () => undefined), spawnTerminal: vi.fn(async () => "unused"),
      getTerminalCwd: vi.fn(async () => null), closeTerminal, waitForTerminalExit: vi.fn(async () => undefined),
      listTerminalSessions: vi.fn(async () => { throw new Error("inventory down"); }),
    };
    const { result, unmount } = renderHook(() => useWorkspaceStore({ workspaceId: "default", initialWorktrees: [alpha, beta], services }));
    await act(async () => {
      result.current.restoreWorkspace({ ...stateWithVisibleTab(alpha.path, { activeWorktreePath: alpha.path }), workspaceId: "default" } as WorkspaceState);
    });
    await act(async () => { await result.current.syncWorktrees([beta]); });
    expect(closeTerminal).not.toHaveBeenCalled();
    expect(result.current.state.sessions["session-live"]).toBeDefined();
    expect(result.current.state.worktrees.map((w) => w.path)).toEqual([alpha.path, beta.path]);
    unmount();
  });
});

describe("what a worktree listing may take away", () => {
  const pairedId = `daemon:${"a".repeat(64)}`;
  const pairedProject: RegisteredProject = { workspaceId: pairedId, repoRoot: beta.path, gitRoot: beta.path,
    target: { kind: "pairedDaemon", hostId: "host-a" }, remoteWorkspaceId: "remote" };
  afterEach(() => { remoteHostStore.reset(); localStorage.clear(); clearWorkspaceSnapshot(); });

  /** Deletes alpha of an SSH project while another project is open; its pane is only in the snapshot. */
  function deleteAlphaWhileClosed() {
    setWorkspaceSnapshot("ssh:build", { ...stateWithVisibleTab(alpha.path, { activeWorktreePath: beta.path }), workspaceId: "ssh:build" });
    const before = open("default");
    act(() => before.result.current.store.markWorktreeDeleted(alpha.path, "ssh:build"));
    before.unmount();
  }

  /** A store that shows beta, with one pane parked in alpha. */
  function open(workspaceId: string, rows?: () => Promise<TerminalSessionSummary[]>, pane: Partial<TerminalSession> = {}) {
    remoteHostStore.setState((state) => ({ ...state, nativeStatus: "ready", machineFeaturesEnabled: true,
      hosts: { "host-a": { hostId: "host-a", machineId: "machine-a", generation: "1", name: "Alpha", address: "", transport: "relay",
        authStatus: "paired", grantScope: "machine", online: true } } }));
    const closeTerminal = vi.fn(async () => undefined);
    const services: WorkspaceServices = {
      ensureTerminalEvents: vi.fn(async () => undefined), spawnTerminal: vi.fn(async () => "unused"),
      getTerminalCwd: vi.fn(async () => null), closeTerminal, waitForTerminalExit: vi.fn(async () => undefined),
      listTerminalSessions: rows ?? vi.fn(async () => []),
    };
    const listWorktrees = vi.fn<WorkspaceRuntimeServices["listWorktrees"]>(async () => [alpha, beta]);
    const runtimeServices: WorkspaceRuntimeServices = {
      ensureTerminalEvents: vi.fn(async () => undefined), listWorktrees,
      onWorktreeChanged: vi.fn(async () => () => undefined), isTauriRuntime: () => true,
    };
    const registeredProjects = [pairedProject];
    const view = renderHook(({ ownerReadyKey }: { ownerReadyKey: string | null }) => {
      const store = useWorkspaceStore({ workspaceId, initialWorktrees: [alpha, beta], services, registeredProjects });
      const runtime = useWorkspaceRuntime({
        workspaceId, registeredWorkspaceId: null, activeWorktreePath: store.state.activeWorktreePath, ownerReadyKey,
        syncWorktrees: store.syncWorktrees, ensureTabForWorktree: store.ensureTabForWorktree,
        plainRootWorktree: beta, services: runtimeServices,
      });
      return { store, runtime };
    }, { initialProps: { ownerReadyKey: null as string | null } });
    const visible = stateWithVisibleTab(alpha.path, { activeWorktreePath: beta.path });
    const session = { ...visible.sessions["session-live"], workspaceId, ownerSessionId: "owner-live", ...pane };
    act(() => view.result.current.store.restoreWorkspace({ ...visible, workspaceId, sessions: { "session-live": session },
      layout: { ...visible.layout, tabs: [], activeTabId: null, layoutsByTabId: {} },
      worktreeLayouts: { [alpha.path]: visible.layout } } as WorkspaceState));
    const state = () => view.result.current.store.state;
    return { ...view, closeTerminal, listWorktrees, state,
      refresh: () => act(async () => { await view.result.current.runtime.refreshWorktrees({ allowCreate: false }); }),
      sync: (rows: Worktree[]) => act(async () => { await view.result.current.store.syncWorktrees(rows); }) };
  }

  const ownerRow = (running: boolean) => ({ target: { sessionId: "owner-live" }, running });
  const localRow = (running: boolean) => ({ sessionId: "backend-live", worktreePath: alpha.path, running });

  it.each([
    ["local", "default", "names none", async () => []],
    ["local", "default", "is unknown", async () => null],
    ["local", "default", "fails", async () => { throw new Error("listing failed"); }],
    ["SSH", "ssh:build", "names none", async () => []],
    ["SSH", "ssh:build", "fails", async () => { throw new Error("SSH_CONNECT_FAILED"); }],
    ["paired", pairedId, "is unknown", async () => null],
  ] as Array<[string, string, string, WorkspaceRuntimeServices["listWorktrees"]]>)(
    "keeps every pane of a %s project (%s) when its listing %s", async (_kind, workspaceId, _case, listing) => {
      const { closeTerminal, listWorktrees, refresh, state } = open(workspaceId);
      listWorktrees.mockImplementation(listing);
      await refresh();
      expect(listWorktrees).toHaveBeenCalledTimes(1);
      expect(state().worktrees.map((row) => row.path)).toEqual([alpha.path, beta.path]);
      expect(state().activeWorktreePath).toBe(beta.path);
      expect(parkedTabIds(state(), alpha.path)).toEqual(["tab-live"]);
      expect(state().sessions["session-live"]).toBeDefined();
      expect(closeTerminal).not.toHaveBeenCalled();
    });

  it("removes a worktree its paired owner deleted, keeps what the owner still runs, and closes nothing there", async () => {
    for (const running of [true, false]) {
      pairedOwner.sessions.mockResolvedValue({ completeness: "complete", sessions: [ownerRow(running)] });
      const { closeTerminal, state, sync, unmount } = open(pairedId);
      await sync([beta]);
      expect(state().worktrees.map((row) => row.path)).toEqual(running ? [beta.path, alpha.path] : [beta.path]);
      expect(Object.keys(state().sessions)).toEqual(running ? ["session-live"] : []);
      expect(closeTerminal).not.toHaveBeenCalled();
      unmount();
    }
  });

  it("takes nothing away while a paired owner lists its sessions only in part", async () => {
    pairedOwner.sessions.mockResolvedValue({ completeness: "partial", sessions: [] });
    const { closeTerminal, state, sync } = open(pairedId);
    await sync([beta]);
    expect(state().worktrees.map((row) => row.path)).toEqual([alpha.path, beta.path]);
    expect(state().sessions["session-live"]).toBeDefined();
    expect(closeTerminal).not.toHaveBeenCalled();
  });

  it("keeps the ended pane of a paired worktree while its owner does not have the project ready", async () => {
    pairedOwner.projects.mockResolvedValue({ completeness: "complete", unavailableWorkspaceIds: [],
      projects: [{ workspaceId: pairedId, availability: "unavailable" }] });
    // The owner answers about sessions, so its answer does not protect this pane.
    pairedOwner.sessions.mockResolvedValue({ completeness: "complete", sessions: [ownerRow(false)] });
    const { closeTerminal, listWorktrees, refresh, state } = open(pairedId);
    listWorktrees.mockImplementation(() => listPairedProjectWorktrees(pairedProject));
    await refresh();
    expect(pairedOwner.projects).toHaveBeenCalledTimes(1);
    expect(state().worktrees.map((row) => row.path)).toEqual([alpha.path, beta.path]);
    expect(parkedTabIds(state(), alpha.path)).toEqual(["tab-live"]);
    expect(state().sessions["session-live"]).toBeDefined();
    expect(closeTerminal).not.toHaveBeenCalled();
  });

  it("keeps a paired worktree without panes while its owner is offline", async () => {
    const { listWorktrees, refresh, result, state } = open(pairedId);
    act(() => result.current.store.restoreWorkspace({ ...state(), sessions: {}, worktreeLayouts: {} }));
    act(() => remoteHostStore.setState((hosts) => ({ ...hosts,
      hosts: { "host-a": { ...hosts.hosts["host-a"], online: false } } })));
    listWorktrees.mockImplementation(() => listPairedProjectWorktrees(pairedProject));
    await refresh();
    expect(listWorktrees).toHaveBeenCalledTimes(1);
    expect(state().worktrees.map((row) => row.path)).toEqual([alpha.path, beta.path]);
  });

  const failure = (kind: "transport" | "expired") => ({ kind, message: kind }) as TerminalSession["remoteFailure"];
  const ended: PaneContinuity = { state: "interrupted", owned: false, reason: "endedByOwner" };
  it.each([
    ["keeps", "is connected", {}, localRow(true)],
    ["keeps", "is reconnecting", { remoteConnectionState: "reconnecting" }, localRow(false)],
    ["keeps", "is disconnected", { remoteConnectionState: "disconnected" }, localRow(false)],
    ["keeps", "expired because the link failed", { remoteConnectionState: "expired", remoteFailure: failure("transport") }, localRow(false)],
    ["keeps", "is missing from the list", { remoteConnectionState: "reconnecting" }, null],
    ["removes", "exited", { remoteConnectionState: "expired", remoteFailure: null, lifecycle: "exited" }, localRow(false)],
    ["removes", "expired on its target", { remoteConnectionState: "expired", remoteFailure: failure("expired") }, null],
    ["removes", "is confirmed gone", { backendUnavailableReason: "remote_session_gone" }, null],
    ["removes", "is recorded as ended by its target", {}, { ...localRow(false), continuity: ended }],
  ] as Array<[string, string, Partial<TerminalSession>, TerminalSessionSummary | null]>)(
    "%s an SSH pane whose session %s, and never sends a close", async (outcome, _case, pane, row) => {
      const { closeTerminal, state, sync } = open("ssh:build", async () => row ? [row] : [], pane);
      await sync([beta]);
      expect(state().worktrees.map((entry) => entry.path)).toEqual(outcome === "keeps" ? [beta.path, alpha.path] : [beta.path]);
      expect(Object.keys(state().sessions)).toEqual(outcome === "keeps" ? ["session-live"] : []);
      expect(closeTerminal).not.toHaveBeenCalled();
    });

  it.each([
    ["restoring", { continuity: { state: "restoring", owned: true } }],
    ["hibernated", { processState: "hibernated" }],
  ] as Array<[string, Partial<TerminalSessionSummary>]>)("keeps a local pane that is %s", async (_case, row) => {
    const { closeTerminal, state, sync } = open("default", async () => [{ ...localRow(false), ...row }]);
    await sync([beta]);
    expect(state().sessions["session-live"]).toBeDefined();
    expect(closeTerminal).not.toHaveBeenCalled();
  });

  it("closes the panes of a paired worktree the user deleted here", async () => {
    pairedOwner.sessions.mockResolvedValue({ completeness: "complete", sessions: [ownerRow(true)] });
    const { closeTerminal, result, state, sync } = open(pairedId);
    act(() => result.current.store.markWorktreeDeleted(alpha.path));
    await sync([beta]);
    expect(state().sessions).toEqual({});
    expect(closeTerminal).toHaveBeenCalledExactlyOnceWith("backend-live", { removePanes: true });
  });

  it("closes the panes of a deleted SSH worktree after a restart, once its machine accepts the close", async () => {
    deleteAlphaWhileClosed();

    const { closeTerminal, state, sync } = open("ssh:build", async () => [localRow(false)], { remoteConnectionState: "disconnected" });
    closeTerminal.mockRejectedValueOnce({ code: "SSH_CONNECT_FAILED", message: "offline", details: {} });
    await sync([beta]);
    expect(closeTerminal).toHaveBeenCalledExactlyOnceWith("backend-live", { removePanes: true });
    expect(state().sessions["session-live"]).toBeDefined();
    expect(state().worktrees.map((row) => row.path)).toEqual([beta.path, alpha.path]);

    await sync([beta]);
    expect(closeTerminal).toHaveBeenCalledTimes(2);
    expect(state().sessions).toEqual({});
    expect(state().worktrees.map((row) => row.path)).toEqual([beta.path]);
  });

  it("closes only the old panes when a deleted SSH worktree is created again under the same name", async () => {
    deleteAlphaWhileClosed();
    const { closeTerminal, result, state, sync } = open("ssh:build", async () => [localRow(true)]);
    await sync([alpha, beta]);
    expect(closeTerminal).toHaveBeenCalledExactlyOnceWith("backend-live", { removePanes: true });
    expect(state().sessions).toEqual({});
    expect(state().worktrees).toEqual([alpha, beta]);

    // A program in the new worktree is not the user's deletion, also when a listing omits its path.
    const fresh = stateWithVisibleTab(alpha.path, { activeWorktreePath: alpha.path, backendSessionId: "backend-new" });
    act(() => result.current.store.restoreWorkspace({ ...fresh, workspaceId: "ssh:build",
      sessions: { "session-live": { ...fresh.sessions["session-live"], workspaceId: "ssh:build" } } }));
    await sync([beta]);
    expect(closeTerminal).toHaveBeenCalledTimes(1);
    expect(state().sessions["session-live"]?.backendSessionId).toBe("backend-new");
    expect(tabIds(state())).toEqual(["tab-live"]);
  });

  it.each(["failed", "interrupted"] as const)("drops a local pane whose restore %s only when the user deleted its worktree", async (outcome) => {
    const kept: TerminalSessionSummary = { ...localRow(false), continuity: { state: outcome, owned: true } };
    const { state, result, sync } = open("default", async () => [kept]);
    await sync([beta]);
    expect(state().sessions["session-live"]).toBeDefined();
    act(() => result.current.store.markWorktreeDeleted(alpha.path));
    await sync([beta]);
    expect(state().sessions).toEqual({});
    expect(state().worktrees.map((row) => row.path)).toEqual([beta.path]);
  });

  it.each(["default", "ssh:build"])("takes nothing away from %s while the session list is partial", async (workspaceId) => {
    const partial = Object.assign([] as TerminalSessionSummary[], { completeness: "partial" as const });
    const { closeTerminal, state, sync } = open(workspaceId, async () => partial,
      workspaceId === "default" ? {} : { remoteConnectionState: "expired", remoteFailure: null });
    await sync([beta]);
    expect(state().worktrees.map((row) => row.path)).toEqual([alpha.path, beta.path]);
    expect(state().sessions["session-live"]).toBeDefined();
    expect(closeTerminal).not.toHaveBeenCalled();
  });

  it("lists again when the owner comes back, also while an older listing is still open", async () => {
    let answer!: (rows: Worktree[] | null) => void;
    const { listWorktrees, rerender, result, state } = open(pairedId);
    listWorktrees.mockImplementationOnce(() => new Promise((resolve) => { answer = resolve; }));
    const gamma = { ...beta, path: "/repo/gamma" };
    listWorktrees.mockResolvedValue([alpha, beta, gamma]);
    act(() => { void result.current.runtime.refreshWorktrees({ allowCreate: false }); });
    rerender({ ownerReadyKey: "1" });
    expect(listWorktrees).toHaveBeenCalledTimes(1);
    await act(async () => { answer(null); });
    await waitFor(() => expect(state().worktrees.map((row) => row.path)).toEqual([alpha.path, beta.path, gamma.path]));
    expect(listWorktrees).toHaveBeenCalledTimes(2);
  });

  it("adds a row without pruning the panes of a worktree that is not listed", () => {
    const state = { ...stateWithVisibleTab(alpha.path, { activeWorktreePath: alpha.path }), worktrees: [] };
    const next = workspaceReducer(state, { type: "ADD_WORKTREES", worktrees: [beta] });
    expect(next.worktrees).toEqual([beta]);
    expect(next.sessions).toBe(state.sessions);
    expect(tabIds(next)).toEqual(["tab-live"]);
  });
});

describe("localRecoveryBlockReason", () => {
  it("knows PAIRED_PROXY_BLOCKED and keeps unknown non-empty codes verbatim", () => {
    expect(localRecoveryBlockReason("PAIRED_PROXY_BLOCKED")).toBe("PAIRED_PROXY_BLOCKED");
    expect(localRecoveryBlockReason("SOMETHING_NEW")).toBe("SOMETHING_NEW");
    expect(localRecoveryBlockReason("")).toBe("identity_conflict");
    expect(localRecoveryBlockReason(null)).toBe("identity_conflict");
  });
});
