import { act, cleanup, render, renderHook, waitFor } from "@testing-library/react";
import { useState } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const mocks = vi.hoisted(() => ({
  layoutGet: vi.fn(),
  layoutPut: vi.fn(),
  pairedTerminalReattach: vi.fn(),
  listTerminalSessions: vi.fn(),
  describeTerminal: vi.fn(),
  getTerminalRemoteStatus: vi.fn(),
}));

const syncMocks = vi.hoisted(() => ({
  stubLoop: false,
  toSharedLayoutSpy: vi.fn(),
  localChanged: vi.fn(),
  start: vi.fn(() => Promise.resolve()),
  stop: vi.fn(),
  lastApplyRemote: null as null | ((doc: SharedLayout) => void),
  resumed: [] as boolean[],
}));

vi.mock("../lib/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/tauri")>()),
  layoutGet: mocks.layoutGet,
  layoutPut: mocks.layoutPut,
  pairedTerminalReattach: mocks.pairedTerminalReattach,
  // Panes follow their restored sessions from the list; the loop judges absence from the inventory.
  listTerminalSessions: mocks.listTerminalSessions,
  listTerminalInventory: mocks.listTerminalSessions,
  describeTerminal: async (sessionId: string) => mocks.describeTerminal(sessionId) ?? null,
  getTerminalRemoteStatus: async (sessionId: string) => mocks.getTerminalRemoteStatus(sessionId),
}));

vi.mock("./layoutSync", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./layoutSync")>();
  return {
    ...actual,
    toSharedLayout: (...args: Parameters<typeof actual.toSharedLayout>) => {
      syncMocks.toSharedLayoutSpy(...args);
      return actual.toSharedLayout(...args);
    },
    createLayoutSyncLoop: (options: Parameters<typeof actual.createLayoutSyncLoop>[0]) => {
      if (!syncMocks.stubLoop) {
        return actual.createLayoutSyncLoop(options);
      }
      syncMocks.lastApplyRemote = options.applyRemote;
      syncMocks.resumed.push(options.resume !== undefined);
      return {
        start: syncMocks.start,
        stop: syncMocks.stop,
        localChanged: syncMocks.localChanged,
        panesChanged: () => undefined,
        readAgain: () => undefined,
        memory: () => ({ known: null, seen: null, unanswered: [], doubted: new Set<string>(), mine: [], named: new Set<string>() }),
      };
    },
  };
});

import { notePaneContinuitySupport, resetPaneContinuitySupport } from "../lib/paneContinuity";
import type { PairedDaemonProjectAdapter } from "../lib/pairedDaemonProject";
import { replaceExitedShellSession } from "../lib/shellReplacement";
import type { SpawnTerminalResult } from "../lib/tauri";
import { createMailPaneContent, createTerminalPaneContent, isTerminalTab, type RegisteredProject, type TerminalSession, type WorkspaceTab, type Worktree } from "../lib/types";
import { createLayoutState, layoutReducer } from "./layout";
import { applySharedLayoutToState, type SharedLayout, type SharedTab } from "./layoutSync";
import { useLayoutSync } from "./useLayoutSync";
import type { WorkspaceAction, WorkspaceState } from "./workspaceStore";
import { clearWorkspaceSnapshot, getWorkspaceSnapshot, setWorkspaceSnapshot } from "./workspaceSnapshotCache";

const REPO_ROOT = "/Users/alice/repo";

function worktree(path: string, identity?: { wsId: string; slug: string }): Worktree {
  return {
    ...(identity ? { identity } : {}),
    path,
    head: "abc123",
    branch: null,
    bare: false,
    detached: false,
    locked: null,
    prunable: null,
  };
}

const featureWorktree = worktree(`${REPO_ROOT}/.ferryx-worktrees/ws/feat-1`, { wsId: "ws", slug: "feat-1" });
const secondWorktree = worktree(`${REPO_ROOT}/.ferryx-worktrees/ws/feat-2`, { wsId: "ws", slug: "feat-2" });
const mainCheckout = worktree(REPO_ROOT);
const externalWorktree = worktree("/Volumes/scratch/feature-b");

function localProject(): RegisteredProject {
  return { workspaceId: "ws", repoRoot: REPO_ROOT };
}

function pairedProject(suffix = "a"): RegisteredProject {
  return {
    workspaceId: `daemon:${suffix.repeat(64)}`,
    repoRoot: REPO_ROOT,
    target: { kind: "pairedDaemon", hostId: "host-1" },
    remoteWorkspaceId: `ws-${suffix}`,
  };
}

function stateWith(
  worktrees: Worktree[],
  activeWorktreePath: string | null,
): WorkspaceState {
  return {
    worktrees,
    activeWorktreePath,
    sessions: {},
    layout: createLayoutState(),
  };
}

function doc(revision: number, tabs: SharedTab[] = [], worktreeKey?: string): SharedLayout {
  return { workspaceId: "ws", ...(worktreeKey ? { worktreeKey } : {}), revision, tabs };
}

function terminalTab(id: string, backendSessionId: string): SharedTab {
  return {
    id,
    kind: "terminal",
    label: id,
    pinned: false,
    paneTree: { type: "leaf", leafId: `${id}-leaf`, backendSessionId },
  };
}

type Handle = { setState: (updater: (state: WorkspaceState) => WorkspaceState) => void };

function Harness({
  project,
  initialState,
  adapter,
  onDispatch,
  handle,
}: {
  project: RegisteredProject;
  initialState: WorkspaceState;
  adapter?: PairedDaemonProjectAdapter | null;
  onDispatch: (action: WorkspaceAction) => void;
  handle: Handle;
}) {
  const [state, setState] = useState(initialState);
  handle.setState = setState;
  useLayoutSync({
    project,
    state,
    enabled: true,
    adapter: adapter ?? null,
    debounceMs: 0,
    dispatch: (action) => {
      onDispatch(action);
      // App applies a restore exactly like this; enrichment of a minted pane depends on it.
      if (action.type === "RESTORE_WORKSPACE") setState(action.state);
    },
  });
  return null;
}

function renderSync(
  initial: { project: RegisteredProject; state: WorkspaceState; adapter?: PairedDaemonProjectAdapter | null },
  options: { key?: string } = {},
) {
  const calls: WorkspaceAction[] = [];
  const handle: Handle = { setState: () => {} };
  const view = render(
    <Harness
      key={options.key}
      project={initial.project}
      initialState={initial.state}
      adapter={initial.adapter}
      handle={handle}
      onDispatch={(action) => calls.push(action)}
    />,
  );
  const rerenderWith = (next: typeof initial, key?: string) => view.rerender(
    <Harness
      key={key}
      project={next.project}
      initialState={next.state}
      adapter={next.adapter}
      handle={handle}
      onDispatch={(action) => calls.push(action)}
    />,
  );
  return { calls, handle, rerenderWith, unmount: view.unmount };
}

/** RESTORE_WORKSPACE actions that carry the host-side patch `enrichDetached` writes. */
function enrichedRestores(calls: WorkspaceAction[]) {
  return calls.filter((action): action is Extract<WorkspaceAction, { type: "RESTORE_WORKSPACE" }> =>
    action.type === "RESTORE_WORKSPACE"
    && Object.values(action.state.sessions).some((session) => session.cwd === "/host/worktree"));
}

function parkedRead(first: SharedLayout | null): void {
  mocks.layoutGet.mockImplementationOnce(async () => {
    if (first) return first;
    return new Promise<SharedLayout>(() => {});
  });
  mocks.layoutGet.mockImplementation(() => new Promise<SharedLayout>(() => {}));
}

/**
 * A paired adapter whose first read answers `layout` and whose later reads park, so the loop
 * never spins; `sessions` answers the enrichment read.
 */
function pairedAdapter(
  layout: SharedLayout,
  sessions: () => Promise<unknown>,
): PairedDaemonProjectAdapter {
  let reads = 0;
  return {
    context: { hostId: "host-1", generation: "3" },
    layoutGet: vi.fn(async (_workspaceId: string, _afterRevision?: number, worktreeKey?: string) => {
      reads += 1;
      if (reads > 1) return new Promise<never>(() => {});
      return { layout: { ...layout, ...(worktreeKey ? { worktreeKey } : {}) } };
    }),
    layoutPut: vi.fn(async (_workspaceId: string, baseRevision: number, tabs: unknown, worktreeKey?: string) => ({
      layout: doc(baseRevision + 1, tabs as SharedTab[], worktreeKey),
      conflict: false,
    })),
    sessions: vi.fn(sessions),
  } as unknown as PairedDaemonProjectAdapter;
}

function hostSessionRow(backendSessionId: string) {
  return {
    sessions: [{
      target: { sessionId: backendSessionId, daemonEpoch: "7", machineId: "machine-1" },
      cwd: "/host/worktree",
      worktree: { wsId: "ws", slug: "feat-1" },
      running: true,
    }],
  };
}

describe("useLayoutSync standalone tabs", () => {
  afterEach(() => { vi.useRealTimers(); });

  it("publishes a tab it cannot show back unchanged after a local split", async () => {
    const unknown: SharedTab = {
      id: "board", kind: "whiteboard", label: "Board", pinned: false, paneTree: null,
      content: { paneKind: "whiteboard" },
    };
    vi.useFakeTimers();
    const settle = () => act(async () => { await vi.advanceTimersByTimeAsync(3_000); });
    parkedRead(doc(1, [unknown, terminalTab("tab", "backend-1")]));
    mocks.layoutPut.mockClear();
    mocks.layoutPut.mockImplementation(async (_workspaceId: string, baseRevision: number, tabs: SharedTab[]) => ({
      layout: doc(baseRevision + 1, tabs),
      conflict: false,
    }));
    const { calls, handle, unmount } = renderSync({ project: localProject(), state: stateWith([], null) });
    await settle();
    expect(calls.some((action) => action.type === "RESTORE_WORKSPACE")).toBe(true);

    // The store adds a split's leaf and its session at once; the backend id follows the spawn.
    const s2: TerminalSession = {
      id: "s2", cwd: REPO_ROOT, workspaceId: "ws", worktree: null, backendSessionId: null, lifecycle: "working", reconnectLifecycle: "spawning",
    };
    act(() => handle.setState((state) => ({
      ...state,
      sessions: { ...state.sessions, s2 },
      layout: layoutReducer(state.layout, { type: "SPLIT_PANE", tabId: "tab", direction: "horizontal", sessionId: "s2" }),
    })));
    await settle();
    expect(mocks.layoutPut).not.toHaveBeenCalled();
    act(() => handle.setState((state) => {
      expect(Object.values(state.layout.layoutsByTabId?.tab?.sessionIdsByLeafId ?? {})).toContain("s2");
      return { ...state, sessions: { ...state.sessions, s2: { ...s2, backendSessionId: "backend-2" } } };
    }));
    await settle();

    expect(mocks.layoutPut).toHaveBeenCalled();
    const tabs = mocks.layoutPut.mock.calls.at(-1)?.[2] as SharedTab[];
    expect(tabs.map((tab) => tab.id)).toEqual(["board", "tab"]);
    expect(tabs[0]).toEqual(unknown);
    expect(tabs[1].paneTree).toMatchObject({
      type: "split", first: { backendSessionId: "backend-1" }, second: { backendSessionId: "backend-2" },
    });
    unmount();
  });
});

