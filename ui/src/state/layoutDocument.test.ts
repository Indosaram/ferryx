import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const native = vi.hoisted(() => ({
  layoutGet: vi.fn(),
  layoutPut: vi.fn(),
  listTerminalInventory: vi.fn(),
  listTerminalSessions: vi.fn(),
  describeTerminal: vi.fn(),
  pairedTerminalReattach: vi.fn(),
  getTerminalRemoteStatus: vi.fn(),
}));

vi.mock("../lib/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/tauri")>()),
  ...native,
}));

import type { PairedDaemonProjectAdapter } from "../lib/pairedDaemonProject";
import type { RegisteredProject, TerminalSession, Worktree } from "../lib/types";
import { createLayoutState } from "./layout";
import { createLayoutDocument, forgetAdoptedOwners, type LayoutDocumentScope } from "./layoutDocument";
import { getLayoutMemory, getLayoutStart, setLayoutStart } from "./layoutMemories";
import { applySharedLayout, type SharedLayout, type SharedTab } from "./layoutSync";
import { clearWorkspaceSnapshot } from "./workspaceSnapshotCache";
import { workspaceReducer, type WorkspaceAction, type WorkspaceState } from "./workspaceStore";

const MAIN = "/repo";
const FEATURE = "/repo/.ferryx-worktrees/ws/feat";
const OTHER = "/elsewhere/other";
const PROJECT: RegisteredProject = { workspaceId: "ws", repoRoot: MAIN };
const FEATURE_DOCUMENT = { workspaceId: "ws", worktreeKey: "wt:feat" };

const row = (path: string, slug?: string): Worktree => ({
  path, head: "", branch: null, bare: false, detached: false, locked: null, prunable: null,
  ...(slug ? { identity: { wsId: "ws", slug } } : {}),
});
const web = (id: string, label = id): SharedTab =>
  ({ id, kind: "browser", label, pinned: false, paneTree: null, content: { paneKind: "browser", url: `https://${id}.test/` } });
const terminal = (id: string, backendSessionId = `s-${id}`): SharedTab =>
  ({ id, kind: "terminal", label: id, pinned: false, paneTree: { type: "leaf", leafId: `leaf-${id}`, backendSessionId } });
const layoutOf = (tabs: SharedTab[]) => applySharedLayout(
  createLayoutState(), { workspaceId: "ws", revision: 1, tabs }, (backendSessionId) => `local-${backendSessionId}`,
  { workspaceRoot: MAIN, workspaceId: "ws" },
).layout;
const sessionOn = (backendSessionId: string): TerminalSession => ({
  id: `local-${backendSessionId}`, cwd: MAIN, workspaceId: "ws", worktree: null, backendSessionId, lifecycle: "working",
});
const idsOf = (tabs: readonly { id: string }[] | undefined) => tabs?.map((tab) => tab.id);

/** A window that shows the main checkout, with `parked` in the feature worktree. */
function desktop(parked: SharedTab[] | null, overrides: Partial<LayoutDocumentScope> = {}) {
  let state: WorkspaceState = {
    workspaceId: "ws",
    worktrees: [row(MAIN), row(FEATURE, "feat"), row(OTHER)],
    activeWorktreePath: MAIN,
    layout: layoutOf([terminal("m"), web("w")]),
    worktreeLayouts: { [OTHER]: layoutOf([web("o")]), ...(parked ? { [FEATURE]: layoutOf(parked) } : {}) },
    sessions: Object.fromEntries(["s-m", "s-t"].map(sessionOn).map((session) => [session.id, session])),
  };
  const window = {
    state: () => state,
    parked: () => state.worktreeLayouts?.[FEATURE],
    restore: (next: WorkspaceState) => { state = workspaceReducer(state, { type: "RESTORE_WORKSPACE", state: next }); },
    dispatched: [] as WorkspaceAction["type"][],
    isCurrent: true,
    document: (scope: Partial<LayoutDocumentScope> = {}) => createLayoutDocument({
      project: PROJECT, worktreePath: FEATURE, wireKey: "wt:feat", contentRoot: MAIN, adapter: null,
      getState: () => state,
      dispatch: (action) => {
        window.dispatched.push(action.type);
        state = workspaceReducer(state, action);
      },
      isCurrent: () => window.isCurrent,
      ...overrides,
      ...scope,
    }),
    /** One pass over the document of `scope`, and what follows from it. */
    async pass(scope?: Partial<LayoutDocumentScope>, wasAway = false) {
      const { loop, leave } = window.document(scope).openLoop({ wasAway });
      const result = await loop.syncOnce();
      await vi.advanceTimersByTimeAsync(0);
      leave();
      return result;
    },
  };
  return window;
}

