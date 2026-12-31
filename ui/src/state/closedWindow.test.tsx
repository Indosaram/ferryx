import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

const tauriMocks = vi.hoisted(() => ({
  listTerminalSessions: vi.fn(),
  describeTerminal: vi.fn(async () => null),
  getHostBootTimeMs: vi.fn(async () => null),
}));
vi.mock("../lib/tauri", async (importOriginal) => ({ ...await importOriginal<typeof import("../lib/tauri")>(), ...tauriMocks }));
vi.mock("../lib/terminalTransport/tauriTransport", () => ({ defaultTauriTransport: { listSessions: tauriMocks.listTerminalSessions } }));

import type { PersistedWorkspaceSession } from "../lib/types";
import { moveClosedWindowPanes } from "./closedWindow";
import { clearHmrWorkspaceState } from "./hmrWorkspaceState";
import { getLayoutMemory } from "./layoutMemories";
import { remoteHostKey } from "./remoteHostStore";
import { shownPanes } from "./shownPanes";
import { createLayoutState } from "./layout";
import { clearWorkspaceSnapshot, getWorkspaceSnapshot, setWorkspaceSnapshot } from "./workspaceSnapshotCache";
import { createOwnedWorkspaceAccess } from "./workspaceOwnerAccess";
import { resetLocalRecoveryForTests, useWorkspaceStore, type WorkspaceAction, type WorkspaceState } from "./workspaceStore";
import { readSavedWorkspace, resetWorkspaceRestore, setWorkspaceRestoreStatus } from "./workspaceRestore";

type Pane = { id: string; backend: string | null; path?: string; ended?: boolean };

/** A saved session with one tab per pane; panes of /repo are visible, the others parked. */
function saved(workspaces: Record<string, Pane[]>): PersistedWorkspaceSession {
  const layoutOf = (panes: Pane[]) => ({
    splitMode: "none", primaryTabId: null, secondaryTabId: null, activeTabId: panes[0] ? `tab-${panes[0].id}` : null,
    tabs: panes.map((pane) => ({ id: `tab-${pane.id}`, kind: "terminal", label: pane.id, sessionId: pane.id })),
  });
  return {
    version: 3, timestamp: 1, activeWorkspaceId: Object.keys(workspaces)[0],
    workspaces: Object.fromEntries(Object.entries(workspaces).map(([workspaceId, panes]) => {
      const parked = [...new Set(panes.flatMap((pane) => pane.path ?? []))];
      return [workspaceId, {
        workspaceId, repoRoot: "/repo", activeWorktreePath: "/repo",
        worktrees: ["/repo", ...parked].map((path) => ({ path, branch: "main", head: "", isMain: path === "/repo", isLocked: false })),
        layout: layoutOf(panes.filter((pane) => !pane.path)),
        worktreeLayouts: Object.fromEntries(parked.map((path) => [path, layoutOf(panes.filter((pane) => pane.path === path))])),
        terminalSessions: Object.fromEntries(panes.map((pane) => [pane.id, {
          localSessionId: pane.id, backendSessionId: pane.backend, worktreePath: pane.path ?? "/repo", cwd: pane.path ?? "/repo", createdAt: 1,
          ...(pane.ended ? { continuity: { state: "interrupted", owned: false, reason: "endedByOwner" } } : {}),
        }])),
      }];
    })),
  } as unknown as PersistedWorkspaceSession;
}

const shown = (state: WorkspaceState | null) =>
  shownPanes(state!).map(({ tab, worktreePath }) => `${tab.label}@${worktreePath}`).sort();