describe("useLayoutSync before the project is ready", () => {
  it("keeps a new shell opened in a restored SSH pane before the sync began", async () => {
    const project: RegisteredProject = { workspaceId: "ssh:host:repo", repoRoot: REPO_ROOT, target: { kind: "ssh", hostId: "host" } };
    const saved: SharedLayout = { ...doc(1, [terminalTab("tab", "old")]), workspaceId: project.workspaceId };
    parkedRead(saved);
    mocks.layoutPut.mockReset();
    mocks.layoutPut.mockImplementation(async (workspaceId: string, baseRevision: number, tabs: SharedTab[]) =>
      ({ layout: { workspaceId, revision: baseRevision + 1, tabs }, conflict: false }));
    let current: WorkspaceState = applySharedLayoutToState({ ...stateWith([], null), workspaceId: project.workspaceId }, saved).state;
    const view = renderHook(({ state, enabled }) => useLayoutSync({
      project, state, enabled, adapter: null, debounceMs: 0,
      dispatch: (action) => { if (action.type === "RESTORE_WORKSPACE") current = action.state; },
    }), { initialProps: { state: current, enabled: false } });

    const [pane] = Object.values(current.sessions);
    current = { ...current, sessions: { [pane.id]: { ...pane, backendSessionId: "new" } } };
    view.rerender({ state: current, enabled: false });
    view.rerender({ state: current, enabled: true });

    await waitFor(() => expect(mocks.layoutPut).toHaveBeenCalled());
    expect(mocks.layoutPut.mock.calls[0][2]).toEqual([terminalTab("tab", "new")]);
    const shown = current.layout.layoutsByTabId.tab.sessionIdsByLeafId["tab-leaf"];
    expect(current.sessions[shown]).toMatchObject({ id: pane.id, backendSessionId: "new" });
    view.unmount();
  });

  describe("while a new shell is opened in a pane that has no session", () => {
    beforeEach(() => { vi.useFakeTimers(); });
    afterEach(() => {
      vi.useRealTimers();
      mocks.listTerminalSessions.mockReset();
      mocks.getTerminalRemoteStatus.mockReset();
    });
    const advance = (ms: number) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });

    /** The machine's first document still names the pane's ended session, in a tab named `Shared`. */
    async function openingShell() {
      const project: RegisteredProject = { workspaceId: "ssh:host:noid", repoRoot: REPO_ROOT, target: { kind: "ssh", hostId: "host" } };
      const saved: SharedLayout = { ...doc(1, [{ ...terminalTab("tab", "ended"), label: "Shared" }]), workspaceId: project.workspaceId };
      parkedRead(saved);
      mocks.layoutPut.mockReset();
      mocks.layoutPut.mockImplementation(async (workspaceId: string, baseRevision: number, tabs: SharedTab[]) => (baseRevision === 0
        ? { layout: saved, conflict: true }
        : { layout: { workspaceId, revision: baseRevision + 1, tabs }, conflict: false }));
      mocks.listTerminalSessions.mockResolvedValue([{ sessionId: "new", running: true }]);
      mocks.getTerminalRemoteStatus.mockResolvedValue({
        type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false,
        paired: { state: "expired", generation: 0, failure: null, endedOnTarget: "ended" },
      });
      let current: WorkspaceState = applySharedLayoutToState(
        { ...stateWith([], null), workspaceId: project.workspaceId }, doc(1, [terminalTab("tab", "older")]),
      ).state;
      const [pane] = Object.values(current.sessions);
      current = { ...current, sessions: { [pane.id]: {
        ...pane, workspaceId: project.workspaceId, backendSessionId: null, lifecycle: "exited", recoveryState: { phase: "startFailed", reason: "refused" },
      } } };
      const view = renderHook(({ state }) => useLayoutSync({
        project, state, getState: () => current, enabled: true, adapter: null, debounceMs: 0,
        dispatch: (action) => { if (action.type === "RESTORE_WORKSPACE") current = action.state; },
      }), { initialProps: { state: current } });
      let answer!: (result: SpawnTerminalResult) => void;
      let refuse!: (error: unknown) => void;
      const spawned = new Promise<SpawnTerminalResult>((resolve, reject) => { answer = resolve; refuse = reject; });
      const spawn = vi.fn(() => spawned);
      const settled = Promise.allSettled([replaceExitedShellSession(pane.id, {
        getSessions: () => current.sessions,
        spawn,
        dispatch: ({ sessionId, backendSessionId }) => {
          current = { ...current, sessions: { ...current.sessions, [sessionId]: { ...current.sessions[sessionId], backendSessionId } } };
        },
      }, { allowSshEscape: true })]);
      await advance(0);
      return {
        pane, spawn, settled, refuse, unmount: view.unmount,
        opened: () => answer({
          sessionId: "new", daemonEpoch: "1", session: { sessionId: "new", cwd: REPO_ROOT, cols: 80, rows: 24, running: true },
        }),
        rename: (label: string) => {
          current = { ...current, layout: { ...current.layout, tabs: current.layout.tabs.map((tab) => ({ ...tab, label })) } };
          view.rerender({ state: current });
        },
        label: () => current.layout.tabs[0].label,
        shown: () => current.sessions[current.layout.layoutsByTabId.tab.sessionIdsByLeafId["tab-leaf"]],
      };
    }

    it("holds the first document and publishes the new shell in its pane", async () => {
      const one = await openingShell();
      expect(one.label()).toBe("tab");
      one.opened();
      await advance(1_000);
      expect(mocks.layoutPut.mock.calls.at(-1)?.slice(1, 3)).toEqual([1, [{ ...terminalTab("tab", "new"), label: "Shared" }]]);
      expect(one.shown()).toMatchObject({ id: one.pane.id, backendSessionId: "new" });
      one.unmount();
    });

    it("holds it too when it answers another edit sent meanwhile", async () => {
      const one = await openingShell();
      one.rename("Mine");
      await advance(3_000);
      expect(mocks.layoutPut).toHaveBeenCalledTimes(1);
      expect(one.shown().id).toBe(one.pane.id);
      one.opened();
      await advance(1_000);
      expect(mocks.layoutPut.mock.calls.at(-1)?.[1]).toBe(1);
      expect(mocks.layoutPut.mock.calls.at(-1)?.[2]).toMatchObject([{ id: "tab", paneTree: { backendSessionId: "new" } }]);
      expect(one.shown()).toMatchObject({ id: one.pane.id, backendSessionId: "new" });
      one.unmount();
    });

    it("shows the document after 30 s when the shell is still not open", async () => {
      const one = await openingShell();
      await advance(29_999);
      expect(one.label()).toBe("tab");
      await advance(1);
      expect(one.label()).toBe("Shared");
      one.refuse(new Error("refused"));
      await one.settled;
      one.unmount();
    });

    it("shows the document at once when the shell could not be opened", async () => {
      const one = await openingShell();
      expect(one.label()).toBe("tab");
      one.refuse(new Error("refused"));
      await advance(0);
      expect((await one.settled)[0].status).toBe("rejected");
      expect(one.label()).toBe("Shared");
      expect(one.spawn).toHaveBeenCalledTimes(1);
      expect(mocks.layoutPut).not.toHaveBeenCalled();
      one.unmount();
    });
  });

  /** A window on an SSH project that is not registered yet; the machine's document is `saved`. */
  function unregistered(saved: SharedLayout) {
    const project: RegisteredProject = { workspaceId: "ssh:host:parked", repoRoot: REPO_ROOT, target: { kind: "ssh", hostId: "host" } };
    parkedRead({ ...saved, workspaceId: project.workspaceId });
    mocks.layoutPut.mockReset();
    mocks.layoutPut.mockImplementation(async (workspaceId: string, baseRevision: number, tabs: SharedTab[]) =>
      ({ layout: { workspaceId, revision: baseRevision + 1, tabs }, conflict: false }));
    const empty: WorkspaceState = { ...stateWith([mainCheckout, featureWorktree], REPO_ROOT), workspaceId: project.workspaceId };
    let current = empty;
    const view = renderHook(({ state, enabled }) => useLayoutSync({
      project, state, getState: () => current, enabled, adapter: null, debounceMs: 0,
      dispatch: (action) => { if (action.type === "RESTORE_WORKSPACE") current = action.state; },
    }), { initialProps: { state: current, enabled: false } });
    const show = (state: WorkspaceState, enabled = false) => {
      current = state;
      view.rerender({ state, enabled });
    };
    return { empty, show, state: () => current, unmount: view.unmount };
  }
  const publishedTabs = () => (mocks.layoutPut.mock.calls.at(-1)?.[2] as SharedTab[] | undefined)?.map((tab) => tab.id);

  it("does not take a pane lost while its worktree was not shown for one the person closed", async () => {
    const saved = doc(1, [terminalTab("kept", "kept"), terminalTab("lost", "lost"), terminalTab("closed", "closed")]);
    const { empty, show, state, unmount } = unregistered(saved);
    const without = (from: WorkspaceState, tabId: string): WorkspaceState =>
      ({ ...from, layout: layoutReducer(from.layout, { type: "CLOSE_TAB", tabId }) });
    show(applySharedLayoutToState(empty, saved).state);
    show(without(state(), "closed"));
    const parked = state();
    show({ ...empty, activeWorktreePath: featureWorktree.path });
    show(without(parked, "lost"));
    show(state(), true);

    await waitFor(() => expect(mocks.layoutPut).toHaveBeenCalled());
    expect(publishedTabs()).toEqual(["kept", "lost"]);
    expect(state().layout.tabs.map((tab) => tab.id)).toEqual(["kept", "lost"]);
    unmount();
  });

  it("counts edits from the saved layout when that is read only after a tab was opened and closed", async () => {
    const saved = doc(1, [terminalTab("tab", "old")]);
    const { empty, show, state, unmount } = unregistered(saved);
    show(applySharedLayoutToState(empty, doc(0, [terminalTab("early", "early")])).state);
    show(empty);
    show(applySharedLayoutToState(empty, saved).state);
    const [pane] = Object.values(state().sessions);
    show({ ...state(), sessions: { [pane.id]: { ...pane, backendSessionId: "new" } } });
    show(state(), true);

    await waitFor(() => expect(mocks.layoutPut).toHaveBeenCalled());
    expect(mocks.layoutPut.mock.calls[0][2]).toEqual([terminalTab("tab", "new")]);
    unmount();
  });
});

describe("useLayoutSync standalone tab convergence", () => {
  afterEach(() => {
    syncMocks.stubLoop = false;
  });
  const web = (url: string): SharedTab => ({
    id: "web", kind: "browser", label: "Docs", pinned: false, paneTree: null, content: { paneKind: "browser", url },
  });
  const urlOf = (tab: WorkspaceTab | undefined) => (tab?.kind === "browser" ? tab.url : undefined);

  /** Window B, already showing the document's first URL, with the loop driven by hand. */
  async function windowB() {
    syncMocks.stubLoop = true;
    syncMocks.localChanged.mockClear();
    const view = renderSync({ project: localProject(), state: stateWith([], null) });
    await waitFor(() => expect(syncMocks.start).toHaveBeenCalled());
    act(() => syncMocks.lastApplyRemote?.(doc(1, [web("https://a.test/1")])));
    const read = () => {
      let state!: WorkspaceState;
      act(() => view.handle.setState((current) => (state = current)));
      return state;
    };
    const navigate = (url: string) => act(() => view.handle.setState((state) => ({
      ...state,
      layout: {
        ...state.layout,
        tabs: state.layout.tabs.map((tab) => (tab.id === "web" && tab.kind === "browser" ? { ...tab, url } : tab)),
      },
    })));
    return { ...view, read, navigate };
  }

  it("follows the other window's navigation once and publishes nothing back", async () => {
    const b = await windowB();

    act(() => syncMocks.lastApplyRemote?.(doc(2, [web("https://a.test/2")])));

    expect(urlOf(b.read().layout.tabs[0])).toBe("https://a.test/2");
    expect(syncMocks.localChanged).not.toHaveBeenCalled();
    b.unmount();
  });

  it("does not publish the redirect of a page it just followed", async () => {
    const b = await windowB();
    act(() => syncMocks.lastApplyRemote?.(doc(2, [web("https://a.test/2")])));

    b.navigate("https://a.test/login");

    expect(syncMocks.localChanged).not.toHaveBeenCalled();
    b.unmount();
  });

  it("does not let an unrelated document change undo a local navigation", async () => {
    const b = await windowB();
    b.navigate("https://b.test/");

    act(() => syncMocks.lastApplyRemote?.(doc(2, [web("https://a.test/1"), terminalTab("tab", "backend-1")])));

    expect(urlOf(b.read().layout.tabs.find((tab) => tab.id === "web"))).toBe("https://b.test/");
    b.unmount();
  });

  it("takes the document's URL when both windows navigated", async () => {
    const b = await windowB();
    b.navigate("https://b.test/");

    // What a refused publish answers with: the other window's write.
    act(() => syncMocks.lastApplyRemote?.(doc(2, [web("https://a.test/2")])));

    expect(urlOf(b.read().layout.tabs[0])).toBe("https://a.test/2");
    b.unmount();
  });
});

