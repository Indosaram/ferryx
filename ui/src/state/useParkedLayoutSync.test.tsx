import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const native = vi.hoisted(() => ({
  invoke: vi.fn(),
  /** The windows' event handlers by event name. */
  listeners: new Map<string, Set<(event: { payload: unknown }) => void>>(),
}));

// Only the native boundary is replaced: the store, the hooks, the loops and the paired adapter are real.
vi.mock("@tauri-apps/api/core", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/core")>()),
  isTauri: () => true,
  invoke: native.invoke,
}));
vi.mock("@tauri-apps/api/event", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/event")>()),
  listen: async (name: string, handler: (event: { payload: unknown }) => void) => {
    const handlers = native.listeners.get(name) ?? new Set<(event: { payload: unknown }) => void>();
    native.listeners.set(name, handlers.add(handler));
    return () => { handlers.delete(handler); };
  },
}));
// In a browser every window has its own copy of this, on its own global.
vi.mock("./hmrWorkspaceState", () => {
  const states = new Map<string, unknown>();
  return {
    getHmrWorkspaceState: (workspaceId: string) => states.get(workspaceId) ?? null,
    setHmrWorkspaceState: (workspaceId: string, state: unknown) => { states.set(workspaceId, state); },
    clearHmrWorkspaceState: (workspaceId?: string) => {
      if (workspaceId === undefined) states.clear();
      else states.delete(workspaceId);
    },
  };
});

import { notePaneContinuitySupport, resetPaneContinuitySupport } from "../lib/paneContinuity";
import type { PairedHostOperationRequest } from "../lib/pairedDaemonProject";
import { followUnattachedPanes } from "../lib/pairedPaneRebind";
import { resetPairedSessionOwnersForTest } from "../lib/pairedSessionOwners";
import { serializeWorkspaceState } from "../lib/sessionPersistence";
import type { PersistedWorkspaceSession, RegisteredProject, TerminalSession, Worktree } from "../lib/types";
import { moveClosedWindowPanes } from "./closedWindow";
import { clearHmrWorkspaceState } from "./hmrWorkspaceState";
import { createLayoutState } from "./layout";
import { captureLayoutRecords, setLayoutSaver, withLayoutRecords } from "./layoutMemories";
import * as layoutDocument from "./layoutDocument";
import { applySharedLayout, worktreePathDigest, type SharedPane, type SharedTab } from "./layoutSync";
import { remoteHostKey, remoteHostStore } from "./remoteHostStore";
import { useLayoutSync, usePairedLayoutAdapter } from "./useLayoutSync";
import { useParkedLayoutSync } from "./useParkedLayoutSync";
import { createOwnedWorkspaceAccess } from "./workspaceOwnerAccess";
import { preloadWorkspaceSnapshots, resetWorkspaceRestore, useWorkspaceRestore } from "./workspaceRestore";
import { clearWorkspaceSnapshot, getWorkspaceSnapshot, setWorkspaceSnapshot } from "./workspaceSnapshotCache";
import {
  createInitialState, resetLocalRecoveryForTests, setLocalRecoveryPersistence, useWorkspaceStore, wakeLocalSessionRecovery, workspaceReducer,
  type WorkspaceAction, type WorkspaceState,
} from "./workspaceStore";

/** The id a project has at its owner: the name of its folder. */
const idOf = (repoRoot: string) => repoRoot.split("/").at(-1)!;
const row = (path: string, slug?: string): Worktree => ({
  path, head: "", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null,
  ...(slug ? { identity: { wsId: path.split("/").at(-2)!, slug } } : {}),
});
const featureOf = (repoRoot: string, slug = "feat") => `${repoRoot}/.ferryx-worktrees/${idOf(repoRoot)}/${slug}`;
const rowsOf = (repoRoot: string) => [row(repoRoot), row(featureOf(repoRoot), "feat")];

const X: RegisteredProject = { workspaceId: "x", repoRoot: "/repo/x" };
const Y: RegisteredProject = { workspaceId: "y", repoRoot: "/repo/y" };
const X_FEATURE = featureOf(X.repoRoot);
const Y_FEATURE = featureOf(Y.repoRoot);

const RELAY = "https://relay.example";
const HOST_A = remoteHostKey(RELAY, "machine-a");
const HOST_B = remoteHostKey(RELAY, "machine-b");
const paired = (hostId: string, name: string, digit: string): RegisteredProject => ({
  workspaceId: `daemon:${digit.repeat(64)}`, repoRoot: `/srv/${name}`, remoteWorkspaceId: name,
  target: { kind: "pairedDaemon", hostId },
});
const P = paired(HOST_A, "p", "a");
const Q = paired(HOST_B, "q", "b");
const P_FEATURE = featureOf(P.repoRoot);

const web = (id: string, label = id): SharedTab =>
  ({ id, kind: "browser", label, pinned: false, paneTree: null, content: { paneKind: "browser", url: `https://${id}.test/` } });
const leaf = (leafId: string, backendSessionId: string): SharedPane => ({ type: "leaf", leafId, backendSessionId });
const terminal = (id: string, paneTree: SharedPane = leaf(`leaf-${id}`, `s-${id}`)): SharedTab =>
  ({ id, kind: "terminal", label: id, pinned: false, paneTree });
const wire = <Value,>(value: Value): Value => JSON.parse(JSON.stringify(value)) as Value;
const idsOf = (tabs: readonly { id: string }[]) => tabs.map((tab) => tab.id);

function emit(name: string, payload: unknown): void {
  for (const handler of [...native.listeners.get(name) ?? []]) handler({ payload });
}

/** A promise a test settles when it wants to. */
function gate() {
  let open!: () => void;
  const opened = new Promise<void>((resolve) => { open = resolve; });
  return { open, opened };
}

const sessionsIn = (tabs: readonly SharedTab[]) => [...JSON.stringify(tabs).matchAll(/"backendSessionId":"([^"]+)"/g)].map(([, id]) => id);
/** The tab the daemon gives a session that no window placed. */
const ownerTab = (sessionId: string): SharedTab => ({ ...terminal(`tab:owner-${sessionId}`, leaf(`pane:owner-${sessionId}`, sessionId)), label: "Terminal" });
const isOwnerTab = (tab: SharedTab) => tab.id.startsWith("tab:owner-");

type Doc = { workspaceId: string; worktreeKey: string; revision: number; startId?: string; tabs: SharedTab[] };

/** Every read of a document in flight, over all machines. */
let reading = 0;
let mostReading = 0;

/** A daemon that keeps documents: the one of this computer, or one paired with it. */
function machine(hostId: string | null) {
  const documents = new Map<string, Doc>();
  const polls = new Set<() => void>();
  const keyOf = (workspaceId: string, worktreeKey: string) => `${workspaceId}/${worktreeKey}`;
  let readingHere = 0;
  let starts = 0;
  const owner = {
    online: true,
    /** Whether it tells that a document changed. */
    announces: true,
    epoch: "7",
    /** Whether it marks each start of a document; an older one does not. */
    marksStarts: true,
    /** What a paired one says it can do. */
    capabilities: ["terminalCreateV1", "layoutSyncV1", "paneContinuityV1"],
    /** How many documents it keeps; the one written longest ago goes first. */
    capacity: Infinity,
    /** Those no document names; it lists the others too. */
    sessions: [] as string[],
    isListComplete: true,
    /** The projects that were removed here; no window can write a document of one. */
    removed: new Set<string>(),
    /** Reads and answers to puts wait for these. */
    holdReads: null as Promise<void> | null,
    holdAnswers: null as Promise<void> | null,
    /** Every read that asked for whatever document there is, which each pass and each new loop does once. */
    reads: [] as string[],
    puts: [] as string[],
    mostReading: 0,
    documents,
    /** Every session with the worktree it runs in. */
    listed: () => new Map<string, string>([
      ...owner.sessions.map((id) => [id, "main"] as const),
      ...[...documents.values()].flatMap(({ worktreeKey, tabs }) =>
        sessionsIn(tabs).map((id) => [id, worktreeKey] as const)),
    ]),
    doc: (workspaceId: string, worktreeKey: string) => documents.get(keyOf(workspaceId, worktreeKey)),
    ids: (workspaceId: string, worktreeKey: string) => idsOf(documents.get(keyOf(workspaceId, worktreeKey))?.tabs ?? []),
    announce(change: { workspaceId: string | null; worktreeKey?: string; revision?: number }) {
      const payload = { worktreeKey: null, revision: null, ...change };
      if (hostId) emit("paired_workspace_layout_changed", { ...payload, hostId });
      else emit("workspace_layout_changed", payload);
    },
    /** Another device writes. */
    write(tabs: SharedTab[], workspaceId: string, worktreeKey: string) {
      const key = keyOf(workspaceId, worktreeKey);
      const last = documents.get(key);
      const revision = (last?.revision ?? 0) + 1;
      const startId = last ? last.startId : owner.marksStarts ? `start-${starts += 1}` : undefined;
      documents.delete(key);
      documents.set(key, { workspaceId, worktreeKey, revision, ...(startId ? { startId } : {}), tabs: wire(tabs) });
      const evicted = documents.size > owner.capacity ? [...documents.values()][0] : null;
      if (evicted) documents.delete(keyOf(evicted.workspaceId, evicted.worktreeKey));
      for (const wake of [...polls]) wake();
      if (!owner.announces) return;
      owner.announce({ workspaceId, worktreeKey, revision });
      if (evicted) owner.announce({ ...evicted, revision: 0 });
    },
  };
  const reached = () => {
    if (!owner.online) throw Object.assign(new Error("offline"), { code: "HOST_UNAVAILABLE" });
  };
  const get = async (workspaceId: string, worktreeKey: string, after: number | undefined): Promise<Doc> => {
    const read = () => documents.get(keyOf(workspaceId, worktreeKey)) ?? { workspaceId, worktreeKey, revision: 0, tabs: [] };
    reached();
    if (after === undefined) {
      owner.reads.push(keyOf(workspaceId, worktreeKey));
      readingHere += 1;
      reading += 1;
      owner.mostReading = Math.max(owner.mostReading, readingHere);
      mostReading = Math.max(mostReading, reading);
      try {
        await (owner.holdReads ?? Promise.resolve());
      } finally {
        readingHere -= 1;
        reading -= 1;
      }
    }
    const { startId } = read();
    while (after !== undefined && read().revision === after && read().startId === startId) await new Promise<void>((resolve) => { polls.add(resolve); });
    reached();
    return wire(read());
  };
  const put = async (workspaceId: string, worktreeKey: string, baseRevision: number, tabs: SharedTab[], baseStartId?: string) => {
    reached();
    if (owner.removed.has(workspaceId)) throw Object.assign(new Error("removed"), { code: "MACHINE_SERVICE_UNAVAILABLE" });
    const current = documents.get(keyOf(workspaceId, worktreeKey));
    if ((current?.revision ?? 0) !== baseRevision || (owner.marksStarts && baseStartId && current?.startId !== baseStartId)) {
      return { conflict: true, layout: wire(current ?? { workspaceId, worktreeKey, revision: 0, tabs: [] }) };
    }
    owner.puts.push(keyOf(workspaceId, worktreeKey));
    // As the daemon does: a pane that a window placed needs no tab of the owner's in another worktree.
    const placed = new Set(sessionsIn(tabs.filter((tab) => !isOwnerTab(tab))));
    const others = [...documents.values()].filter((doc) => doc.workspaceId === workspaceId && doc.worktreeKey !== worktreeKey);
    const placedThere = new Set(others.flatMap((doc) => sessionsIn(doc.tabs.filter((tab) => !isOwnerTab(tab)))));
    const without = (all: SharedTab[], gone: Set<string>) => all.filter((tab) => !isOwnerTab(tab) || !sessionsIn([tab]).some((id) => gone.has(id)));
    owner.write(without(tabs, placedThere), workspaceId, worktreeKey);
    for (const doc of others) {
      const kept = without(doc.tabs, placed);
      if (kept.length < doc.tabs.length) owner.write(kept, workspaceId, doc.worktreeKey);
    }
    const layout = wire(documents.get(keyOf(workspaceId, worktreeKey)));
    await owner.holdAnswers;
    reached();
    return { conflict: false, layout };
  };
  return Object.assign(owner, { get, put });
}

type Machine = ReturnType<typeof machine>;
let local: Machine;
let hosts: Record<string, Machine>;
/** Every native command a window sent. */
let commands: string[];
let savedFile: PersistedWorkspaceSession | null;
/** Set while the saved session cannot be read, or its read waits. */
let holdFile: (() => Promise<void>) | null;

function answerPaired(host: Machine, machineId: string, { operation }: PairedHostOperationRequest): Promise<{ kind: string; data: unknown }> | { kind: string; data: unknown } {
  if (!host.online) throw new Error("connection lost");
  switch (operation.kind) {
    case "capabilities":
      return { kind: "capabilities", data: {
        apiVersion: 1, machineId, daemonEpoch: host.epoch, platform: "linux", accessScope: "machine", permission: "control",
        capabilities: host.capabilities,
        limits: { directoryEntries: 1000, terminalSessions: 64 },
      } };
    case "sessions":
      return { kind: "sessions", data: {
        revision: "1", completeness: host.isListComplete ? "complete" : "partial", unavailableWorkspaceIds: [],
        sessions: [...host.listed()].map(([sessionId, worktreeKey]) => ({
          target: { machineId, daemonEpoch: host.epoch, sessionId }, workspaceId: operation.workspaceId ?? "p", worktree: null,
          cwd: worktreeKey === "main" ? P.repoRoot : P_FEATURE, cols: 120, rows: 36, running: true, providerSession: null, startSequence: "0", endSequence: "0",
        })),
      } };
    case "session":
      return { kind: "session", data: { status: "expired", target: { machineId, daemonEpoch: host.epoch, sessionId: operation.sessionId } } };
    case "layoutGet":
      return host.get(operation.workspaceId, operation.worktreeKey ?? "", operation.afterRevision).then((data) => ({ kind: "layout", data }));
    case "layoutPut":
      return host.put(operation.workspaceId, operation.worktreeKey ?? "", operation.baseRevision, operation.tabs as SharedTab[], operation.baseStartId)
        .then(({ conflict, layout }) => ({ kind: conflict ? "layoutConflict" : "layout", data: layout }));
    default:
      throw new Error(`unexpected operation ${operation.kind}`);
  }
}

