import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const native = vi.hoisted(() => ({
  layoutGet: vi.fn(),
  layoutPut: vi.fn(),
  listTerminalInventory: vi.fn(),
}));

// Only the daemon is replaced: the store, the hook, the loop, the saved file and its reader are real.
vi.mock("../lib/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/tauri")>()),
  layoutGet: native.layoutGet,
  layoutPut: native.layoutPut,
  listTerminalInventory: native.listTerminalInventory,
  listTerminalSessions: native.listTerminalInventory,
  describeTerminal: async () => null,
}));

import { saveBrowserSettings } from "../lib/browserSettings";
import { isSessionSleeping, setSessionSleeping } from "../lib/sessionLifecycle";
import { persistedSessionFingerprint, serializeWorkspaceState } from "../lib/sessionPersistence";
import { createBrowserPaneContent, type PersistedWorkspaceSession, type RegisteredProject, type Worktree } from "../lib/types";
import { moveClosedWindowPanes, type MovedProject } from "./closedWindow";
import { clearHmrWorkspaceState } from "./hmrWorkspaceState";
import { createLayoutState } from "./layout";
import {
  captureLayoutRecords,
  getLayoutMemory,
  onLayoutRead,
  recallLayoutRecords,
  noteLayoutRemoval,
  runDocumentLoop,
  setLayoutSaver,
  takeLateAnswer,
  withLayoutRecords,
  type LayoutMemory,
} from "./layoutMemories";
import { publishedFor, type SharedLayout, type SharedPane, type SharedTab } from "./layoutSync";
import { useLayoutSync } from "./useLayoutSync";
import { createOwnedWorkspaceAccess } from "./workspaceOwnerAccess";
import { preloadWorkspaceSnapshots, readSavedWorkspace } from "./workspaceRestore";
import { clearWorkspaceSnapshot, getWorkspaceSnapshot } from "./workspaceSnapshotCache";
import { useWorkspaceStore, type WorkspaceAction, type WorkspaceState } from "./workspaceStore";

const row = (path: string): Worktree =>
  ({ path, head: "", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null });

const X: RegisteredProject = { workspaceId: "x", repoRoot: "/repo/x" };
const Y: RegisteredProject = { workspaceId: "y", repoRoot: "/repo/y" };
const FEATURE = "/elsewhere/feature";

const web = (id: string, label = id): SharedTab =>
  ({ id, kind: "browser", label, pinned: false, paneTree: null, content: { paneKind: "browser", url: `https://${id}.test/` } });
const leaf = (leafId: string, backendSessionId: string): SharedPane => ({ type: "leaf", leafId, backendSessionId });
const terminal = (id: string, paneTree: SharedPane = leaf(`leaf-${id}`, `s-${id}`)): SharedTab =>
  ({ id, kind: "terminal", label: id, pinned: false, paneTree });
const split = (first: SharedPane, second: SharedPane, ratio = 0.5): SharedPane =>
  ({ type: "split", direction: "horizontal", ratio, first, second });
/** A kind this build does not know. */
const board: SharedTab = { id: "board", kind: "whiteboard", label: "Board", pinned: false, paneTree: null, content: { paneKind: "whiteboard" } };

const wire = <Value,>(value: Value): Value => JSON.parse(JSON.stringify(value)) as Value;
const idsOf = (tabs: readonly { id: string }[]) => tabs.map((tab) => tab.id);

/** The daemon that keeps the documents, reached through the desktop's native commands. */
function documentOwner() {
  const documents = new Map<string, SharedLayout>();
  const polls = new Set<() => void>();
  const keyOf = (workspaceId: string, worktreeKey?: string) => `${workspaceId}/${worktreeKey ?? ""}`;
  const owner = {
    online: true,
    /** What happens to the next put: its answer, or the put itself, never arrives. */
    nextPut: "answer" as "answer" | "lose the answer" | "lose the put",
    epoch: "7",
    puts: [] as SharedTab[][],
    doc: (workspaceId = "x", worktreeKey = "main") => documents.get(keyOf(workspaceId, worktreeKey))!,
    /** Another device writes. */
    write(tabs: SharedTab[], workspaceId = "x", worktreeKey = "main") {
      const revision = (documents.get(keyOf(workspaceId, worktreeKey))?.revision ?? 0) + 1;
      documents.set(keyOf(workspaceId, worktreeKey), { workspaceId, worktreeKey, revision, tabs });
      for (const wake of [...polls]) wake();
    },
    /** Its store is gone, as after a reinstall. */
    forget() { documents.clear(); },
  };
  const unreached = () => Object.assign(new Error("offline"), { code: "HOST_UNAVAILABLE" });
  native.layoutGet.mockImplementation(async (workspaceId: string, after?: number | null, worktreeKey?: string) => {
    const read = () => documents.get(keyOf(workspaceId, worktreeKey)) ?? { workspaceId, worktreeKey, revision: 0, tabs: [] };
    if (!owner.online) throw unreached();
    while (after != null && read().revision === after) {
      await new Promise<void>((resolve) => { polls.add(resolve); });
    }
    if (!owner.online) throw unreached();
    return wire(read());
  });
  native.layoutPut.mockImplementation(async (workspaceId: string, baseRevision: number, tabs: SharedTab[], worktreeKey?: string) => {
    const how = owner.nextPut;
    owner.nextPut = "answer";
    if (!owner.online || how === "lose the put") throw unreached();
    const current = documents.get(keyOf(workspaceId, worktreeKey));
    if ((current?.revision ?? 0) !== baseRevision) return { conflict: true, layout: wire(current) };
    owner.puts.push(wire(tabs));
    // The connection goes with the answer, or the open read would bring the document at once.
    if (how === "lose the answer") owner.online = false;
    owner.write(wire(tabs), workspaceId, worktreeKey);
    if (how === "lose the answer") throw unreached();
    return { conflict: false, layout: wire(documents.get(keyOf(workspaceId, worktreeKey))) };
  });
  native.listTerminalInventory.mockImplementation(async () => Object.assign(
    ["s-t", "s-left", "s-right", "s-agent"].map((sessionId) => ({
      sessionId, running: true, daemonEpoch: owner.epoch, worktreePath: X.repoRoot, workspaceId: "x",
    })),
    { completeness: "complete" },
  ));
  return owner;
}

const advance = (ms = 5_000) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });

type Shown = { project: RegisteredProject; enabled: boolean; projects?: RegisteredProject[] };

/** One run of the app: it shows `project` from what `saved` holds. `enabled` is false while its machine cannot be registered. */
async function start(saved: PersistedWorkspaceSession | null, { project = X, enabled = true }: Partial<Shown> = {}) {
  clearHmrWorkspaceState();
  clearWorkspaceSnapshot();
  let file = saved;
  if (saved) await preloadWorkspaceSnapshots(["x", "y"], saved, async () => native.listTerminalInventory(), async () => null);
  const view = renderHook((shown: Shown) => {
    const store = useWorkspaceStore({ workspaceId: shown.project.workspaceId, initialWorktrees: [row(shown.project.repoRoot)] });
    const live = () => store.activity.getState();
    useLayoutSync({
      project: shown.project, projects: "projects" in shown ? shown.projects : [X, Y], state: store.state, dispatch: store.dispatchWorkspaceAction, enabled: shown.enabled, debounceMs: 300,
      getState: () => (live().workspaceId === store.state.workspaceId ? live() : store.state),
    });
    return store;
  }, { initialProps: { project, enabled } as Shown });
  const state = (): WorkspaceState => view.result.current.activity.getState();
  const app = {
    state,
    tabs: () => idsOf(state().layout.tabs),
    dispatch: (action: WorkspaceAction) => view.result.current.dispatchWorkspaceAction(action),
    act: (...steps: (WorkspaceAction | (() => unknown))[]) => act(() => {
      for (const step of steps) {
        if (typeof step === "function") step();
        else view.result.current.dispatchWorkspaceAction(step);
      }
    }),
    show: (next: Partial<Shown>) => act(() => view.rerender({ project, enabled: true, ...next })),
    /** What App writes when a save of the shown project is asked for now. */
    save(shown = state()): PersistedWorkspaceSession {
      const workspaceId = shown.workspaceId!;
      const by = workspaceId === "y" ? Y : X;
      const records = captureLayoutRecords(workspaceId, shown);
      file = wire(withLayoutRecords(serializeWorkspaceState(workspaceId, by.repoRoot, shown, file, by), workspaceId, records));
      return file;
    },
    quit: () => view.unmount(),
  };
  await advance();
  return app;
}

let owner: ReturnType<typeof documentOwner>;

beforeEach(() => {
  localStorage.clear();
  vi.useFakeTimers();
  owner = documentOwner();
});

afterEach(() => {
  setLayoutSaver(undefined);
  vi.restoreAllMocks();
  vi.useRealTimers();
});

/** A run that showed `tabs` and lost its owner after that. */
async function offlineWith(tabs: SharedTab[]) {
  owner.online = true;
  owner.write(tabs);
  const app = await start(null);
  expect(app.tabs()).toEqual(expect.arrayContaining(idsOf(tabs.filter((tab) => tab.kind !== "whiteboard"))));
  owner.online = false;
  return app;
}

/** The next run of the app, with the owner back. */
async function restart(saved: PersistedWorkspaceSession, shown?: Partial<Shown>) {
  owner.online = true;
  return start(saved, shown);
}

/** What a tool or a late answer changes in a project that is not open. */
function dispatchParked(workspaceId: string, ...actions: WorkspaceAction[]) {
  const owned = createOwnedWorkspaceAccess(workspaceId, {
    isMounted: () => false, getState: () => getWorkspaceSnapshot(workspaceId)!, dispatch: () => {},
  });
  for (const action of actions) owned.dispatch(action);
}

const leafIdsOf = (pane: SharedPane | null | undefined): string[] =>
  !pane ? [] : pane.type === "leaf" ? [pane.leafId] : [...leafIdsOf(pane.first), ...leafIdsOf(pane.second)];
const treeOf = (tabs: SharedTab[], id: string) => tabs.find((tab) => tab.id === id)?.paneTree;