describe("useLayoutSync external worktree files", () => {
  it("publishes a file path relative to a worktree outside the repository", async () => {
    parkedRead(doc(1));
    mocks.layoutPut.mockImplementation(async (_workspaceId: string, base: number, tabs: SharedTab[]) => ({
      layout: doc(base + 1, tabs), conflict: false,
    }));
    const { handle, unmount } = renderSync({
      project: localProject(),
      state: stateWith([externalWorktree], externalWorktree.path),
    });
    await waitFor(() => expect(mocks.layoutGet).toHaveBeenCalled());

    act(() => handle.setState((state) => ({
      ...state,
      layout: createLayoutState([{
        kind: "file", id: "file", label: "a.ts", path: `${externalWorktree.path}/src/a.ts`, backendSessionId: "",
        line: null, col: null, workspaceId: "ws", previewId: "file",
      }], "file"),
    })));

    await waitFor(() => expect(mocks.layoutPut).toHaveBeenCalled());
    const tabs = mocks.layoutPut.mock.calls.at(-1)?.[2] as SharedTab[];
    expect(tabs[0].content).toEqual({ paneKind: "file", fileRelPath: "src/a.ts" });
    unmount();
  });
});

describe("useLayoutSync local daemon restore", () => {
  const restored = doc(2, [terminalTab("tab", "new")]);

  /** One pane on `old`, read the way App reads it: the live snapshot of its workspace. */
  function renderRestoring(stubLoop = true) {
    syncMocks.stubLoop = stubLoop;
    const initial: WorkspaceState = {
      ...stateWith([], null),
      workspaceId: "ws",
      sessions: {
        shell: { id: "shell", cwd: REPO_ROOT, workspaceId: "ws", worktree: null, backendSessionId: "old", lifecycle: "working" },
      },
      layout: {
        ...createLayoutState([{ id: "tab", label: "tab", sessionId: "shell" }], "tab"),
        layoutsByTabId: {
          tab: { root: { type: "leaf", leafId: "tab-leaf" }, activeLeafId: "tab-leaf", expandedLeafId: null, sessionIdsByLeafId: { "tab-leaf": "shell" } },
        },
      },
    };
    setWorkspaceSnapshot("ws", initial);
    let switched: WorkspaceState | null = null;
    const dispatch = vi.fn<(action: WorkspaceAction) => void>();
    const view = renderHook((state: WorkspaceState) => useLayoutSync({
      project: localProject(),
      state,
      getState: () => switched ?? getWorkspaceSnapshot("ws") ?? initial,
      dispatch,
      enabled: true,
      debounceMs: 0,
    }), { initialProps: initial });
    /** A user edit: the window commits it and renders it, as App does. */
    const edit = (tabs: WorkspaceTab[], sessionIdsByTab: Record<string, string>) => {
      const current = getWorkspaceSnapshot("ws") ?? initial;
      const next: WorkspaceState = {
        ...current,
        sessions: {
          ...current.sessions,
          ...Object.fromEntries(Object.values(sessionIdsByTab).filter((id) => !current.sessions[id]).map((id) => [
            id,
            { id, cwd: REPO_ROOT, workspaceId: "ws", worktree: null, backendSessionId: `${id}-backend`, lifecycle: "working" } as TerminalSession,
          ])),
        },
        layout: {
          ...createLayoutState(tabs, tabs[0]?.id),
          layoutsByTabId: Object.fromEntries(Object.entries(sessionIdsByTab).map(([tabId, sessionId]) => [
            tabId,
            { root: { type: "leaf" as const, leafId: `${tabId}-leaf` }, activeLeafId: `${tabId}-leaf`, expandedLeafId: null, sessionIdsByLeafId: { [`${tabId}-leaf`]: sessionId } },
          ])),
        },
      };
      setWorkspaceSnapshot("ws", next);
      act(() => view.rerender(next));
    };
    const apply = (next: SharedLayout = restored) =>
      (syncMocks.lastApplyRemote as (next: SharedLayout) => void | Promise<void>)(next);
    return { apply, dispatch, edit, unmount: view.unmount, switchAway: () => { switched = { ...initial, workspaceId: "other" }; } };
  }

  const appliedSessions = (dispatch: ReturnType<typeof renderRestoring>["dispatch"]) =>
    dispatch.mock.calls.flatMap(([action]) => (action.type === "RESTORE_WORKSPACE" ? [Object.keys(action.state.sessions)] : []));

  afterEach(() => {
    vi.useRealTimers();
    syncMocks.stubLoop = false;
    mocks.listTerminalSessions.mockReset();
    clearWorkspaceSnapshot("ws");
  });

  it("moves a pane to its restored session before applying the document that names it", async () => {
    mocks.listTerminalSessions.mockResolvedValue([
      { sessionId: "new", running: true, continuity: { state: "restoring", owned: true, recoveredFrom: "old" } },
    ]);
    const { apply, dispatch, unmount } = renderRestoring();

    await act(async () => { await apply(); });

    expect(getWorkspaceSnapshot("ws")?.sessions.shell.backendSessionId).toBe("new");
    expect(appliedSessions(dispatch).filter((ids) => ids.length > 1)).toEqual([]);
    unmount();
  });

  it("applies the document after a failed listing", async () => {
    mocks.listTerminalSessions.mockRejectedValue(new Error("daemon list unavailable"));
    const { apply, dispatch, unmount } = renderRestoring();

    await act(async () => { await apply(); });

    expect(mocks.listTerminalSessions).toHaveBeenCalledTimes(1);
    expect(appliedSessions(dispatch)).toHaveLength(1);
    unmount();
  });

  it("applies the document when the listing never answers, and only once", async () => {
    vi.useFakeTimers();
    let answer!: (rows: unknown[]) => void;
    mocks.listTerminalSessions.mockReturnValue(new Promise((resolve) => { answer = resolve; }));
    const { apply, dispatch, unmount } = renderRestoring();
    const applying = apply();
    expect(dispatch).not.toHaveBeenCalled();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_000);
      await applying;
    });
    expect(appliedSessions(dispatch)).toHaveLength(1);

    await act(async () => {
      answer([]);
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(appliedSessions(dispatch)).toHaveLength(1);
    unmount();
  });

  it("keeps a tab opened during the listing and sends it to the host", async () => {
    vi.useFakeTimers();
    let answer!: (rows: unknown[]) => void;
    mocks.listTerminalSessions.mockReturnValue(new Promise((resolve) => { answer = resolve; }));
    parkedRead(restored);
    mocks.layoutPut.mockImplementation(async (_workspaceId: string, base: number, tabs: SharedTab[]) => ({
      layout: doc(base + 1, tabs), conflict: false,
    }));
    const { dispatch, edit, unmount } = renderRestoring(false);
    await act(() => vi.advanceTimersByTimeAsync(0));
    expect(mocks.listTerminalSessions).toHaveBeenCalledTimes(1);

    edit(
      [{ id: "tab", label: "tab", sessionId: "shell" }, { id: "added", label: "added", sessionId: "second" }],
      { tab: "shell", added: "second" },
    );
    await act(async () => {
      answer([{ sessionId: "new", running: true, continuity: { state: "restoring", owned: true, recoveredFrom: "old" } }]);
      await vi.advanceTimersByTimeAsync(10);
    });

    const [, base, tabs] = mocks.layoutPut.mock.calls.at(-1) as [string, number, SharedTab[]];
    expect(base).toBe(2);
    expect(tabs.map((tab) => [tab.id, tab.paneTree?.type === "leaf" && tab.paneTree.backendSessionId]))
      .toEqual([["tab", "new"], ["added", "second-backend"]]);
    expect(getWorkspaceSnapshot("ws")?.layout.tabs.map((tab) => tab.id)).toEqual(["tab", "added"]);
    expect(dispatch).not.toHaveBeenCalled();
    unmount();
  });

  it("merges a tab added during the listing with the pane the document adds", async () => {
    let answer!: (rows: unknown[]) => void;
    mocks.listTerminalSessions.mockReturnValue(new Promise((resolve) => { answer = resolve; }));
    const { apply, dispatch, edit, unmount } = renderRestoring();

    await act(async () => {
      const applying = apply(doc(2, [terminalTab("tab", "new"), terminalTab("remote", "other")]));
      edit(
        [{ id: "tab", label: "tab", sessionId: "shell" }, { id: "added", label: "added", sessionId: "second" }],
        { tab: "shell", added: "second" },
      );
      answer([]);
      await applying;
    });

    const restoredTabs = dispatch.mock.calls.flatMap(([action]) =>
      (action.type === "RESTORE_WORKSPACE" ? [action.state.layout.tabs.map((tab) => tab.id).sort()] : []));
    expect(restoredTabs).toEqual([["added", "remote", "tab"]]);
    unmount();
  });

  it("applies a document that adds a pane over a rename made during the listing", async () => {
    let answer!: (rows: unknown[]) => void;
    mocks.listTerminalSessions.mockReturnValue(new Promise((resolve) => { answer = resolve; }));
    const { apply, dispatch, edit, unmount } = renderRestoring();

    await act(async () => {
      const applying = apply(doc(2, [terminalTab("tab", "new"), terminalTab("remote", "other")]));
      edit([{ id: "tab", label: "renamed", sessionId: "shell" }], { tab: "shell" });
      answer([]);
      await applying;
    });

    expect(appliedSessions(dispatch)).toHaveLength(1);
    const [layout] = dispatch.mock.calls.flatMap(([action]) => (action.type === "RESTORE_WORKSPACE" ? [action.state.layout] : []));
    expect(layout.tabs.map((tab) => [tab.id, tab.label])).toEqual([["tab", "renamed"], ["remote", "remote"]]);
    expect(layout.layoutsByTabId?.remote?.sessionIdsByLeafId).toEqual({ "remote-leaf": "layout-sync:other" });
    unmount();
  });

  it("drops the document when the workspace switches during the listing", async () => {
    let answer!: (rows: unknown[]) => void;
    mocks.listTerminalSessions.mockReturnValue(new Promise((resolve) => { answer = resolve; }));
    const { apply, dispatch, switchAway, unmount } = renderRestoring();

    await act(async () => {
      const applying = apply();
      switchAway();
      answer([]);
      await applying;
    });

    expect(dispatch).not.toHaveBeenCalled();
    unmount();
  });
});