async function answer(command: string, args: Record<string, unknown> = {}): Promise<unknown> {
  commands.push(command);
  const { workspaceId, worktreeKey = "", sessionId } = args as { workspaceId: string; worktreeKey?: string; sessionId: string };
  const listed = () => [...local.listed().keys()].map((id) => ({
    sessionId: id, running: true, daemonEpoch: local.epoch, worktreePath: null, workspaceId: "x",
  }));
  switch (command) {
    case "cmd_layout_get": return local.get(workspaceId, worktreeKey, args.afterRevision as number | undefined);
    case "cmd_layout_put": return local.put(workspaceId, worktreeKey, args.baseRevision as number, args.tabs as SharedTab[], args.baseStartId as string | undefined);
    case "cmd_terminal_inventory": return { completeness: "complete", sessions: listed() };
    case "cmd_terminal_list": return listed();
    case "cmd_terminal_describe": return { sessionId, running: true, cwd: "/described", daemonEpoch: local.epoch };
    case "cmd_session_load": {
      await holdFile?.();
      return savedFile;
    }
    case "cmd_paired_session_owner": return sessionId.slice("daemon-session:".length);
    case "cmd_paired_terminal_reattach":
      return `daemon-session:${(args.descriptor as { target: { sessionId: string } }).target.sessionId}`;
    case "paired_host_operation": {
      const request = args.request as PairedHostOperationRequest;
      const machineId = remoteHostStore.getState().hosts[request.hostId].machineId!;
      const result = await answerPaired(hosts[request.hostId], machineId, request);
      return { hostId: request.hostId, generation: request.generation, result: wire(result) };
    }
    default: return null;
  }
}

const advance = (ms = 1_000) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });

/** What one window is made of; another set of modules is another window. */
const thisWindow = {
  captureLayoutRecords, clearHmrWorkspaceState, createOwnedWorkspaceAccess, getWorkspaceSnapshot, preloadWorkspaceSnapshots,
  useLayoutSync, usePairedLayoutAdapter, useParkedLayoutSync, useWorkspaceRestore, useWorkspaceStore, wakeLocalSessionRecovery, withLayoutRecords,
};

/** The same modules once more, as another window has them. */
async function anotherWindow(): Promise<typeof thisWindow> {
  vi.resetModules();
  const [store, sync, parked, access, restore, memories, hmr, snapshots] = await Promise.all([
    import("./workspaceStore"), import("./useLayoutSync"), import("./useParkedLayoutSync"), import("./workspaceOwnerAccess"),
    import("./workspaceRestore"), import("./layoutMemories"), import("./hmrWorkspaceState"), import("./workspaceSnapshotCache"),
  ]);
  expect(memories.captureLayoutRecords).not.toBe(captureLayoutRecords);
  return { ...store, ...sync, ...parked, ...access, ...restore, ...memories, ...hmr, ...snapshots };
}

type Shown = {
  open: RegisteredProject;
  projects: RegisteredProject[];
  listed: Record<string, Worktree[]>;
  /** Whether the project on screen could be registered, which its own loop waits for. */
  isRegistered: boolean;
};

type Start = Partial<Shown> & {
  saved?: PersistedWorkspaceSession | null;
  /** Projects that join the list only later are not read at the start. */
  known?: RegisteredProject[];
  /** The sessions the daemon runs at the start; it can also be out of reach then. */
  running?: () => { sessionId: string; daemonEpoch: string; running: boolean }[];
  /** Whether a project that is opened is restored as App does it. */
  restores?: boolean;
  /** Runs between the read of the saved session and the first render. */
  prepare?: () => void;
  modules?: typeof thisWindow;
};

/** A window of the app, with every project but the open one parked. */
async function openWindow({ saved = null, known, running = () => [], restores = false, prepare, modules = thisWindow, ...start }: Start = {}) {
  const projects = start.projects ?? [X, Y];
  const initial: Shown = {
    open: X, projects, isRegistered: true,
    listed: Object.fromEntries([...projects, Y, P, Q].map((project) => [project.workspaceId, rowsOf(project.repoRoot)])),
    ...start,
  };
  await modules.preloadWorkspaceSnapshots((known ?? projects).map((project) => project.workspaceId), saved, async () => running(), async () => null);
  prepare?.();
  let renders = 0;
  const view = renderHook((shown: Shown) => {
    renders += 1;
    const store = modules.useWorkspaceStore({
      workspaceId: shown.open.workspaceId, initialWorktrees: shown.listed[shown.open.workspaceId] ?? rowsOf(shown.open.repoRoot),
      // As App, which reads what changes often where it draws it.
      subscription: "structure",
    });
    const live = () => store.activity.getState();
    const accessTo = (workspaceId: string) => modules.createOwnedWorkspaceAccess(workspaceId, {
      isMounted: () => live().workspaceId === workspaceId, getState: live, dispatch: store.dispatchWorkspaceAction,
    });
    const { restoreWorkspace } = store;
    modules.useWorkspaceRestore({
      workspaceId: shown.open.workspaceId, recoveredFromHmr: false, enabled: restores && shown.isRegistered, restoreWorkspace,
      reconcileLocalSessions: () => modules.wakeLocalSessionRecovery(shown.open.workspaceId),
    });
    const adapter = modules.usePairedLayoutAdapter(shown.open);
    modules.useLayoutSync({
      project: shown.open, projects: shown.projects, state: store.state, dispatch: store.dispatchWorkspaceAction,
      enabled: shown.isRegistered, adapter,
      getState: () => (live().workspaceId === store.state.workspaceId ? live() : store.state),
    });
    modules.useParkedLayoutSync({
      projects: shown.projects, openWorkspaceId: shown.open.workspaceId, isOpenRegistered: shown.isRegistered, state: store.state, listedWorktrees: shown.listed,
      getState: (workspaceId) => accessTo(workspaceId).getState(),
      dispatch: (workspaceId, action) => accessTo(workspaceId).dispatch(action),
      enabled: true,
    });
    return { store, accessTo };
  }, { initialProps: initial });
  let shown = initial;
  const stateOf = (workspaceId: string) => view.result.current.accessTo(workspaceId).getState();
  const layoutAt = (workspaceId: string, path: string) => {
    const state = stateOf(workspaceId);
    return state?.activeWorktreePath === path ? state.layout : state?.worktreeLayouts?.[path];
  };
  const window = {
    stateOf,
    state: () => view.result.current.store.activity.getState(),
    layoutAt,
    renders: () => renders,
    /** Tabs in the order they are shown. */
    tabs: (workspaceId: string, path: string) => Object.values(layoutAt(workspaceId, path)?.tabGroups ?? {}).flatMap((group) => group.tabIds),
    labels: (workspaceId: string, path: string) => layoutAt(workspaceId, path)?.tabs.map((tab) => tab.label),
    /** The owner's session of every pane of a layout. */
    sessionsAt(workspaceId: string, path: string): (string | null | undefined)[] {
      const sessions = stateOf(workspaceId)?.sessions ?? {};
      return Object.values(layoutAt(workspaceId, path)?.layoutsByTabId ?? {})
        .flatMap((tab) => Object.values(tab.sessionIdsByLeafId)).filter(Boolean)
        .map((id) => sessions[id as string]?.backendSessionId);
    },
    /** A person or a tool acts on any project. */
    dispatch: (workspaceId: string, ...actions: WorkspaceAction[]) => act(() => {
      for (const action of actions) view.result.current.accessTo(workspaceId).dispatch(action);
    }),
    openWorktree: (path: string) => act(() => view.result.current.store.dispatchWorkspaceAction({ type: "SELECT_WORKTREE", path })),
    show(next: Partial<Shown>) {
      shown = { ...shown, ...next };
      act(() => view.rerender(shown));
    },
    /** What App writes when every project with a state is saved now. */
    save(): PersistedWorkspaceSession {
      let file: PersistedWorkspaceSession | null = null;
      for (const project of shown.projects) {
        const state = stateOf(project.workspaceId);
        if (!state) continue;
        const records = modules.captureLayoutRecords(project.workspaceId, state);
        file = wire(modules.withLayoutRecords(
          serializeWorkspaceState(project.workspaceId, project.repoRoot, state, file, project), project.workspaceId, records,
        ));
      }
      return { ...file!, activeWorkspaceId: shown.open.workspaceId };
    },
    quit: () => {
      view.unmount();
      forgetProcess();
    },
  };
  await advance();
  return window;
}

function forgetProcess(): void {
  clearHmrWorkspaceState();
  clearWorkspaceSnapshot();
  resetWorkspaceRestore();
  layoutDocument.forgetAdoptedOwners(() => true);
}

const layoutOf = (tabs: SharedTab[], repoRoot = "/repo", ofSession = (backendSessionId: string) => `local-${backendSessionId}`) => applySharedLayout(
  createLayoutState(), { workspaceId: "ws", revision: 1, tabs }, ofSession, { workspaceRoot: repoRoot, workspaceId: "ws" },
).layout;

const added = (path: string, id = "added"): WorkspaceAction => ({
  type: "ADD_TAB_WITH_SESSION", targetWorktreePath: path, activate: false,
  tab: { id, kind: "browser", label: id, browserId: `b-${id}`, url: `https://${id}.test/`, worktreePath: path },
});

let saves: string[];
/** Those of `saves` that must not wait. */
let edits: string[];

beforeEach(() => {
  localStorage.clear();
  vi.useFakeTimers();
  reading = 0;
  mostReading = 0;
  commands = [];
  saves = [];
  edits = [];
  savedFile = null;
  holdFile = null;
  local = machine(null);
  // The document of the worktree on screen; without one, that window writes the first.
  local.write([], "x", "main");
  hosts = { [HOST_A]: machine(HOST_A), [HOST_B]: machine(HOST_B) };
  native.invoke.mockImplementation(answer);
  setLayoutSaver((workspaceId, isEdit) => {
    saves.push(workspaceId);
    if (isEdit) edits.push(workspaceId);
  });
  remoteHostStore.setState((state) => ({
    ...state,
    nativeStatus: "ready",
    machineFeaturesEnabled: true,
    hosts: Object.fromEntries([[HOST_A, "machine-a"], [HOST_B, "machine-b"]].map(([hostId, machineId]) => [hostId, {
      hostId, name: machineId, address: RELAY, relayOrigin: RELAY, transport: "relay" as const, machineId,
      authStatus: "paired" as const, grantScope: "machine" as const, generation: "3", online: true,
    }])),
  }));
});

afterEach(() => {
  cleanup();
  // Whatever a document names, nothing is started for it.
  expect(commands.filter((command) => command.includes("spawn"))).toEqual([]);
  forgetProcess();
  native.listeners.clear();
  setLayoutSaver(undefined);
  resetLocalRecoveryForTests();
  resetPairedSessionOwnersForTest();
  resetPaneContinuitySupport();
  vi.useRealTimers();
});

const setOnline = (hostId: string, online: boolean) => act(() => {
  hosts[hostId].online = online;
  remoteHostStore.setState((state) => ({ ...state, hosts: { ...state.hosts, [hostId]: { ...state.hosts[hostId], online } } }));
});