describe("a pane closed here that the owner would give a tab", () => {
  const opened: WorkspaceAction = {
    type: "ADD_TAB_WITH_SESSION", leafId: "leaf-new", tab: { id: "new", label: "new", sessionId: "front-new" },
    session: { id: "front-new", workspaceId: "x", cwd: X.repoRoot, worktreePath: X.repoRoot, worktree: null, backendSessionId: "s-new", lifecycle: "working", processState: "running" },
  };

  it.each([
    ["that no document had", false],
    ["of a document that the owner lost", true],
  ])("stays closed after a restart while its process still runs, as a pane %s", async (_pane, wasShared) => {
    const before = await offlineWith([terminal("t")]);
    owner.online = wasShared;
    before.act(opened);
    await advance(30_000);
    expect(idsOf(owner.doc().tabs)).toEqual(wasShared ? ["t", "new"] : ["t"]);
    before.act({ type: "CLOSE_TAB", tabId: "new" });
    await advance(30_000);
    expect(idsOf(owner.doc().tabs)).toEqual(["t"]);
    const saved = before.save();
    before.quit();
    const list = native.listTerminalInventory.getMockImplementation()!;
    native.listTerminalInventory.mockImplementation(async () => Object.assign([...await list(), ...["s-new", "s-other"].map((sessionId) => ({
      sessionId, running: true, daemonEpoch: owner.epoch, cwd: X.repoRoot, worktreePath: X.repoRoot, workspaceId: "x",
      continuity: { state: "none", owned: true, awaitsTabIn: "x" },
    }))], { completeness: "complete" }));

    const after = await restart(saved);
    await advance(60_000);
    // One nobody here ever had gets a tab.
    expect(idsOf(owner.doc().tabs)).toEqual(["t", "tab:owner-s-other"]);
    expect(after.tabs()).toEqual(["t", "tab:owner-s-other"]);
    after.quit();
  });

  it("stays closed after a restart although the owner gave it a tab", async () => {
    owner.write([terminal("t")]);
    const before = await start(null);
    before.act(opened);
    before.act({ type: "CLOSE_TAB", tabId: "new" });
    const saved = before.save();
    before.quit();
    owner.write([terminal("t"), terminal("tab:owner-s-new", leaf("pane:owner-s-new", "s-new"))]);

    const after = await restart(saved);
    expect(idsOf(owner.doc().tabs)).toEqual(["t"]);
    expect(after.tabs()).toEqual(["t"]);
    after.quit();
  });
});

describe("an edit that could not be sent before a restart", () => {
  it("closes a browser tab in the document it was closed in", async () => {
    const before = await offlineWith([web("a"), web("b"), terminal("t")]);
    before.act({ type: "CLOSE_TAB", tabId: "a" });
    await advance(400);
    const saved = before.save();
    before.quit();

    const after = await restart(saved);
    expect(idsOf(owner.doc().tabs)).toEqual(["b", "t"]);
    expect(after.tabs()).toEqual(["b", "t"]);
    after.quit();
  });

  it("closes a browser tab in a document another device changed since", async () => {
    const before = await offlineWith([web("a"), web("b"), terminal("t")]);
    before.act({ type: "CLOSE_TAB", tabId: "a" });
    await advance(400);
    const saved = before.save();
    before.quit();
    owner.write([web("a"), web("b", "renamed there"), terminal("t"), web("new")]);

    const after = await restart(saved);
    expect(owner.doc().tabs.map((tab) => [tab.id, tab.label])).toEqual([["b", "renamed there"], ["t", "t"], ["new", "new"]]);
    expect([...after.tabs()].sort()).toEqual(["b", "new", "t"]);
    after.quit();
  });

  const pair = () => terminal("t", split(leaf("left", "s-left"), leaf("right", "s-right")));
  const edits: [name: string, actions: WorkspaceAction[], check: (tabs: SharedTab[]) => void][] = [
    ["rename", [{ type: "RENAME_TAB", tabId: "a", label: "mine" }],
      (tabs) => expect(tabs.find((tab) => tab.id === "a")?.label).toBe("mine")],
    ["pin", [{ type: "SET_TAB_PINNED", tabId: "a", pinned: true }],
      (tabs) => expect(tabs.find((tab) => tab.id === "a")?.pinned).toBe(true)],
    ["reorder", [{ type: "REORDER_TAB", tabId: "a", targetIndex: 2 }],
      (tabs) => expect(idsOf(tabs.filter((tab) => tab.id !== "new"))).toEqual(["b", "t", "a"])],
    ["ratio change", [{ type: "SET_PANE_RATIO", tabId: "t", path: "", ratio: 0.7 }],
      (tabs) => expect(treeOf(tabs, "t")).toMatchObject({ type: "split", ratio: 0.7 })],
    ["pane swap", [{ type: "SWAP_PANES", tabId: "t", sourceLeafId: "left", targetLeafId: "right" }],
      (tabs) => expect(leafIdsOf(treeOf(tabs, "t"))).toEqual(["right", "left"])],
    ["split", [{
      type: "SPLIT_PANE", tabId: "t", targetLeafId: "right", direction: "vertical", newLeafId: "page",
      content: createBrowserPaneContent({ browserId: "b-page", url: "https://page.test/" }),
    }], (tabs) => expect(leafIdsOf(treeOf(tabs, "t"))).toEqual(["left", "right", "page"])],
    ["closed pane", [{ type: "CLOSE_PANE", tabId: "t", leafId: "right" }],
      (tabs) => expect(leafIdsOf(treeOf(tabs, "t"))).toEqual(["left"])],
    ["new address", [{ type: "UPDATE_BROWSER_TAB", tabId: "a", updates: { url: "https://moved.test/", label: "moved" } }],
      (tabs) => expect(tabs.find((tab) => tab.id === "a")).toMatchObject({ label: "moved", content: { url: "https://moved.test/" } })],
  ];
  for (const elsewhere of [false, true]) {
    it.each(edits)(`publishes a %s${elsewhere ? " beside another device's edit" : ""}`, async (_name, actions, check) => {
      const before = await offlineWith([web("a"), web("b"), pair()]);
      before.act(...actions);
      await advance(400);
      const saved = before.save();
      before.quit();
      if (elsewhere) owner.write([web("a"), web("b"), pair(), web("new")]);

      const after = await restart(saved);
      check(owner.doc().tabs);
      expect([...idsOf(owner.doc().tabs)].sort()).toEqual(["a", "b", ...(elsewhere ? ["new"] : []), "t"]);
      after.quit();
    });
  }

  it.each(edits)("publishes a %s that was made right before the app quit", async (_name, actions, check) => {
    const before = await offlineWith([web("a"), web("b"), pair()]);
    let saved!: PersistedWorkspaceSession;
    before.act(...actions, () => { saved = before.save(); });
    before.quit();

    const after = await restart(saved);
    check(owner.doc().tabs);
    expect([...idsOf(owner.doc().tabs)].sort()).toEqual(["a", "b", "t"]);
    after.quit();
  });

  it.each(edits)("publishes a %s that was made in a project that is not open", async (_name, actions, check) => {
    const before = await offlineWith([web("a"), web("b"), pair()]);
    before.show({ project: Y });
    await advance();
    act(() => dispatchParked("x", ...actions));
    const saved = before.save(getWorkspaceSnapshot("x")!);
    before.quit();

    const after = await restart(saved);
    check(owner.doc().tabs);
    expect([...idsOf(owner.doc().tabs)].sort()).toEqual(["a", "b", "t"]);
    after.quit();
  });

  it.each(edits)("publishes a %s that was made in a restored project before it was opened", async (_name, actions, check) => {
    const first = await offlineWith([web("a"), web("b"), web("c"), pair()]);
    first.act({ type: "CLOSE_TAB", tabId: "c" });
    await advance(400);
    const saved = first.save();
    first.quit();
    const second = await start(saved, { project: Y });
    act(() => dispatchParked("x", ...actions));
    const savedAgain = second.save(getWorkspaceSnapshot("x")!);
    second.quit();

    const third = await restart(savedAgain);
    check(owner.doc().tabs);
    expect([...idsOf(owner.doc().tabs)].sort()).toEqual(["a", "b", "t"]);
    third.quit();
  });

  it("keeps where tabs lay beside closed ones over a restart", async () => {
    const memoryOf = (saved: PersistedWorkspaceSession) => Object.values(saved.workspaces.x.layoutMemory as Record<string, { order?: string[]; seenOrder?: string[] }>)[0];
    const tabs = [web("a"), web("b"), web("c"), terminal("t")];
    owner.write(tabs);
    const first = await start(null);
    // Another device's document comes before the new tab was sent, and then the connection goes.
    first.act({ type: "ADD_TAB_WITH_SESSION", tab: { kind: "browser", id: "n", label: "n", browserId: "n", url: "https://n.test/" } });
    owner.write(tabs.map((tab) => (tab.id === "c" ? { ...tab, label: "other" } : tab)));
    await advance(100);
    owner.online = false;
    first.act({ type: "REORDER_TAB", tabId: "b", targetIndex: 0 });
    await advance(400);
    first.act({ type: "CLOSE_TAB", tabId: "a" });
    await advance(400);
    const saved = first.save();
    first.quit();
    const { order, seenOrder } = memoryOf(saved);
    expect([order, seenOrder]).toEqual([["b", "a", "c", "t", "n"], ["a", "b", "c", "t", "n"]]);

    const second = await start(saved);
    expect(memoryOf(second.save())).toMatchObject({ order, seenOrder });
    second.quit();
  });

  it("is still sent when the machine stayed out of reach over a second restart", async () => {
    const first = await offlineWith([web("a"), web("b"), web("c"), terminal("t")]);
    first.act({ type: "RENAME_TAB", tabId: "b", label: "first run" });
    await advance(400);
    const saved = first.save();
    first.quit();

    // Its project is not registered in this run, so no loop reads what is edited.
    const second = await start(saved, { enabled: false });
    second.act({ type: "CLOSE_TAB", tabId: "a" }, { type: "RENAME_TAB", tabId: "c", label: "second run" });
    await advance();
    const savedAgain = second.save();
    second.quit();

    const third = await restart(savedAgain);
    expect(owner.doc().tabs.map((tab) => [tab.id, tab.label])).toEqual([["b", "first run"], ["c", "second run"], ["t", "t"]]);
    third.quit();
  });

  it("is written once more to an owner that lost its documents", async () => {
    const before = await offlineWith([web("a"), web("b")]);
    before.act({ type: "CLOSE_TAB", tabId: "a" });
    await advance(400);
    const saved = before.save();
    before.quit();
    owner.forget();

    const after = await restart(saved);
    expect(idsOf(owner.doc().tabs)).toEqual(["b"]);
    expect(owner.puts).toHaveLength(1);
    after.quit();
  });

  /** Where the app is stopped: the step the close of `a` had reached. */
  const steps: [name: string, reach: () => Promise<void>][] = [
    ["before the put", async () => {}],
    ["with a put that never arrived", async () => { owner.nextPut = "lose the put"; await advance(400); }],
    ["with a put whose answer was lost", async () => { owner.nextPut = "lose the answer"; await advance(400); }],
    ["after the answer", async () => { await advance(400); }],
  ];
  it.each(steps)("continues from storage when it was stopped %s", async (_name, reach) => {
    owner.write([web("a"), web("b"), terminal("t")]);
    const before = await start(null);
    before.act({ type: "CLOSE_TAB", tabId: "a" });
    await reach();
    const saved = before.save();
    before.quit();
    owner.write([...owner.doc().tabs, web("new")]);

    const after = await restart(saved);
    expect([...idsOf(owner.doc().tabs)].sort()).toEqual(["b", "new", "t"]);
    expect([...after.tabs()].sort()).toEqual(["b", "new", "t"]);
    after.quit();
  });
});