describe("moving the panes of a closed window", () => {
  afterEach(() => { cleanup(); clearWorkspaceSnapshot(); clearHmrWorkspaceState(); resetWorkspaceRestore(); resetLocalRecoveryForTests(); });

  async function openMain(panes: Pane[]) {
    const state = await readSavedWorkspace("open", saved({ open: panes }));
    const view = renderHook(() => useWorkspaceStore({ workspaceId: "open" }));
    act(() => view.result.current.restoreWorkspace(state!));
    const move = (closed: PersistedWorkspaceSession, workspaceId: string, own: PersistedWorkspaceSession | null = null) => {
      const dispatch = (workspaceId: string, action: WorkspaceAction) => createOwnedWorkspaceAccess(workspaceId, {
        isMounted: () => workspaceId === "open",
        getState: () => view.result.current.state,
        dispatch: view.result.current.dispatchWorkspaceAction,
      }).dispatch(action);
      return act(() => moveClosedWindowPanes(closed, workspaceId, async () => own, dispatch, { openWorkspaceId: () => "open", projects: ["open", "other", "ended"].map((workspaceId) => ({ workspaceId, repoRoot: "/repo" })) }));
    };
    return { move, state: () => view.result.current.state, dispatch: (action: WorkspaceAction) => view.result.current.dispatchWorkspaceAction(action) };
  }

  it("keeps every pane that is not recorded as ended, once, in its own worktree", async () => {
    tauriMocks.listTerminalSessions.mockResolvedValue([
      { sessionId: "b-shared", worktreePath: "/repo", running: true },
      { sessionId: "b-restoring", worktreePath: "/repo", running: false, continuity: { state: "restoring", owned: true } },
    ]);
    const main = await openMain([{ id: "shared", backend: "b-shared" }, { id: "clash", backend: "b-main" }]);
    const activeTabId = main.state().layout.activeTabId;
    const result = await main.move(saved({ open: [
      { id: "shared", backend: "b-shared" },
      { id: "restoring", backend: "b-restoring" },
      { id: "clash", backend: "b-other" },
      { id: "asleep", backend: null },
      { id: "ended", backend: "b-ended", ended: true },
      { id: "unlisted", backend: "b-unlisted", path: "/repo/feature" },
    ] }), "open");

    expect(result.changed).toBe(true);
    expect(shown(main.state())).toEqual(["asleep@/repo", "clash@/repo", "clash@/repo", "restoring@/repo", "shared@/repo", "unlisted@/repo/feature"]);
    const backends = shownPanes(main.state()).map(({ session }) => session.backendSessionId);
    expect(new Set(backends).size).toBe(6);
    expect(backends).toEqual(expect.arrayContaining(["b-main", "b-other", "b-restoring", "b-unlisted"]));
    expect(main.state().worktrees.map((row) => row.path)).toEqual(["/repo", "/repo/feature"]);
    expect(main.state().layout.activeTabId).toBe(activeTabId);
  });

  it("moves only what the owner of a file from an earlier close still holds, once", async () => {
    tauriMocks.listTerminalSessions.mockResolvedValue([
      { sessionId: "b-main", worktreePath: "/repo", running: true },
      { sessionId: "b-running", worktreePath: "/repo", running: true },
      { sessionId: "b-failed", worktreePath: "/repo", running: false, continuity: { state: "failed", owned: true } },
    ]);
    const main = await openMain([{ id: "main", backend: "b-main" }]);
    const projects = [{ workspaceId: "open", repoRoot: "/repo" }];
    const answer = (completeness: "complete" | "partial") => async () =>
      Object.assign([...await tauriMocks.listTerminalSessions()], { completeness });
    const closed = saved({
      open: [{ id: "copy", backend: "b-main" }, { id: "running", backend: "b-running" }, { id: "failed", backend: "b-failed" }, { id: "old", backend: "b-old" }],
      removed: [{ id: "gone", backend: "b-running" }],
    });
    const dispatch = (workspaceId: string, action: WorkspaceAction) => createOwnedWorkspaceAccess(workspaceId, {
      isMounted: () => workspaceId === "open",
      getState: main.state,
      dispatch: main.dispatch,
    }).dispatch(action);

    const partial = await moveClosedWindowPanes(closed, "open", async () => null, dispatch, { openWorkspaceId: () => "open", projects, listTerminalSessions: answer("partial") });
    expect(partial).toMatchObject({ unknown: true, changed: false });
    expect(shown(main.state())).toEqual(["main@/repo"]);

    const complete = (workspaceId: string) => act(() => moveClosedWindowPanes(closed, workspaceId, async () => null, dispatch, { openWorkspaceId: () => "open", projects, listTerminalSessions: answer("complete") }));
    expect((await complete("open")).changed).toBe(true);
    expect(await complete("removed")).toMatchObject({ unknown: false, changed: false });
    expect(shown(main.state())).toEqual(["failed@/repo", "main@/repo", "running@/repo"]);
    expect(getWorkspaceSnapshot("removed")).toBeNull();
  });

  it("asks again on a retry: a pane closed since stays closed, one shown here is still saved, one asleep is kept", async () => {
    tauriMocks.listTerminalSessions.mockResolvedValue([]);
    const main = await openMain([{ id: "shown", backend: "b-shown" }]);
    const closed = saved({
      open: [{ id: "shown", backend: "b-shown" }, { id: "closed", backend: "b-closed" }],
      other: [{ id: "closed", backend: "b-closed" }, { id: "asleep", backend: null }],
    });
    const options = {
      openWorkspaceId: () => "open", projects: ["open", "other"].map((workspaceId) => ({ workspaceId, repoRoot: "/repo" })),
      listTerminalSessions: async () => [],
    };
    const dispatch = (workspaceId: string, action: WorkspaceAction) => createOwnedWorkspaceAccess(workspaceId, {
      isMounted: () => workspaceId === "open", getState: main.state, dispatch: main.dispatch,
    }).dispatch(action);

    const retry = async (workspaceId: string, keepAsleep: boolean) =>
      (await act(() => moveClosedWindowPanes(closed, workspaceId, async () => null, dispatch, { ...options, keepAsleep }))).changed;

    expect([await retry("open", false), await retry("other", false)]).toEqual([true, false]);
    expect(getWorkspaceSnapshot("other")).toBeNull();
    expect([await retry("open", true), await retry("other", true)]).toEqual([true, true]);
    expect(shown(main.state())).toEqual(["shown@/repo"]);
    expect(shown(getWorkspaceSnapshot("other"))).toEqual(["asleep@/repo"]);
  });

  it("still asks for a save when a retry finds the panes already shown", async () => {
    tauriMocks.listTerminalSessions.mockResolvedValue([]);
    const main = await openMain([{ id: "main", backend: "b-main" }]);
    const closed = saved({ open: [{ id: "theirs", backend: "b-theirs" }] });
    expect((await main.move(closed, "open")).changed).toBe(true);
    expect((await main.move(closed, "open")).changed).toBe(true);
    expect(shown(main.state())).toEqual(["main@/repo", "theirs@/repo"]);
  });

  it("waits while an account placeholder may be the project, and drops its panes once the key is gone", async () => {
    tauriMocks.listTerminalSessions.mockResolvedValue([]);
    const closed = saved({ "paired-local": [{ id: "theirs", backend: "b-theirs" }] });
    closed.workspaces["paired-local"]!.remoteWorkspaceId = "there";
    const dispatch = vi.fn();
    const move = (projects: { workspaceId: string; repoRoot: string }[]) =>
      moveClosedWindowPanes(closed, "paired-local", async () => null, dispatch, { openWorkspaceId: () => "open", projects });
    expect(await move([{ workspaceId: "account:machine/there", repoRoot: "" }])).toMatchObject({ unknown: true, changed: false });
    expect(await move([])).toMatchObject({ unknown: false, changed: false });
    expect(dispatch).not.toHaveBeenCalled();
  });

  it("does not take the placeholder of another machine for a paired project with the same id there", async () => {
    tauriMocks.listTerminalSessions.mockResolvedValue([]);
    const id = `daemon:${"a".repeat(64)}`;
    const closed = saved({ [id]: [{ id: "theirs", backend: `daemon-session:${"b".repeat(64)}` }] });
    closed.workspaces[id]!.remoteWorkspaceId = "there";
    closed.workspaces[id]!.target = { kind: "pairedDaemon", hostId: remoteHostKey("https://relay.example", "machine") };
    const move = (placeholder: string) => moveClosedWindowPanes(closed, id, async () => null, vi.fn(), {
      openWorkspaceId: () => "open", projects: [{ workspaceId: placeholder, repoRoot: "" }],
    });
    expect(await move("account:machine/there")).toMatchObject({ unknown: true, changed: false });
    expect(await move("account:other/there")).toMatchObject({ unknown: false, changed: false });
  });

  it("moves the panes of an SSH project folded into its paired twin, and lists it again", async () => {
    tauriMocks.listTerminalSessions.mockResolvedValue([]);
    const main = await openMain([{ id: "main", backend: "b-main" }]);
    const closed = saved({ "ssh:box": [{ id: "remote", backend: "b-remote" }] });
    closed.workspaces["ssh:box"]!.target = { kind: "ssh", hostId: "box" };
    const result = await moveClosedWindowPanes(closed, "ssh:box", async () => null, vi.fn(), { openWorkspaceId: () => "open", projects: [], duplicateOf: () => "twin" });
    expect(result).toMatchObject({ unknown: false, changed: true, folded: { workspaceId: "ssh:box" } });
    expect(shown(main.state())).toEqual(["main@/repo"]);
  });

  it("adds them beside this window's own saved panes in a project it has not opened", async () => {
    tauriMocks.listTerminalSessions.mockResolvedValue([]);
    const main = await openMain([{ id: "main", backend: "b-main" }]);
    const closed = saved({ other: [{ id: "theirs", backend: "b-theirs" }], ended: [{ id: "over", backend: "b-over", ended: true }] });
    const own = saved({ other: [{ id: "ours", backend: "b-ours" }] });
    expect((await main.move(closed, "other", own)).changed).toBe(true);
    expect((await main.move(closed, "ended", own)).changed).toBe(false);
    expect(shown(getWorkspaceSnapshot("other"))).toEqual(["ours@/repo", "theirs@/repo"]);
    expect(getWorkspaceSnapshot("ended")).toBeNull();
    expect(shown(main.state())).toEqual(["main@/repo"]);
  });

  it("adds nothing to a project the user opens meanwhile until its own tabs are restored", async () => {
    const own = saved({ other: [{ id: "ours", backend: "b-ours" }] });
    const closed = saved({ other: [{ id: "theirs", backend: "b-theirs" }] });
    tauriMocks.listTerminalSessions.mockResolvedValue([]);
    const view = renderHook(({ workspaceId }) => useWorkspaceStore({ workspaceId }), { initialProps: { workspaceId: "open" } });
    let openId = "open";
    const dispatch = (workspaceId: string, action: WorkspaceAction) => createOwnedWorkspaceAccess(workspaceId, {
      isMounted: () => workspaceId === openId,
      getState: () => view.result.current.state,
      dispatch: view.result.current.dispatchWorkspaceAction,
    }).dispatch(action);
    let answer!: (session: PersistedWorkspaceSession) => void;
    let asked!: () => void;
    const reading = new Promise<void>((resolve) => { asked = resolve; });
    const loadOwn = vi.fn(async () => own).mockImplementationOnce(() => {
      asked();
      return new Promise<PersistedWorkspaceSession>((resolve) => { answer = resolve; });
    });
    const options = { projects: [{ workspaceId: "other", repoRoot: "/repo" }], openWorkspaceId: () => openId };

    const first = moveClosedWindowPanes(closed, "other", loadOwn, dispatch, options);
    await reading;
    openId = "other";
    view.rerender({ workspaceId: "other" });
    await act(async () => { answer(own); await first; });
    expect(await first).toMatchObject({ unknown: true, unread: true, changed: false });
    expect(shown(view.result.current.state)).toEqual([]);

    const restored = await readSavedWorkspace("other", own);
    act(() => {
      view.result.current.restoreWorkspace(restored!);
      setWorkspaceRestoreStatus("other", "restored");
    });
    await act(async () => { await moveClosedWindowPanes(closed, "other", loadOwn, dispatch, options); });
    expect(shown(view.result.current.state)).toEqual(["ours@/repo", "theirs@/repo"]);
  });

  it("reads this window's saved panes of a project that was opened but never restored", async () => {
    tauriMocks.listTerminalSessions.mockResolvedValue([]);
    const main = await openMain([{ id: "main", backend: "b-main" }]);
    // What a switch away from a project that could not open leaves behind.
    setWorkspaceSnapshot("other", { workspaceId: "other", activeWorktreePath: null, worktrees: [], sessions: {}, layout: createLayoutState() });
    const file = (id: string, revision: number) => {
      const session = saved({ other: [{ id, backend: `b-${id}` }] });
      session.workspaces.other.layoutMemory = { main: {
        known: { workspaceId: "other", worktreeKey: "main", revision, tabs: [] }, seen: [], unanswered: [], mine: [],
        doubted: [], named: [], unshown: [], daemonEpoch: null, worktreePath: "/repo",
      } };
      return session;
    };
    await main.move(file("theirs", 9), "other", file("ours", 3));
    expect(shown(getWorkspaceSnapshot("other"))).toEqual(["ours@/repo", "theirs@/repo"]);
    // The unsent edits that go with a layout are read from the same file.
    expect(getLayoutMemory({ workspaceId: "other", worktreeKey: "main" })?.memory.known?.revision).toBe(3);
  });
});