describe("a change made on another device", () => {
  it.each([
    ["a worktree of the open project", X, X_FEATURE, "wt:feat"],
    ["the worktree another project opens with", Y, Y.repoRoot, "main"],
    ["another worktree of another project", Y, Y_FEATURE, "wt:feat"],
    ["a worktree of a paired machine", P, P_FEATURE, "wt:feat"],
  ])("reaches %s: add, close, rename, reorder and split", async (_name, project, path, worktreeKey) => {
    const { workspaceId } = project;
    const owner = project === P ? hosts[HOST_A] : local;
    const ownerId = project.remoteWorkspaceId ?? workspaceId;
    local.write([web("m")], "x", "main");
    owner.write([web("a"), terminal("t"), web("b")], ownerId, worktreeKey);
    const app = await openWindow({ projects: [X, Y, P] });
    expect(app.tabs(workspaceId, path)).toEqual(["a", "t", "b"]);
    const { layout, activeWorktreePath } = app.state();
    const change = async (tabs: SharedTab[]) => {
      act(() => owner.write(tabs, ownerId, worktreeKey));
      await advance();
    };

    await change([web("a"), terminal("t"), web("b"), web("new")]);
    expect(app.tabs(workspaceId, path)).toEqual(["a", "t", "b", "new"]);
    await change([web("a"), terminal("t"), web("new")]);
    expect(app.tabs(workspaceId, path)).toEqual(["a", "t", "new"]);
    await change([web("a", "renamed"), terminal("t"), web("new")]);
    expect(app.labels(workspaceId, path)).toEqual(["renamed", "t", "new"]);
    await change([web("new"), web("a", "renamed"), terminal("t")]);
    expect(app.tabs(workspaceId, path)).toEqual(["new", "a", "t"]);
    await change([web("new"), web("a", "renamed"), terminal("t", {
      type: "split", direction: "horizontal", ratio: 0.5, first: leaf("leaf-t", "s-t"), second: leaf("leaf-new", "s-new"),
    })]);
    expect(app.sessionsAt(workspaceId, path)).toEqual(["s-t", "s-new"]);

    // Neither what is on screen nor the document changed through this.
    expect(app.state().layout).toBe(layout);
    expect(app.state().activeWorktreePath).toBe(activeWorktreePath);
    expect(app.state().workspaceId).toBe("x");
    expect(owner.puts).toEqual([]);
    expect(commands).not.toContain("cmd_paired_terminal_reattach");
    expect(saves).toContain(workspaceId);
  });

  it("closes the browser session of a tab it removed", async () => {
    local.write([web("a"), web("b")], "y", "wt:feat");
    await openWindow();
    commands = [];
    act(() => local.write([web("b")], "y", "wt:feat"));
    await advance();
    expect(native.invoke).toHaveBeenCalledWith("cmd_browser_close", { browserId: "browser-shared-a" });
    expect(commands.filter((command) => command === "cmd_browser_close")).toHaveLength(1);
  });

  it("reads a known revision once and writes no layout, but follows a renamed leaf", async () => {
    local.write([terminal("t")], "y", "wt:feat");
    const app = await openWindow();
    const layout = app.layoutAt("y", Y_FEATURE);
    local.reads = [];
    act(() => local.announce({ workspaceId: "y", worktreeKey: "wt:feat", revision: 1 }));
    await advance(120_000);
    expect(local.reads).toEqual(["y/wt:feat"]);
    expect(app.layoutAt("y", Y_FEATURE)).toBe(layout);

    // The daemon started the session of the leaf anew, which makes no new revision.
    local.doc("y", "wt:feat")!.tabs = [terminal("t", leaf("leaf-t", "s-new"))];
    act(() => local.announce({ workspaceId: "y", worktreeKey: "wt:feat", revision: 1 }));
    await advance(10_000);
    expect(app.sessionsAt("y", Y_FEATURE)).toEqual(["s-new"]);
    expect(local.puts).toEqual([]);
  });

  it("causes at most two passes however often it is announced", async () => {
    local.write([web("a")], "y", "wt:feat");
    await openWindow();
    local.reads = [];
    const held = gate();
    local.holdReads = held.opened;
    for (let index = 0; index < 40; index += 1) act(() => local.write([web("a"), web(`n${index}`)], "y", "wt:feat"));
    await advance();
    local.holdReads = null;
    held.open();
    await advance(120_000);
    expect(local.reads).toHaveLength(2);
  });

  it("is caught up on focus when its owner announces nothing", async () => {
    local.announces = false;
    local.write([web("a")], "y", "wt:feat");
    const app = await openWindow();
    local.write([web("a"), web("b")], "y", "wt:feat");
    local.reads = [];
    act(() => { window.dispatchEvent(new Event("focus")); });
    await advance(61_000);
    expect(local.reads).toEqual([]);
    expect(app.tabs("y", Y_FEATURE)).toEqual(["a"]);

    act(() => { window.dispatchEvent(new Event("focus")); });
    await advance();
    expect(app.tabs("y", Y_FEATURE)).toEqual(["a", "b"]);
  });

  it("is looked for on every machine when the events of all may be lost", async () => {
    const app = await openWindow({ projects: [X, Y, P, Q] });
    for (const owner of [local, ...Object.values(hosts)]) owner.announces = false;
    local.write([web("l")], "y", "main");
    hosts[HOST_A].write([web("a")], "p", "main");
    hosts[HOST_B].write([web("b")], "q", "main");
    act(() => local.announce({ workspaceId: null }));
    await advance();
    expect([[Y, "l"], [P, "a"], [Q, "b"]].every(([project, id]) => {
      const { workspaceId, repoRoot } = project as RegisteredProject;
      return app.tabs(workspaceId, repoRoot)[0] === id;
    })).toBe(true);

    hosts[HOST_A].write([web("a"), web("a2")], "p", "main");
    hosts[HOST_B].reads = [];
    act(() => hosts[HOST_A].announce({ workspaceId: null }));
    await advance();
    expect(app.tabs(P.workspaceId, P.repoRoot)).toEqual(["a", "a2"]);
    expect(hosts[HOST_B].reads).toEqual([]);
  });

  it("asks once more for every document of a machine when all of its events were lost many times", async () => {
    await openWindow({ projects: [X, P] });
    const owner = hosts[HOST_A];
    owner.reads = [];
    const held = gate();
    owner.holdReads = held.opened;
    for (let index = 0; index < 20; index += 1) act(() => owner.announce({ workspaceId: null }));
    await advance();
    owner.holdReads = null;
    held.open();
    await advance(120_000);
    // Both documents were being read when the announcements came.
    expect(owner.reads).toHaveLength(4);
  });
});

describe("an edit made here", () => {
  it("stays when the worktree is left before it is sent, another device writes, and it is opened again", async () => {
    local.write([web("a"), web("b")], "x", "main");
    const app = await openWindow();
    local.online = false;
    app.dispatch("x", { type: "CLOSE_TAB", tabId: "a" });
    app.openWorktree(X_FEATURE);
    await advance(400);
    local.write([web("a"), web("b"), web("c")], "x", "main");
    local.online = true;
    await advance(10_000);
    expect(local.ids("x", "main")).toEqual(["b", "c"]);

    app.openWorktree(X.repoRoot);
    await advance(10_000);
    expect(app.tabs("x", X.repoRoot)).toEqual(["b", "c"]);
    expect(local.ids("x", "main")).toEqual(["b", "c"]);
  });

  it("waits for the answer to a put of the loop that showed the worktree", async () => {
    local.write([web("a"), web("b")], "x", "main");
    const app = await openWindow();
    const held = gate();
    local.holdAnswers = held.opened;
    app.dispatch("x", { type: "CLOSE_TAB", tabId: "a" });
    await advance(400);
    expect(local.puts).toEqual(["x/main"]);
    local.reads = [];
    app.openWorktree(X_FEATURE);
    await advance();
    expect(local.reads).not.toContain("x/main");
    local.holdAnswers = null;
    held.open();
    await advance(10_000);
    expect(local.reads).toContain("x/main");
    expect(local.puts.filter((key) => key === "x/main")).toHaveLength(1);
    expect(local.ids("x", "main")).toEqual(["b"]);
  });

  it.each([
    ["is answered before the close", 0, true],
    ["is answered after the close", 0, false],
    ["is answered long after the worktree is shown", 5_000, false],
  ])("closes a tab for good whose put by a pass %s", async (_name, wait, isAnsweredFirst) => {
    local.write([web("one")], "x", "wt:feat");
    const app = await openWindow();
    const held = gate();
    local.holdAnswers = held.opened;
    app.dispatch("x", added(X_FEATURE));
    await advance();
    // The owner has it, and the pass does not know that yet.
    expect(local.ids("x", "wt:feat")).toEqual(["one", "added"]);

    app.openWorktree(X_FEATURE);
    if (isAnsweredFirst) {
      held.open();
      await advance();
    }
    app.dispatch("x", { type: "CLOSE_TAB", tabId: "added" });
    await advance(wait);
    local.holdAnswers = null;
    held.open();
    await advance(20_000);
    expect(app.tabs("x", X_FEATURE)).toEqual(["one"]);
    expect(local.ids("x", "wt:feat")).toEqual(["one"]);
  });

  it("closes a tab before the project is registered, and a pass is the first loop of its worktree", async () => {
    local.write([web("a"), web("b")], "x", "main");
    const before = await openWindow();
    const saved = before.save();
    before.quit();
    // As saved by a version that kept no record of what is unsent.
    delete saved.workspaces.x.layoutMemory;

    const app = await openWindow({ saved, isRegistered: false });
    expect(app.tabs("x", X.repoRoot)).toEqual(["a", "b"]);
    local.reads = [];
    app.dispatch("x", { type: "CLOSE_TAB", tabId: "a" });
    app.openWorktree(X_FEATURE);
    await advance();
    expect(local.reads).not.toContain("x/main");
    app.show({ isRegistered: true });
    await advance(10_000);
    expect(local.ids("x", "main")).toEqual(["b"]);
    expect(app.tabs("x", X.repoRoot)).toEqual(["b"]);
  });

  const gone: WorkspaceAction = { type: "BROWSER_SESSION_GONE", browserId: "browser-shared-a" };

  it.each([["the open project", X], ["another project", Y], ["a paired project", P]] as const)("sends the first tab of a worktree without a layout: %s", async (_name, project) => {
    const owner = project === P ? hosts[HOST_A] : local;
    const id = project === P ? "p" : project.workspaceId;
    owner.sessions = ["s-any"];
    owner.write([web("m")], id, "main");
    const app = await openWindow({ projects: project === P ? [X, P] : [X, Y] });
    await advance(90_000);
    const path = featureOf(project.repoRoot);
    expect(app.layoutAt(project.workspaceId, path)).toBeUndefined();
    app.dispatch(project.workspaceId, added(path));
    await advance(2_000);
    expect(owner.ids(id, "wt:feat")).toEqual(["added"]);
    expect(app.tabs(project.workspaceId, path)).toEqual(["added"]);
  });

  it("closes a browser tab of a parked worktree from Browser mode", async () => {
    local.write([web("a"), web("b")], "y", "wt:feat");
    const app = await openWindow();
    app.dispatch("y", gone);
    await advance();
    expect(local.ids("y", "wt:feat")).toEqual(["b"]);
    expect(local.puts).toEqual(["y/wt:feat"]);
  });

  it("closes a browser tab of a parked worktree when a save and a restart come before the pass", async () => {
    local.write([web("a"), web("b")], "y", "wt:feat");
    const before = await openWindow();
    local.online = false;
    before.dispatch("y", gone);
    await advance();
    const saved = before.save();
    before.quit();
    expect(local.ids("y", "wt:feat")).toEqual(["a", "b"]);

    local.online = true;
    const app = await openWindow({ saved });
    await advance(10_000);
    expect(local.ids("y", "wt:feat")).toEqual(["b"]);
    expect(app.tabs("y", Y_FEATURE)).toEqual(["b"]);
  });

  it("closes a browser tab while a pass waits for its owner and the worktree is opened next", async () => {
    local.write([web("a"), web("b")], "x", "wt:feat");
    const app = await openWindow();
    const held = gate();
    local.holdReads = held.opened;
    act(() => local.announce({ workspaceId: "x", worktreeKey: "wt:feat", revision: 1 }));
    await advance();
    app.dispatch("x", gone);
    app.openWorktree(X_FEATURE);
    local.holdReads = null;
    held.open();
    await advance(10_000);
    expect(local.ids("x", "wt:feat")).toEqual(["b"]);
    expect(app.tabs("x", X_FEATURE)).toEqual(["b"]);
  });

  it("keeps a tab closed that a pass published and another device closed while the app restarted offline", async () => {
    local.write([web("one")], "y", "wt:feat");
    const before = await openWindow();
    before.dispatch("y", added(Y_FEATURE));
    await advance();
    expect(local.ids("y", "wt:feat")).toEqual(["one", "added"]);
    const saved = before.save();
    before.quit();

    local.write([web("one")], "y", "wt:feat");
    local.online = false;
    const app = await openWindow({ saved });
    expect(app.tabs("y", Y_FEATURE)).toEqual(["one", "added"]);
    local.online = true;
    await advance(60_000);
    expect(app.tabs("y", Y_FEATURE)).toEqual(["one"]);
    expect(local.ids("y", "wt:feat")).toEqual(["one"]);
  });
});

describe("a worktree that is opened, left or not listed during a pass", () => {
  it("shows each session once when it is opened while a pass reads its document", async () => {
    local.write([terminal("t")], "x", "wt:feat");
    const app = await openWindow();
    local.reads = [];
    local.holdReads = gate().opened;
    act(() => local.write([terminal("t"), terminal("new")], "x", "wt:feat"));
    await advance();
    expect(local.reads).toEqual(["x/wt:feat"]);
    local.holdReads = null;
    app.openWorktree(X_FEATURE);
    await advance(10_000);
    expect(app.sessionsAt("x", X_FEATURE).sort()).toEqual(["s-new", "s-t"]);
    expect(app.tabs("x", X_FEATURE)).toEqual(["t", "new"]);
    expect(local.puts).toEqual([]);
  });

  it("shows each session once when it is opened while a pass waits for the answer to its put", async () => {
    local.write([terminal("t")], "x", "wt:feat");
    const app = await openWindow();
    const held = gate();
    local.holdAnswers = held.opened;
    app.dispatch("x", added(X_FEATURE));
    await advance();
    expect(local.puts).toEqual(["x/wt:feat"]);
    local.reads = [];
    app.openWorktree(X_FEATURE);
    act(() => local.write([terminal("t"), web("added"), terminal("new")], "x", "wt:feat"));
    await advance();
    // The next loop waits for that answer.
    expect(local.reads).not.toContain("x/wt:feat");
    held.open();
    await advance(10_000);
    expect(app.sessionsAt("x", X_FEATURE).sort()).toEqual(["s-new", "s-t"]);
    expect(app.tabs("x", X_FEATURE)).toEqual(["t", "added", "new"]);
    expect(local.ids("x", "wt:feat")).toEqual(["t", "added", "new"]);
    expect(local.puts).toEqual(["x/wt:feat"]);
  });

  it.each([["once it is answered", true], ["after 3 s without an answer", false]])(
    "lets the put of a pass end before the next loop starts, %s", async (_name, isAnswered) => {
      local.write([web("one")], "x", "wt:feat");
      const app = await openWindow();
      const held = gate();
      local.holdAnswers = held.opened;
      app.dispatch("x", added(X_FEATURE));
      await advance();
      expect(local.puts).toEqual(["x/wt:feat"]);
      local.reads = [];
      app.openWorktree(X_FEATURE);
      await advance(2_900);
      expect(local.reads).not.toContain("x/wt:feat");
      if (isAnswered) held.open();
      await advance(isAnswered ? 0 : 200);
      expect(local.reads).toContain("x/wt:feat");
      held.open();
      await advance(10_000);
      expect(local.ids("x", "wt:feat")).toEqual(["one", "added"]);
      expect(app.tabs("x", X_FEATURE)).toEqual(["one", "added"]);
      expect(local.puts).toEqual(["x/wt:feat"]);
    });

  it("does not wait for the read of a pass to show a worktree in step", async () => {
    local.write([web("a")], "x", "wt:feat");
    const app = await openWindow();
    local.holdReads = gate().opened;
    act(() => local.announce({ workspaceId: "x", worktreeKey: "wt:feat", revision: 1 }));
    await advance();
    local.holdReads = null;
    app.openWorktree(X_FEATURE);
    await advance();
    act(() => local.write([web("a"), web("b")], "x", "wt:feat"));
    await advance();
    expect(app.tabs("x", X_FEATURE)).toEqual(["a", "b"]);
  });

  it("loses and doubles nothing while projects are switched quickly", async () => {
    const written = (extra: string[]) => [terminal("t"), web("a"), ...extra.map((id) => web(id))];
    for (const id of ["x", "y"]) local.write(written([]), id, "main");
    const app = await openWindow();
    for (let index = 0; index < 12; index += 1) {
      const held = gate();
      local.holdReads = held.opened;
      app.show({ open: index % 2 === 0 ? Y : X });
      act(() => local.write(written([`n${index}`]), index % 3 === 0 ? "x" : "y", "main"));
      await advance(20);
      held.open();
      await advance(20);
    }
    local.holdReads = null;
    await advance(20_000);
    expect(local.puts).toEqual([]);
    for (const project of [X, Y]) {
      expect(app.tabs(project.workspaceId, project.repoRoot)).toEqual(local.ids(project.workspaceId, "main"));
      expect(app.sessionsAt(project.workspaceId, project.repoRoot)).toEqual(["s-t"]);
    }
  });

  it.each([["during a pass", true], ["between two passes", false]])(
    "keeps a browser tab of a worktree that a listing leaves out %s", async (_name, isDuring) => {
      local.write([web("one")], "x", "wt:feat");
      const app = await openWindow();
      const held = gate();
      if (isDuring) {
        local.holdReads = held.opened;
        act(() => local.announce({ workspaceId: "x", worktreeKey: "wt:feat", revision: 1 }));
        await advance();
      }
      app.dispatch("x", { type: "SET_WORKTREES", worktrees: [row(X.repoRoot)] });
      expect(app.layoutAt("x", X_FEATURE)).toBeUndefined();
      local.holdReads = null;
      held.open();
      await advance(10_000);
      expect(local.ids("x", "wt:feat")).toEqual(["one"]);

      app.dispatch("x", { type: "SET_WORKTREES", worktrees: rowsOf(X.repoRoot) });
      await advance(10_000);
      expect(local.ids("x", "wt:feat")).toEqual(["one"]);
      expect(app.tabs("x", X_FEATURE)).toEqual(["one"]);
      expect(local.puts).toEqual([]);
    });

  it("syncs a worktree that a listing names later", async () => {
    local.write([web("one")], "y", "wt:feat");
    const app = await openWindow({ listed: { x: rowsOf(X.repoRoot), y: [row(Y.repoRoot)] } });
    expect(local.reads).not.toContain("y/wt:feat");
    app.show({ listed: { x: rowsOf(X.repoRoot), y: rowsOf(Y.repoRoot) } });
    await advance();
    expect(app.tabs("y", Y_FEATURE)).toEqual(["one"]);
    // Without its row, the worktree would not be saved.
    expect(app.stateOf("y")?.worktrees.map((worktree) => worktree.path)).toContain(Y_FEATURE);
  });
});