describe("a restart that loses or changes tabs nobody edited", () => {
  const savedTab = (saved: PersistedWorkspaceSession, id: string) =>
    saved.workspaces.x.layout.tabs.find((tab) => tab.id === id)!;
  const filters: [name: string, filter: (app: Awaited<ReturnType<typeof start>>) => PersistedWorkspaceSession][] = [
    ["browser restore is turned off", (app) => {
      saveBrowserSettings({ restoreTabsOnLaunch: false });
      return app.save();
    }],
    ["the tab moved to a private profile", (app) => {
      app.act({ type: "UPDATE_BROWSER_TAB", tabId: "a", updates: { profileId: "private" } });
      return app.save();
    }],
    ["the saved address is invalid", (app) => {
      const saved = app.save();
      savedTab(saved, "a").browser!.url = "javascript:void 0";
      return saved;
    }],
    ["the saved worktree is unknown", (app) => {
      const saved = app.save();
      savedTab(saved, "a").browser!.worktreePath = "/gone";
      return saved;
    }],
  ];
  it.each(filters)("publishes no close when %s", async (_name, filter) => {
    owner.write([web("a"), web("b"), terminal("t")]);
    const before = await start(null);
    const saved = filter(before);
    before.quit();
    clearWorkspaceSnapshot();
    await preloadWorkspaceSnapshots(["x"], saved, async () => native.listTerminalInventory(), async () => null);
    // The filter did apply.
    expect(idsOf(getWorkspaceSnapshot("x")!.layout.tabs)).not.toContain("a");

    const after = await restart(saved);
    expect(owner.puts).toEqual([]);
    expect(idsOf(owner.doc().tabs)).toEqual(["a", "b", "t"]);
    after.quit();
  });

  it("publishes no close in a project whose layout was not in the last save", async () => {
    owner.write([web("a")]);
    owner.write([web("one")], "y");
    const before = await start(null, { project: Y });
    before.save();
    before.act({
      type: "ADD_TAB_WITH_SESSION",
      tab: { id: "two", kind: "browser", label: "two", browserId: "browser-two", url: "https://two.test/" },
    });
    await advance();
    expect(idsOf(owner.doc("y").tabs)).toEqual(["one", "two"]);
    before.show({ project: X });
    await advance();
    const saved = before.save();
    before.quit();
    expect(idsOf(saved.workspaces.y.layout.tabs)).toEqual(["one"]);

    const puts = owner.puts.length;
    const after = await restart(saved, { project: Y });
    expect(owner.puts).toHaveLength(puts);
    expect(after.tabs()).toEqual(["one", "two"]);
    after.quit();
  });

  it("publishes no close from a layout that is older than its memory", async () => {
    owner.write([web("a")]);
    const before = await start(null);
    const old = before.save();
    owner.write([web("a"), web("b")]);
    await advance();
    const saved = before.save();
    before.quit();
    saved.workspaces.x.layout = old.workspaces.x.layout;

    const after = await restart(saved);
    expect(owner.puts).toEqual([]);
    expect(after.tabs()).toEqual(["a", "b"]);
    after.quit();
  });

  it("publishes no close of a parked layout that a listing dropped before the save", async () => {
    owner.write([web("a")]);
    const before = await start(null);
    const { worktreeKey } = await showFeature(before);
    before.act({ type: "SELECT_WORKTREE", path: X.repoRoot });
    await advance();
    before.act(
      { type: "SET_WORKTREES", worktrees: [row(X.repoRoot)] },
      { type: "SET_WORKTREES", worktrees: [row(X.repoRoot), row(FEATURE)] },
    );
    expect(before.state().worktreeLayouts?.[FEATURE]?.tabs ?? []).toEqual([]);
    const saved = before.save();
    before.quit();

    const puts = owner.puts.length;
    const after = await restart(saved);
    after.act({ type: "SELECT_WORKTREE", path: FEATURE });
    await advance();
    expect(owner.puts).toHaveLength(puts);
    expect(idsOf(owner.doc("x", worktreeKey).tabs)).toEqual(["one", "two"]);
    expect(after.tabs()).toEqual(["one", "two"]);
    after.quit();
  });

  const everyKind: SharedTab[] = [
    web("a"),
    { id: "file", kind: "file", label: "notes.md", pinned: true, paneTree: null, content: { paneKind: "file", fileRelPath: "docs/notes.md" } },
    { id: "desk", kind: "remoteDesktop", label: "Desk", pinned: false, paneTree: null, content: { paneKind: "remoteDesktop", hostId: "host-1" } },
    terminal("t", split(leaf("left", "s-left"), { type: "leaf", leafId: "page", backendSessionId: "", paneKind: "browser", browserId: "b-1", url: "https://page.test/" }, 0.3)),
    // Restoring renames this agent.
    terminal("agent", { type: "leaf", leafId: "leaf-agent", backendSessionId: "s-agent", agentType: "gemini" }),
    board,
  ];
  it.each(["with every put answered", "with the answer of the last put lost"])("publishes nothing without an edit, %s", async (how) => {
    owner.write(everyKind);
    const before = await start(null);
    before.act({
      type: "ADD_TAB_WITH_SESSION", tab: { id: "mail", kind: "mail", label: "Mail", sessionId: "" },
    });
    const isLost = how === "with the answer of the last put lost";
    if (isLost) owner.nextPut = "lose the answer";
    before.act({ type: "RENAME_TAB", tabId: "a", label: "renamed" });
    await advance(400);
    expect(getLayoutMemory({ workspaceId: "x", worktreeKey: "main" })!.memory.unanswered).toHaveLength(isLost ? 1 : 0);
    const saved = before.save();
    before.quit();
    expect(owner.puts).toHaveLength(1);
    const document = wire(owner.doc());
    expect(document.tabs.find((tab) => tab.id === "a")?.label).toBe("renamed");

    const after = await restart(saved);
    expect(owner.puts).toHaveLength(1);
    expect(owner.doc()).toEqual(document);
    expect(after.tabs()).toEqual(expect.arrayContaining(["a", "file", "desk", "t", "agent"]));
    after.quit();
  });

  it("keeps a tab of an unknown kind as it is in the document through a pass, a save and a restart", async () => {
    owner.write([web("a"), board, web("b")]);
    const before = await start(null);
    before.act({ type: "RENAME_TAB", tabId: "b", label: "online" });
    await advance();
    expect(owner.doc().tabs[1]).toEqual(board);
    owner.online = false;
    before.act({ type: "CLOSE_TAB", tabId: "a" });
    await advance(400);
    const saved = before.save();
    before.quit();

    const after = await restart(saved);
    expect(owner.doc().tabs).toEqual([board, web("b", "online")]);
    expect(after.tabs()).toEqual(["b"]);
    after.quit();
  });

  it("shows a saved tab that an older build could not show", async () => {
    owner.write([web("a"), web("b")]);
    const before = await start(null);
    const saved = before.save();
    before.quit();
    const { layout, layoutMemory } = saved.workspaces.x;
    layout.tabs = layout.tabs.filter((tab) => tab.id !== "b");
    for (const group of layout.tabGroups ?? []) group.tabIds = group.tabIds.filter((id) => id !== "b");
    Object.assign((layoutMemory as Record<string, object>).main, { unshown: [{ index: 1, tab: web("b") }] });

    const after = await restart(saved);
    expect(after.tabs()).toEqual(["a", "b"]);
    expect(owner.puts).toEqual([]);
    after.quit();
  });
});

describe("an unsent edit while the machine of its project is offline", () => {
  /** What the account lists for X then. */
  const unavailable: RegisteredProject = { workspaceId: "account:machine-x/x", repoRoot: "" };
  const main = { workspaceId: "x", worktreeKey: "main" };

  async function editedOffline() {
    const app = await offlineWith([web("a"), web("b"), web("c")]);
    app.act({ type: "CLOSE_TAB", tabId: "a" }, { type: "RENAME_TAB", tabId: "b", label: "mine" });
    await advance(400);
    app.show({ project: Y, projects: [unavailable, Y] });
    await advance();
    return app;
  }
  const expectSent = () => expect(owner.doc().tabs.map((tab) => [tab.id, tab.label])).toEqual([["b", "mine"], ["c", "c"]]);

  it("is sent once the machine is back", async () => {
    const app = await editedOffline();
    owner.online = true;
    app.show({ project: X });
    await advance();
    expectSent();
    expect(app.tabs()).toEqual(["b", "c"]);
    app.quit();
  });

  it("is sent after a restart in between", async () => {
    const app = await editedOffline();
    const saved = app.save(getWorkspaceSnapshot("x")!);
    app.quit();
    const after = await restart(saved);
    expectSent();
    after.quit();
  });

  it("is kept while the list is not complete, and forgotten once the project is removed", async () => {
    const app = await editedOffline();
    app.show({ project: Y, projects: undefined });
    expect(getLayoutMemory(main)).not.toBeNull();
    app.show({ project: Y, projects: [unavailable, Y] });
    expect(getLayoutMemory(main)).not.toBeNull();
    app.show({ project: Y, projects: [Y] });
    expect(getLayoutMemory(main)).toBeNull();
    app.quit();
  });

  it("is forgotten when only another machine's project has the same id", async () => {
    const onMachineX: RegisteredProject = { ...X, remoteWorkspaceId: "x", target: { kind: "pairedDaemon", hostId: "https://relay.test/host/machine-x" } };
    const app = await start(null, { project: Y, projects: [onMachineX, Y] });
    for (const machine of ["machine-x", "machine-z"]) {
      runDocumentLoop(main, X.repoRoot, { memory: () => memoryOf([web("a")], 1), localChanged: () => {} })();
      app.show({ project: Y, projects: [onMachineX, Y] });
      app.show({ project: Y, projects: [{ workspaceId: `account:${machine}/x`, repoRoot: "" }, Y] });
      expect(getLayoutMemory(main) !== null).toBe(machine === "machine-x");
    }
    app.quit();
  });
});