describe("useLayoutSync transport scoping", () => {
  it("sends the managed worktree slug, never a path, for both desktop and paired clients", async () => {
    parkedRead(doc(1));
    mocks.layoutPut.mockImplementation(async (_workspaceId: string, baseRevision: number, tabs: SharedTab[], worktreeKey?: string) => ({
      layout: doc(baseRevision + 1, tabs, worktreeKey),
      conflict: false,
    }));

    const { handle, unmount } = renderSync({
      project: localProject(),
      state: stateWith([featureWorktree, secondWorktree], featureWorktree.path),
    });
    await waitFor(() => expect(mocks.layoutGet).toHaveBeenCalled());
    expect(mocks.layoutGet.mock.calls[0][2]).toBe("wt:feat-1");

    // A local layout change publishes into the same bucket.
    act(() => {
      const s1: TerminalSession = {
        id: "s1", cwd: featureWorktree.path, workspaceId: "ws", worktree: null, backendSessionId: "backend-1", lifecycle: "working",
      };
      handle.setState((state) => ({
        ...state, sessions: { s1 }, layout: createLayoutState([{ id: "tab", label: "tab", sessionId: "s1" }], "tab"),
      }));
    });
    await waitFor(() => expect(mocks.layoutPut).toHaveBeenCalled());
    expect(mocks.layoutPut.mock.calls[0][3]).toBe("wt:feat-1");

    // The paired transport derives the same key from the identity, even on a Windows-shaped path.
    const pairedWorktree = worktree("C:\\Users\\alice\\repo\\.ferryx-worktrees\\ws\\feat-1", { wsId: "ws", slug: "feat-1" });
    const adapter = pairedAdapter(doc(2), async () => hostSessionRow("none"));
    const paired = renderSync({
      project: pairedProject(),
      adapter,
      state: stateWith([pairedWorktree], pairedWorktree.path),
    });
    await waitFor(() => expect(adapter.layoutGet).toHaveBeenCalled());
    expect((adapter.layoutGet as unknown as { mock: { calls: unknown[][] } }).mock.calls[0][2]).toBe("wt:feat-1");

    for (const transmitted of [
      JSON.stringify(mocks.layoutGet.mock.calls),
      JSON.stringify(mocks.layoutPut.mock.calls),
      JSON.stringify((adapter.layoutGet as unknown as { mock: { calls: unknown[][] } }).mock.calls),
    ]) {
      expect(transmitted).not.toContain(REPO_ROOT);
      expect(transmitted).not.toContain("ferryx-worktrees");
      expect(transmitted).not.toContain("C:\\Users");
    }
    paired.unmount();
    unmount();
  });

  it("uses `main` for the main checkout and a digest for an unmanaged worktree", async () => {
    parkedRead(null);
    const { rerenderWith, unmount } = renderSync({
      project: localProject(),
      state: stateWith([mainCheckout, externalWorktree], mainCheckout.path),
    });
    await waitFor(() => expect(mocks.layoutGet).toHaveBeenCalled());
    expect(mocks.layoutGet.mock.calls[0][2]).toBe("main");

    rerenderWith(
      { project: localProject(), state: stateWith([mainCheckout, externalWorktree], externalWorktree.path) },
      "external",
    );
    await waitFor(() => expect(mocks.layoutGet.mock.calls.length).toBeGreaterThan(1));
    const externalKey = mocks.layoutGet.mock.calls.at(-1)?.[2];
    expect(externalKey).toMatch(/^ext:[0-9a-f]{16}$/);
    expect(JSON.stringify(mocks.layoutGet.mock.calls)).not.toContain("/Volumes/scratch");
    unmount();
  });

  it("scopes publish and poll per worktree bucket and keeps the workspace-level document otherwise", async () => {
    mocks.layoutGet.mockImplementation(async (_workspaceId: string, afterRevision: number | null, worktreeKey?: string) => {
      // A long poll on the revision the loop already holds parks instead of answering twice.
      if (worktreeKey === "wt:feat-1" && afterRevision === null) return doc(4, [terminalTab("tab-1", "backend-1")], worktreeKey);
      if (worktreeKey === "wt:feat-2" && afterRevision === null) return doc(9, [terminalTab("tab-2", "backend-2")], worktreeKey);
      return new Promise<SharedLayout>(() => {});
    });
    mocks.layoutPut.mockImplementation(async (_workspaceId: string, baseRevision: number, tabs: SharedTab[], worktreeKey?: string) => ({
      layout: doc(baseRevision + 1, tabs, worktreeKey),
      conflict: false,
    }));

    const first = renderSync({
      project: localProject(),
      state: stateWith([featureWorktree, secondWorktree], featureWorktree.path),
    });
    await waitFor(() => expect(mocks.layoutGet).toHaveBeenCalled());
    expect(mocks.layoutGet.mock.calls.every((call) => call[2] === "wt:feat-1")).toBe(true);
    // The feat-1 document landed on feat-1's own tab.
    expect(first.calls.some((action) => action.type === "RESTORE_WORKSPACE"
      && action.state.layout.tabs.some((tab) => tab.id === "tab-1"))).toBe(true);
    first.unmount();

    const second = renderSync({
      project: localProject(),
      state: stateWith([featureWorktree, secondWorktree], secondWorktree.path),
    });
    await waitFor(() => expect(mocks.layoutGet.mock.calls.some((call) => call[2] === "wt:feat-2")).toBe(true));
    // feat-1's tab never leaked into feat-2's apply, and every read named this workspace.
    expect(second.calls.some((action) => action.type === "RESTORE_WORKSPACE"
      && action.state.layout.tabs.some((tab) => tab.id === "tab-2"))).toBe(true);
    expect(second.calls.some((action) => action.type === "RESTORE_WORKSPACE"
      && action.state.layout.tabs.some((tab) => tab.id === "tab-1"))).toBe(false);
    expect(mocks.layoutGet.mock.calls.every((call) => call[0] === "ws")).toBe(true);
    second.unmount();

    // No worktree resolved: the document stays the workspace-level one.
    mocks.layoutGet.mockClear();
    parkedRead(doc(1));
    const third = renderSync({ project: localProject(), state: stateWith([], null) });
    await waitFor(() => expect(mocks.layoutGet).toHaveBeenCalled());
    expect(mocks.layoutGet.mock.calls[0][2]).toBeUndefined();
    third.unmount();
  });

  it("derives the bucket from the active path before worktree rows hydrate", async () => {
    // A fresh window polls layouts before the worktree listing arrives, so the active path is
    // often the only identity in hand. Falling back to "no key" there targets the workspace-level
    // document, which any earlier window may have written with tab entries that carry no pane
    // tree - applying it is what leaves a restored window with no panes at all.
    parkedRead(null);
    const main = renderSync({ project: localProject(), state: stateWith([], REPO_ROOT) });
    await waitFor(() => expect(mocks.layoutGet).toHaveBeenCalled());
    expect(mocks.layoutGet.mock.calls[0][2]).toBe("main");
    main.unmount();

    mocks.layoutGet.mockClear();
    parkedRead(null);
    const external = renderSync({ project: localProject(), state: stateWith([], "/Volumes/scratch/feature-b") });
    await waitFor(() => expect(mocks.layoutGet).toHaveBeenCalled());
    expect(mocks.layoutGet.mock.calls[0][2]).toMatch(/^ext:[0-9a-f]{16}$/);
    expect(JSON.stringify(mocks.layoutGet.mock.calls)).not.toContain("/Volumes/scratch");
    external.unmount();
  });
});

describe("useLayoutSync detached-pane enrichment", () => {
  function deferred<T>() {
    let resolve!: (value: T) => void;
    const promise = new Promise<T>((settle) => { resolve = settle; });
    return { promise, resolve };
  }

  it("enriches a minted pane and parks the synced layout under the active worktree", async () => {
    const adapter = pairedAdapter(doc(2, [terminalTab("remote", "backend-9")]), async () => hostSessionRow("backend-9"));
    const { calls, unmount } = renderSync({
      project: pairedProject(),
      adapter,
      state: stateWith([featureWorktree], featureWorktree.path),
    });
    await waitFor(() => expect(enrichedRestores(calls)).toHaveLength(1));

    const restored = enrichedRestores(calls)[0];
    expect(restored.state.sessions["layout-sync:backend-9"]).toMatchObject({
      cwd: "/host/worktree",
      daemonEpoch: "7",
      lifecycle: "working",
      processState: "running",
    });
    // The parked copy of this worktree carries the synced layout and its live session id.
    const parked = restored.state.worktreeLayouts?.[featureWorktree.path];
    expect(parked?.tabs.map((tab) => tab.id)).toEqual(["remote"]);
    const parkedTab = parked?.tabs[0];
    if (!parkedTab || !isTerminalTab(parkedTab)) throw new Error("expected a parked terminal tab");
    expect(parkedTab.sessionId).toBe("layout-sync:backend-9");
    unmount();
  });

  it("adopts a local proxy for the minted pane and keeps publishing the host session id", async () => {
    mocks.pairedTerminalReattach.mockResolvedValueOnce("daemon-session:proxy-9");
    const adapter = pairedAdapter(doc(2, [terminalTab("remote", "backend-9")]), async () => hostSessionRow("backend-9"));
    const { calls, handle, unmount } = renderSync({
      project: pairedProject(),
      adapter,
      state: stateWith([featureWorktree], featureWorktree.path),
    });
    await waitFor(() => expect(enrichedRestores(calls)).toHaveLength(1));

    expect(mocks.pairedTerminalReattach).toHaveBeenCalledWith({
      hostId: "host-1",
      generation: "3",
      target: { sessionId: "backend-9", daemonEpoch: "7", machineId: "machine-1" },
    });
    expect(enrichedRestores(calls)[0].state.sessions["layout-sync:backend-9"]).toMatchObject({
      backendSessionId: "daemon-session:proxy-9",
      daemonEpoch: "7",
    });

    // A later local change publishes the host's id for the adopted pane, never the proxy id.
    act(() => {
      handle.setState((state) => ({
        ...state,
        layout: layoutReducer(state.layout, { type: "SET_TAB_PINNED", tabId: "remote", pinned: true }),
      }));
    });
    await waitFor(() => expect(adapter.layoutPut).toHaveBeenCalled());
    const published = JSON.stringify(vi.mocked(adapter.layoutPut).mock.calls.at(-1)?.[2]);
    expect(published).toContain("backend-9");
    expect(published).not.toContain("daemon-session:");
    unmount();
  });

  it("does not dispatch after unmount", async () => {
    const gate = deferred<ReturnType<typeof hostSessionRow>>();
    const adapter = pairedAdapter(doc(2, [terminalTab("remote", "backend-9")]), () => gate.promise);
    const { calls, unmount } = renderSync({
      project: pairedProject(),
      adapter,
      state: stateWith([featureWorktree], featureWorktree.path),
    });
    await waitFor(() => expect(adapter.sessions).toHaveBeenCalled());
    unmount();

    await act(async () => {
      gate.resolve(hostSessionRow("backend-9"));
      await gate.promise;
    });
    expect(enrichedRestores(calls)).toHaveLength(0);
  });

  it("does not dispatch once the window switched to another workspace", async () => {
    const gate = deferred<ReturnType<typeof hostSessionRow>>();
    const adapter = pairedAdapter(doc(2, [terminalTab("remote", "backend-9")]), () => gate.promise);
    const project = pairedProject("a");
    const { calls, handle, unmount } = renderSync({
      project,
      adapter,
      state: { ...stateWith([featureWorktree], featureWorktree.path), workspaceId: project.workspaceId },
    });
    await waitFor(() => expect(adapter.sessions).toHaveBeenCalled());

    // The store repoints this hook's state at another workspace without changing the effect's
    // inputs: only the state check inside `enrichDetached` can notice.
    act(() => {
      handle.setState((state) => ({ ...state, workspaceId: "another-workspace" }));
    });

    await act(async () => {
      gate.resolve(hostSessionRow("backend-9"));
      await gate.promise;
    });
    expect(enrichedRestores(calls)).toHaveLength(0);
    unmount();
  });

  it("does not dispatch once the active worktree's key changed", async () => {
    const gate = deferred<ReturnType<typeof hostSessionRow>>();
    // Only the first effect's session read may resolve: the restarted effect parks, so any
    // dispatch after the switch could only come from the torn-down one.
    let reads = 0;
    const adapter = pairedAdapter(doc(2, [terminalTab("remote", "backend-9")]), () => {
      reads += 1;
      return reads === 1 ? gate.promise : new Promise<never>(() => {});
    });
    const { calls, handle, unmount } = renderSync({
      project: pairedProject(),
      adapter,
      state: stateWith([featureWorktree, secondWorktree], featureWorktree.path),
    });
    await waitFor(() => expect(adapter.sessions).toHaveBeenCalled());

    // Selecting another worktree changes `wireKey`, so this effect is torn down mid-flight.
    act(() => {
      handle.setState((state) => ({ ...state, activeWorktreePath: secondWorktree.path }));
    });

    await act(async () => {
      gate.resolve(hostSessionRow("backend-9"));
      await gate.promise;
    });
    expect(enrichedRestores(calls)).toHaveLength(0);
    unmount();
  });

  it("hydrates agentType and providerSession for local layout-sync panes from describeTerminal", async () => {
    const provider = { key: "session_id" as const, id: "1908f6de-ef1d-424b-8f89-d66be0db44b5" };
    mocks.describeTerminal.mockResolvedValueOnce({
      sessionId: "backend-local-9",
      cwd: "/host/worktree",
      cols: 80,
      rows: 24,
      running: true,
      daemonEpoch: "epoch-7",
      incarnation: "inc-7",
      agentType: "antigravity",
      providerSession: provider,
      agentReleased: false,
    });
    parkedRead(doc(2, [terminalTab("local-remote", "backend-local-9")]));
    const { calls, unmount } = renderSync({
      project: localProject(),
      state: stateWith([featureWorktree], featureWorktree.path),
    });
    await waitFor(() => expect(enrichedRestores(calls)).toHaveLength(1));
    expect(mocks.describeTerminal).toHaveBeenCalledWith("backend-local-9");
    expect(enrichedRestores(calls)[0].state.sessions["layout-sync:backend-local-9"]).toMatchObject({
      cwd: "/host/worktree",
      daemonEpoch: "epoch-7",
      incarnation: "inc-7",
      agentType: "antigravity",
      providerSession: provider,
    });
    unmount();
  });

  it("clears stale agent identity on local layout-sync panes when daemon reports agentReleased", async () => {
    const stale = { key: "session_id" as const, id: "1908f6de-ef1d-424b-8f89-d66be0db44b5" };
    mocks.describeTerminal.mockResolvedValueOnce({
      sessionId: "backend-released-1",
      cwd: "/host/worktree",
      cols: 80,
      rows: 24,
      running: true,
      agentReleased: true,
    });
    const staleTab: SharedTab = {
      ...terminalTab("released", "backend-released-1"),
      paneTree: {
        type: "leaf",
        leafId: "released-leaf",
        backendSessionId: "backend-released-1",
        agentType: "antigravity",
        providerSession: stale,
      },
    };
    parkedRead(doc(3, [staleTab]));
    const { calls, unmount } = renderSync({
      project: localProject(),
      state: stateWith([featureWorktree], featureWorktree.path),
    });
    await waitFor(() => expect(enrichedRestores(calls)).toHaveLength(1));
    expect(enrichedRestores(calls)[0].state.sessions["layout-sync:backend-released-1"]).toMatchObject({
      cwd: "/host/worktree",
      agentType: null,
      providerSession: null,
    });
    unmount();
  });

  it("drops stale providerSession on local layout-sync panes when daemon reports a different agent family without a session yet", async () => {
    const staleClaude = { key: "session_id" as const, id: "d49fdc31-682a-40b4-811a-eea8a17f6cf9" };
    mocks.describeTerminal.mockResolvedValueOnce({
      sessionId: "backend-replaced-1",
      cwd: "/host/worktree",
      cols: 80,
      rows: 24,
      running: true,
      agentType: "antigravity",
      providerSession: null,
      agentReleased: false,
    });
    const staleTab: SharedTab = {
      ...terminalTab("replaced", "backend-replaced-1"),
      paneTree: {
        type: "leaf",
        leafId: "replaced-leaf",
        backendSessionId: "backend-replaced-1",
        agentType: "claude",
        providerSession: staleClaude,
      },
    };
    parkedRead(doc(4, [staleTab]));
    const { calls, unmount } = renderSync({
      project: localProject(),
      state: stateWith([featureWorktree], featureWorktree.path),
    });
    await waitFor(() => expect(enrichedRestores(calls)).toHaveLength(1));
    expect(enrichedRestores(calls)[0].state.sessions["layout-sync:backend-replaced-1"]).toMatchObject({
      agentType: "antigravity",
      providerSession: null,
    });
    unmount();
  });
});