describe("a project this window does not have open", () => {
  it("gets its tabs once a project of the account has its id here", async () => {
    hosts[HOST_A].write([web("a"), terminal("t")], "p", "main");
    const placeholder: RegisteredProject = { workspaceId: "account:machine-a/p", repoRoot: P.repoRoot };
    const app = await openWindow({ projects: [X, placeholder], known: [X] });
    await advance(10_000);
    expect(hosts[HOST_A].reads).toEqual([]);

    app.show({ projects: [X, P] });
    await advance();
    expect(app.tabs(P.workspaceId, P.repoRoot)).toEqual(["a", "t"]);
    expect(commands.filter((command) => command === "cmd_session_load")).toHaveLength(1);
    expect(app.state().workspaceId).toBe("x");

    app.show({ open: P });
    await advance(10_000);
    expect(app.tabs(P.workspaceId, P.repoRoot)).toEqual(["a", "t"]);
    expect(hosts[HOST_A].puts).toEqual([]);
  });

  it("keeps its saved tabs when it joins the list later", async () => {
    local.write([web("a"), web("b")], "y", "main");
    const before = await openWindow();
    local.online = false;
    before.dispatch("y", { type: "CLOSE_TAB", tabId: "a" });
    savedFile = before.save();
    before.quit();

    local.online = true;
    const app = await openWindow({ projects: [X], known: [X] });
    app.show({ projects: [X, Y] });
    await advance(10_000);
    expect(app.tabs("y", Y.repoRoot)).toEqual(["b"]);
    expect(local.ids("y", "main")).toEqual(["b"]);
  });

  it("sends the unsent edits it takes over from a closed window without being opened", async () => {
    local.write([web("a"), web("b")], "y", "main");
    const second = await openWindow();
    local.online = false;
    second.dispatch("y", { type: "CLOSE_TAB", tabId: "a" });
    await advance();
    const closed = second.save();
    second.quit();

    const main = await openWindow();
    expect(main.stateOf("y")).toBeNull();
    // The next try is up to a minute away by now.
    await advance(300_000);
    local.online = true;
    await act(() => moveClosedWindowPanes(closed, "y", async () => null, main.dispatch, { projects: [X, Y], openWorkspaceId: () => "x" }));
    await advance();
    expect(local.ids("y", "main")).toEqual(["b"]);
    expect(main.tabs("y", Y.repoRoot)).toEqual(["b"]);
  });

  it("is saved with the project on screen as the one to open next", async () => {
    const before = await openWindow();
    saves = [];
    act(() => local.write([web("a")], "y", "main"));
    await advance();
    expect(saves).toEqual(["y"]);
    const saved = before.save();
    before.quit();
    expect(saved.activeWorkspaceId).toBe("x");
    const app = await openWindow({ saved });
    expect(app.state().workspaceId).toBe("x");
    expect(app.tabs("y", Y.repoRoot)).toEqual(["a"]);
  });
});

describe("saved tabs", () => {
  const split = (id: string) => terminal(id, {
    type: "split", direction: "horizontal", ratio: 0.3, first: leaf(`leaf-${id}`, `s-${id}`), second: leaf(`leaf-${id}-2`, `s-${id}-2`),
  });
  const running = () => [...local.listed().keys()].map((sessionId) => ({ sessionId, daemonEpoch: local.epoch, running: true }));

  /** The session file of an app that kept no layout records, whose tabs are in no document. */
  async function savedWith(tabs: Record<string, SharedTab[]>, projects = [X, Y]): Promise<PersistedWorkspaceSession> {
    for (const [document, content] of Object.entries(tabs)) {
      const [workspaceId, worktreeKey] = document.split("/");
      local.write(content, workspaceId, worktreeKey);
    }
    const before = await openWindow({ projects });
    await advance(10_000);
    const saved = before.save();
    before.quit();
    for (const workspace of Object.values(saved.workspaces)) {
      delete workspace.layoutMemory;
      delete workspace.sharedContent;
    }
    local.documents.clear();
    local.write([], "x", "main");
    local.sessions = Object.values(tabs).flatMap(sessionsIn);
    local.puts = [];
    local.reads = [];
    commands = [];
    return saved;
  }

  it("reach a first document of every listed worktree with their panes, names and order", async () => {
    const saved = await savedWith({ "y/main": [web("a", "Docs"), split("t")], "y/wt:feat": [terminal("f")], "x/wt:feat": [web("p")] });
    const app = await openWindow({ saved, running });
    await advance(10_000);
    expect(local.doc("y", "main")?.tabs).toMatchObject([web("a", "Docs"), split("t")]);
    expect(local.doc("y", "wt:feat")?.tabs).toMatchObject([terminal("f")]);
    expect(local.ids("x", "wt:feat")).toEqual(["p"]);
    expect([...local.puts].sort()).toEqual(["x/wt:feat", "y/main", "y/wt:feat"]);
    // No window writes the document of a whole project any more.
    expect([...local.documents.values()].map(({ worktreeKey }) => worktreeKey)).not.toContain("");
    expect(app.tabs("y", Y.repoRoot)).toEqual(["a", "t"]);

    await advance(61_000);
    act(() => { window.dispatchEvent(new Event("focus")); });
    await advance(10_000);
    expect(local.puts).toHaveLength(3);
  });

  it("stay beside the tab the daemon gave a session of a phone", async () => {
    const saved = await savedWith({ "y/main": [split("t")] });
    local.write([ownerTab("s-phone")], "y", "main");
    const app = await openWindow({ saved, running });
    await advance(10_000);
    expect(new Set(local.ids("y", "main"))).toEqual(new Set(["tab:owner-s-phone", "t"]));
    expect(new Set(app.sessionsAt("y", Y.repoRoot))).toEqual(new Set(["s-phone", "s-t", "s-t-2"]));
    expect(local.puts).toEqual(["y/main"]);
  });

  it("reach a document in which a phone opened and closed a session first", async () => {
    const saved = await savedWith({ "y/main": [web("a"), split("t")] });
    local.write([ownerTab("s-phone")], "y", "main");
    local.write([], "y", "main");
    const app = await openWindow({ saved, running });
    await advance(10_000);
    expect(local.doc("y", "main")).toMatchObject({ revision: 3, tabs: [web("a"), split("t")] });
    expect(app.tabs("y", Y.repoRoot)).toEqual(["a", "t"]);
  });

  it("leave out a terminal that another desktop closed", async () => {
    const saved = await savedWith({ "y/main": [terminal("one"), terminal("two")] });
    local.sessions = ["s-one"];
    local.write([terminal("one"), terminal("two")], "y", "main");
    local.write([terminal("one")], "y", "main");
    native.invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === "cmd_terminal_describe" && args?.sessionId === "s-two") {
        throw Object.assign(new Error("closed"), { code: "SESSION_NOT_FOUND", details: { paneEnded: "closed" } });
      }
      return answer(command, args);
    });
    // The saved file is read before the daemon says which sessions there are.
    const app = await openWindow({ saved, running: () => { throw new Error("starting"); } });
    await advance(10_000);
    expect(local.ids("y", "main")).toEqual(["one"]);
    expect(app.tabs("y", Y.repoRoot)).toEqual(["one"]);
    expect(local.puts).toEqual([]);
  });

  it("wait for a worktree that no listing names yet", async () => {
    const saved = await savedWith({ "y/main": [web("a")], "y/wt:feat": [web("f")] });
    const app = await openWindow({ saved, listed: { x: rowsOf(X.repoRoot), y: [row(Y.repoRoot)] } });
    await advance(10_000);
    expect(local.puts).toEqual(["y/main"]);
    app.show({ listed: { x: rowsOf(X.repoRoot), y: rowsOf(Y.repoRoot) } });
    await advance(10_000);
    expect(local.puts).toEqual(["y/main", "y/wt:feat"]);
    expect(local.ids("y", "wt:feat")).toEqual(["f"]);
  });

  it("of two folders with one slug stay apart, parked and opened in turn, whichever is listed first", async () => {
    const other = `${Y.repoRoot}/.ferryx-worktrees/old/feat`;
    // The desktop's own listing names no identity.
    const folders = [row(Y_FEATURE), row(other)];
    const state = { ...createInitialState([row(Y.repoRoot), ...folders], "y"), worktreeLayouts: {
      [Y_FEATURE]: layoutOf([web("new-a"), web("new-b")], Y.repoRoot), [other]: layoutOf([web("old-a"), web("old-b")], Y.repoRoot),
    } } as WorkspaceState;
    const saved = wire(serializeWorkspaceState("y", Y.repoRoot, state, null, Y));
    const start = { saved, restores: true };
    const app = await openWindow({ ...start, listed: { x: rowsOf(X.repoRoot), y: [row(Y.repoRoot), ...folders] } });
    const second = await openWindow({
      ...start, listed: { x: rowsOf(X.repoRoot), y: [row(Y.repoRoot), ...folders].reverse() }, modules: await anotherWindow(),
    });
    await advance(10_000);
    app.show({ open: Y });
    for (const path of [Y_FEATURE, other, Y_FEATURE, Y.repoRoot]) {
      app.openWorktree(path);
      await advance(10_000);
    }
    for (const window of [app, second]) {
      expect(window.tabs("y", Y_FEATURE)).toEqual(["new-a", "new-b"]);
      expect(window.tabs("y", other)).toEqual(["old-a", "old-b"]);
    }
    expect(local.ids("y", "wt:feat")).toEqual(["new-a", "new-b"]);
    expect(local.ids("y", `ext:${worktreePathDigest(other)}`)).toEqual(["old-a", "old-b"]);
  });

  it.each([["still has its documents", true], ["forgot them", false]])("of a project removed and added again follow the daemon, which %s", async (_name, isKept) => {
    const saved = await savedWith({ "y/main": [web("a"), split("t")], "y/wt:feat": [terminal("f")] });
    savedFile = saved;
    const app = await openWindow({ saved, running });
    await advance(10_000);
    app.dispatch("y", { type: "CLOSE_TAB", tabId: "a" });
    await advance(5_000);
    expect(local.ids("y", "main")).toEqual(["t"]);
    app.show({ projects: [X] });
    act(() => { clearWorkspaceSnapshot("y"); clearHmrWorkspaceState("y"); });
    if (!isKept) {
      for (const key of ["y/main", "y/wt:feat"]) local.documents.delete(key);
      local.sessions = [];
    }
    await advance(5_000);
    local.puts = [];
    app.show({ projects: [X, Y] });
    for (const time of [10_000, 70_000]) {
      await advance(time);
      act(() => { window.dispatchEvent(new Event("focus")); });
    }
    await advance(10_000);
    expect(app.tabs("y", Y.repoRoot)).toEqual(isKept ? ["t"] : []);
    expect(app.tabs("y", Y_FEATURE)).toEqual(isKept ? ["f"] : []);
    expect(local.ids("y", "main")).toEqual(isKept ? ["t"] : []);
    expect(local.puts).toEqual([]);
  });

  it.each([["parked", X], ["on screen", Y]])("of a project another device removed do not bring it back while it is %s", async (_name, open) => {
    const saved = await savedWith({ "y/main": [web("a")], "y/wt:feat": [web("f")] });
    const app = await openWindow({ saved, open, restores: true });
    await advance(10_000);
    expect(local.ids("y", "wt:feat")).toEqual(["f"]);
    commands = [];
    local.puts = [];
    local.removed.add("y");
    for (const key of ["main", "wt:feat"]) local.documents.delete(`y/${key}`);
    for (const worktreeKey of ["main", "wt:feat"]) act(() => local.announce({ workspaceId: "y", worktreeKey, revision: 0 }));
    await advance(30_000);
    expect(local.puts).toEqual([]);
    expect([...local.documents.keys()].filter((key) => key.startsWith("y/"))).toEqual([]);
    expect(new Set(commands.filter((command) => !command.startsWith("cmd_layout_") && !command.startsWith("cmd_terminal_")))).toEqual(new Set());

    app.show({ open: X, projects: [X] });
    await advance(10_000);
    commands = [];
    act(() => local.announce({ workspaceId: "y", worktreeKey: "main", revision: 0 }));
    await advance(70_000);
    expect(commands.filter((command) => command === "cmd_layout_put")).toEqual([]);
    expect([...local.documents.keys()].filter((key) => key.startsWith("y/"))).toEqual([]);
  });

  it("are not published while their file cannot be read, and are once it can", async () => {
    savedFile = await savedWith({ "y/main": [web("a")], "y/wt:feat": [web("f")] });
    holdFile = async () => { throw new Error("unreadable"); };
    await openWindow({ known: [X] });
    await advance(300_000);
    expect(local.doc("y", "main")).toBeUndefined();
    expect(local.puts).toEqual([]);

    holdFile = null;
    act(() => { window.dispatchEvent(new Event("focus")); });
    await advance(10_000);
    expect(local.ids("y", "main")).toEqual(["a"]);
    expect(local.ids("y", "wt:feat")).toEqual(["f"]);
  });

  it("do not replace what a project got here while their file was read", async () => {
    savedFile = await savedWith({ "y/main": [web("a")], "y/wt:feat": [web("f")] });
    const held = gate();
    holdFile = () => held.opened;
    const app = await openWindow({ known: [X] });
    act(() => setWorkspaceSnapshot("y", { ...createInitialState(rowsOf(Y.repoRoot), "y"), layout: layoutOf([web("here")]) }));
    held.open();
    await advance(10_000);
    expect(app.tabs("y", Y.repoRoot)).toEqual(["here"]);
    expect(local.ids("y", "main")).toEqual(["here"]);
    // The worktree that got nothing has its saved tabs.
    expect(app.tabs("y", Y_FEATURE)).toEqual(["f"]);
    expect(local.ids("y", "wt:feat")).toEqual(["f"]);
  });

  it("are published again as soon as a new daemon that lost the documents is there", async () => {
    const saved = await savedWith({ "y/main": [web("a"), terminal("t")], "y/wt:feat": [web("f")] });
    await openWindow({ saved, running });
    await advance(10_000);
    local.documents.clear();
    local.epoch = "8";
    local.puts = [];
    // What a window hears each time it is connected to a daemon.
    act(() => local.announce({ workspaceId: null }));
    await advance(10_000);
    expect(local.ids("y", "main")).toEqual(["a", "t"]);
    expect(local.ids("y", "wt:feat")).toEqual(["f"]);
  });

  it("are shown with what a pass changed when their project is opened, and its live session is connected", async () => {
    const saved = await savedWith({ "y/main": [terminal("t")] });
    for (const session of Object.values(saved.workspaces.y!.terminalSessions)) Object.assign(session!, { incarnation: "i-1", daemonEpoch: "7" });
    let isThere = false;
    native.invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command !== "cmd_terminal_describe" || args?.sessionId !== "s-t") return answer(command, args);
      if (!isThere) throw Object.assign(new Error("starting"), { code: "OWNER_UNAVAILABLE" });
      return { sessionId: "s-t", running: true, cwd: Y.repoRoot, daemonEpoch: "7", incarnation: "i-1",
        recoveryAuthority: { status: "running", incarnation: "i-1", daemonEpoch: "7" } };
    });
    setLocalRecoveryPersistence(async () => {});
    const app = await openWindow({ saved, restores: true, running: () => { throw new Error("starting"); } });
    act(() => local.write([terminal("t"), web("new")], "y", "main"));
    await advance(10_000);
    const shown = () => Object.values(app.stateOf("y")?.sessions ?? {}).find((session) => session.backendSessionId === "s-t");
    expect(app.tabs("y", Y.repoRoot)).toEqual(["t", "new"]);
    expect(shown()?.remoteConnectionState).toBe("reconnecting");

    isThere = true;
    app.show({ open: Y });
    await advance(1_000);
    expect(app.state().workspaceId).toBe("y");
    expect(app.tabs("y", Y.repoRoot)).toEqual(["t", "new"]);
    expect(shown()?.remoteConnectionState).not.toBe("reconnecting");
    expect(shown()?.lifecycle).not.toBe("exited");
  });

  it("take the place of the tab the daemon gave their session in another worktree, from two desktops at once", async () => {
    const saved = await savedWith({ "y/main": [split("t")] });
    local.write([ownerTab("s-t"), ownerTab("s-other")], "y", "wt:feat");
    const held = gate();
    local.holdReads = held.opened;
    const first = await openWindow({ saved, running });
    const second = await openWindow({ saved, running, modules: await anotherWindow() });
    local.holdReads = null;
    held.open();
    await advance(60_000);
    expect(local.doc("y", "main")?.tabs).toMatchObject([split("t")]);
    expect(local.ids("y", "wt:feat")).toEqual(["tab:owner-s-other"]);
    for (const app of [first, second]) {
      expect(app.sessionsAt("y", Y.repoRoot)).toEqual(["s-t", "s-t-2"]);
      expect(app.sessionsAt("y", Y_FEATURE)).toEqual(["s-other"]);
      expect(Object.values(app.stateOf("y")!.sessions).find((session) => session.backendSessionId === "s-t")?.lifecycle).not.toBe("exited");
    }
    expect(commands.filter((command) => /terminal_(close|kill|terminate)/.test(command))).toEqual([]);
  });

  it("of 30 projects reach every document once: owner away at first, a restart in the middle, two desktops", async () => {
    const projects = Array.from({ length: 30 }, (_, index): RegisteredProject => ({ workspaceId: `p${index}`, repoRoot: `/repo/p${index}` }));
    const listed = Object.fromEntries(projects.map((project) => [project.workspaceId, rowsOf(project.repoRoot)]));
    const all = Object.fromEntries(projects.flatMap(({ workspaceId: id }) => [
      [`${id}/main`, [web(`${id}-a`), split(`${id}-t`)]], [`${id}/wt:feat`, [terminal(`${id}-f`)]],
    ])) as Record<string, SharedTab[]>;
    for (const [document, tabs] of Object.entries(all)) {
      const [workspaceId, worktreeKey] = document.split("/");
      local.write(tabs, workspaceId, worktreeKey);
    }
    const start = { projects, listed, open: projects[0], running };
    const before = await openWindow(start);
    await advance(30_000);
    const saved = before.save();
    before.quit();
    for (const workspace of Object.values(saved.workspaces)) {
      delete workspace.layoutMemory;
      delete workspace.sharedContent;
    }
    local.sessions = Object.values(all).flatMap(sessionsIn);
    local.documents.clear();
    local.puts = [];

    local.online = false;
    const early = await openWindow({ ...start, saved });
    expect(local.puts).toEqual([]);
    local.online = true;
    // It gets through some of them only: a few projects are announced one by one, as a machine-wide
    // announcement also wakes the worktree on screen and every document is there before the window quits.
    act(() => { for (let i = 1; i <= 10; i += 1) local.announce({ workspaceId: `p${i}`, revision: 1 }); });
    for (let turn = 0; turn < 1_000 && local.documents.size < 10; turn += 1) await advance(1);
    const reached = local.documents.size;
    expect(reached).toBeGreaterThanOrEqual(10);
    const half = early.save();
    early.quit();
    expect(local.documents.size).toBeLessThan(60);

    const held = gate();
    local.holdReads = held.opened;
    const first = await openWindow({ ...start, saved: half });
    const second = await openWindow({ ...start, saved, modules: await anotherWindow() });
    local.holdReads = null;
    held.open();
    await advance(120_000);
    const contents = Object.fromEntries([...local.documents].map(([key, { tabs }]) => [key, tabs]));
    expect(Object.keys(contents).sort()).toEqual(Object.keys(all).sort());
    expect(contents).toMatchObject(all);
    for (const { workspaceId, repoRoot } of projects) {
      for (const app of [first, second]) {
        expect(app.tabs(workspaceId, repoRoot)).toEqual([`${workspaceId}-a`, `${workspaceId}-t`]);
        expect(app.tabs(workspaceId, featureOf(repoRoot))).toEqual([`${workspaceId}-f`]);
      }
    }
    local.puts = [];
    await advance(300_000);
    expect(local.puts).toEqual([]);
  });
});