describe("the unsent edits of a window that was closed", () => {
  const pair = () => terminal("t", split(leaf("left", "s-left"), leaf("right", "s-right")));

  /** The file of a window that made `actions` offline and was then closed. */
  async function closedAfter(tabs: SharedTab[], ...actions: WorkspaceAction[]) {
    const second = await offlineWith(tabs);
    second.act(...actions);
    await advance(400);
    const closed = second.save();
    second.quit();
    return closed;
  }
  const takeOver = (closed: PersistedWorkspaceSession, own: PersistedWorkspaceSession | null = null) =>
    act(() => moveClosedWindowPanes(closed, "x", async () => own, dispatchParked, { projects: [X, Y], openWorkspaceId: () => "y" }));
  const edits: WorkspaceAction[] = [
    { type: "CLOSE_TAB", tabId: "a" }, { type: "RENAME_TAB", tabId: "b", label: "mine" }, { type: "CLOSE_PANE", tabId: "t", leafId: "right" },
  ];
  const expectSent = () => {
    expect(owner.doc().tabs.map((tab) => [tab.id, tab.label])).toEqual([["b", "mine"], ["t", "t"]]);
    expect(leafIdsOf(treeOf(owner.doc().tabs, "t"))).toEqual(["left"]);
  };

  it("are sent by a window that has no layout of the project", async () => {
    const closed = await closedAfter([web("a"), web("b"), pair()], ...edits);
    const main = await start(null, { project: Y });
    expect(await takeOver(closed)).toMatchObject({ changed: true, unknown: false });
    owner.online = true;
    main.show({ project: X });
    await advance();
    expectSent();
    expect(main.tabs()).toEqual(["b", "t"]);
    main.quit();
  });

  it("are sent after a restart that follows the takeover", async () => {
    const closed = await closedAfter([web("a"), web("b"), pair()], ...edits);
    const main = await start(null, { project: Y });
    await takeOver(closed);
    const saved = main.save(getWorkspaceSnapshot("x")!);
    main.quit();
    const after = await restart(saved);
    expectSent();
    after.quit();
  });

  it("are sent for a project without terminals, also when the first save failed", async () => {
    const closed = await closedAfter([web("a"), web("b")], { type: "CLOSE_TAB", tabId: "a" });
    const main = await start(null, { project: Y });
    expect((await takeOver(closed)).changed).toBe(true);
    expect((await takeOver(closed)).changed).toBe(true);
    owner.online = true;
    main.show({ project: X });
    await advance();
    expect(idsOf(owner.doc().tabs)).toEqual(["b"]);
    main.quit();
  });

  it("are taken over for that project alone", async () => {
    const closed = await closedAfter([web("a"), web("b")], { type: "CLOSE_TAB", tabId: "a" });
    closed.workspaces.y = { ...wire(closed.workspaces.x), workspaceId: "y" };
    const main = await start(null, { project: Y, enabled: false });
    await takeOver(closed);
    expect(getLayoutMemory({ workspaceId: "x", worktreeKey: "main" })).not.toBeNull();
    expect(getLayoutMemory({ workspaceId: "y", worktreeKey: "main" })).toBeNull();
    main.quit();
  });

  it("publish no close of a pane that ended", async () => {
    const closed = await closedAfter([web("a"), web("b"), pair()], { type: "CLOSE_TAB", tabId: "a" });
    const ended = Object.values(closed.workspaces.x.terminalSessions).find((session) => session.backendSessionId === "s-right")!;
    ended.continuity = { state: "interrupted", owned: false, reason: "endedByOwner" };
    const main = await start(null, { project: Y });
    await takeOver(closed);
    expect(Object.keys(getWorkspaceSnapshot("x")!.layout.layoutsByTabId.t.sessionIdsByLeafId)).toEqual(["left"]);
    owner.online = true;
    main.show({ project: X });
    await advance();
    expect(idsOf(owner.doc().tabs)).toEqual(["b", "t"]);
    expect(leafIdsOf(treeOf(owner.doc().tabs, "t"))).toEqual(["left", "right"]);
    main.quit();
  });

  it("merge into this window's own layout and memory", async () => {
    owner.write([web("a"), web("b"), terminal("t")]);
    const main = await start(null);
    const own = main.save();
    main.quit();
    const closed = await closedAfter([web("a"), web("b"), terminal("t")], { type: "CLOSE_TAB", tabId: "a" });
    const later = await start(null, { project: Y });
    await takeOver(closed, own);
    owner.online = true;
    later.show({ project: X });
    await advance();
    expect(idsOf(owner.doc().tabs)).toEqual(["b", "t"]);
    later.quit();
  });

  it("keep both the closed window's close and this window's rename", async () => {
    owner.write([web("a"), web("b"), terminal("t")]);
    const main = await start(null);
    owner.online = false;
    main.act({ type: "RENAME_TAB", tabId: "b", label: "own-name" });
    await advance(400);
    const own = main.save();
    main.quit();
    const closed = await closedAfter([web("a"), web("b"), terminal("t")], { type: "CLOSE_TAB", tabId: "a" });
    const later = await start(null, { project: Y });
    await takeOver(closed, own);
    owner.online = true;
    later.show({ project: X });
    await advance();
    expect(owner.doc().tabs.map((tab) => [tab.id, tab.label])).toEqual([["b", "own-name"], ["t", "t"]]);
    later.quit();
  });

  it("reach the project that is open in the taking-over window", async () => {
    const closed = await closedAfter(
      [web("a"), web("b"), terminal("t")],
      { type: "CLOSE_TAB", tabId: "a" },
      { type: "RENAME_TAB", tabId: "b", label: "closed-name" },
      {
        type: "ADD_TAB_WITH_SESSION",
        leafId: "leaf-n",
        tab: { id: "n", label: "n", sessionId: "front-n" },
        session: {
          id: "front-n",
          workspaceId: "x",
          cwd: `${X.repoRoot}/sub`,
          worktreePath: X.repoRoot,
          worktree: null,
          backendSessionId: "s-agent",
          lifecycle: "working",
          processState: "running",
        },
      },
    );
    owner.online = true;
    const main = await start(null, { project: X });
    expect(main.tabs()).toEqual(["a", "b", "t"]);

    const dispatch = (workspaceId: string, action: WorkspaceAction) => {
      if (workspaceId === "x") main.dispatch(action);
      else dispatchParked(workspaceId, action);
    };
    const result = await act(() =>
      moveClosedWindowPanes(closed, "x", async () => null, dispatch, {
        projects: [X, Y],
        openWorkspaceId: () => "x",
      }),
    );
    expect(result).toMatchObject({ changed: true, unknown: false });
    expect(main.tabs()).toEqual(["b", "t", "n"]);
    expect(main.state().layout.tabs.find((tab) => tab.id === "b")?.label).toBe("closed-name");

    await advance();
    expect(owner.doc().tabs.map((tab) => [tab.id, tab.label])).toEqual([["b", "closed-name"], ["t", "t"], ["n", "n"]]);
    main.quit();
  });

  it("use the closed window's base so a tab closed elsewhere does not come back", async () => {
    const closed = await closedAfter([web("a"), web("b"), web("c")], { type: "CLOSE_TAB", tabId: "a" });
    owner.online = true;
    owner.write([web("b")]);
    const main = await start(null, { project: X });
    expect(main.tabs()).toEqual(["b"]);

    const dispatch = (workspaceId: string, action: WorkspaceAction) => {
      if (workspaceId === "x") main.dispatch(action);
      else dispatchParked(workspaceId, action);
    };
    await act(() =>
      moveClosedWindowPanes(closed, "x", async () => null, dispatch, {
        projects: [X, Y],
        openWorkspaceId: () => "x",
      }),
    );
    await advance();
    expect(main.tabs()).toEqual(["b"]);
    expect(idsOf(owner.doc().tabs)).toEqual(["b"]);
    main.quit();
  });

  it("use the closed window's base so tabs closed elsewhere do not come back when the document is empty", async () => {
    const closed = await closedAfter([web("a"), web("b"), web("c")], { type: "CLOSE_TAB", tabId: "a" });
    owner.online = true;
    owner.write([]);
    const main = await start(null, { project: X });
    expect(main.tabs()).toEqual([]);

    const dispatch = (workspaceId: string, action: WorkspaceAction) => {
      if (workspaceId === "x") main.dispatch(action);
      else dispatchParked(workspaceId, action);
    };
    await act(() =>
      moveClosedWindowPanes(closed, "x", async () => null, dispatch, {
        projects: [X, Y],
        openWorkspaceId: () => "x",
      }),
    );
    await advance();
    expect(main.tabs()).toEqual([]);
    expect(idsOf(owner.doc().tabs)).toEqual([]);
    main.quit();
  });

  it("use an empty base when the live window has a layout but no sync memory", async () => {
    const closed = await closedAfter(
      [web("a"), web("b"), web("c")],
      { type: "ADD_TAB_WITH_SESSION", tab: { kind: "browser", id: "n", label: "n", browserId: "b-n", url: "https://n.test/" } },
    );
    owner.online = true;
    owner.write([web("z")]);
    const liveWindow = await start(null);
    const own = liveWindow.save();
    liveWindow.quit();
    delete own.workspaces.x.layoutMemory;

    owner.write([web("a"), web("b"), web("c")]);
    owner.online = false;
    const later = await start(null, { project: Y });
    await takeOver(closed, own);
    owner.online = true;
    later.show({ project: X });
    await advance();
    expect([...idsOf(owner.doc().tabs)].sort()).toEqual(["a", "b", "c", "n", "z"]);
    later.quit();
  });

  it("merge only once per closed window and project when a retry repeats the save", async () => {
    const closed = await closedAfter(
      [web("a"), web("b")],
      { type: "RENAME_TAB", tabId: "b", label: "closed-name" },
      { type: "ADD_TAB_WITH_SESSION", tab: { kind: "browser", id: "n", label: "n", browserId: "b-n", url: "https://n.test/" } },
    );
    const main = await offlineWith([web("a"), web("b")]);
    const taken = new Map<string, MovedProject>();
    const dispatch = (workspaceId: string, action: WorkspaceAction) => {
      if (workspaceId === "x") main.dispatch(action);
      else dispatchParked(workspaceId, action);
    };
    const runTakeOver = () =>
      act(() =>
        moveClosedWindowPanes(closed, "x", async () => null, dispatch, {
          projects: [X, Y],
          openWorkspaceId: () => "x",
          taken,
          takenKey: "ws-1/x",
        }),
      );

    expect((await runTakeOver()).changed).toBe(true);
    expect(main.tabs()).toEqual(["a", "b", "n"]);
    expect(main.state().layout.tabs.find((tab) => tab.id === "b")?.label).toBe("closed-name");

    // Simulate save failing; in between, the user renames b and closes n locally.
    main.act({ type: "RENAME_TAB", tabId: "b", label: "here-name" }, { type: "CLOSE_TAB", tabId: "n" });
    await advance(400);

    expect((await runTakeOver()).changed).toBe(true);
    expect(main.tabs()).toEqual(["a", "b"]);
    expect(main.state().layout.tabs.find((tab) => tab.id === "b")?.label).toBe("here-name");
    main.quit();
  });

  it("take cwd, title and worktree of an added pane from the closed file and skip ended panes", async () => {
    const closed = await closedAfter(
      [web("a"), terminal("t")],
      {
        type: "ADD_TAB_WITH_SESSION",
        leafId: "leaf-n",
        tab: { id: "n", label: "n", sessionId: "front-n" },
        session: {
          id: "front-n",
          workspaceId: "x",
          cwd: `${X.repoRoot}/sub`,
          worktreePath: X.repoRoot,
          worktree: null,
          backendSessionId: "s-agent",
          lifecycle: "working",
          processState: "running",
        },
      },
      {
        type: "ADD_TAB_WITH_SESSION",
        leafId: "leaf-dead",
        tab: { id: "dead", label: "dead", sessionId: "front-dead" },
        session: {
          id: "front-dead",
          workspaceId: "x",
          cwd: `${X.repoRoot}/dead`,
          worktreePath: X.repoRoot,
          worktree: null,
          backendSessionId: "s-dead",
          lifecycle: "working",
          processState: "running",
        },
      },
    );
    closed.workspaces.x.activityBySessionId = {
      ...(closed.workspaces.x.activityBySessionId ?? {}),
      "front-n": { state: "done", title: "custom-title", isAgent: false },
    };
    const ended = Object.values(closed.workspaces.x.terminalSessions).find((session) => session.backendSessionId === "s-dead")!;
    ended.continuity = { state: "interrupted", owned: false, reason: "endedByOwner" };

    const main = await offlineWith([web("a"), terminal("t")]);
    const dispatch = (workspaceId: string, action: WorkspaceAction) => {
      if (workspaceId === "x") main.dispatch(action);
      else dispatchParked(workspaceId, action);
    };
    await act(() =>
      moveClosedWindowPanes(closed, "x", async () => null, dispatch, {
        projects: [X, Y],
        openWorkspaceId: () => "x",
      }),
    );

    expect(main.tabs()).toEqual(["a", "t", "n"]);
    const addedSessionId = main.state().layout.layoutsByTabId.n.sessionIdsByLeafId["leaf-n"];
    expect(main.state().sessions[addedSessionId]).toMatchObject({
      backendSessionId: "s-agent",
      cwd: `${X.repoRoot}/sub`,
      worktreePath: X.repoRoot,
    });
    expect(main.state().activityBySessionId?.[addedSessionId]?.title).toBe("custom-title");
    main.quit();
  });

  it("take over a worktree layout and its unsent edits when the live window has no layout of that worktree", async () => {
    owner.write([web("a")]);
    const second = await start(null);
    const { worktreeKey } = await showFeature(second);
    owner.online = false;
    second.act(
      { type: "CLOSE_TAB", tabId: "one" },
      { type: "RENAME_TAB", tabId: "two", label: "renamed-two" },
      { type: "ADD_TAB_WITH_SESSION", tab: { kind: "browser", id: "n", label: "n", browserId: "b-n", url: "https://n.test/" } },
    );
    await advance(400);
    const closed = second.save();
    second.quit();

    owner.online = true;
    const main = await offlineWith([web("a")]);
    const dispatch = (workspaceId: string, action: WorkspaceAction) => {
      if (workspaceId === "x") main.dispatch(action);
      else dispatchParked(workspaceId, action);
    };
    const result = await act(() =>
      moveClosedWindowPanes(closed, "x", async () => null, dispatch, {
        projects: [X, Y],
        openWorkspaceId: () => "x",
      }),
    );
    expect(result).toMatchObject({ changed: true, unknown: false });
    expect(main.state().worktreeLayouts?.[FEATURE]?.tabs.map((tab) => [tab.id, tab.label])).toEqual([
      ["two", "renamed-two"],
      ["n", "n"],
    ]);
    expect(getLayoutMemory({ workspaceId: "x", worktreeKey })).not.toBeNull();

    owner.online = true;
    main.act({ type: "SELECT_WORKTREE", path: FEATURE });
    await advance();
    expect(owner.doc("x", worktreeKey).tabs.map((tab) => [tab.id, tab.label])).toEqual([
      ["two", "renamed-two"],
      ["n", "n"],
    ]);
    main.quit();
  });

  it("wait for an unread worktree layout while offline so a close and rename hold when the machine returns", async () => {
    owner.write([web("a")]);
    const second = await start(null);
    const { worktreeKey } = await showFeature(second);
    owner.online = false;
    second.act(
      { type: "CLOSE_TAB", tabId: "one" },
      { type: "RENAME_TAB", tabId: "two", label: "renamed-two" },
      { type: "ADD_TAB_WITH_SESSION", tab: { kind: "browser", id: "n", label: "n", browserId: "b-n", url: "https://n.test/" } },
    );
    await advance(400);
    const closed = second.save();
    second.quit();

    owner.online = true;
    const main = await offlineWith([web("a")]);
    main.act({ type: "ADD_WORKTREES", worktrees: [row(FEATURE)] }, { type: "SELECT_WORKTREE", path: FEATURE });
    await advance();
    expect(main.tabs()).toEqual([]);

    const dispatch = (workspaceId: string, action: WorkspaceAction) => {
      if (workspaceId === "x") main.dispatch(action);
      else dispatchParked(workspaceId, action);
    };
    const runTakeOver = () =>
      act(() =>
        moveClosedWindowPanes(closed, "x", async () => null, dispatch, {
          projects: [X, Y],
          openWorkspaceId: () => "x",
        }),
      );

    const first = await runTakeOver();
    expect(first).toMatchObject({ changed: false, unknown: true });

    main.act({
      type: "ADD_TAB_WITH_SESSION",
      tab: { kind: "browser", id: "local", label: "local", browserId: "b-local", url: "https://local.test/" },
    });
    await advance();
    expect(main.tabs()).toEqual(["local"]);

    const whileOffline = await runTakeOver();
    expect(whileOffline).toMatchObject({ changed: false, unknown: true });

    let readCount = 0;
    const stopRead = onLayoutRead((doc) => {
      if (doc.workspaceId === "x" && doc.worktreeKey === worktreeKey) readCount += 1;
    });
    owner.online = true;
    await advance();
    stopRead();
    expect(readCount).toBeGreaterThan(0);

    const secondAttempt = await runTakeOver();
    expect(secondAttempt).toMatchObject({ changed: true, unknown: false });
    await advance();
    expect(owner.doc("x", worktreeKey).tabs.map((tab) => [tab.id, tab.label])).toEqual([
      ["two", "renamed-two"],
      ["n", "n"],
      ["local", "local"],
    ]);
    main.quit();
  });

  it("keep a closed window's close and rename after switching away from an unread worktree while offline", async () => {
    owner.write([web("a")]);
    const second = await start(null);
    const { worktreeKey } = await showFeature(second);
    owner.online = false;
    second.act(
      { type: "CLOSE_TAB", tabId: "one" },
      { type: "RENAME_TAB", tabId: "two", label: "renamed-two" },
      { type: "ADD_TAB_WITH_SESSION", tab: { kind: "browser", id: "n", label: "n", browserId: "b-n", url: "https://n.test/" } },
    );
    await advance(400);
    const closed = second.save();
    second.quit();

    owner.online = true;
    const main = await offlineWith([web("a")]);
    main.act({ type: "ADD_WORKTREES", worktrees: [row(FEATURE)] }, { type: "SELECT_WORKTREE", path: FEATURE });
    await advance();
    expect(main.tabs()).toEqual([]);

    const dispatch = (workspaceId: string, action: WorkspaceAction) => {
      if (workspaceId === "x") main.dispatch(action);
      else dispatchParked(workspaceId, action);
    };
    const runTakeOver = () =>
      act(() =>
        moveClosedWindowPanes(closed, "x", async () => null, dispatch, {
          projects: [X, Y],
          openWorkspaceId: () => "x",
        }),
      );

    const first = await runTakeOver();
    expect(first).toMatchObject({ changed: false, unknown: true });

    main.act({
      type: "ADD_TAB_WITH_SESSION",
      tab: { kind: "browser", id: "local", label: "local", browserId: "b-local", url: "https://local.test/" },
    });
    await advance();
    expect(main.tabs()).toEqual(["local"]);

    main.act({ type: "SELECT_WORKTREE", path: X.repoRoot });
    await advance();

    const secondAttempt = await runTakeOver();
    expect(secondAttempt).toMatchObject({ changed: true, unknown: false });
    expect(getLayoutMemory({ workspaceId: "x", worktreeKey })?.memory.known).not.toBeNull();

    owner.online = true;
    main.act({ type: "SELECT_WORKTREE", path: FEATURE });
    await advance();
    expect(owner.doc("x", worktreeKey).tabs.map((tab) => [tab.id, tab.label])).toEqual([
      ["two", "renamed-two"],
      ["n", "n"],
      ["local", "local"],
    ]);
    main.quit();
  });

  it("keep a closed window's close and rename when an unread parked pass is running", async () => {
    owner.write([web("a")]);
    const second = await start(null);
    const { worktreeKey } = await showFeature(second);
    owner.online = false;
    second.act(
      { type: "CLOSE_TAB", tabId: "one" },
      { type: "RENAME_TAB", tabId: "two", label: "renamed-two" },
      { type: "ADD_TAB_WITH_SESSION", tab: { kind: "browser", id: "n", label: "n", browserId: "b-n", url: "https://n.test/" } },
    );
    await advance(400);
    const closed = second.save();
    second.quit();

    owner.online = true;
    const main = await offlineWith([web("a")]);
    main.act({ type: "ADD_WORKTREES", worktrees: [row(FEATURE)] }, { type: "SELECT_WORKTREE", path: FEATURE });
    await advance();
    main.act({
      type: "ADD_TAB_WITH_SESSION",
      tab: { kind: "browser", id: "local", label: "local", browserId: "b-local", url: "https://local.test/" },
    });
    await advance();
    main.act({ type: "SELECT_WORKTREE", path: X.repoRoot });
    await advance();

    const parkedMemory = getLayoutMemory({ workspaceId: "x", worktreeKey })!.memory;
    expect(parkedMemory.known).toBeNull();
    const handOver = vi.fn(async () => {
      await Promise.resolve();
      leaveParked();
    });
    const localChanged = vi.fn();
    const leaveParked = runDocumentLoop({ workspaceId: "x", worktreeKey }, FEATURE, {
      memory: () => parkedMemory,
      localChanged,
      handOver,
      isAwaitingRead: () => true,
    });

    const dispatch = (workspaceId: string, action: WorkspaceAction) => {
      if (workspaceId === "x") main.dispatch(action);
      else dispatchParked(workspaceId, action);
    };
    const result = await act(() =>
      moveClosedWindowPanes(closed, "x", async () => null, dispatch, {
        projects: [X, Y],
        openWorkspaceId: () => "x",
      }),
    );
    expect(result).toMatchObject({ changed: true, unknown: false });
    expect(handOver).toHaveBeenCalledTimes(1);
    expect(localChanged).not.toHaveBeenCalled();
    await advance();
    expect(getLayoutMemory({ workspaceId: "x", worktreeKey })?.memory.known).not.toBeNull();

    owner.online = true;
    main.act({ type: "SELECT_WORKTREE", path: FEATURE });
    await advance();
    expect(owner.doc("x", worktreeKey).tabs.map((tab) => [tab.id, tab.label])).toEqual([
      ["two", "renamed-two"],
      ["n", "n"],
      ["local", "local"],
    ]);
    main.quit();
  });

  it("end the unread layout wait when an offline owner later refuses layouts permanently", async () => {
    owner.write([web("a")]);
    const second = await start(null);
    const { worktreeKey } = await showFeature(second);
    owner.online = false;
    second.act(
      { type: "CLOSE_TAB", tabId: "one" },
      { type: "RENAME_TAB", tabId: "two", label: "renamed-two" },
      { type: "ADD_TAB_WITH_SESSION", tab: { kind: "browser", id: "n", label: "n", browserId: "b-n", url: "https://n.test/" } },
    );
    await advance(400);
    const closed = second.save();
    second.quit();

    owner.online = true;
    const main = await offlineWith([web("a")]);
    main.act({ type: "ADD_WORKTREES", worktrees: [row(FEATURE)] }, { type: "SELECT_WORKTREE", path: FEATURE });
    await advance();
    expect(main.tabs()).toEqual([]);

    const dispatch = (workspaceId: string, action: WorkspaceAction) => {
      if (workspaceId === "x") main.dispatch(action);
      else dispatchParked(workspaceId, action);
    };
    const runTakeOver = () =>
      act(() =>
        moveClosedWindowPanes(closed, "x", async () => null, dispatch, {
          projects: [X, Y],
          openWorkspaceId: () => "x",
        }),
      );

    const whileOffline = await runTakeOver();
    expect(whileOffline).toMatchObject({ changed: false, unknown: true });

    let readCount = 0;
    const stopRead = onLayoutRead((doc) => {
      if (doc.workspaceId === "x" && doc.worktreeKey === worktreeKey) readCount += 1;
    });
    const getImpl = native.layoutGet.getMockImplementation()!;
    const refused = Object.assign(new Error("unsupported"), { code: "UNSUPPORTED_CAPABILITY" });
    const refusalAfters: (number | null | undefined)[] = [];
    native.layoutGet.mockImplementation(async (workspaceId: string, after?: number | null, key?: string) => {
      if (workspaceId === "x" && key === worktreeKey) {
        refusalAfters.push(after);
        throw refused;
      }
      return getImpl(workspaceId, after, key);
    });

    await advance();
    stopRead();
    expect(readCount).toBe(1);
    expect(refusalAfters.length).toBeGreaterThan(1);
    expect(refusalAfters.every((after) => after === null)).toBe(true);

    const afterRefusal = await runTakeOver();
    expect(afterRefusal).toMatchObject({ changed: true, unknown: false });
    expect(main.state().layout.tabs.map((tab) => [tab.id, tab.label])).toEqual([
      ["two", "renamed-two"],
      ["n", "n"],
    ]);
    main.quit();
  });

  it("keep waiting through a passing IO_ERROR after offline so the closed window's close and rename hold", async () => {
    owner.write([web("a")]);
    const second = await start(null);
    const { worktreeKey } = await showFeature(second);
    owner.online = false;
    second.act(
      { type: "CLOSE_TAB", tabId: "one" },
      { type: "RENAME_TAB", tabId: "two", label: "renamed-two" },
      { type: "ADD_TAB_WITH_SESSION", tab: { kind: "browser", id: "n", label: "n", browserId: "b-n", url: "https://n.test/" } },
    );
    await advance(400);
    const closed = second.save();
    second.quit();

    owner.online = true;
    const main = await offlineWith([web("a")]);
    main.act({ type: "ADD_WORKTREES", worktrees: [row(FEATURE)] }, { type: "SELECT_WORKTREE", path: FEATURE });
    await advance();
    expect(main.tabs()).toEqual([]);

    main.act({
      type: "ADD_TAB_WITH_SESSION",
      tab: { kind: "browser", id: "local", label: "local", browserId: "b-local", url: "https://local.test/" },
    });
    await advance();
    expect(main.tabs()).toEqual(["local"]);

    const dispatch = (workspaceId: string, action: WorkspaceAction) => {
      if (workspaceId === "x") main.dispatch(action);
      else dispatchParked(workspaceId, action);
    };
    const runTakeOver = () =>
      act(() =>
        moveClosedWindowPanes(closed, "x", async () => null, dispatch, {
          projects: [X, Y],
          openWorkspaceId: () => "x",
        }),
      );

    const whileOffline = await runTakeOver();
    expect(whileOffline).toMatchObject({ changed: false, unknown: true });

    let readCount = 0;
    const stopRead = onLayoutRead((doc) => {
      if (doc.workspaceId === "x" && doc.worktreeKey === worktreeKey) readCount += 1;
    });
    const getImpl = native.layoutGet.getMockImplementation()!;
    const transient = Object.assign(new Error("io"), { code: "IO_ERROR" });
    let failWithIo = true;
    let ioCalls = 0;
    native.layoutGet.mockImplementation(async (workspaceId: string, after?: number | null, key?: string) => {
      if (workspaceId === "x" && key === worktreeKey && failWithIo) {
        ioCalls += 1;
        throw transient;
      }
      return getImpl(workspaceId, after, key);
    });

    await advance();
    expect(ioCalls).toBeGreaterThan(0);
    expect(readCount).toBe(0);

    const duringIoError = await runTakeOver();
    expect(duringIoError).toMatchObject({ changed: false, unknown: true });

    failWithIo = false;
    owner.online = true;
    await advance();
    stopRead();
    expect(readCount).toBeGreaterThan(0);

    const afterRead = await runTakeOver();
    expect(afterRead).toMatchObject({ changed: true, unknown: false });
    await advance();
    expect(owner.doc("x", worktreeKey).tabs.map((tab) => [tab.id, tab.label])).toEqual([
      ["two", "renamed-two"],
      ["n", "n"],
      ["local", "local"],
    ]);
    main.quit();
  });

  it("keep a closed window's rename on an overlapping tab without sync memory while leaving an untouched tab alone", async () => {
    const closed = await closedAfter([web("a"), web("b")], { type: "RENAME_TAB", tabId: "b", label: "closed-b" });
    owner.online = true;
    owner.write([web("a", "live-a"), web("b", "b")]);
    const liveWindow = await start(null);
    const own = liveWindow.save();
    liveWindow.quit();
    delete own.workspaces.x.layoutMemory;

    owner.write([web("a"), web("b")]);
    owner.online = false;
    const later = await start(null, { project: Y });
    await takeOver(closed, own);
    owner.online = true;
    later.show({ project: X });
    await advance();
    expect(owner.doc().tabs.map((tab) => [tab.id, tab.label])).toEqual([
      ["a", "live-a"],
      ["b", "closed-b"],
    ]);
    later.quit();
  });

  it("do not mark a running session asleep when a closed clone shares its frontend id", async () => {
    const closed = await closedAfter([web("a"), terminal("t")], { type: "RENAME_TAB", tabId: "a", label: "renamed-a" });
    owner.online = true;
    const main = await offlineWith([web("a"), terminal("t")]);
    const liveId = main.state().layout.layoutsByTabId.t.sessionIdsByLeafId["leaf-t"];
    setSessionSleeping(liveId, false);
    expect(isSessionSleeping(liveId)).toBe(false);

    const oldCloneId = Object.keys(closed.workspaces.x.terminalSessions)[0]!;
    closed.workspaces.x = JSON.parse(JSON.stringify(closed.workspaces.x).replaceAll(oldCloneId, liveId));
    closed.workspaces.x.terminalSessions[liveId]!.backendSessionId = null;

    const dispatch = (workspaceId: string, action: WorkspaceAction) => {
      if (workspaceId === "x") main.dispatch(action);
      else dispatchParked(workspaceId, action);
    };
    await act(() =>
      moveClosedWindowPanes(closed, "x", async () => null, dispatch, {
        projects: [X, Y],
        openWorkspaceId: () => "x",
      }),
    );

    expect(main.state().layout.tabs.find((tab) => tab.id === "a")?.label).toBe("renamed-a");
    expect(isSessionSleeping(liveId)).toBe(false);
    main.quit();
  });
});