let stored: SharedLayout;

beforeEach(() => {
  vi.useFakeTimers();
  native.layoutGet.mockImplementation(async () => stored);
  native.layoutPut.mockImplementation(async (workspaceId: string, _base: number, tabs: SharedTab[], worktreeKey?: string) => {
    stored = { workspaceId, worktreeKey, revision: stored.revision + 1, tabs };
    return { conflict: false, layout: stored };
  });
  native.listTerminalInventory.mockImplementation(async () => Object.assign(
    ["s-m", "s-t", "s-new"].map((sessionId) => ({ sessionId, running: true, daemonEpoch: "7", worktreePath: FEATURE })),
    { completeness: "complete" },
  ));
  native.listTerminalSessions.mockResolvedValue([]);
  native.describeTerminal.mockResolvedValue(null);
});

afterEach(() => {
  forgetAdoptedOwners(() => true);
  clearWorkspaceSnapshot();
  vi.resetAllMocks();
  vi.useRealTimers();
});

const shared = (...tabs: SharedTab[]) => { stored = { ...FEATURE_DOCUMENT, revision: 2, tabs }; };

describe("the document of a worktree that is not on screen", () => {
  it("changes only the parked layout and adds its panes", async () => {
    const window = desktop([web("a"), terminal("t")]);
    const before = window.state();
    const wasActive = window.parked()?.activeTabId;
    shared(web("a", "renamed"), terminal("t"), terminal("new"));

    expect(await window.pass()).toBe("settled");

    const after = window.state();
    expect(window.parked()?.tabs.map((tab) => [tab.id, tab.label])).toEqual([["a", "renamed"], ["t", "t"], ["new", "new"]]);
    expect(window.parked()?.activeTabId).toBe(wasActive);
    expect(after.sessions["layout-sync:s-new"]).toMatchObject({ backendSessionId: "s-new", worktreePath: FEATURE });
    expect(after.layout).toBe(before.layout);
    expect(after.activeWorktreePath).toBe(before.activeWorktreePath);
    expect(after.worktreeLayouts?.[OTHER]).toBe(before.worktreeLayouts?.[OTHER]);
    for (const [id, session] of Object.entries(before.sessions)) expect(after.sessions[id]).toBe(session);
    expect(window.dispatched).toEqual(["RESTORE_WORKSPACE"]);
    expect(native.layoutPut).not.toHaveBeenCalled();
  });

  it("fills in what the daemon knows about a pane it added", async () => {
    const window = desktop([web("a")]);
    const { layout } = window.state();
    native.describeTerminal.mockResolvedValue({ sessionId: "s-new", running: true, cwd: "/host/feat", agentType: "claude", daemonEpoch: "7" });
    shared(web("a"), terminal("new"));

    await window.pass();

    expect(window.state().sessions["layout-sync:s-new"]).toMatchObject({ cwd: "/host/feat", agentType: "claude", daemonEpoch: "7" });
    expect(idsOf(window.parked()?.tabs)).toEqual(["a", "new"]);
    expect(window.state().layout).toBe(layout);
  });

  it("writes nothing when its scope is over between the read and the apply", async () => {
    const window = desktop([web("a")]);
    const before = window.state();
    shared(web("a"), web("b"));
    native.layoutGet.mockImplementation(async () => {
      window.isCurrent = false;
      return stored;
    });

    await window.pass();

    expect(window.state()).toBe(before);
    expect(window.dispatched).toEqual([]);
    expect(native.layoutPut).not.toHaveBeenCalled();
    expect(getLayoutMemory(FEATURE_DOCUMENT)?.memory.known).toBeNull();
  });

  it("writes nothing when its scope is over while an apply waits for the restored panes", async () => {
    const window = desktop([terminal("t")]);
    const before = window.state();
    shared(terminal("t", "s-new"));
    let list = (_rows: unknown[]) => {};
    const isAsked = new Promise<void>((asked) => {
      native.listTerminalSessions.mockImplementation(() => new Promise((resolve) => {
        list = resolve;
        asked();
      }));
    });

    const pass = window.pass();
    await isAsked;
    window.isCurrent = false;
    list([]);
    await pass;

    expect(window.state()).toBe(before);
    expect(window.dispatched).toEqual([]);
    expect(getLayoutMemory(FEATURE_DOCUMENT)?.memory.known).toBeNull();
  });

  it("neither writes nor sends anything while the window has no layout for it", async () => {
    const window = desktop(null);
    const before = window.state();
    shared(web("a"));

    await window.pass();

    expect(window.state()).toBe(before);
    expect(window.dispatched).toEqual([]);
    expect(native.layoutPut).not.toHaveBeenCalled();
  });

  it("sends the close made on screen before any loop ran, and not a loss since", async () => {
    const window = desktop([web("b")]);
    const shown = (tabs: SharedTab[]): WorkspaceState => ({ ...window.state(), activeWorktreePath: FEATURE, layout: layoutOf(tabs) });
    setLayoutStart("ws", FEATURE, { first: shown([web("a"), web("b"), web("c")]), last: shown([web("b"), web("c")]), parked: [] });
    shared(web("a"), web("b"), web("c"));

    expect(await window.pass(undefined, true)).toBe("settled");

    expect(idsOf(stored.tabs)).toEqual(["b", "c"]);
    expect(idsOf(window.parked()?.tabs)).toEqual(["b", "c"]);
    expect(getLayoutStart("ws", FEATURE)).toBeUndefined();
  });

  it("keeps naming the owner's session of a pane that an earlier loop adopted", async () => {
    const project: RegisteredProject = {
      workspaceId: "ws", repoRoot: MAIN, target: { kind: "pairedDaemon", hostId: "host" }, remoteWorkspaceId: "remote",
    };
    const adapter = {
      context: { hostId: "host", generation: "1" },
      layoutGet: async () => ({ layout: stored }),
      sessions: async () => ({ completeness: "complete", sessions: [{
        target: { sessionId: "s-new", daemonEpoch: "7", machineId: "machine" }, cwd: "/host/feat", worktree: null, running: true,
      }] }),
    } as unknown as PairedDaemonProjectAdapter;
    native.pairedTerminalReattach.mockResolvedValue("daemon-session:proxy");
    const window = desktop([web("a")], { project, adapter });
    shared(web("a"), terminal("new"));

    await window.pass();

    expect(window.state().sessions["layout-sync:s-new"]).toMatchObject({ backendSessionId: "daemon-session:proxy" });
    expect(window.document().read(window.state())).toEqual(stored.tabs);
    // Another pane on that proxy, whose own id does not say which session the proxy is of.
    const second = { ...sessionOn("other"), backendSessionId: "daemon-session:proxy" };
    const state = {
      ...window.state(), sessions: { [second.id]: second }, worktreeLayouts: { [FEATURE]: layoutOf([terminal("again", "other")]) },
    };
    expect(window.document().read(state)).toEqual([terminal("again", "s-new")]);
  });
});