describe("an owner that cannot be reached", () => {
  it.each([["for a read", false], ["for a put", true]])("settles the document after it returns: gone %s", async (_name, isPut) => {
    local.write([web("a")], "y", "wt:feat");
    const app = await openWindow();
    const held = gate();
    if (isPut) local.holdAnswers = held.opened;
    else local.holdReads = held.opened;
    if (isPut) app.dispatch("y", added(Y_FEATURE));
    else act(() => local.write([web("a"), web("added")], "y", "wt:feat"));
    await advance();
    local.online = false;
    local.holdAnswers = null;
    local.holdReads = null;
    held.open();
    await advance(20_000);
    local.online = true;
    local.reads = [];
    await advance(60_000);
    expect(app.tabs("y", Y_FEATURE)).toEqual(["a", "added"]);
    expect(local.ids("y", "wt:feat")).toEqual(["a", "added"]);
    // One retry settled it, and no other follows.
    expect(local.reads).toEqual(["y/wt:feat"]);
  });

  it("is asked again later each time", async () => {
    await openWindow({ projects: [X, Y], listed: { x: [row(X.repoRoot)], y: [row(Y.repoRoot)] } });
    const asked = () => native.invoke.mock.calls.filter(([command, args]) =>
      command === "cmd_layout_get" && (args as { workspaceId: string }).workspaceId === "y").length;
    local.online = false;
    act(() => local.announce({ workspaceId: "y", worktreeKey: "main", revision: 1 }));
    const counts: number[] = [];
    const before = asked();
    for (const ms of [4_000, 2_000, 10_000, 20_000, 40_000, 60_000, 60_000]) {
      await advance(ms);
      counts.push(asked() - before);
    }
    expect(counts).toEqual([1, 2, 3, 4, 5, 6, 7]);
  });

  it("gets the edits of its projects when the paired machine is online again", async () => {
    hosts[HOST_A].write([web("a"), web("b")], "p", "wt:feat");
    const app = await openWindow({ projects: [X, P] });
    setOnline(HOST_A, false);
    app.dispatch(P.workspaceId, { type: "CLOSE_TAB", tabId: "a" });
    await advance(30_000);
    expect(hosts[HOST_A].ids("p", "wt:feat")).toEqual(["a", "b"]);
    setOnline(HOST_A, true);
    await advance();
    expect(hosts[HOST_A].ids("p", "wt:feat")).toEqual(["b"]);
  });

  it("does not hold up another one, and no machine gets more than its share", async () => {
    const rows = (project: RegisteredProject) => [row(project.repoRoot),
      ...Array.from({ length: 5 }, (_, index) => row(featureOf(project.repoRoot, `w${index}`), `w${index}`))];
    hosts[HOST_A].holdReads = gate().opened;
    hosts[HOST_B].write([web("b")], "q", "wt:w4");
    local.write([web("l")], "y", "wt:w4");
    const app = await openWindow({
      projects: [X, P, Q, Y], listed: Object.fromEntries([X, P, Q, Y].map((project) => [project.workspaceId, rows(project)])),
    });
    await advance();
    expect(app.tabs(Q.workspaceId, featureOf(Q.repoRoot, "w4"))).toEqual(["b"]);
    expect(app.tabs("y", featureOf(Y.repoRoot, "w4"))).toEqual(["l"]);
    expect(hosts[HOST_A].mostReading).toBe(2);
    expect(hosts[HOST_B].mostReading).toBeLessThanOrEqual(2);
    // The worktree on screen reads beside the queue.
    expect(mostReading).toBeLessThanOrEqual(5);
  });
});

it("a change here arrives within 2 s while two paired machines do not answer", async () => {
  const app = await openWindow({ projects: [X, Y, P, Q] });
  for (const owner of Object.values(hosts)) {
    owner.holdReads = gate().opened;
    owner.mostReading = 0;
    act(() => owner.announce({ workspaceId: null }));
  }
  await advance();
  expect(Object.values(hosts).map((owner) => owner.mostReading).sort()).toEqual([1, 2]);
  act(() => local.write([web("l")], "y", "main"));
  await advance(2_000);
  expect(app.tabs("y", Y.repoRoot)).toEqual(["l"]);
});

it("a third paired machine does not wait for two that do not answer", async () => {
  const third = remoteHostKey(RELAY, "machine-c");
  const R: RegisteredProject = { ...P, workspaceId: `daemon:${"c".repeat(64)}`, repoRoot: "/srv/c", remoteWorkspaceId: "r", target: { kind: "pairedDaemon", hostId: third } } as RegisteredProject;
  hosts[third] = machine(third);
  const { hosts: paired } = remoteHostStore.getState();
  remoteHostStore.setState((state) => ({ ...state, hosts: { ...paired, [third]: { ...paired[HOST_A], hostId: third, machineId: "machine-c", name: "machine-c" } } }));
  hosts[third].write([web("r")], "r", "main");
  for (const id of [HOST_A, HOST_B]) hosts[id].holdReads = gate().opened;
  const app = await openWindow({ projects: [X, P, Q, R], listed: { x: rowsOf(X.repoRoot), [P.workspaceId]: rowsOf(P.repoRoot), [Q.workspaceId]: rowsOf(Q.repoRoot), [R.workspaceId]: rowsOf(R.repoRoot) } });
  await advance(12_000);
  expect(app.tabs(R.workspaceId, R.repoRoot)).toEqual(["r"]);
  expect(Math.max(hosts[HOST_A].mostReading, hosts[HOST_B].mostReading)).toBeLessThanOrEqual(2);
  act(() => hosts[third].write([web("r"), web("s")], "r", "main"));
  await advance(2_000);
  expect(app.tabs(R.workspaceId, R.repoRoot)).toEqual(["r", "s"]);
});