describe("useLayoutSync conversation identity", () => {
  const conversation = { key: "session_id" as const, id: "conv-1" };

  function agentTab(id: string, backendSessionId: string): SharedTab {
    return {
      ...terminalTab(id, backendSessionId),
      paneTree: { type: "leaf", leafId: `${id}-leaf`, backendSessionId, agentType: "claude", providerSession: conversation },
    };
  }

  it("rebinds a minted agent pane whose backend died to the live session holding its conversation", async () => {
    // The helper restarted: the host lists the conversation under a re-spawned backend only.
    const adapter = pairedAdapter(doc(2, [agentTab("remote", "backend-dead")]), async () => ({
      sessions: [{ ...hostSessionRow("backend-new").sessions[0], providerSession: conversation }],
    }));
    const { calls, unmount } = renderSync({ project: pairedProject(), adapter, state: stateWith([featureWorktree], featureWorktree.path) });
    await waitFor(() => expect(enrichedRestores(calls)).toHaveLength(1));
    const pane = enrichedRestores(calls)[0].state.sessions["layout-sync:backend-dead"];
    expect(pane).toMatchObject({ backendSessionId: "backend-new", providerSession: conversation, processState: "running" });
    unmount();
  });

  it("never respawns a minted agent pane whose conversation the host does not list", async () => {
    const adapter = pairedAdapter(doc(2, [agentTab("remote", "backend-dead")]), async () => hostSessionRow("backend-new"));
    const { calls, unmount } = renderSync({ project: pairedProject(), adapter, state: stateWith([featureWorktree], featureWorktree.path) });
    await waitFor(() => expect(adapter.sessions).toHaveBeenCalled());
    // The session read resolves on the microtask queue; flush it before asserting nothing happened.
    await act(async () => { await (adapter.sessions as ReturnType<typeof vi.fn>).mock.results[0]?.value; });
    expect(calls.filter((action) => action.type === "RESTORE_WORKSPACE")).toHaveLength(1);
    unmount();
  });

  it("fills an empty conversation from the one the agent was started with, and never replaces a held one", async () => {
    const startedWith = { key: "session_id" as const, id: "conv-started" };
    const pane = async (tab: SharedTab) => {
      const adapter = pairedAdapter(doc(2, [tab]), async () => ({
        sessions: [{ ...hostSessionRow("backend-9").sessions[0], launchProviderSession: startedWith }],
      }));
      const { calls, unmount } = renderSync({ project: pairedProject(), adapter, state: stateWith([featureWorktree], featureWorktree.path) });
      await waitFor(() => expect(enrichedRestores(calls)).toHaveLength(1));
      const session = enrichedRestores(calls)[0].state.sessions["layout-sync:backend-9"];
      unmount();
      return session;
    };
    expect((await pane(terminalTab("remote", "backend-9"))).providerSession).toEqual(startedWith);
    expect((await pane(agentTab("remote", "backend-9"))).providerSession).toEqual(conversation);
  });

  it("does not rebind two panes to one live session", async () => {
    const twoLeaves: SharedTab = {
      id: "remote", kind: "terminal", label: "remote", pinned: false,
      paneTree: {
        type: "split", direction: "horizontal", ratio: 0.5,
        first: { type: "leaf", leafId: "a", backendSessionId: "backend-dead-1", agentType: "claude", providerSession: conversation },
        second: { type: "leaf", leafId: "b", backendSessionId: "backend-dead-2", agentType: "claude", providerSession: conversation },
      },
    };
    const adapter = pairedAdapter(doc(2, [twoLeaves]), async () => ({
      sessions: [{ ...hostSessionRow("backend-new").sessions[0], providerSession: conversation }],
    }));
    const { calls, unmount } = renderSync({ project: pairedProject(), adapter, state: stateWith([featureWorktree], featureWorktree.path) });
    await waitFor(() => expect(enrichedRestores(calls)).toHaveLength(1));
    const sessions = enrichedRestores(calls)[0].state.sessions;
    const bound = [sessions["layout-sync:backend-dead-1"], sessions["layout-sync:backend-dead-2"]]
      .filter((session) => session?.backendSessionId === "backend-new");
    expect(bound).toHaveLength(1);
    unmount();
  });

  it("binds an applied leaf to the local session already holding its conversation, once", async () => {
    syncMocks.stubLoop = true;
    try {
      const live: TerminalSession = {
        id: "live", cwd: "/repo", workspaceId: "ws", worktree: null, backendSessionId: "backend-new",
        lifecycle: "working", processState: "running", agentType: "claude", providerSession: conversation,
      };
      const { calls, unmount } = renderSync({
        project: localProject(),
        state: { ...stateWith([], null), sessions: { live } },
      });
      const twoLeaves: SharedTab = {
        id: "remote", kind: "terminal", label: "remote", pinned: false,
        paneTree: {
          type: "split", direction: "horizontal", ratio: 0.5,
          first: { type: "leaf", leafId: "a", backendSessionId: "backend-dead-1", agentType: "claude", providerSession: conversation },
          second: { type: "leaf", leafId: "b", backendSessionId: "backend-dead-2", agentType: "claude", providerSession: conversation },
        },
      };
      act(() => syncMocks.lastApplyRemote?.(doc(3, [twoLeaves])));
      const restore = calls.find((action): action is Extract<WorkspaceAction, { type: "RESTORE_WORKSPACE" }> => action.type === "RESTORE_WORKSPACE");
      expect(restore?.state.layout.layoutsByTabId.remote.sessionIdsByLeafId).toEqual({ a: "live", b: "layout-sync:backend-dead-2" });
      expect(restore?.state.sessions["layout-sync:backend-dead-2"]).toMatchObject({ agentType: "claude", providerSession: conversation });
      unmount();
    } finally {
      syncMocks.stubLoop = false;
    }
  });
});

function localTerminalTab(id: string, sessionId: string, label = id): WorkspaceTab {
  return { id, label, sessionId };
}

function makeSession(
  id: string,
  backendSessionId: string | null,
  overrides: Partial<TerminalSession> = {},
): TerminalSession {
  return {
    id,
    cwd: "/repo",
    workspaceId: "ws-1",
    worktree: null,
    backendSessionId,
    lifecycle: "working",
    processState: "running",
    ...overrides,
  };
}

function makeState(
  layout: WorkspaceState["layout"],
  sessions: Record<string, TerminalSession>,
): WorkspaceState {
  return {
    workspaceId: "ws-1",
    worktrees: [],
    activeWorktreePath: null,
    sessions,
    layout,
  };
}

const fastPathProject: RegisteredProject = {
  workspaceId: "ws-1",
  repoRoot: "/repo",
};

function FastPathHarness({
  state,
  dispatch,
  enabled = true,
}: {
  state: WorkspaceState;
  dispatch: (action: WorkspaceAction) => void;
  enabled?: boolean;
}) {
  useLayoutSync({ project: fastPathProject, state, dispatch, enabled });
  return null;
}