describe("the document of the worktree on screen", () => {
  it("shows a change once and keeps the active tab and the panes that stay", async () => {
    const window = desktop([web("a")]);
    const before = window.state();
    const onShown = vi.fn();
    const main = { worktreePath: MAIN, wireKey: "main", onShown };
    stored = { workspaceId: "ws", worktreeKey: "main", revision: 2, tabs: [web("n"), terminal("m"), web("w")] };

    expect(await window.pass(main)).toBe("settled");

    const after = window.state();
    expect(idsOf(after.layout.tabs)).toEqual(["n", "m", "w"]);
    expect(after.layout.activeTabId).toBe(before.layout.activeTabId);
    expect(after.layout.layoutsByTabId.m).toEqual(before.layout.layoutsByTabId.m);
    expect(after.worktreeLayouts?.[MAIN]).toBe(after.layout);
    expect(window.parked()).toBe(before.worktreeLayouts?.[FEATURE]);
    expect(window.dispatched).toEqual(["RESTORE_WORKSPACE"]);
    expect(onShown).toHaveBeenCalledTimes(1);

    await window.pass(main);
    expect(window.state()).toBe(after);
    expect(native.layoutPut).not.toHaveBeenCalled();
  });

  it("gives a pane opened on another device what its daemon says about it", async () => {
    native.describeTerminal.mockResolvedValue({ running: true, daemonEpoch: "7", incarnation: "first" });
    const window = desktop([web("a")]);
    stored = { workspaceId: "ws", worktreeKey: "main", revision: 2, tabs: [terminal("m"), web("w"), terminal("new")] };

    await window.pass({ worktreePath: MAIN, wireKey: "main" });

    expect(window.state().sessions["layout-sync:s-new"]).toMatchObject({ daemonEpoch: "7", incarnation: "first" });
  });

  it("says who controls a pane that was refused while it was adopted", async () => {
    const failure = { kind: "disconnected", message: "CONTROL_CONFLICT", holder: "Phone", takeover: true };
    native.pairedTerminalReattach.mockResolvedValue("daemon-session:proxy");
    native.getTerminalRemoteStatus.mockResolvedValue({
      type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false, paired: { state: "disconnected", generation: 0, failure },
    });
    const project: RegisteredProject = {
      workspaceId: "ws", repoRoot: MAIN, target: { kind: "pairedDaemon", hostId: "host" }, remoteWorkspaceId: "remote",
    };
    const adapter = {
      context: { hostId: "host", generation: "1" },
      layoutGet: async () => ({ layout: stored }),
      sessions: async () => ({ completeness: "complete", sessions: ["s-m", "s-new"].map((sessionId) => ({
        target: { sessionId, daemonEpoch: "7", machineId: "machine" }, cwd: MAIN, worktree: null, running: true,
      })) }),
    } as unknown as PairedDaemonProjectAdapter;
    const window = desktop([web("a")], { project, adapter, worktreePath: MAIN, wireKey: "main" });
    stored = { workspaceId: "ws", worktreeKey: "main", revision: 2, tabs: [terminal("m"), web("w"), terminal("new")] };

    await window.pass();

    expect(window.state().sessions["layout-sync:s-new"]).toMatchObject({
      backendSessionId: "daemon-session:proxy", remoteConnectionState: "disconnected",
      recoveryState: { phase: "blocked", reason: "CONTROL_CONFLICT" }, remoteFailure: failure,
    });
  });

  it("does not take a refusal over that ended while it was read", async () => {
    const failure = { kind: "disconnected", message: "CONTROL_CONFLICT", holder: "Phone", takeover: true };
    native.pairedTerminalReattach.mockResolvedValue("daemon-session:proxy");
    const project: RegisteredProject = {
      workspaceId: "ws", repoRoot: MAIN, target: { kind: "pairedDaemon", hostId: "host" }, remoteWorkspaceId: "remote",
    };
    const adapter = {
      context: { hostId: "host", generation: "1" },
      layoutGet: async () => ({ layout: stored }),
      sessions: async () => ({ completeness: "complete", sessions: ["s-m", "s-new"].map((sessionId) => ({
        target: { sessionId, daemonEpoch: "7", machineId: "machine" }, cwd: MAIN, worktree: null, running: true,
      })) }),
    } as unknown as PairedDaemonProjectAdapter;
    const window = desktop([web("a")], { project, adapter, worktreePath: MAIN, wireKey: "main" });
    stored = { workspaceId: "ws", worktreeKey: "main", revision: 2, tabs: [terminal("m"), web("w"), terminal("new")] };
    const answer = (paired: unknown) => ({ type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false, paired });
    native.getTerminalRemoteStatus.mockImplementation(async (backendSessionId: string) => {
      const state = window.state();
      const session = Object.values(state.sessions).find((candidate) => candidate.backendSessionId === backendSessionId)!;
      if (session.remoteGeneration === 3) return answer({ state: "connected", generation: 3, failure: null });
      window.restore({ ...state, sessions: { ...state.sessions, [session.id]: { ...session, remoteConnectionState: "connected", remoteGeneration: 3 } } });
      return answer({ state: "disconnected", generation: 0, failure });
    });

    await window.pass();

    const shown = window.state().sessions["layout-sync:s-new"];
    expect(shown).toMatchObject({ remoteConnectionState: "connected", remoteGeneration: 3 });
    expect(shown.recoveryState ?? null).toBeNull();
  });

  it.each(["is still read", "was replaced meanwhile"])("says who controls a pane whose owner had not answered yet when it was adopted, and whose document %s", async (document) => {
    const failure = { kind: "disconnected", message: "CONTROL_CONFLICT", holder: "Phone", takeover: true };
    native.pairedTerminalReattach.mockResolvedValue("daemon-session:proxy");
    const paired = (state: string, refusal: typeof failure | null) =>
      ({ type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false, paired: { state, generation: 0, failure: refusal } });
    native.getTerminalRemoteStatus
      .mockResolvedValueOnce(paired("reconnecting", null))
      .mockRejectedValueOnce(new Error("the daemon is busy"))
      .mockResolvedValue(paired("disconnected", failure));
    const project: RegisteredProject = {
      workspaceId: "ws", repoRoot: MAIN, target: { kind: "pairedDaemon", hostId: "host" }, remoteWorkspaceId: "remote",
    };
    const adapter = {
      context: { hostId: "host", generation: "1" },
      layoutGet: async () => ({ layout: stored }),
      sessions: async () => ({ completeness: "complete", sessions: ["s-m", "s-new"].map((sessionId) => ({
        target: { sessionId, daemonEpoch: "7", machineId: "machine" }, cwd: MAIN, worktree: null, running: true,
      })) }),
    } as unknown as PairedDaemonProjectAdapter;
    const window = desktop([web("a")], { project, adapter, worktreePath: MAIN, wireKey: "main" });
    stored = { workspaceId: "ws", worktreeKey: "main", revision: 2, tabs: [terminal("m"), web("w"), terminal("new")] };

    await window.pass();
    // A worktree that was just listed is read under another name from then on.
    window.isCurrent = document === "is still read";
    // The app may not listen yet, or know the pane yet, when the daemon announces the refusal.
    await vi.advanceTimersByTimeAsync(30_000);

    expect(window.state().sessions["layout-sync:s-new"]).toMatchObject({
      recoveryState: { phase: "blocked", reason: "CONTROL_CONFLICT" }, remoteFailure: failure,
    });
    const asked = native.getTerminalRemoteStatus.mock.calls.length;
    await vi.advanceTimersByTimeAsync(30_000);
    expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(asked);
  });

  it("asks a daemon that only answers with an error less and less often who controls a pane", async () => {
    native.pairedTerminalReattach.mockResolvedValue("daemon-session:proxy");
    native.getTerminalRemoteStatus.mockRejectedValue(new Error("no such session"));
    const project: RegisteredProject = {
      workspaceId: "ws", repoRoot: MAIN, target: { kind: "pairedDaemon", hostId: "host" }, remoteWorkspaceId: "remote",
    };
    const adapter = {
      context: { hostId: "host", generation: "1" },
      layoutGet: async () => ({ layout: stored }),
      sessions: async () => ({ completeness: "complete", sessions: ["s-m", "s-new"].map((sessionId) => ({
        target: { sessionId, daemonEpoch: "7", machineId: "machine" }, cwd: MAIN, worktree: null, running: true,
      })) }),
    } as unknown as PairedDaemonProjectAdapter;
    const window = desktop([web("a")], { project, adapter, worktreePath: MAIN, wireKey: "main" });
    stored = { workspaceId: "ws", worktreeKey: "main", revision: 2, tabs: [terminal("new"), web("w")] };

    await window.pass();
    await vi.advanceTimersByTimeAsync(60_000);
    const inFirstMinute = native.getTerminalRemoteStatus.mock.calls.length;
    await vi.advanceTimersByTimeAsync(60 * 60_000);

    // One chain of requests: 250 ms, doubled each time, and then every five minutes.
    expect(inFirstMinute).toBeGreaterThan(5);
    expect(native.getTerminalRemoteStatus.mock.calls.length).toBeLessThan(inFirstMinute + 16);
  });

  it("keeps asking every few seconds who controls a pane that reconnects", async () => {
    native.pairedTerminalReattach.mockResolvedValue("daemon-session:proxy");
    native.getTerminalRemoteStatus.mockResolvedValue({
      type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false, paired: { state: "reconnecting", generation: 1, failure: null },
    });
    const project: RegisteredProject = {
      workspaceId: "ws", repoRoot: MAIN, target: { kind: "pairedDaemon", hostId: "host" }, remoteWorkspaceId: "remote",
    };
    const adapter = {
      context: { hostId: "host", generation: "1" },
      layoutGet: async () => ({ layout: stored }),
      sessions: async () => ({ completeness: "complete", sessions: ["s-m", "s-new"].map((sessionId) => ({
        target: { sessionId, daemonEpoch: "7", machineId: "machine" }, cwd: MAIN, worktree: null, running: true,
      })) }),
    } as unknown as PairedDaemonProjectAdapter;
    const window = desktop([web("a")], { project, adapter, worktreePath: MAIN, wireKey: "main" });
    stored = { workspaceId: "ws", worktreeKey: "main", revision: 2, tabs: [terminal("new"), web("w")] };

    await window.pass();
    await vi.advanceTimersByTimeAsync(60 * 60_000);
    const inFirstHour = native.getTerminalRemoteStatus.mock.calls.length;
    await vi.advanceTimersByTimeAsync(60_000);

    expect(native.getTerminalRemoteStatus.mock.calls.length).toBeGreaterThanOrEqual(inFirstHour + 5);
  });

  it("leaves a pane alone once an announcement says what its proxy does", async () => {
    native.pairedTerminalReattach.mockResolvedValue("daemon-session:proxy");
    const project: RegisteredProject = {
      workspaceId: "ws", repoRoot: MAIN, target: { kind: "pairedDaemon", hostId: "host" }, remoteWorkspaceId: "remote",
    };
    const adapter = {
      context: { hostId: "host", generation: "1" },
      layoutGet: async () => ({ layout: stored }),
      sessions: async () => ({ completeness: "complete", sessions: ["s-m", "s-new"].map((sessionId) => ({
        target: { sessionId, daemonEpoch: "7", machineId: "machine" }, cwd: MAIN, worktree: null, running: true,
      })) }),
    } as unknown as PairedDaemonProjectAdapter;
    const window = desktop([web("a")], { project, adapter, worktreePath: MAIN, wireKey: "main" });
    stored = { workspaceId: "ws", worktreeKey: "main", revision: 2, tabs: [terminal("new"), web("w")] };
    native.getTerminalRemoteStatus.mockImplementation(async () => {
      const state = window.state();
      const session = state.sessions["layout-sync:s-new"];
      window.restore({ ...state, sessions: {
        ...state.sessions, [session.id]: { ...session, remoteConnectionState: "reconnecting", remoteGeneration: 1 },
      } });
      return { type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false, paired: { state: "reconnecting", generation: 1, failure: null } };
    });

    await window.pass();
    const asked = native.getTerminalRemoteStatus.mock.calls.length;
    expect(asked).toBeGreaterThan(0);
    await vi.advanceTimersByTimeAsync(60_000);

    expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(asked);
  });

  it("says who controls a pane whose first attempt was announced while the refusal was read", async () => {
    const failure = { kind: "disconnected", message: "CONTROL_CONFLICT", holder: "Phone", takeover: true };
    native.pairedTerminalReattach.mockResolvedValue("daemon-session:proxy");
    const project: RegisteredProject = {
      workspaceId: "ws", repoRoot: MAIN, target: { kind: "pairedDaemon", hostId: "host" }, remoteWorkspaceId: "remote",
    };
    const adapter = {
      context: { hostId: "host", generation: "1" },
      layoutGet: async () => ({ layout: stored }),
      sessions: async () => ({ completeness: "complete", sessions: ["s-m", "s-new"].map((sessionId) => ({
        target: { sessionId, daemonEpoch: "7", machineId: "machine" }, cwd: MAIN, worktree: null, running: true,
      })) }),
    } as unknown as PairedDaemonProjectAdapter;
    const window = desktop([web("a")], { project, adapter, worktreePath: MAIN, wireKey: "main" });
    stored = { workspaceId: "ws", worktreeKey: "main", revision: 2, tabs: [terminal("m"), web("w"), terminal("new")] };
    native.getTerminalRemoteStatus.mockImplementation(async () => {
      const state = window.state();
      const session = state.sessions["layout-sync:s-new"];
      if (session.remoteConnectionState === "connected") {
        window.restore({ ...state, sessions: {
          ...state.sessions, [session.id]: { ...session, remoteConnectionState: "reconnecting", remoteGeneration: 0 },
        } });
      }
      return { type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false, paired: { state: "disconnected", generation: 0, failure } };
    });

    await window.pass();

    expect(window.state().sessions["layout-sync:s-new"]).toMatchObject({
      recoveryState: { phase: "blocked", reason: "CONTROL_CONFLICT" }, remoteFailure: failure,
    });
  });
});