describe("a paired machine without shared layouts", () => {
  it("is asked after a reconnect when another part of the app heard it before any pass", async () => {
    setOnline(HOST_A, false);
    hosts[HOST_A].write([web("a")], "p", "main");
    const app = await openWindow({ projects: [X, P] });
    act(() => notePaneContinuitySupport(HOST_A, ["terminalCreateV1"]));
    setOnline(HOST_A, true);
    await advance();
    expect(app.tabs(P.workspaceId, P.repoRoot)).toEqual(["a"]);
  });


  const requests = () => commands.filter((command) => command === "paired_host_operation").length;
  async function openWithout() {
    hosts[HOST_A].capabilities = ["terminalCreateV1", "paneContinuityV1"];
    hosts[HOST_A].write([web("a")], "p", "main");
    setWorkspaceSnapshot(P.workspaceId, createInitialState(rowsOf(P.repoRoot), P.workspaceId));
    const app = await openWindow({ projects: [X, P] });
    await advance(10_000);
    commands = [];
    await advance(3_600_000);
    act(() => { window.dispatchEvent(new Event("focus")); });
    act(() => hosts[HOST_A].announce({ workspaceId: null }));
    app.dispatch(P.workspaceId, added(P_FEATURE));
    await advance(3_600_000);
    expect(requests()).toBe(0);
    hosts[HOST_A].capabilities = ["terminalCreateV1", "layoutSyncV1", "paneContinuityV1"];
    return app;
  }

  it("is asked again once it reconnects, however soon", async () => {
    const app = await openWithout();
    hosts[HOST_A].capabilities = ["terminalCreateV1", "paneContinuityV1"];
    setOnline(HOST_A, false);
    setOnline(HOST_A, true);
    await advance();
    expect(app.tabs(P.workspaceId, P.repoRoot)).toEqual([]);
    hosts[HOST_A].capabilities = ["terminalCreateV1", "layoutSyncV1", "paneContinuityV1"];
    setOnline(HOST_A, false);
    setOnline(HOST_A, true);
    await advance();
    expect(app.tabs(P.workspaceId, P.repoRoot)).toEqual(["a"]);
  });

  it("is asked again once another answer names them, and gets the edits made here", async () => {
    const app = await openWithout();
    act(() => notePaneContinuitySupport(HOST_A, hosts[HOST_A].capabilities));
    await advance();
    expect(app.tabs(P.workspaceId, P.repoRoot)).toEqual(["a"]);
    expect(hosts[HOST_A].ids("p", "wt:feat")).toEqual(["added"]);
  });
});

describe("a paired project that is not open", () => {
  const paneOf = (sessionId: string): TerminalSession => ({
    id: `local-${sessionId}`, cwd: P.repoRoot, workspaceId: P.workspaceId, worktree: null, worktreePath: P.repoRoot,
    backendSessionId: `daemon-session:${sessionId}`, ownerSessionId: sessionId, lifecycle: "working",
  });
  const withPane = () => {
    hosts[HOST_A].sessions = ["s-t"];
    const state = createInitialState(rowsOf(P.repoRoot), P.workspaceId);
    setWorkspaceSnapshot(P.workspaceId, { ...state, layout: layoutOf([terminal("t")]), sessions: { "local-s-t": paneOf("s-t") } });
  };

  it("leaves a new pane detached, and the paired watcher attaches it", async () => {
    const app = await openWindow({ projects: [X, P] });
    act(() => hosts[HOST_A].write([terminal("new")], "p", "main"));
    await advance();
    expect(app.sessionsAt(P.workspaceId, P.repoRoot)).toEqual(["s-new"]);
    expect(commands).not.toContain("cmd_paired_terminal_reattach");

    // What the watcher does on a pane change, on focus and every 30 s.
    await act(async () => {
      await followUnattachedPanes({
        getState: app.stateOf, dispatch: (workspaceId, action) => app.dispatch(workspaceId, action),
      }, HOST_A, () => [X, P]);
    });
    expect(commands.filter((command) => command === "cmd_paired_terminal_reattach")).toHaveLength(1);
    expect(app.sessionsAt(P.workspaceId, P.repoRoot)).toEqual(["daemon-session:s-new"]);
  });

  it("stays idle when a shell of it exits by itself", async () => {
    const owner = hosts[HOST_A];
    owner.write([terminal("t")], "p", "main");
    const app = await openWindow({ projects: [X, P], prepare: withPane });
    owner.reads = [];
    app.dispatch(P.workspaceId, { type: "SESSION_CLOSED", sessionId: "local-s-t", backendSessionId: "daemon-session:s-t" });
    await advance(120_000);
    expect(owner.reads).toEqual([]);
    expect(owner.puts).toEqual([]);
    expect(app.tabs(P.workspaceId, P.repoRoot)).toEqual([]);

    // The owner takes the pane out of its document itself.
    act(() => owner.write([], "p", "main"));
    await advance(120_000);
    expect(owner.reads).toEqual(["p/main"]);
    expect(owner.puts).toEqual([]);
  });

  it("releases the proxy of a session it lost", async () => {
    hosts[HOST_A].write([terminal("t")], "p", "main");
    const app = await openWindow({ projects: [X, P], prepare: withPane });
    const forget = vi.spyOn(layoutDocument, "forgetAdoptedOwners");
    const isReleased = () => forget.mock.calls.some(([isOver]) => isOver("daemon-session:s-t", P.workspaceId));
    app.dispatch(P.workspaceId, { type: "RENAME_TAB", tabId: "t", label: "renamed" });
    expect(isReleased()).toBe(false);
    app.dispatch(P.workspaceId, { type: "SESSION_CLOSED", sessionId: "local-s-t", backendSessionId: "daemon-session:s-t" });
    expect(isReleased()).toBe(true);
    forget.mockRestore();
  });

  it("writes the first document after 15 s over several passes when the owner never lists every session", async () => {
    const owner = hosts[HOST_A];
    owner.isListComplete = false;
    await openWindow({ projects: [X, P], prepare: withPane });
    await advance(10_000);
    expect(owner.reads.filter((key) => key === "p/main").length).toBeGreaterThan(1);
    expect(owner.puts).toEqual([]);
    await advance(30_000);
    expect(owner.puts).toEqual(["p/main"]);
    expect(owner.ids("p", "main")).toEqual(["t"]);
  });
});

describe("a document that was dropped or lost and begun again", () => {
  const known = [web("a"), web("b"), terminal("t")];
  /** Y main is known at `revision`, and its owner has it no longer. */
  async function dropped(project: RegisteredProject, revision: number, marks: boolean, epoch = "7") {
    const owner = project.target ? hosts[HOST_A] : local;
    const id = project.remoteWorkspaceId ?? project.workspaceId;
    owner.marksStarts = marks;
    for (let count = 0; count < revision; count += 1) owner.write(known, id, "main");
    owner.sessions = ["s-any", "s-t"];
    const app = await openWindow({ projects: [X, project] });
    expect(app.tabs(project.workspaceId, project.repoRoot)).toEqual(["a", "b", "t"]);
    owner.documents.delete(`${id}/main`);
    owner.epoch = epoch;
    owner.puts = [];
    return { app, owner, id, tabs: () => app.tabs(project.workspaceId, project.repoRoot) };
  }

  it.each([
    ["a local owner", Y, 4, true], ["a paired owner", P, 4, true], ["an owner at the same revision", Y, 1, true],
    ["an older local owner", Y, 4, false], ["an older paired owner", P, 4, false], ["an older owner at the same revision", Y, 1, false],
  ] as const)("keeps every tab when %s started it for a new session", async (_name, project, revision, marks) => {
    for (const epoch of ["7", "8"]) {
      const { app, owner, id, tabs } = await dropped(project, revision, marks, epoch);
      owner.sessions.push("s-new");
      act(() => owner.write([ownerTab("s-new")], id, "main"));
      await advance(60_000);
      expect([...tabs()].sort()).toEqual(["a", "b", "t", "tab:owner-s-new"]);
      expect([...owner.ids(id, "main")].sort()).toEqual(["a", "b", "t", "tab:owner-s-new"]);
      expect(owner.puts).toHaveLength(1);
      app.quit();
      clearWorkspaceSnapshot(project.workspaceId);
      clearHmrWorkspaceState(project.workspaceId);
      owner.documents.clear();
      owner.epoch = "7";
    }
  });

  it.each([Y, P])("keeps every tab when its revision has passed the known one", async (project) => {
    const { owner, id, tabs } = await dropped(project, 2, true);
    owner.announces = false;
    for (let count = 0; count < 5; count += 1) owner.write([web("phone")], id, "main");
    owner.announces = true;
    act(() => owner.write([web("phone")], id, "main"));
    await advance(60_000);
    expect([...tabs()].sort()).toEqual(["a", "b", "phone", "t"]);
    expect([...owner.ids(id, "main")].sort()).toEqual(["a", "b", "phone", "t"]);
  });

  it.each([true, false])("keeps every tab when it holds a tab again that the owner made (starts are marked: %s)", async (marks) => {
    local.marksStarts = marks;
    for (let count = 0; count < 3; count += 1) local.write([web("a"), ownerTab("s-1")], "y", "main");
    local.sessions = ["s-1"];
    const app = await openWindow();
    local.documents.delete("y/main");
    act(() => local.write([ownerTab("s-1")], "y", "main"));
    await advance(60_000);
    expect([...app.tabs("y", Y.repoRoot)].sort()).toEqual(["a", "tab:owner-s-1"]);
  });

  it.each([true, false])("keeps every tab when the worktree is opened before the owner's list arrives (starts are marked: %s)", async (marks) => {
    const { app, owner, id, tabs } = await dropped(P, 4, marks, "8");
    const held = gate();
    const list = native.invoke.getMockImplementation()!;
    native.invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      const kind = (args?.request as PairedHostOperationRequest | undefined)?.operation.kind;
      if (kind === "sessions") await held.opened;
      return list(command, args);
    });
    act(() => owner.write([web("c")], id, "main"));
    await advance();
    app.show({ open: P });
    await advance();
    held.open();
    await advance(60_000);
    app.show({ open: X });
    await advance(60_000);
    expect([...tabs()].sort()).toEqual(["a", "b", "c", "t"]);
    expect([...owner.ids(id, "main")].sort()).toEqual(["a", "b", "c", "t"]);
  });

  it.each([["parked", X], ["on screen", Y]])("keeps every tab when an edit here comes before the new document at the known revision, worktree %s", async (_name, open) => {
    local.write([web("a"), web("b")], "y", "main");
    const app = await openWindow({ open });
    expect(app.tabs("y", Y.repoRoot)).toEqual(["a", "b"]);
    local.documents.delete("y/main");
    local.announces = false;
    local.write([web("c")], "y", "main");
    app.dispatch("y", { type: "RENAME_TAB", tabId: "b", label: "mine" });
    await advance(60_000);
    expect([...app.tabs("y", Y.repoRoot)].sort()).toEqual(["a", "b", "c"]);
    expect([...local.ids("y", "main")].sort()).toEqual(["a", "b", "c"]);
  });

  it.each([true, false])("keeps every tab when an edit was not sent yet (starts are marked: %s)", async (marks) => {
    const { app, owner, id, tabs } = await dropped(P, 4, marks, "8");
    owner.online = false;
    app.dispatch(P.workspaceId, { type: "RENAME_TAB", tabId: "b", label: "mine" });
    await advance(3_000);
    owner.announces = false;
    owner.write([web("c")], id, "main");
    owner.online = true;
    await advance(120_000);
    expect([...tabs()].sort()).toEqual(["a", "b", "c", "t"]);
    expect(owner.doc(id, "main")?.tabs.find((tab) => tab.id === "b")?.label).toBe("mine");
  });
});