describe("useLayoutSync fast-path guard", () => {
  beforeEach(() => {
    syncMocks.stubLoop = true;
    syncMocks.toSharedLayoutSpy.mockClear();
    syncMocks.localChanged.mockClear();
    syncMocks.start.mockClear();
    syncMocks.stop.mockClear();
    syncMocks.lastApplyRemote = null;
  });

  afterEach(() => {
    cleanup();
    syncMocks.stubLoop = false;
  });

  it("skips toSharedLayout when state.layout and every session backendSessionId are unchanged", () => {
    const layout = createLayoutState([localTerminalTab("tab-1", "s1")], "tab-1");
    const s1 = makeSession("s1", "backend-1");
    const dispatch = vi.fn();

    const { rerender } = render(
      <FastPathHarness state={makeState(layout, { s1 })} dispatch={dispatch} />,
    );

    // Mount initializes snapshot once inside the loop effect; the change-watcher effect hits fast path.
    expect(syncMocks.toSharedLayoutSpy).toHaveBeenCalledTimes(1);
    syncMocks.toSharedLayoutSpy.mockClear();

    // Unrelated session metadata update (cwd / lifecycle) with identical layout and backendSessionId.
    rerender(
      <FastPathHarness
        state={makeState(layout, {
          s1: makeSession("s1", "backend-1", { cwd: "/repo/subdir", lifecycle: "exited" }),
        })}
        dispatch={dispatch}
      />,
    );

    expect(syncMocks.toSharedLayoutSpy).not.toHaveBeenCalled();
    expect(syncMocks.localChanged).not.toHaveBeenCalled();
  });

  it("runs toSharedLayout and signals localChanged when a session backendSessionId changes or session count changes", () => {
    const layout = createLayoutState([localTerminalTab("tab-1", "s1")], "tab-1");
    const dispatch = vi.fn();

    const { rerender } = render(
      <FastPathHarness state={makeState(layout, { s1: makeSession("s1", "backend-1") })} dispatch={dispatch} />,
    );
    syncMocks.toSharedLayoutSpy.mockClear();
    syncMocks.localChanged.mockClear();

    // Changing backendSessionId must bypass the fast path and notify the sync loop.
    rerender(
      <FastPathHarness state={makeState(layout, { s1: makeSession("s1", "backend-2") })} dispatch={dispatch} />,
    );
    expect(syncMocks.toSharedLayoutSpy).toHaveBeenCalledTimes(1);
    expect(syncMocks.localChanged).toHaveBeenCalledTimes(1);

    syncMocks.toSharedLayoutSpy.mockClear();
    syncMocks.localChanged.mockClear();

    // Adding an extra session changes session count and must bypass the fast path.
    rerender(
      <FastPathHarness
        state={makeState(layout, {
          s1: makeSession("s1", "backend-2"),
          s2: makeSession("s2", null),
        })}
        dispatch={dispatch}
      />,
    );
    expect(syncMocks.toSharedLayoutSpy).toHaveBeenCalledTimes(1);
    expect(syncMocks.localChanged).not.toHaveBeenCalled();

    syncMocks.toSharedLayoutSpy.mockClear();

    // Removing that session changes session count again and must bypass the fast path.
    rerender(
      <FastPathHarness
        state={makeState(layout, {
          s1: makeSession("s1", "backend-2"),
        })}
        dispatch={dispatch}
      />,
    );
    expect(syncMocks.toSharedLayoutSpy).toHaveBeenCalledTimes(1);
  });

  it("bypasses the fast path when state.layout changes", () => {
    const layout1 = createLayoutState([localTerminalTab("tab-1", "s1")], "tab-1");
    const sessions = {
      s1: makeSession("s1", "backend-1"),
      s2: makeSession("s2", "backend-2"),
    };
    const dispatch = vi.fn();

    const { rerender } = render(
      <FastPathHarness state={makeState(layout1, sessions)} dispatch={dispatch} />,
    );
    syncMocks.toSharedLayoutSpy.mockClear();
    syncMocks.localChanged.mockClear();

    const layout2 = layoutReducer(layout1, {
      type: "SPLIT_PANE",
      tabId: "tab-1",
      direction: "horizontal",
      sessionId: "s2",
      ratio: 0.5,
    });
    rerender(<FastPathHarness state={makeState(layout2, sessions)} dispatch={dispatch} />);

    expect(syncMocks.toSharedLayoutSpy).toHaveBeenCalledTimes(1);
    expect(syncMocks.localChanged).toHaveBeenCalledTimes(1);
  });

  it("keeps prevLayoutRef and prevIdsRef in sync inside applyRemote so committing remote state hits the fast path", () => {
    const initialLayout = createLayoutState([localTerminalTab("tab-1", "s1")], "tab-1");
    const initialState = makeState(initialLayout, {
      s1: makeSession("s1", "backend-1"),
    });
    let restoredState: WorkspaceState | null = null;
    const dispatch = vi.fn((action: WorkspaceAction) => {
      if (action.type === "RESTORE_WORKSPACE") {
        restoredState = action.state;
      }
    });

    const { rerender } = render(<FastPathHarness state={initialState} dispatch={dispatch} />);
    syncMocks.toSharedLayoutSpy.mockClear();
    syncMocks.localChanged.mockClear();

    const remoteDoc: SharedLayout = {
      workspaceId: "ws-1",
      revision: 2,
      tabs: [
        {
          id: "tab-1",
          kind: "terminal",
          label: "tab-1",
          pinned: false,
          paneTree: {
            type: "split",
            direction: "horizontal",
            ratio: 0.5,
            first: { type: "leaf", leafId: "leaf-a", backendSessionId: "backend-1" },
            second: { type: "leaf", leafId: "leaf-b", backendSessionId: "backend-remote" },
          },
        },
      ],
    };

    act(() => {
      syncMocks.lastApplyRemote?.(remoteDoc);
    });

    expect(dispatch).toHaveBeenCalledTimes(1);
    expect(restoredState).not.toBeNull();
    // applyRemote called toSharedLayout once to compute the applied baseline.
    expect(syncMocks.toSharedLayoutSpy).toHaveBeenCalledTimes(1);
    syncMocks.toSharedLayoutSpy.mockClear();

    // Committing the exact restored layout & sessions must hit the fast path with zero re-serialization.
    rerender(<FastPathHarness state={restoredState!} dispatch={dispatch} />);
    expect(syncMocks.toSharedLayoutSpy).not.toHaveBeenCalled();
    expect(syncMocks.localChanged).not.toHaveBeenCalled();
  });
});

describe("useLayoutSync restored panes", () => {
  afterEach(() => resetPaneContinuitySupport());

  /** A window showing `backend-9` in a leaf the host now names `backend-10`. */
  async function applyRenamedLeaf(capabilities: string[]) {
    notePaneContinuitySupport("host-1", capabilities);
    mocks.pairedTerminalReattach.mockResolvedValue("daemon-session:proxy-10");
    const shown = terminalTab("remote", "backend-9");
    const renamed = terminalTab("remote", "backend-10");
    const state = stateWith([featureWorktree], featureWorktree.path);
    const applied = applySharedLayoutToState({ sessions: {}, layout: state.layout }, doc(1, [shown]));
    const adapter = pairedAdapter(doc(2, [renamed]), async () => hostSessionRow("backend-10"));
    const rendered = renderSync({
      project: pairedProject(),
      adapter,
      state: { ...state, layout: applied.state.layout, sessions: applied.state.sessions },
    });
    return { adapter, ...rendered };
  }

  it("moves the leaf's own pane to the new session on a host that restores panes", async () => {
    const { calls, unmount } = await applyRenamedLeaf(["paneContinuityV1"]);
    await waitFor(() => expect(calls.map((action) => action.type)).toContain("REBIND_SESSION_BACKEND"));

    expect(calls.find((action) => action.type === "REBIND_SESSION_BACKEND")).toMatchObject({
      sessionId: "layout-sync:backend-9",
      backendSessionId: "daemon-session:proxy-10",
      ownerSessionId: "backend-10",
    });
    unmount();
  });

  it("keeps the old behavior on a host without the capability", async () => {
    const { calls, unmount } = await applyRenamedLeaf([]);
    await waitFor(() => expect(enrichedRestores(calls)).toHaveLength(1));

    expect(Object.keys(enrichedRestores(calls)[0].state.sessions)).toContain("layout-sync:backend-10");
    // Only the new pane is bound to its proxy; the leaf's old pane is not moved.
    expect(calls.flatMap((action) => (action.type === "REBIND_SESSION_BACKEND" ? [action.sessionId] : [])))
      .toEqual(["layout-sync:backend-10"]);
    unmount();
  });
});

describe("useLayoutSync paired panes the document cannot name yet", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    mocks.pairedTerminalReattach.mockResolvedValue(null);
  });
  afterEach(() => {
    vi.useRealTimers();
    mocks.pairedTerminalReattach.mockReset();
    resetPaneContinuitySupport();
  });
  const settle = () => act(async () => { await vi.advanceTimersByTimeAsync(3_000); });

  /** A paired owner that keeps what is put; a read waits for a newer document. */
  function pairedOwner(initial: SharedLayout, running: string[]) {
    let stored = initial;
    let wake: (() => void)[] = [];
    const list = { running, completeness: "complete" };
    const save = (tabs: SharedTab[]) => {
      stored = { ...stored, revision: stored.revision + 1, tabs };
      for (const waiter of wake.splice(0)) waiter();
    };
    const adapter = {
      context: { hostId: "host-1", generation: "3" },
      layoutGet: async (_workspaceId: string, after?: number, worktreeKey?: string) => {
        while (after === stored.revision) await new Promise<void>((resolve) => { wake.push(resolve); });
        return { layout: { ...stored, worktreeKey } };
      },
      layoutPut: vi.fn(async (_workspaceId: string, base: number, tabs: unknown, worktreeKey?: string) => {
        const conflict = base !== stored.revision;
        if (!conflict) save(tabs as SharedTab[]);
        return { layout: { ...stored, worktreeKey }, conflict };
      }),
      sessions: async () => ({
        completeness: list.completeness,
        sessions: list.running.map((id) => ({ ...hostSessionRow(id).sessions[0], continuity: null })),
      }),
      // Whatever does not run was closed there, which an owner that is still starting cannot tell.
      session: async () => {
        if (list.completeness !== "complete") throw { code: "HOST_UNAVAILABLE", message: "starting" };
        throw { code: "SESSION_NOT_FOUND", message: "closed", details: { paneEnded: "closed" } };
      },
    } as unknown as PairedDaemonProjectAdapter;
    return { adapter, list, save, stored: () => stored };
  }

  const paired = (id: string, ownerSessionId?: string): TerminalSession => ({
    id, cwd: "/host/worktree", workspaceId: "ws", worktree: null, lifecycle: "working", processState: "running",
    backendSessionId: `daemon-session:${id}`, ...(ownerSessionId ? { ownerSessionId } : {}),
  });
  const showing = (sessions: TerminalSession[]): WorkspaceState => ({
    ...stateWith([featureWorktree], featureWorktree.path),
    sessions: Object.fromEntries(sessions.map((session) => [session.id, session])),
    layout: createLayoutState(sessions.map((session) => ({ id: `tab-${session.id}`, label: session.id, sessionId: session.id })), `tab-${sessions[0].id}`),
  });
  const backends = (layout: SharedLayout) =>
    [...JSON.stringify(layout.tabs).matchAll(/"backendSessionId":"([^"]*)"/g)].map((match) => match[1]).sort();
  function current(handle: Handle): WorkspaceState {
    const states: WorkspaceState[] = [];
    act(() => handle.setState((state) => {
      states.push(state);
      return state;
    }));
    return states[states.length - 1];
  }

  it("publishes a new pane when its owner id arrives and never its proxy id", async () => {
    const owner = pairedOwner(doc(1, [terminalTab("near", "near")]), ["near", "owner-new"]);
    const { handle, unmount } = renderSync({ project: pairedProject(), adapter: owner.adapter, state: showing([paired("new")]) });
    await settle();
    expect(backends(owner.stored())).toEqual(["near"]);
    expect(current(handle).layout.tabs.map((tab) => tab.id).sort()).toEqual(["near", "tab-new"]);

    act(() => handle.setState((state) => ({
      ...state, sessions: { ...state.sessions, new: { ...state.sessions.new, ownerSessionId: "owner-new" } },
    })));
    await settle();
    expect(backends(owner.stored())).toEqual(["near", "owner-new"]);
    expect(JSON.stringify(vi.mocked(owner.adapter.layoutPut).mock.calls)).not.toContain("daemon-session:");
    expect(Object.values(current(handle).layout.layoutsByTabId?.["tab-new"]?.sessionIdsByLeafId ?? {})).toEqual(["new"]);
    unmount();
  });

  it("writes the first document beside a Mail split and keeps that pane when documents arrive", async () => {
    notePaneContinuitySupport("host-1", ["paneContinuityV1"]);
    const owner = pairedOwner(doc(0), ["owner-a"]);
    const state = showing([paired("a", "owner-a")]);
    state.layout = {
      ...state.layout,
      layoutsByTabId: {
        "tab-a": {
          root: {
            type: "split", direction: "vertical", ratio: 0.5,
            first: { type: "leaf", leafId: "shell" }, second: { type: "leaf", leafId: "mail" },
          },
          activeLeafId: "shell",
          expandedLeafId: null,
          sessionIdsByLeafId: { shell: "a", mail: "" },
          contentsByLeafId: { shell: createTerminalPaneContent("a"), mail: createMailPaneContent() },
        },
      },
    };
    const { handle, unmount } = renderSync({ project: pairedProject(), adapter: owner.adapter, state });
    await settle();
    expect(backends(owner.stored())).toEqual(["owner-a"]);

    owner.list.running.push("b");
    owner.save([...owner.stored().tabs, terminalTab("b", "b")]);
    await settle();
    const { layout } = current(handle);
    expect(layout.tabs.map((tab) => tab.id)).toEqual(["tab-a", "b"]);
    expect(layout.layoutsByTabId?.["tab-a"]?.contentsByLeafId?.mail).toEqual({ kind: "mail" });
    expect(layout.layoutsByTabId?.["tab-a"]?.sessionIdsByLeafId.shell).toBe("a");
    expect(backends(owner.stored())).toEqual(["b", "owner-a"]);
    unmount();
  });

  it("keeps a pane open and unpublished until its owner can say that it ended", async () => {
    const owner = pairedOwner(doc(1, [terminalTab("near", "near")]), ["near"]);
    owner.list.completeness = "partial";
    const { handle, unmount } = renderSync({
      project: pairedProject(), adapter: owner.adapter, state: showing([paired("stale", "owner-stale")]),
    });
    await settle();
    expect(backends(owner.stored())).toEqual(["near"]);
    expect(current(handle).layout.tabs.map((tab) => tab.id).sort()).toEqual(["near", "tab-stale"]);

    owner.list.completeness = "complete";
    await act(async () => { await vi.advanceTimersByTimeAsync(30_000); });
    expect(backends(owner.stored())).toEqual(["near"]);
    expect(current(handle).layout.tabs.map((tab) => tab.id)).toEqual(["near"]);
    unmount();
  });
});