/** Shows another worktree with a document of two tabs. */
async function showFeature(app: Awaited<ReturnType<typeof start>>) {
  app.act({ type: "ADD_WORKTREES", worktrees: [row(FEATURE)] }, { type: "SELECT_WORKTREE", path: FEATURE });
  await advance();
  const worktreeKey = native.layoutGet.mock.calls.map((call) => call[2] as string).filter((key) => key.startsWith("ext:")).at(-1)!;
  owner.write([web("one"), web("two")], "x", worktreeKey);
  await advance();
  expect(app.tabs()).toEqual(["one", "two"]);
  return { worktreeKey };
}

describe("a pane closed in a layout nobody looks at", () => {
  const closes: [name: string, action: WorkspaceAction][] = [
    ["the browser host ended it", { type: "BROWSER_SESSION_GONE", browserId: "browser-shared-one" }],
    ["its tab was closed", { type: "CLOSE_TAB", tabId: "one" }],
  ];
  it.each(closes)("is closed in the document after a restart when %s", async (_name, action) => {
    owner.write([web("a")]);
    const before = await start(null);
    const { worktreeKey } = await showFeature(before);
    before.act({ type: "SELECT_WORKTREE", path: X.repoRoot });
    await advance();
    before.act(action);
    const saved = before.save();
    before.quit();

    const after = await restart(saved);
    expect(idsOf(owner.doc("x", worktreeKey).tabs)).toEqual(["one", "two"]);
    after.act({ type: "SELECT_WORKTREE", path: FEATURE });
    await advance();
    expect(idsOf(owner.doc("x", worktreeKey).tabs)).toEqual(["two"]);
    after.quit();
  });

  it("is closed in the document when its split was taken back", async () => {
    owner.write([web("a")]);
    const before = await start(null);
    const { worktreeKey } = await showFeature(before);
    owner.write([web("one"), terminal("t", split(leaf("left", "s-left"), leaf("right", "s-right")))], "x", worktreeKey);
    await advance();
    before.act({ type: "SELECT_WORKTREE", path: X.repoRoot });
    await advance();
    const { id } = Object.values(before.state().sessions).find((session) => session.backendSessionId === "s-right")!;
    before.act({ type: "LOCAL_SPLIT_REMOVE", sessionId: id });
    const { memory } = getLayoutMemory({ workspaceId: "x", worktreeKey })!;
    expect([leafIdsOf(treeOf(memory.mine, "t")), leafIdsOf(treeOf(memory.seen!, "t"))]).toEqual([["left"], ["left", "right"]]);
    before.quit();
  });

  it("is closed in the document of a project that is not open", async () => {
    owner.write([web("a"), web("b")]);
    const app = await start(null);
    app.show({ project: Y });
    await advance();
    const saves = vi.fn();
    setLayoutSaver(saves);
    createOwnedWorkspaceAccess("x", { isMounted: () => false, getState: app.state, dispatch: () => {} }).dispatch({ type: "CLOSE_TAB", tabId: "a" });
    expect(saves).toHaveBeenCalledWith("x", true);
    const saved = app.save(getWorkspaceSnapshot("x")!);
    app.quit();

    const after = await restart(saved);
    expect(idsOf(owner.doc().tabs)).toEqual(["b"]);
    after.quit();
  });

  it("counts as lost when the owner announced the end of its session", async () => {
    owner.write([web("a")]);
    const before = await start(null);
    const { worktreeKey } = await showFeature(before);
    owner.write([web("one"), terminal("t")], "x", worktreeKey);
    await advance();
    before.act({ type: "SELECT_WORKTREE", path: X.repoRoot });
    await advance();
    before.act({ type: "SESSION_CLOSED", sessionId: null, backendSessionId: "s-t" });
    const { memory } = getLayoutMemory({ workspaceId: "x", worktreeKey })!;
    expect(idsOf(memory.mine)).toEqual(["one", "t"]);
    expect(idsOf(before.state().worktreeLayouts![FEATURE].tabs)).toEqual(["one"]);
    before.quit();
  });

  it("still counts as lost after another tab of the layout was changed", async () => {
    owner.write([web("a")]);
    const before = await start(null);
    const { worktreeKey } = await showFeature(before);
    owner.write([web("one"), terminal("t")], "x", worktreeKey);
    await advance();
    before.act({ type: "SELECT_WORKTREE", path: X.repoRoot });
    await advance();
    before.act(
      { type: "SESSION_CLOSED", sessionId: null, backendSessionId: "s-t" },
      { type: "UPDATE_BROWSER_TAB", tabId: "one", updates: { label: "moved" } },
    );
    const { memory } = getLayoutMemory({ workspaceId: "x", worktreeKey })!;
    expect(memory.mine.map((tab) => [tab.id, tab.label])).toEqual([["one", "moved"], ["t", "t"]]);
    before.quit();
  });

  it("is told to the loop that syncs the layout, before that loop can read it", () => {
    const tabs = [web("one"), web("two")];
    const state = (ids: string[]): WorkspaceState => ({
      workspaceId: "x", worktrees: [row(X.repoRoot)], activeWorktreePath: X.repoRoot, sessions: {},
      layout: createLayoutState(ids.map((id) => ({ id, kind: "browser" as const, label: id, browserId: id, url: `https://${id}.test/` }))),
    });
    const document = { workspaceId: "x", worktreeKey: "main" };
    const known = memoryOf(tabs);
    const localChanged = vi.fn();
    const leave = runDocumentLoop(document, X.repoRoot, { memory: () => known, localChanged });

    noteLayoutRemoval({ type: "CLOSE_TAB", tabId: "one" }, "x", state(["one", "two"]), state(["two"]));
    expect(localChanged).toHaveBeenCalledTimes(1);
    expect(idsOf(getLayoutMemory(document)!.memory.mine)).toEqual(["two"]);
    leave();
    const { memory } = getLayoutMemory(document)!;
    expect([idsOf(memory.mine), idsOf(memory.seen!)]).toEqual([["two"], ["one", "two"]]);
  });
});