describe("an owner that keeps 256 documents", () => {
  const worktrees = [row(Y.repoRoot), ...Array.from({ length: 256 }, (_, index) => row(featureOf(Y.repoRoot, `w${index}`), `w${index}`))];
  const withTabs = () => {
    const state = createInitialState(worktrees, "y");
    setWorkspaceSnapshot("y", {
      ...state,
      layout: layoutOf([web("main")]),
      worktreeLayouts: Object.fromEntries(worktrees.slice(1).map((worktree, index) => [worktree.path, layoutOf([web(`t${index}`)])])),
    });
  };
  const evicted = () => worktrees.map((_, index) => (index === 0 ? "main" : `wt:w${index - 1}`)).filter((key) => !local.doc("y", key));

  async function full() {
    local.capacity = 256;
    // Only a running session names the epoch of the local daemon.
    local.sessions = ["s-any"];
    const app = await openWindow({ listed: { x: [row(X.repoRoot)], y: worktrees }, prepare: withTabs, isRegistered: false });
    await advance(30_000);
    expect(local.puts).toHaveLength(257);
    expect(evicted()).toHaveLength(1);
    return app;
  }

  it("gets no document back that it dropped, however often all are read", async () => {
    await full();
    for (let round = 0; round < 3; round += 1) {
      await advance(61_000);
      act(() => { window.dispatchEvent(new Event("focus")); });
      await advance(1_000);
    }
    expect(local.reads.length).toBeGreaterThan(3 * 257);
    expect(local.puts).toHaveLength(257);
  });

  it("comes to rest too when it cannot name its epoch", async () => {
    local.capacity = 256;
    await openWindow({ listed: { x: [row(X.repoRoot)], y: worktrees }, prepare: withTabs, isRegistered: false });
    await advance(30_000);
    // Each document is written, and given back at most once.
    expect(local.puts.length).toBeLessThanOrEqual(2 * 257);
    local.puts = [];
    for (let round = 0; round < 3; round += 1) {
      await advance(61_000);
      act(() => { window.dispatchEvent(new Event("focus")); });
      await advance(1_000);
    }
    expect(local.puts).toEqual([]);
  });

  it("gets a dropped document back once its parked layout is edited", async () => {
    const app = await full();
    const [key] = evicted();
    const [tabId] = key === "main" ? ["main"] : [`t${key.slice("wt:w".length)}`];
    app.dispatch("y", { type: "RENAME_TAB", tabId, label: "edited" });
    await advance(10_000);
    expect(local.doc("y", key)?.tabs.map((tab) => tab.label)).toEqual(["edited"]);
    expect(local.puts).toHaveLength(258);
  });

  // With a start of its own the document says nothing about the tab it lacks: the other window cannot tell
  // the one who closed it from one who never saw it, so the tab comes back once.
  it.each([
    ["rename", true, { type: "RENAME_TAB", tabId: "a", label: "new" }, [["a", "new"], ["b", "b"]]],
    ["rename", false, { type: "RENAME_TAB", tabId: "a", label: "new" }, [["a", "new"], ["b", "b"]]],
    ["close", false, { type: "BROWSER_SESSION_GONE", browserId: "browser-shared-a" }, [["b", "b"]]],
    ["close of a tab that comes back once", true, { type: "BROWSER_SESSION_GONE", browserId: "browser-shared-a" }, [["a", "a"], ["b", "b"]]],
  ] as [string, boolean, WorkspaceAction, string[][]][])("agrees on a %s made in one window after it dropped the document, also in the other (starts are marked: %s)", async (_name, marks, action, tabs) => {
    local.marksStarts = marks;
    for (let revision = 0; revision < 4; revision += 1) local.write([web("a"), web("b")], "y", "main");
    local.sessions = ["s-any"];
    const first = await openWindow();
    const second = await openWindow({ modules: await anotherWindow() });
    local.documents.delete("y/main");
    act(() => local.announce({ workspaceId: "y", worktreeKey: "main", revision: 0 }));
    await advance(5_000);
    expect(local.puts).toEqual([]);
    first.dispatch("y", action);
    await advance(30_000);
    expect(local.doc("y", "main")?.tabs.map(({ id, label }) => [id, label])).toEqual(tabs);
    for (const app of [first, second]) {
      expect(app.tabs("y", Y.repoRoot)).toEqual(tabs.map(([id]) => id));
      expect(app.labels("y", Y.repoRoot)).toEqual(tabs.map(([, label]) => label));
    }
  });

  it.each(["y", "x"])("loses no tab when a desktop that was away begins a dropped document from an older one: %s on screen here", async (open) => {
    local.sessions = ["s-any"];
    local.write([web("a")], "y", "main");
    const before = await openWindow();
    const saved = before.save();
    before.quit();
    for (let count = 0; count < 3; count += 1) local.write([web("a"), web("b")], "y", "main");
    const here = await openWindow({ open: open === "y" ? Y : X });
    await advance(10_000);
    expect(here.tabs("y", Y.repoRoot)).toEqual(["a", "b"]);
    local.documents.delete("y/main");
    const back = await openWindow({ modules: await anotherWindow(), saved, open: Y });
    await advance(60_000);
    for (const app of [here, back]) expect(app.tabs("y", Y.repoRoot)).toEqual(["a", "b"]);
    expect(local.ids("y", "main")).toEqual(["a", "b"]);
  });

  it("is seen at once on screen when it is begun again at the known revision", async () => {
    local.documents.delete("x/main");
    local.sessions = ["s-any"];
    local.write([web("m")], "x", "main");
    const app = await openWindow();
    await advance(5_000);
    saves = [];
    local.documents.delete("x/main");
    act(() => local.write([web("m")], "x", "main"));
    await advance();
    // The next start needs to know which document this layout equals.
    expect(saves).toContain("x");
    expect(JSON.stringify(app.save().workspaces.x)).toContain(JSON.stringify({ startId: local.doc("x", "main")?.startId }).slice(1, -1));
    local.documents.delete("x/main");
    act(() => local.write([web("p")], "x", "main"));
    await advance();
    expect(app.tabs("x", X.repoRoot).sort()).toEqual(["m", "p"]);
  });

  it.each([["with", true], ["without", false]])("keeps the tabs of the new document when one on screen is edited at the same moment, known %s its start", async (_name, marks) => {
    local.documents.delete("x/main");
    local.sessions = ["s-any"];
    local.marksStarts = marks;
    local.write([web("m")], "x", "main");
    const app = await openWindow();
    await advance(5_000);
    local.marksStarts = true;
    local.documents.delete("x/main");
    act(() => local.write([web("phone")], "x", "main"));
    app.dispatch("x", { type: "RENAME_TAB", tabId: "m", label: "mine" });
    await advance(10_000);
    expect(local.doc("x", "main")?.tabs.map(({ label }) => label).sort()).toEqual(["mine", "phone"]);
    expect(app.labels("x", X.repoRoot)?.sort()).toEqual(["mine", "phone"]);
  });

  it("loses no tab when the older document is from before the daemon marked starts", async () => {
    local.sessions = ["s-any"];
    local.marksStarts = false;
    local.write([web("a")], "y", "main");
    const before = await openWindow();
    const saved = before.save();
    before.quit();
    for (let count = 0; count < 3; count += 1) local.write([web("a"), web("b")], "y", "main");
    const here = await openWindow();
    await advance(10_000);
    local.marksStarts = true;
    local.documents.delete("y/main");
    const back = await openWindow({ modules: await anotherWindow(), saved, open: Y });
    await advance(60_000);
    for (const app of [here, back]) expect(app.tabs("y", Y.repoRoot)).toEqual(["a", "b"]);
    expect(local.ids("y", "main")).toEqual(["a", "b"]);
  });

  const named = () => local.doc("y", "main")?.tabs.map(({ id, label, pinned }) => [id, label, pinned]);
  const given: WorkspaceAction[] = [{ type: "RENAME_TAB", tabId: "a", label: "mine" }, { type: "SET_TAB_PINNED", tabId: "b", pinned: true }];

  it.each([["by this window", true, false], ["by another one while this window looks", false, false], ["by this window, which was closed since", true, true]])(
    "keeps a name and a pin given since %s when a desktop that was away begins it from an older one", async (_name, isOwn, isClosed) => {
      local.sessions = ["s-any"];
      local.write([web("a"), web("b")], "y", "main");
      const before = await openWindow();
      const old = before.save();
      before.quit();
      let here = await openWindow();
      await advance(5_000);
      if (isOwn) here.dispatch("y", ...given);
      else act(() => local.write([{ ...web("a"), label: "mine" }, { ...web("b"), pinned: true }], "y", "main"));
      await advance(10_000);
      const wanted = [["a", "mine", false], ["b", "b", true]];
      expect(named()).toEqual(wanted);
      const saved = here.save();
      if (isClosed) here.quit();
      local.documents.delete("y/main");
      const back = await openWindow({ modules: await anotherWindow(), saved: old, open: Y });
      await advance(20_000);
      if (isClosed) here = await openWindow({ saved });
      await advance(60_000);
      expect(named()).toEqual(wanted);
      for (const app of [here, back]) expect(app.labels("y", Y.repoRoot)).toEqual(["mine", "b"]);
    });

  it("keeps a name given elsewhere in the new document that this window never had", async () => {
    local.sessions = ["s-any"];
    local.write([web("a")], "y", "main");
    const app = await openWindow();
    await advance(5_000);
    app.dispatch("y", { type: "RENAME_TAB", tabId: "a", label: "mine" });
    await advance(10_000);
    local.documents.delete("y/main");
    act(() => local.write([{ ...web("a"), label: "newer" }], "y", "main"));
    await advance(60_000);
    expect(app.labels("y", Y.repoRoot)).toEqual(["newer"]);
    expect(named()).toEqual([["a", "newer", false]]);
  });

  it("follows a name that is set back to the former one in the same document", async () => {
    local.sessions = ["s-any"];
    local.write([web("a")], "y", "main");
    const app = await openWindow();
    await advance(5_000);
    app.dispatch("y", { type: "RENAME_TAB", tabId: "a", label: "mine" });
    await advance(10_000);
    act(() => local.write([web("a")], "y", "main"));
    await advance(60_000);
    expect(app.labels("y", Y.repoRoot)).toEqual(["a"]);
    expect(named()).toEqual([["a", "a", false]]);
  });

  it.each([["parked", X], ["on screen", Y]])("takes an edit made here that was not sent yet onto the new document, worktree %s", async (_name, open) => {
    local.sessions = ["s-any"];
    local.write([web("a"), web("b")], "y", "main");
    const app = await openWindow({ open });
    await advance(5_000);
    local.documents.delete("y/main");
    local.announces = false;
    local.write([{ ...web("a"), label: "other" }, web("b"), web("c")], "y", "main");
    app.dispatch("y", { type: "RENAME_TAB", tabId: "a", label: "mine" });
    await advance(60_000);
    expect(named()).toEqual([["a", "mine", false], ["b", "b", false], ["c", "c", false]]);
    expect(app.labels("y", Y.repoRoot)).toEqual(["mine", "b", "c"]);
  });

  // Such a record says nothing about when the document began, so the other device may never have seen the tab
  // it lacks: a tab that was closed there comes back once.
  it("gives back a tab closed elsewhere once when this window's record is of a version that named no start", async () => {
    local.sessions = ["s-any"];
    for (let count = 0; count < 3; count += 1) local.write([web("a"), web("b")], "y", "main");
    const before = await openWindow();
    const saved = JSON.parse(JSON.stringify(before.save()).replace(/"startId":"[^"]+",?/g, "")) as PersistedWorkspaceSession;
    before.quit();
    local.write([web("b")], "y", "main");
    const app = await openWindow({ saved });
    await advance(60_000);
    expect([...app.tabs("y", Y.repoRoot)].sort()).toEqual(["a", "b"]);
    expect([...local.ids("y", "main")].sort()).toEqual(["a", "b"]);
    app.dispatch("y", { type: "CLOSE_TAB", tabId: "a" });
    await advance(60_000);
    expect(app.tabs("y", Y.repoRoot)).toEqual(["b"]);
    expect(local.ids("y", "main")).toEqual(["b"]);
  });

  it("takes no tab with it when a new daemon already holds a newer, smaller document", async () => {
    for (let revision = 0; revision < 4; revision += 1) local.write([web("a"), web("b")], "y", "main");
    local.sessions = ["s-any"];
    const app = await openWindow();
    local.documents.delete("y/main");
    local.epoch = "8";
    act(() => local.write([web("c")], "y", "main"));
    await advance(30_000);
    expect(app.tabs("y", Y.repoRoot).sort()).toEqual(["a", "b", "c"]);
    expect(local.ids("y", "main").sort()).toEqual(["a", "b", "c"]);
  });

  it("gets a dropped document back once its worktree is opened", async () => {
    const app = await full();
    const [key] = evicted();
    app.show({ open: Y, isRegistered: true });
    app.openWorktree(key === "main" ? Y.repoRoot : featureOf(Y.repoRoot, key.slice("wt:".length)));
    await advance(10_000);
    expect(local.doc("y", key)).toBeDefined();
  });

  it("gets its documents back when a new daemon lost them", async () => {
    await full();
    local.documents.clear();
    local.epoch = "8";
    local.capacity = Infinity;
    local.puts = [];
    await advance(61_000);
    act(() => { window.dispatchEvent(new Event("focus")); });
    await advance(10_000);
    expect(new Set(local.puts).size).toBe(257);
    expect(local.puts).toHaveLength(257);
  });
});

it("follows edits of a second window in both, without an echo", async () => {
  local.write([web("a"), web("b")], "y", "wt:feat");
  const first = await openWindow();
  const second = await openWindow({ modules: await anotherWindow() });
  expect(second.tabs("y", Y_FEATURE)).toEqual(["a", "b"]);

  second.dispatch("y", { type: "CLOSE_TAB", tabId: "a" });
  await advance();
  expect({ first: first.tabs("y", Y_FEATURE), second: second.tabs("y", Y_FEATURE), doc: local.ids("y", "wt:feat"), puts: local.puts }).toEqual({
    first: ["b"], second: ["b"], doc: ["b"], puts: ["y/wt:feat"],
  });
  first.dispatch("y", added(Y_FEATURE));
  await advance(10_000);
  for (const app of [first, second]) expect(app.tabs("y", Y_FEATURE)).toEqual(["b", "added"]);
  expect(local.puts).toEqual(["y/wt:feat", "y/wt:feat"]);
});

it("starts calmly with 30 projects of 10 worktrees", async () => {
  const projects = Array.from({ length: 30 }, (_, index): RegisteredProject => ({ workspaceId: `p${index}`, repoRoot: `/repo/p${index}` }));
  const listed = Object.fromEntries(projects.map((project) => [project.workspaceId, [row(project.repoRoot),
    ...Array.from({ length: 9 }, (_, index) => row(featureOf(project.repoRoot, `w${index}`), `w${index}`))]]));
  local.documents.clear();
  for (const { workspaceId } of projects) {
    local.write([web("main")], workspaceId, "main");
    for (let index = 0; index < 9; index += 1) local.write([web(`t${index}`)], workspaceId, `wt:w${index}`);
  }
  const app = await openWindow({ projects, open: projects[0], listed });
  await advance(10_000);
  expect(app.tabs("p29", featureOf("/repo/p29", "w8"))).toEqual(["t8"]);

  // One read each, and the first one of the worktree on screen.
  expect(local.reads).toHaveLength(300);
  expect(new Set(local.reads).size).toBe(300);
  expect(mostReading).toBeLessThanOrEqual(5);
  expect(local.puts).toEqual([]);
  // Once for the worktree on screen, and once for all others.
  expect(commands.filter((command) => command === "cmd_terminal_inventory")).toHaveLength(2);
  expect(new Set(saves).size).toBe(30);
  commands = [];
  const renders = app.renders();
  await advance(300_000);
  expect(commands).toEqual([]);
  expect(app.renders()).toBe(renders);
});

describe("APPLY_PARKED_LAYOUT", () => {
  const layout = layoutOf([web("new")]);
  const before: WorkspaceState = {
    ...createInitialState(rowsOf(X.repoRoot), "x"), layout: layoutOf([web("shown")]), worktreeLayouts: { [Y_FEATURE]: layoutOf([web("other")]) },
  };

  it("changes one parked layout and nothing else", () => {
    const after = workspaceReducer(before, { type: "APPLY_PARKED_LAYOUT", worktree: before.worktrees[1], layout, sessions: {} });
    expect(after).toEqual({ ...before, worktreeLayouts: { ...before.worktreeLayouts, [X_FEATURE]: layout } });
    expect(after.layout).toBe(before.layout);
    expect(after.sessions).toBe(before.sessions);
    expect(after.worktrees).toBe(before.worktrees);
    expect(after.worktreeLayouts?.[Y_FEATURE]).toBe(before.worktreeLayouts?.[Y_FEATURE]);
  });

  it("changes the layout a parked project opens with, and adds a row it does not have", () => {
    const main = workspaceReducer(before, { type: "APPLY_PARKED_LAYOUT", worktree: before.worktrees[0], layout, sessions: {} });
    expect(main.layout).toBe(layout);
    const later = row(featureOf(X.repoRoot, "later"), "later");
    expect(workspaceReducer(before, { type: "APPLY_PARKED_LAYOUT", worktree: later, layout, sessions: {} }).worktrees).toEqual([...before.worktrees, later]);
  });
});

describe("what is saved", () => {
  const gone: WorkspaceAction = { type: "BROWSER_SESSION_GONE", browserId: "browser-shared-a" };
  const withoutRecords = (saved: PersistedWorkspaceSession) => {
    for (const workspace of Object.values(saved.workspaces)) {
      delete workspace.layoutMemory;
      delete workspace.sharedContent;
    }
    return saved;
  };

  it.each([["no pass runs", false], ["a pass waits for an answer that never comes", true]])(
    "holds a tab closed while %s", async (_name, isDuring) => {
      local.write([web("a"), web("b")], "y", "wt:feat");
      const before = await openWindow();
      if (isDuring) {
        local.holdReads = gate().opened;
        act(() => local.announce({ workspaceId: "y", worktreeKey: "wt:feat", revision: 1 }));
        await advance();
      }
      expect(edits).toEqual([]);
      before.dispatch("y", gone);
      expect(edits).toEqual(["y"]);
      const saved = before.save();
      before.quit();

      local.holdReads = null;
      const app = await openWindow({ saved });
      await advance(10_000);
      expect(app.tabs("y", Y_FEATURE)).toEqual(["b"]);
      expect(local.ids("y", "wt:feat")).toEqual(["b"]);
    });

  it("holds that a document was read which the saved layout already equals", async () => {
    for (const [workspaceId, worktreeKey] of [["x", "main"], ["x", "wt:feat"], ["y", "main"]]) local.write([web("a"), web("b")], workspaceId, worktreeKey);
    const old = await openWindow();
    const saved = withoutRecords(old.save());
    old.quit();

    saves = [];
    const first = await openWindow({ saved });
    await advance(10_000);
    expect(new Set(saves)).toEqual(new Set(["x", "y"]));
    expect(edits).toEqual([]);
    const next = first.save();
    first.quit();
    for (const [workspaceId, worktreeKey] of [["x", "main"], ["x", "wt:feat"], ["y", "main"]]) local.write([web("b")], workspaceId, worktreeKey);
    const app = await openWindow({ saved: next });
    await advance(10_000);
    expect([app.tabs("x", X.repoRoot), app.tabs("x", X_FEATURE), app.tabs("y", Y.repoRoot)]).toEqual([["b"], ["b"], ["b"]]);
    expect(local.puts).toEqual([]);
    const last = app.save();
    app.quit();

    // Nothing is new to a start that finds all of it saved.
    saves = [];
    await openWindow({ saved: last });
    await advance(10_000);
    expect(saves).toEqual([]);
  });

  it("holds an edit of a person at once, of the layout on screen and of any other", async () => {
    local.write([web("a"), web("b"), terminal("t")], "x", "main");
    local.write([web("a"), web("b")], "x", "wt:feat");
    local.write([web("a"), web("b")], "y", "main");
    // Nothing was ever read of these.
    setOnline(HOST_A, false);
    setWorkspaceSnapshot(P.workspaceId, { ...createInitialState(rowsOf(P.repoRoot), P.workspaceId), layout: layoutOf([web("a"), web("b")]) });
    const app = await openWindow({ projects: [X, Y, P] });
    for (const id of ["x", "y", P.workspaceId]) {
      for (const action of [
        { type: "RENAME_TAB", tabId: "b", label: "mine" }, { type: "SET_TAB_PINNED", tabId: "b", pinned: true }, { type: "CLOSE_TAB", tabId: "a" },
      ] satisfies WorkspaceAction[]) {
        edits = [];
        app.dispatch(id, action);
        expect([action.type, edits]).toEqual([action.type, [id]]);
      }
    }
    edits = [];
    app.dispatch("x", added(X_FEATURE));
    expect(edits).toEqual(["x"]);
  });

  it("holds the name given to a tab right before the window closes, and sends it after a restart", async () => {
    for (const workspaceId of ["x", "y"]) local.write([web("a"), terminal("t")], workspaceId, "main");
    const before = await openWindow();
    let written: PersistedWorkspaceSession | null = null;
    setLayoutSaver((_workspaceId, isEdit) => { if (isEdit) written = before.save(); });
    for (const workspaceId of ["x", "y"]) {
      before.dispatch(workspaceId, { type: "RENAME_TAB", tabId: "t", label: "mine" });
      before.dispatch(workspaceId, { type: "RENAME_TAB", tabId: "a", label: "docs" });
    }
    before.quit();
    expect(local.puts).toEqual([]);

    const app = await openWindow({ saved: written });
    await advance(10_000);
    for (const workspaceId of ["x", "y"]) {
      expect(local.doc(workspaceId, "main")?.tabs).toMatchObject([{ id: "a", label: "docs" }, { id: "t", customLabel: "mine" }]);
      expect(app.stateOf(workspaceId)?.layout.tabs).toMatchObject([{ id: "a", label: "docs" }, { id: "t", customLabel: "mine" }]);
    }
  });

  it("is not written at once for a title, a remote document or each step of a drag", async () => {
    const split: SharedPane = { type: "split", direction: "horizontal", ratio: 0.5, first: leaf("leaf-t", "s-t"), second: leaf("leaf-u", "s-u") };
    local.write([web("a"), terminal("t", split)], "x", "main");
    local.write([web("a")], "y", "main");
    const app = await openWindow();
    await advance(10_000);
    saves = [];
    app.dispatch("x", { type: "UPDATE_BROWSER_TAB", tabId: "a", updates: { label: "title" } });
    const [sessionId] = Object.keys(app.state().sessions);
    app.dispatch("x", { type: "SESSION_TITLE_ACTIVITY", tabId: "t", sessionId, title: "vim" });
    // The layout on screen is saved by App once it has rendered.
    expect(saves).toEqual([]);
    app.dispatch("y", { type: "UPDATE_BROWSER_TAB", tabId: "a", updates: { label: "title" } });
    expect(saves).toEqual(["y"]);
    await advance();
    saves = [];
    for (let step = 1; step <= 60; step += 1) app.dispatch("x", { type: "SET_PANE_RATIO", tabId: "t", path: "", ratio: 0.5 + step / 200 });
    expect(app.state().layout.layoutsByTabId.t.root).toMatchObject({ ratio: 0.8 });
    expect(saves).toEqual([]);
    // One put for the whole drag: App writes these two requests as one.
    await advance();
    expect(saves).toEqual(["x", "x"]);
    act(() => local.write([web("a"), web("n")], "y", "main"));
    await advance(10_000);
    expect(app.tabs("y", Y.repoRoot)).toEqual(["a", "n"]);
    expect(edits).toEqual([]);
  });
});

it("names a worktree by its folder while only its saved row is known", async () => {
  local.write([web("m")], "x", "main");
  local.write([web("a")], "x", "wt:feat");
  const before = await openWindow();
  const saved = before.save();
  before.quit();

  local.reads = [];
  const app = await openWindow({ saved });
  expect(app.state().worktrees.map((worktree) => worktree.identity)).toEqual([undefined, undefined]);
  act(() => local.write([web("a"), web("b")], "x", "wt:feat"));
  await advance(10_000);
  app.openWorktree(X_FEATURE);
  await advance();
  expect(new Set(local.reads.filter((key) => key.startsWith("x/")))).toEqual(new Set(["x/main", "x/wt:feat"]));
  expect(local.puts).toEqual([]);
  expect(app.tabs("x", X_FEATURE)).toEqual(["a", "b"]);

  app.dispatch("x", { type: "SET_WORKTREES", worktrees: rowsOf(X.repoRoot) });
  await advance(10_000);
  expect(app.tabs("x", X_FEATURE)).toEqual(["a", "b"]);
  expect(local.puts).toEqual([]);
});

it("renders the window for a change of the open project only", async () => {
  local.write([web("a")], "y", "main");
  local.write([web("a")], "x", "wt:feat");
  hosts[HOST_A].write([web("a")], "p", "main");
  const app = await openWindow({ projects: [X, Y, P] });
  await advance(10_000);
  const rendersFor = async (owner: Machine, workspaceId: string, worktreeKey: string) => {
    const before = app.renders();
    for (let index = 0; index < 10; index += 1) {
      act(() => owner.write([web("a", `l${index}`)], workspaceId, worktreeKey));
      await advance();
    }
    return app.renders() - before;
  };
  expect(await rendersFor(local, "y", "main")).toBe(0);
  expect(await rendersFor(hosts[HOST_A], "p", "main")).toBe(0);
  // The sidebar shows the tabs of its worktrees.
  expect(await rendersFor(local, "x", "wt:feat")).toBe(10);
  expect(app.labels("y", Y.repoRoot)).toEqual(["l9"]);
});

it("follows a parked SSH project on direct and workspace-wide change announcements under 5 s", async () => {
  const S: RegisteredProject = {
    workspaceId: "ssh:box-a:/srv/s",
    repoRoot: "/srv/s",
    target: { kind: "ssh", hostId: "box-a" },
  };
  const S_FEATURE = featureOf(S.repoRoot);
  local.write([web("a")], S.workspaceId, "main");
  local.write([web("f")], S.workspaceId, "wt:feat");
  const app = await openWindow({ projects: [X, S] });
  await advance(10_000);
  expect(app.tabs(S.workspaceId, S.repoRoot)).toEqual(["a"]);
  expect(app.tabs(S.workspaceId, S_FEATURE)).toEqual(["f"]);

  local.announces = false;
  local.write([web("a"), web("b")], S.workspaceId, "main");
  act(() => emit("workspace_layout_changed", { workspaceId: S.workspaceId, worktreeKey: "main", revision: "2" }));
  await advance(2_000);
  expect(app.tabs(S.workspaceId, S.repoRoot)).toEqual(["a", "b"]);

  // A workspace-wide announcement (`worktreeKey: null`, e.g. from an `ext:` remap or host
  // reconnect) wakes every parked worktree of that SSH project without waiting for focus.
  local.write([web("f"), web("g")], S.workspaceId, "wt:feat");
  act(() => emit("workspace_layout_changed", { workspaceId: S.workspaceId, worktreeKey: null, revision: "2" }));
  await advance(2_000);
  expect(app.tabs(S.workspaceId, S_FEATURE)).toEqual(["f", "g"]);
});

it("reads fresh after a stream-break reconnect instead of waiting for long-poll timeout, for paired and SSH projects", async () => {
  hosts[HOST_A].write([web("before")], "p", "main");
  const app = await openWindow({ open: P, projects: [P] });
  await advance(2_000);
  expect(app.tabs(P.workspaceId, P.repoRoot)).toEqual(["before"]);

  // The paired owner restarts and lands on the same revision with a new start id; the parked
  // long-poll stays blocked until the stream-break announcement breaks it and reads fresh.
  hosts[HOST_A].documents.set("p/main", {
    workspaceId: "p",
    worktreeKey: "main",
    revision: 1,
    startId: "start-restarted",
    tabs: [web("after-restart")],
  });
  act(() => hosts[HOST_A].announce({ workspaceId: null }));
  await advance(2_000);
  expect(app.tabs(P.workspaceId, P.repoRoot)).toEqual(["after-restart", "before"]);
  app.quit();

  // Same for an SSH project whose linked host reconnects (announced with workspaceId, null, 0).
  const S: RegisteredProject = {
    workspaceId: "ssh:box-a:/srv/s",
    repoRoot: "/srv/s",
    target: { kind: "ssh", hostId: "box-a" },
  };
  local.write([web("ssh-before")], S.workspaceId, "main");
  const sshApp = await openWindow({ open: S, projects: [S] });
  await advance(2_000);
  expect(sshApp.tabs(S.workspaceId, S.repoRoot)).toEqual(["ssh-before"]);

  local.documents.set(`${S.workspaceId}/main`, {
    workspaceId: S.workspaceId,
    worktreeKey: "main",
    revision: 1,
    startId: "ssh-start-restarted",
    tabs: [web("ssh-after-restart")],
  });
  act(() => emit("workspace_layout_changed", { workspaceId: S.workspaceId, worktreeKey: null, revision: "0" }));
  await advance(2_000);
  expect(sshApp.tabs(S.workspaceId, S.repoRoot)).toEqual(["ssh-after-restart", "ssh-before"]);
});

it("does not call readAgain on non-reconnect workspace-wide announcements for the shown worktree", async () => {
  const S: RegisteredProject = {
    workspaceId: "ssh:box-a:/srv/s",
    repoRoot: "/srv/s",
    target: { kind: "ssh", hostId: "box-a" },
  };
  local.write([web("a")], S.workspaceId, "main");
  const app = await openWindow({ open: S, projects: [S] });
  await advance(2_000);
  expect(app.tabs(S.workspaceId, S.repoRoot)).toEqual(["a"]);

  const readsBefore = local.reads.filter((key) => key === `${S.workspaceId}/main`).length;
  // A non-zero revision workspace-wide announcement is a normal edit, not a reconnect; the shown
  // worktree keeps its parked long-poll instead of triggering a fresh read.
  act(() => emit("workspace_layout_changed", { workspaceId: S.workspaceId, worktreeKey: null, revision: "2" }));
  await advance(1_500);
  expect(local.reads.filter((key) => key === `${S.workspaceId}/main`).length).toBe(readsBefore);

  // A reconnect announcement (revision 0) does trigger a fresh read.
  act(() => emit("workspace_layout_changed", { workspaceId: S.workspaceId, worktreeKey: null, revision: "0" }));
  await advance(1_500);
  expect(local.reads.filter((key) => key === `${S.workspaceId}/main`).length).toBeGreaterThan(readsBefore);
});