describe("useLayoutSync switching worktrees", () => {
  afterEach(() => {
    vi.useRealTimers();
    mocks.listTerminalSessions.mockReset();
    mocks.layoutGet.mockReset();
    mocks.layoutPut.mockReset();
  });

  it("keeps and publishes a pane and a rename made just before the switch, whose id came while away", async () => {
    vi.useFakeTimers();
    const stored = new Map<string, SharedLayout>();
    const read = (key = "") => stored.get(key) ?? doc(1, key === "wt:feat-1" ? [terminalTab("near", "near")] : [], key);
    mocks.layoutGet.mockImplementation(async (_id: string, after: number | null, key?: string) =>
      (after === read(key).revision ? new Promise<SharedLayout>(() => {}) : read(key)));
    mocks.layoutPut.mockImplementation(async (_id: string, base: number, tabs: SharedTab[], key?: string) => {
      const conflict = base !== read(key).revision;
      if (!conflict) stored.set(key ?? "", doc(base + 1, tabs, key));
      return { layout: read(key), conflict };
    });
    mocks.listTerminalSessions.mockResolvedValue(["near", "late"].map((sessionId) => ({ sessionId, worktreePath: null, running: true })));
    const { handle, unmount } = renderSync({
      project: localProject(), state: stateWith([featureWorktree, secondWorktree], featureWorktree.path),
    });
    const settle = () => act(async () => { await vi.advanceTimersByTimeAsync(3_000); });
    await settle();

    let parked = createLayoutState();
    act(() => handle.setState((state) => {
      const added = layoutReducer(state.layout, { type: "ADD_TAB", tab: { id: "opened", label: "opened", sessionId: "opened" } });
      const moved = layoutReducer(added, { type: "REORDER_TAB", tabId: "opened", targetIndex: 0 });
      parked = { ...moved, tabs: moved.tabs.map((tab) => (tab.id === "near" ? { ...tab, label: "renamed" } : tab)) };
      const opened: TerminalSession = {
        id: "opened", cwd: featureWorktree.path, workspaceId: "ws", worktree: null, backendSessionId: null, lifecycle: "starting",
      };
      return { ...state, layout: parked, sessions: { ...state.sessions, opened } };
    }));
    act(() => handle.setState((state) => ({ ...state, activeWorktreePath: secondWorktree.path, layout: createLayoutState() })));
    await settle();
    act(() => handle.setState((state) => ({
      ...state, sessions: { ...state.sessions, opened: { ...state.sessions.opened, backendSessionId: "late" } },
    })));
    await settle();
    act(() => handle.setState((state) => ({ ...state, activeWorktreePath: featureWorktree.path, layout: parked })));
    await settle();

    const saved = read("wt:feat-1").tabs;
    expect(saved.map((tab) => tab.label)).toEqual(["opened", "renamed"]);
    expect(JSON.stringify(saved)).toContain('"backendSessionId":"late"');
    const states: WorkspaceState[] = [];
    act(() => handle.setState((state) => {
      states.push(state);
      return state;
    }));
    expect(states[0].layout.tabs.map((tab) => tab.id).sort()).toEqual(["near", "opened"]);
    unmount();
  });
});

describe("useLayoutSync panes this computer does not list", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    mocks.listTerminalSessions.mockReset();
    mocks.describeTerminal.mockReset();
    mocks.layoutGet.mockReset();
    mocks.layoutPut.mockReset();
  });

  const missing = (details: Record<string, unknown>) => async () => {
    throw { code: "SESSION_NOT_FOUND", message: "not found", details: { kind: "session_not_found", ...details } };
  };
  const shellPane = (id: string, more: Partial<TerminalSession> = {}): TerminalSession => ({
    id, cwd: REPO_ROOT, workspaceId: "ws", worktree: null, backendSessionId: id, lifecycle: "working", ...more,
  });
  const agent = { agentType: "claude", providerSession: { key: "session_id", id: "conversation" } } as const;
  const wait = () => act(async () => { await vi.advanceTimersByTimeAsync(60_000); });

  /** A window that shows `sessions` against a document another window wrote with only "near" in it. */
  function windowWith(sessions: TerminalSession[], worktrees: Worktree[] = []) {
    let stored = doc(1, [terminalTab("near", "near")]);
    const waiting: (() => void)[] = [];
    mocks.layoutGet.mockImplementation(async (_id: string, after: number | null) => {
      while (after === stored.revision) await new Promise<void>((resolve) => { waiting.push(resolve); });
      return stored;
    });
    mocks.layoutPut.mockImplementation(async (_id: string, base: number, tabs: SharedTab[]) => {
      if (base !== stored.revision) return { layout: stored, conflict: true };
      stored = doc(base + 1, tabs);
      for (const wake of waiting.splice(0)) wake();
      return { layout: stored, conflict: false };
    });
    mocks.listTerminalSessions.mockImplementation(async () => [{ sessionId: "near", worktreePath: null, running: true }]);
    const { calls, handle } = renderSync({ project: localProject(), state: {
      ...stateWith(worktrees, worktrees[0]?.path ?? null),
      sessions: Object.fromEntries(sessions.map((session) => [session.id, session])),
      layout: createLayoutState(sessions.map(({ id }) => ({ id: `tab-${id}`, label: id, sessionId: id })), `tab-${sessions[0].id}`),
    } });
    const tabs = () => {
      const seen: string[][] = [];
      act(() => handle.setState((state) => {
        seen.push(state.layout.tabs.map((tab) => tab.id).sort());
        return state;
      }));
      return seen[seen.length - 1];
    };
    return { calls, handle, tabs, stored: () => stored.tabs.map((tab) => tab.id).sort() };
  }

  it.each([
    ["an older daemon that records no ends", {}, false],
    ["a daemon that lost the record", { paneRecord: "none" }, false],
    ["a daemon where the pane sleeps", { paneRecord: "hibernated" }, true],
  ])("keeps an agent tab missing from %s", async (_, details, published) => {
    mocks.describeTerminal.mockImplementation(missing(details));
    const { calls, tabs, stored } = windowWith([shellPane("agent", agent)]);
    await wait();
    expect(tabs()).toEqual(["near", "tab-agent"]);
    expect(stored()).toEqual(published ? ["near", "tab-agent"] : ["near"]);
    expect(calls.filter((action) => action.type === "PANE_CONTINUITY")).toEqual([]);
  });

  it("gives a terminal a phone opened in this project one tab, and none to another project's or a supervisor's", async () => {
    const { tabs, stored } = windowWith([shellPane("near")], [mainCheckout]);
    const opened = (sessionId: string, continuity: object, worktreePath: string | null = REPO_ROOT) =>
      ({ sessionId, worktreePath, running: true, continuity: { state: "none", owned: true, ...continuity } });
    mocks.listTerminalSessions.mockImplementation(async () => [
      { sessionId: "near", worktreePath: null, running: true },
      opened("phone", { awaitsTabIn: "ws" }),
      opened("elsewhere", { awaitsTabIn: "other" }),
      opened("worker", { background: true }),
      opened("nowhere", { awaitsTabIn: "ws" }, null),
      opened("unknown", {}),
    ]);
    await wait();
    expect(stored()).toEqual(["near", "tab:owner-phone"].sort());
    expect(tabs()).toEqual(stored());
  });

  it.each([
    ["closed", { paneEnded: "closed" }],
    ["cleanly exited", { paneEnded: "exited", paneMayReturn: false }],
  ])("drops a pane once the daemon has it recorded as %s", async (_, details) => {
    mocks.describeTerminal.mockImplementation(missing(details));
    const { tabs } = windowWith([shellPane("shell")]);
    await wait();
    expect(tabs()).toEqual(["near"]);
  });

  it.each([
    ["a daemon that may offer it again", { paneEnded: "exited", paneMayReturn: true }],
    ["an older daemon that cannot say", { paneEnded: "exited" }],
  ])("shows a pane that exited on %s as ended, unpublished, until it is closed", async (_, details) => {
    mocks.describeTerminal.mockImplementation(missing(details));
    const { calls, handle, tabs, stored } = windowWith([shellPane("shell")]);
    await wait();
    const continuity = { state: "none" as const, owned: true, reason: "endedByOwner", mayReturn: true };
    expect(calls).toContainEqual(expect.objectContaining({ type: "PANE_CONTINUITY", sessionId: "shell", ended: true, continuity }));
    // As the app's store does with it.
    act(() => handle.setState((state) => ({
      ...state, sessions: { ...state.sessions, shell: { ...state.sessions.shell, lifecycle: "exited", continuity } },
    })));
    await wait();
    expect(tabs()).toEqual(["near", "tab-shell"]);
    expect(stored()).toEqual(["near"]);

    mocks.describeTerminal.mockImplementation(missing({ paneEnded: "closed" }));
    await wait();
    expect(tabs()).toEqual(["near"]);
  });

  it("shows a shell without any record as interrupted and stops asking", async () => {
    mocks.describeTerminal.mockImplementation(missing({ paneRecord: "none" }));
    const { calls, tabs } = windowWith([shellPane("shell")]);
    await wait();
    expect(tabs()).toEqual(["near", "tab-shell"]);
    expect(calls).toContainEqual(expect.objectContaining({
      type: "PANE_CONTINUITY", sessionId: "shell", ended: true,
      continuity: { state: "interrupted", owned: false, reason: "noRecord" },
    }));
    const shellCalls = () => mocks.describeTerminal.mock.calls.filter(([id]) => id === "shell");
    expect(shellCalls()).toHaveLength(2);
    const totalBefore = mocks.describeTerminal.mock.calls.length;
    await wait();
    expect(shellCalls()).toHaveLength(2);
    expect(mocks.describeTerminal).toHaveBeenCalledTimes(totalBefore);
  });

  it("asks about a few panes at once, and one that never answers holds up no other", async () => {
    let open = 0;
    let most = 0;
    mocks.describeTerminal.mockImplementation(async (sessionId: string) => {
      open += 1;
      most = Math.max(most, open);
      if (sessionId === "pane-0") return new Promise(() => {});
      await Promise.resolve();
      open -= 1;
      return missing(sessionId === "pane-11" ? { paneRecord: "hibernated" } : { paneEnded: "closed" })();
    });
    const { tabs, stored } = windowWith(Array.from({ length: 12 }, (_, index) => shellPane(`pane-${index}`)));
    await wait();
    expect(most).toBeGreaterThan(1);
    expect(most).toBeLessThanOrEqual(4);
    expect(tabs()).toEqual(["near", "tab-pane-0", "tab-pane-11"]);
    expect(stored()).toEqual(["near", "tab-pane-11"]);
  });
});