describe("a browser tab changed in a worktree that is not shown", () => {
  const moved: WorkspaceAction = { type: "UPDATE_BROWSER_TAB", tabId: "one", updates: { url: "https://moved.test/", label: "moved" } };
  const added: WorkspaceAction = {
    type: "ADD_TAB_WITH_SESSION", targetWorktreePath: FEATURE, activate: false,
    tab: { id: "added", kind: "browser", label: "added", browserId: "b-added", url: "https://added.test/", worktreePath: FEATURE },
  };
  const changes: [name: string, actions: WorkspaceAction[], result: SharedTab[]][] = [
    ["the address it was brought to", [moved], [{ ...web("one", "moved"), content: { paneKind: "browser", url: "https://moved.test/" } }, web("two")]],
    ["a tab that was added", [added], [web("one"), web("two"), web("added")]],
    ["no tab that was added and closed again", [added, { type: "CLOSE_TAB", tabId: "added" }], [web("one"), web("two")]],
  ];
  for (const restarts of [false, true]) {
    it.each(changes)(`publishes %s${restarts ? " after a restart" : ""}`, async (_name, actions, result) => {
      owner.write([web("a")]);
      let app = await start(null);
      const { worktreeKey } = await showFeature(app);
      app.act({ type: "SELECT_WORKTREE", path: X.repoRoot });
      await advance();
      app.act(...actions);
      if (restarts) {
        const saved = app.save();
        app.quit();
        app = await restart(saved);
      }
      app.act({ type: "SELECT_WORKTREE", path: FEATURE });
      await advance();
      expect(owner.doc("x", worktreeKey).tabs).toEqual(result);
      app.quit();
    });
  }

  it("asks for a save, but not for what no document holds", async () => {
    owner.write([web("a")]);
    const app = await start(null);
    await showFeature(app);
    app.act({ type: "SELECT_WORKTREE", path: X.repoRoot });
    await advance();
    const saves = vi.fn();
    setLayoutSaver(saves);
    app.act({ type: "UPDATE_BROWSER_TAB", tabId: "one", updates: { loading: true } });
    expect(saves).not.toHaveBeenCalled();
    app.act(moved);
    expect(saves.mock.calls).toEqual([["x"]]);
    app.quit();
  });
});