describe("useLayoutSync tab order across windows", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    mocks.describeTerminal.mockReset();
    mocks.listTerminalSessions.mockReset();
    mocks.layoutGet.mockReset();
    mocks.layoutPut.mockReset();
  });
  const settle = () => act(async () => { await vi.advanceTimersByTimeAsync(3_000); });

  /** Desktop windows on one owner that keeps what is put, each showing `ids` as its document has them. */
  async function windowsOn(ids: string[], count = 2) {
    let stored = doc(1, ids.map((id) => terminalTab(id, id)));
    const running = new Set(ids);
    const waiting: (() => void)[] = [];
    mocks.layoutPut.mockClear();
    // Whatever does not run was closed.
    mocks.describeTerminal.mockImplementation(async (sessionId: string) => {
      if (!running.has(sessionId)) throw { code: "SESSION_NOT_FOUND", message: "closed", details: { paneEnded: "closed" } };
      return null;
    });
    mocks.listTerminalSessions.mockImplementation(async () =>
      [...running].map((sessionId) => ({ sessionId, worktreePath: null, running: true })));
    mocks.layoutGet.mockImplementation(async (_id: string, after: number | null) => {
      while (after === stored.revision) await new Promise<void>((resolve) => { waiting.push(resolve); });
      return stored;
    });
    mocks.layoutPut.mockImplementation(async (_id: string, base: number, tabs: SharedTab[]) => {
      if (base !== stored.revision) return { layout: stored, conflict: true };
      stored = doc(base + 1, tabs);
      for (const wake of waiting.splice(0)) wake();
      return { layout: stored, conflict: false };
    });
    const windows = Array.from({ length: count }, () => {
      const { handle } = renderSync({ project: localProject(), state: stateWith([], null) });
      const layout = () => {
        const states: WorkspaceState[] = [];
        act(() => handle.setState((state) => {
          states.push(state);
          return state;
        }));
        return states[states.length - 1].layout;
      };
      const edit = (action: Parameters<typeof layoutReducer>[1]) => {
        act(() => handle.setState((state) => ({ ...state, layout: layoutReducer(state.layout, action) })));
      };
      return {
        layout,
        edit,
        order: () => layout().tabs.map((tab) => tab.id),
        /** The tabs of each group, side by side as the window shows them. */
        groups: () => Object.values(layout().tabGroups ?? {}).map((group) => group.tabIds),
        groupOf: (id: string) =>
          Object.values(layout().tabGroups ?? {}).find((group) => group.tabIds.includes(id))?.id ?? "",
        open: (id: string) => {
          running.add(id);
          act(() => handle.setState((state) => ({
            ...state,
            sessions: { ...state.sessions, [id]: { ...makeSession(id, id), workspaceId: "ws" } },
            layout: layoutReducer(state.layout, {
              type: "ADD_TAB", tab: { id, label: id, sessionId: id }, sessionId: id, leafId: `${id}-leaf`,
            }),
          })));
        },
        close: (id: string) => {
          running.delete(id);
          edit({ type: "CLOSE_TAB", tabId: id });
        },
      };
    });
    await settle();
    return { windows, stored: () => stored.tabs.map((tab) => tab.id), storedTabs: () => stored.tabs };
  }

  it.each([[0, 1], [1, 0]])("shows a tab moved in window %i in window %i, beside a tab pinned there", async (from, to) => {
    const { windows, stored, storedTabs } = await windowsOn(["a", "b", "c", "d"]);
    windows[to].edit({ type: "ACTIVATE_TAB", tabId: "c" });
    windows[to].edit({ type: "SET_TAB_PINNED", tabId: "b", pinned: true });
    windows[from].edit({ type: "REORDER_TAB", tabId: "a", targetIndex: 2 });
    await settle();

    expect(stored()).toEqual(["b", "c", "a", "d"]);
    expect(storedTabs().filter((tab) => tab.pinned).map((tab) => tab.id)).toEqual(["b"]);
    for (const one of windows) {
      expect(one.order()).toEqual(["b", "c", "a", "d"]);
      expect(one.groups()).toEqual([["b", "c", "a", "d"]]);
      expect(one.layout().tabs.filter((tab) => tab.pinned).map((tab) => tab.id)).toEqual(["b"]);
    }
    expect(windows[to].layout().activeTabId).toBe("c");
  });

  it("publishes no order for its own groups, and the user's moves within and between them once", async () => {
    const { windows: [one, two], stored } = await windowsOn(["a", "b", "c", "d"]);
    one.edit({
      type: "MOVE_TAB_TO_SPLIT", sourceTabId: "c", targetGroupId: one.groupOf("a"), direction: "horizontal", position: "first",
    });
    await settle();
    expect(one.order()).toEqual(["c", "a", "b", "d"]);
    expect(stored()).toEqual(["a", "b", "c", "d"]);
    expect(mocks.layoutPut).not.toHaveBeenCalled();

    two.edit({ type: "REORDER_TAB", tabId: "d", targetIndex: 0 });
    await settle();
    expect(two.order()).toEqual(["d", "a", "b", "c"]);
    expect(one.groups()).toEqual(expect.arrayContaining([["c"], ["d", "a", "b"]]));
    expect(one.layout().activeTabId).toBe("c");
    expect(mocks.layoutPut).toHaveBeenCalledTimes(1);

    // To a place the document already gives it, then to one it does not.
    one.edit({ type: "MOVE_TAB_TO_GROUP", sourceTabId: "b", targetGroupId: one.groupOf("c"), targetIndex: 0 });
    await settle();
    expect(mocks.layoutPut).toHaveBeenCalledTimes(1);
    one.edit({ type: "MOVE_TAB_TO_GROUP", sourceTabId: "c", targetGroupId: one.groupOf("a"), targetIndex: 1 });
    await settle();
    expect(stored()).toEqual(["d", "c", "a", "b"]);
    expect(two.order()).toEqual(["d", "c", "a", "b"]);
    expect(one.groups()).toEqual(expect.arrayContaining([["b"], ["d", "c", "a"]]));
    expect(mocks.layoutPut).toHaveBeenCalledTimes(2);
    await settle();
    await settle();
    expect(mocks.layoutPut).toHaveBeenCalledTimes(2);
  });

  it.each(["open", "close", "move"])("keeps a move made while the other window makes an unseen %s", async (kind) => {
    const { windows: [one, two], stored } = await windowsOn(["a", "b", "c", "d"]);
    one.edit({ type: "REORDER_TAB", tabId: "a", targetIndex: 3 });
    if (kind === "open") two.open("e");
    else if (kind === "close") two.close("b");
    else two.edit({ type: "REORDER_TAB", tabId: "d", targetIndex: 0 });
    await settle();
    await settle();

    const order = stored();
    expect(order.filter((id) => id !== "e")).toEqual(
      kind === "open" ? ["b", "c", "d", "a"] : kind === "close" ? ["c", "d", "a"] : ["d", "b", "c", "a"]);
    expect(order.includes("e")).toBe(kind === "open");
    expect(one.order()).toEqual(order);
    expect(two.order()).toEqual(order);
    const writes = mocks.layoutPut.mock.calls.length;
    await settle();
    expect(mocks.layoutPut).toHaveBeenCalledTimes(writes);
  });

  it("settles on one place for a tab both windows moved", async () => {
    const { windows: [one, two], stored } = await windowsOn(["a", "b", "c", "d"]);
    one.edit({ type: "REORDER_TAB", tabId: "a", targetIndex: 3 });
    two.edit({ type: "REORDER_TAB", tabId: "a", targetIndex: 2 });
    await settle();
    await settle();

    expect([["b", "c", "d", "a"], ["b", "c", "a", "d"]]).toContainEqual(stored());
    expect(one.order()).toEqual(stored());
    expect(two.order()).toEqual(stored());
  });

  it.each(Array.from({ length: 12 }, (_, index) => index + 1))(
    "agrees on every tab and its order after random moves in grouped windows (seed %i)",
    async (seed) => {
      let state = seed;
      const random = (limit: number) => {
        state = (Math.imul(state, 1_103_515_245) + 12_345) >>> 0;
        return (state >>> 16) % limit;
      };
      const { windows, stored } = await windowsOn(["a", "b", "c", "d"], 3);
      const open = new Set(["a", "b", "c", "d"]);
      for (let step = 0; step < 30; step += 1) {
        const one = windows[random(windows.length)];
        const tabs = one.order();
        const id = tabs[random(tabs.length)];
        const other = tabs[random(tabs.length)];
        const roll = random(10);
        if (roll < 2) {
          open.add(`n${step}`);
          one.open(`n${step}`);
        } else if (roll === 2 && tabs.length > 2) {
          open.delete(id);
          one.close(id);
        } else if (roll < 6) {
          one.edit({ type: "REORDER_TAB", tabId: id, targetIndex: random(tabs.length) });
        } else if (roll < 8) {
          one.edit({ type: "MOVE_TAB_TO_GROUP", sourceTabId: id, targetGroupId: one.groupOf(other), targetIndex: random(tabs.length) });
        } else if (roll === 8) {
          one.edit({
            type: "MOVE_TAB_TO_SPLIT", sourceTabId: id, targetGroupId: one.groupOf(other),
            direction: "horizontal", position: random(2) === 0 ? "first" : "second", newGroupId: `group-${step}`,
          });
        }
        await act(async () => { await vi.advanceTimersByTimeAsync(random(3) * 5); });
      }
      for (let round = 0; round < 4; round += 1) await settle();

      const order = stored();
      expect([...order].sort()).toEqual([...open].sort());
      for (const one of windows) {
        expect(one.order().sort()).toEqual([...open].sort());
        // Whatever its groups are, each one holds its tabs in the document's order.
        for (const group of one.groups()) expect(group).toEqual(order.filter((id) => group.includes(id)));
      }
      const writes = mocks.layoutPut.mock.calls.length;
      await settle();
      expect(mocks.layoutPut).toHaveBeenCalledTimes(writes);
    },
  );
});

describe("useLayoutSync forgetting what is over", () => {
  afterEach(() => {
    vi.useRealTimers();
    syncMocks.stubLoop = false;
    mocks.listTerminalSessions.mockReset();
    mocks.layoutGet.mockReset();
    mocks.layoutPut.mockReset();
  });

  it("starts a project fresh that was removed and added again", () => {
    syncMocks.stubLoop = true;
    syncMocks.resumed.length = 0;
    const one: RegisteredProject = { workspaceId: "one", repoRoot: REPO_ROOT };
    const two: RegisteredProject = { workspaceId: "two", repoRoot: "/Users/alice/other" };
    const state = stateWith([], null);
    const both = [one, two];
    const view = renderHook(
      (shown: { project: RegisteredProject; projects: RegisteredProject[] }) =>
        useLayoutSync({ ...shown, state, dispatch: () => {}, enabled: true }),
      { initialProps: { project: one, projects: both } },
    );
    view.rerender({ project: two, projects: both });
    view.rerender({ project: one, projects: both });
    // Removed while shown.
    view.rerender({ project: two, projects: [two] });
    view.rerender({ project: one, projects: both });
    expect(syncMocks.resumed).toEqual([false, false, true, true, false]);
    view.unmount();
  });

  it("drops an SSH pane once its end is on record and asks no more about it", async () => {
    vi.useFakeTimers();
    parkedRead(doc(1, [terminalTab("near", "near")]));
    mocks.listTerminalSessions.mockResolvedValue([]);
    const shell: TerminalSession = {
      id: "shell", cwd: "/repo", workspaceId: "ws", worktree: null, backendSessionId: null, lastBackendSessionId: "ended", lifecycle: "exited",
    };
    const { handle, unmount } = renderSync({
      project: { workspaceId: "ws", repoRoot: REPO_ROOT, target: { kind: "ssh", hostId: "host-1" } },
      state: {
        ...stateWith([featureWorktree], featureWorktree.path),
        sessions: { shell },
        layout: createLayoutState([{ id: "dead", label: "dead", sessionId: "shell" }], "dead"),
      },
    });
    const wait = () => act(async () => { await vi.advanceTimersByTimeAsync(60_000); });
    const tabs = () => {
      const seen: string[][] = [];
      act(() => handle.setState((state) => {
        seen.push(state.layout.tabs.map((tab) => tab.id).sort());
        return state;
      }));
      return seen[0];
    };
    await wait();
    // The list of an SSH project proves no absence.
    expect(tabs()).toEqual(["dead", "near"]);
    expect(mocks.listTerminalSessions).toHaveBeenCalled();

    act(() => handle.setState((state) => ({
      ...state,
      sessions: { ...state.sessions, shell: { ...shell, continuity: { state: "none", owned: true, reason: "endedByOwner" } } },
    })));
    await wait();
    expect(tabs()).toEqual(["near"]);
    mocks.listTerminalSessions.mockClear();
    await wait();
    expect(mocks.listTerminalSessions).not.toHaveBeenCalled();
    expect(mocks.layoutPut).not.toHaveBeenCalled();
    unmount();
  });
});