/** A memory in which the document, the last read and the edits' base agree on `tabs`. */
const memoryOf = (tabs: SharedTab[], revision = 1): LayoutMemory => ({
  known: { workspaceId: "x", worktreeKey: "main", revision, tabs }, seen: tabs, unanswered: [], mine: tabs,
  doubted: new Set(), named: new Set(), unshown: [], daemonEpoch: null,
});

describe("saving what tells the unsent edits", () => {
  it("keeps the replaced names and both orders in one record and reads them back from it", async () => {
    owner.write([web("a"), web("b"), web("c")]);
    const app = await start(null);
    app.act({ type: "RENAME_TAB", tabId: "a", label: "mine" });
    await advance();
    expect(owner.doc().revision).toBe(2);
    // Reads arrive from here on, puts do not.
    native.layoutPut.mockRejectedValue(Object.assign(new Error("offline"), { code: "HOST_UNAVAILABLE" }));
    app.act({
      type: "ADD_TAB_WITH_SESSION", activate: false,
      tab: { id: "new", kind: "browser", label: "new", browserId: "b-new", url: "https://new.test/", worktreePath: X.repoRoot },
    });
    await advance();
    act(() => owner.write([web("a", "mine"), web("b"), web("c", "renamed there")]));
    await advance();
    app.act({ type: "CLOSE_TAB", tabId: "b" });
    await advance();
    const known = () => {
      const { replaced, order, seenOrder } = getLayoutMemory({ workspaceId: "x", worktreeKey: "main" })!.memory;
      return { replaced, order, seenOrder };
    };
    const before = known();
    expect(before).toEqual({
      replaced: [["a", "label", "a"], ["c", "label", "c"]], order: ["a", "b", "c", "new"], seenOrder: ["a", "b", "c", "new"],
    });
    const saved = app.save();
    app.quit();
    expect(saved.workspaces.x.layoutMemory).toMatchObject({ main: before });

    clearWorkspaceSnapshot();
    recallLayoutRecords(saved);
    expect(known()).toEqual(before);
  });

  it("reads every record of tabs that moved, left or were not restored back from the file", () => {
    const document = { workspaceId: "x", worktreeKey: "main" };
    const state: WorkspaceState = {
      workspaceId: "x", worktrees: [row(X.repoRoot)], activeWorktreePath: X.repoRoot, sessions: {}, layout: createLayoutState(),
    };
    const memory: LayoutMemory = {
      ...memoryOf([web("a"), web("b"), web("c")]), movedHere: ["b"], absent: ["c"], absentAmong: ["c", "a", "b"],
      parted: [{ before: web("gone"), now: web("gone", "renamed"), isEdited: true }],
    };
    runDocumentLoop(document, X.repoRoot, { memory: () => memory, localChanged: () => {} })();
    const saved = JSON.parse(JSON.stringify(
      withLayoutRecords(serializeWorkspaceState("x", X.repoRoot, state, null, X), "x", captureLayoutRecords("x", state)),
    )) as PersistedWorkspaceSession;

    clearWorkspaceSnapshot();
    recallLayoutRecords(saved);
    const { movedHere, absent, absentAmong, parted } = getLayoutMemory(document)!.memory;
    expect({ movedHere, absent, absentAmong, parted }).toEqual({
      movedHere: memory.movedHere, absent: memory.absent, absentAmong: memory.absentAmong, parted: memory.parted,
    });
  });

  it("asks for a save when a put is sent and when it is answered", async () => {
    owner.write([web("a")]);
    const app = await start(null);
    const saves = vi.fn();
    setLayoutSaver(saves);
    let answer!: () => void;
    const put = native.layoutPut.getMockImplementation()!;
    native.layoutPut.mockImplementationOnce(async (...args: unknown[]) => {
      await new Promise<void>((resolve) => { answer = resolve; });
      return put(...args);
    });
    app.act({ type: "RENAME_TAB", tabId: "a", label: "mine" });
    expect(saves.mock.calls).toEqual([["x", true]]);
    saves.mockClear();
    await advance(400);
    expect(saves.mock.calls).toEqual([["x"]]);
    expect(getLayoutMemory({ workspaceId: "x", worktreeKey: "main" })!.memory.unanswered).toHaveLength(1);
    await act(async () => { answer(); await vi.advanceTimersByTimeAsync(0); });
    expect(saves.mock.calls).toEqual([["x"], ["x"]]);
    app.quit();
  });

  it("asks for one more save once the loop has read the layout that was saved", async () => {
    const file = (fileRelPath: string): SharedTab =>
      ({ id: "file", kind: "file", label: "File", pinned: false, paneTree: null, content: { paneKind: "file", fileRelPath } });
    owner.write([file("one.md")]);
    const app = await start(null);
    const saves = vi.fn();
    setLayoutSaver(saves);
    const open = (path: string): WorkspaceAction => ({ type: "UPDATE_FILE_TAB", tabId: "file", line: null, col: null, path: `${X.repoRoot}/${path}` });
    const thereAndBack = async (isSaved: boolean) => {
      // Saved in the step of the change, which only the loop can read, once the window has rendered.
      app.act(open("two.md"), ...(isSaved ? [() => app.save()] : []));
      app.act(open("one.md"));
      await advance(400);
    };
    await thereAndBack(false);
    expect(saves).not.toHaveBeenCalled();
    await thereAndBack(true);
    expect(saves.mock.calls).toEqual([["x"]]);
    expect(owner.puts).toEqual([]);
    app.quit();
  });

  it("keeps the daemon the document came from", async () => {
    owner.write([web("a")]);
    const app = await start(null, { enabled: false });
    // A pane the first document lacks: the owner's list is read before it is published.
    app.act({
      type: "ADD_TAB_WITH_SESSION", tab: { id: "left", label: "left", sessionId: "local" },
      session: {
        id: "local", workspaceId: "x", cwd: X.repoRoot, worktree: null, backendSessionId: "s-left", lifecycle: "working", processState: "running",
      },
    });
    app.show({ enabled: true });
    await advance();
    expect(idsOf(owner.doc().tabs)).toEqual(expect.arrayContaining(["a", "left"]));
    const saved = app.save();
    expect(saved.workspaces.x.layoutMemory).toMatchObject({ main: { daemonEpoch: "7", worktreePath: X.repoRoot } });
    app.quit();
  });

  it("counts a memory that changed as a change of the session file", () => {
    const state: WorkspaceState = {
      workspaceId: "x", worktrees: [row(X.repoRoot)], activeWorktreePath: X.repoRoot, sessions: {}, layout: createLayoutState(),
    };
    const session = serializeWorkspaceState("x", X.repoRoot, state, null, X);
    const fingerprintWith = (tabs: SharedTab[]) => {
      clearWorkspaceSnapshot();
      const leave = runDocumentLoop({ workspaceId: "x", worktreeKey: "main" }, X.repoRoot, { memory: () => memoryOf(tabs), localChanged: () => {} });
      leave();
      return persistedSessionFingerprint(withLayoutRecords(session, "x", captureLayoutRecords("x", state)));
    };
    expect(fingerprintWith([web("a")])).toBe(fingerprintWith([web("a")]));
    expect(fingerprintWith([web("a")])).not.toBe(fingerprintWith([web("a", "renamed")]));
    expect(fingerprintWith([web("a")])).not.toBe(persistedSessionFingerprint(session));
  });

  it("takes in a put answered after the stop, but not once another loop took over", () => {
    const document = { workspaceId: "x", worktreeKey: "main" };
    let known = memoryOf([web("a")]);
    const stopped = { memory: () => known, localChanged: () => {} };
    runDocumentLoop(document, X.repoRoot, stopped)();
    known = memoryOf([web("a")], 2);
    takeLateAnswer(document, stopped);
    expect(getLayoutMemory(document)!.memory.known!.revision).toBe(2);

    const next = { memory: () => memoryOf([web("a")], 5), localChanged: () => {} };
    const leave = runDocumentLoop(document, X.repoRoot, next);
    known = memoryOf([web("a")], 3);
    takeLateAnswer(document, stopped);
    leave();
    takeLateAnswer(document, stopped);
    expect(getLayoutMemory(document)!.memory.known!.revision).toBe(5);
  });

  it.each([1, 2])("takes in a put answered after %i fast switches to another project and back", async (switches) => {
    owner.write([web("a"), web("b"), web("c")]);
    const before = await start(null);
    let answer!: () => void;
    const put = native.layoutPut.getMockImplementation()!;
    native.layoutPut.mockImplementationOnce(async (...args: unknown[]) => {
      const result = await put(...args);
      await new Promise<void>((resolve) => { answer = resolve; });
      return result;
    });
    before.act({ type: "ADD_TAB_WITH_SESSION", tab: { id: "n", kind: "browser", label: "n", browserId: "b-n", url: "https://n.test/" } });
    await advance(400);
    before.show({ project: Y });
    for (let more = 1; more < switches; more += 1) {
      before.show({ project: X });
      before.show({ project: Y });
    }
    await act(async () => { answer(); await vi.advanceTimersByTimeAsync(0); });
    const saved = before.save(getWorkspaceSnapshot("x")!);
    before.quit();
    // Another device closed c and the tab opened here.
    owner.write([web("a"), web("b")]);

    const after = await restart(saved);
    expect(idsOf(owner.doc().tabs)).toEqual(["a", "b"]);
    expect(after.tabs()).toEqual(["a", "b"]);
    after.quit();
  });

  it("leaves out a worktree that is gone, but not for good", async () => {
    owner.write([web("a")]);
    const app = await start(null);
    const { worktreeKey } = await showFeature(app);
    app.act({ type: "SELECT_WORKTREE", path: X.repoRoot });
    await advance();
    const savedKeys = () => Object.keys(app.save().workspaces.x.layoutMemory as object).sort();
    expect(savedKeys()).toEqual(expect.arrayContaining(["main", worktreeKey]));
    app.act({ type: "SET_WORKTREES", worktrees: [row(X.repoRoot)] });
    expect(savedKeys()).toEqual(["main"]);
    app.act({ type: "SET_WORKTREES", worktrees: [row(X.repoRoot), row(FEATURE)] });
    expect(savedKeys()).toEqual(expect.arrayContaining(["main", worktreeKey]));
    app.quit();
  });

  it("keeps the unsent close of a worktree that one listing left out, over a restart", async () => {
    owner.write([web("a")]);
    const before = await start(null);
    const { worktreeKey } = await showFeature(before);
    owner.online = false;
    before.act({ type: "CLOSE_TAB", tabId: "one" });
    await advance(400);
    before.act({ type: "SELECT_WORKTREE", path: X.repoRoot }, { type: "SET_WORKTREES", worktrees: [row(X.repoRoot)] });
    const saved = before.save();
    before.quit();

    const after = await restart(saved);
    after.act({ type: "ADD_WORKTREES", worktrees: [row(FEATURE)] }, { type: "SELECT_WORKTREE", path: FEATURE });
    await advance();
    expect(idsOf(owner.doc("x", worktreeKey).tabs)).toEqual(["two"]);
    after.quit();
  });

  it("does not let an answer after a stop replace a newer document", async () => {
    owner.write([web("a")]);
    const app = await start(null);
    let answer!: (value: unknown) => void;
    native.layoutPut.mockImplementationOnce(() => new Promise((resolve) => { answer = resolve; }));
    app.act({ type: "RENAME_TAB", tabId: "a", label: "mine" });
    await advance(400);
    app.show({ project: Y });
    await advance();
    owner.write([web("a"), web("b")]);
    owner.write([web("a"), web("b"), web("c")]);
    app.show({ project: X });
    await advance();
    const { revision } = publishedFor("x", "main")!;
    expect(revision).toBeGreaterThanOrEqual(3);
    await act(async () => {
      answer({ conflict: false, layout: { workspaceId: "x", worktreeKey: "main", revision: 2, tabs: [web("a", "mine")] } });
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(publishedFor("x", "main")!.revision).toBe(revision);
    expect(getLayoutMemory({ workspaceId: "x", worktreeKey: "main" })!.memory.known!.revision).toBe(revision);
    app.quit();
  });
});

describe("a saved session whose layout memory is missing or damaged", () => {
  const memory = (saved: PersistedWorkspaceSession) => saved.workspaces.x.layoutMemory as Record<string, Record<string, unknown>>;
  const damages: [name: string, damage: (saved: PersistedWorkspaceSession) => void][] = [
    ["is missing, as in a file of an older version", (saved) => { delete saved.workspaces.x.layoutMemory; }],
    ["is no object", (saved) => { saved.workspaces.x.layoutMemory = "gone"; }],
    ["has a null record", (saved) => { saved.workspaces.x.layoutMemory = { main: null }; }],
    ["has no known document", (saved) => { delete memory(saved).main.known; }],
    ["has a document without tabs", (saved) => { memory(saved).main.known = { workspaceId: "x", revision: 1 }; }],
    ["has a broken tab in seen", (saved) => { memory(saved).main.seen = [{ id: 7 }]; }],
    ["has no last read", (saved) => { delete memory(saved).main.mine; }],
    ["has a null unanswered put", (saved) => { memory(saved).main.unanswered = [null]; }],
    ["has an unanswered put without a revision", (saved) => { memory(saved).main.unanswered = [{ tabs: "[]", mine: [] }]; }],
    ["has a set that is no list", (saved) => { memory(saved).main.doubted = {}; }],
    ["has a broken unshown tab", (saved) => { memory(saved).main.unshown = [{ index: -1, tab: board }]; }],
    ["has no daemon epoch", (saved) => { delete memory(saved).main.daemonEpoch; }],
  ];

  async function closedOffline(damage: (saved: PersistedWorkspaceSession) => void) {
    const before = await offlineWith([web("a"), web("b"), web("c")]);
    before.act({ type: "CLOSE_TAB", tabId: "a" });
    await advance(400);
    const saved = before.save();
    before.quit();
    expect(memory(saved).main).toBeDefined();
    damage(saved);
    vi.spyOn(console, "warn").mockImplementation(() => {});
    return saved;
  }

  it.each(damages)("closes nothing and follows the last shared document when it %s", async (_name, damage) => {
    const saved = await closedOffline(damage);
    // The other device closed b and opened one; that a was closed here is not known any more.
    owner.write([web("a"), web("c"), web("new")]);
    const puts = owner.puts.length;
    const after = await restart(saved);
    expect(owner.puts).toHaveLength(puts);
    expect(idsOf(owner.doc().tabs)).toEqual(["a", "c", "new"]);
    expect([...after.tabs()].sort()).toEqual(["a", "c", "new"]);
    after.quit();
  });

  it.each([["without", {}], ["with", { opened: ["b"] }]])("counts a saved unanswered put %s a field this build does not know", async (_name, extra) => {
    owner.write([web("a"), web("b")]);
    const before = await start(null);
    owner.nextPut = "lose the answer";
    before.act({ type: "RENAME_TAB", tabId: "b", label: "mine" });
    await advance(400);
    before.act({ type: "CLOSE_TAB", tabId: "a" });
    const saved = before.save();
    before.quit();
    const [sent, ...others] = memory(saved).main.unanswered as object[];
    expect(others).toEqual([]);
    Object.assign(sent, extra);

    const after = await restart(saved);
    expect(owner.doc().tabs).toEqual([web("b", "mine")]);
    after.quit();
  });

  it("does not follow the memory of a closed window instead", async () => {
    owner.write([web("a"), web("z")]);
    const main = await start(null);
    const saved = main.save();
    main.quit();
    delete saved.workspaces.x.layoutMemory;
    owner.write([web("a")]);
    const second = await start(null);
    const closed = second.save();
    second.quit();
    clearWorkspaceSnapshot();
    await readSavedWorkspace("x", closed);
    expect(getLayoutMemory({ workspaceId: "x", worktreeKey: "main" })).toBeNull();

    const after = await start(saved);
    expect(idsOf(owner.doc().tabs)).toEqual(["a"]);
    expect(after.tabs()).toEqual(["a"]);
    after.quit();
  });

  it("keeps what this window knows over an older record of the file", () => {
    const document = { workspaceId: "x", worktreeKey: "main" };
    const file = (revision: number): PersistedWorkspaceSession => {
      clearWorkspaceSnapshot();
      runDocumentLoop(document, X.repoRoot, { memory: () => memoryOf([web("a")], revision), localChanged: () => {} })();
      const state: WorkspaceState = {
        workspaceId: "x", worktrees: [row(X.repoRoot)], activeWorktreePath: X.repoRoot, sessions: {}, layout: createLayoutState(),
      };
      return wire(withLayoutRecords(serializeWorkspaceState("x", X.repoRoot, state, null, X), "x", captureLayoutRecords("x", state)));
    };
    const old = file(3);
    file(4);
    recallLayoutRecords(old);
    expect(getLayoutMemory(document)).toMatchObject({ memory: { known: { revision: 4 } }, isRecalled: false });
    clearWorkspaceSnapshot();
    recallLayoutRecords(old);
    expect(getLayoutMemory(document)).toMatchObject({ memory: { known: { revision: 3 } }, isRecalled: true });
  });
});
