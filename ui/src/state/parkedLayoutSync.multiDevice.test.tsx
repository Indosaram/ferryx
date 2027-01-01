import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { saveBrowserSettings } from "../lib/browserSettings";
import { localPaneSessionId, planLocalPaneUpdate } from "../lib/localPaneRebind";
import type { PairedHostOperationRequest } from "../lib/pairedDaemonProject";
import type { PersistedWorkspaceSession, RegisteredProject, TerminalSession, Worktree } from "../lib/types";
import { readSharedTabPanes } from "../remote/remoteSidebarSource";
import { canonicalJson, deepEqualJson, inDocumentOrder, toSharedLayout, wireWorktreeKey, type SharedLayout, type SharedPane, type SharedTab } from "./layoutSync";
import { workspaceReducer, type WorkspaceAction, type WorkspaceState } from "./workspaceStore";

/*
 * Two or three whole windows on one owner that holds two projects of two worktrees each, and in one of
 * them a folder that another project id left behind, whose worktree has the same slug. Every window has
 * its own copy of the modules and runs the real store, reducer, restore, loop on screen and passes over
 * what is parked (`useLayoutSync`, `useParkedLayoutSync`). Only the owner is a model, reached through
 * the native calls a window makes; it has no merge of its own.
 *
 * The checks at the end are for every worktree. A tab, pane, name or pin that is lost is never excused;
 * the unsent ones a person gave up, with a removed worktree or the restore of browser tabs, are not checked.
 * What is not checked and what is excused is counted by reason, and the counts are printed.
 *
 *   LAYOUT_SIM_SEEDS=3000 LAYOUT_SIM_FROM=1 bun run test src/state/parkedLayoutSync.multiDevice.test.tsx
 */
const SEEDS = Number(process.env.LAYOUT_SIM_SEEDS ?? 100);
const FROM = Number(process.env.LAYOUT_SIM_FROM ?? 1);
const STEPS = 40;
/** Longer than every back-off and wait of a loop and of the passes together. */
const IDLE_MS = 240_000;
const RELAY = "https://relay.example";
const MACHINE = "machine-a";
const EPOCH = "7";
const PROXY = "daemon-session:";

const wire = <Value,>(value: Value): Value => JSON.parse(JSON.stringify(value)) as Value;
const idsOf = (tabs: readonly { id: string }[]) => tabs.map((tab) => tab.id);
const later = (ms: number) => new Promise<void>((resolve) => { setTimeout(resolve, ms); });
const refused = (code: string, details: Record<string, unknown> = {}) => Object.assign(new Error(code), { code, details });
/** How the daemon here passes on what a paired machine refused: its own words in `machineError`, or none without an answer. */
function overPairing(error: unknown): unknown {
  const { code, details } = error as { code?: string; details: Record<string, unknown> };
  if (!code) return error;
  const machineError = code === "SESSION_NOT_FOUND"
    ? { code, message: code, retryable: false, requestId: "00000000-0000-4000-8000-000000000001", details }
    : null;
  return { code, machineError, requestId: null, ambiguous: false };
}
const pick = <Item,>(items: readonly Item[], n: number): Item | undefined => items[n % items.length];
const kindOf = (problem: string) => problem.split(":")[0];
/** React renders only when `act` ends, and a window renders long before the next answer: so time goes on in short steps. */
const RENDER_MS = 100;
async function advance(ms: number): Promise<void> {
  let left = ms;
  do {
    const step = Math.min(left, RENDER_MS);
    await act(async () => { await vi.advanceTimersByTimeAsync(step); });
    left -= step;
  } while (left > 0);
}

function randomFrom(seed: number): () => number {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let mixed = Math.imul(state ^ (state >>> 15), state | 1);
    mixed ^= mixed + Math.imul(mixed ^ (mixed >>> 7), mixed | 61);
    return ((mixed ^ (mixed >>> 14)) >>> 0) / 2 ** 32;
  };
}

type Leaf = Extract<SharedPane, { type: "leaf" }>;
const leavesOf = (pane: SharedPane | null | undefined): Leaf[] =>
  !pane ? [] : pane.type === "leaf" ? [pane] : [...leavesOf(pane.first), ...leavesOf(pane.second)];
const rootRatio = (tab: SharedTab) => (tab.paneTree?.type === "split" ? tab.paneTree.ratio : null);
/** A session keeps its first id as its name when a restart of the owner gives it another. */
const nameOf = (sessionId: string) => sessionId.replace(/-r\d+$/, "");
const placesOf = (tabs: SharedTab[]) => new Map(tabs.flatMap((tab) => leavesOf(tab.paneTree).map((leaf) => [nameOf(leaf.backendSessionId), tab.id] as const)));
const shapeOf = (tab: SharedTab) => canonicalJson([leavesOf(tab.paneTree).map((leaf) => nameOf(leaf.backendSessionId)).sort(), rootRatio(tab)]);
const givenNameOf = (tab: SharedTab) => (tab.paneTree ? tab.customLabel ?? "" : tab.label);
const asRead = (tabs: SharedTab[]) => tabs.map(({ customLabel, unpinned: _mark, ...tab }) => (customLabel ? { ...tab, customLabel } : tab));
const panesOf = (shape: unknown) => canonicalJson((JSON.parse(String(shape)) as unknown[])[0]);

function mapLeaves(pane: SharedPane, change: (leaf: Leaf) => SharedPane | null): SharedPane | null {
  if (pane.type === "leaf") return change(pane);
  const first = mapLeaves(pane.first, change);
  const second = mapLeaves(pane.second, change);
  return first && second ? { ...pane, first, second } : first ?? second;
}
/** `remove_leaves` of the daemon. */
const withoutSessions = (tabs: SharedTab[], isGone: (sessionId: string) => boolean): SharedTab[] => tabs.flatMap((tab) => {
  if (!tab.paneTree) return [tab];
  const paneTree = mapLeaves(tab.paneTree, (leaf) => (isGone(leaf.backendSessionId) ? null : leaf));
  return paneTree ? [{ ...tab, paneTree }] : [];
});
/**
 * `keep_one_leaf` of the daemon: a new leaf of a pane that still has the one `stored` shows it in goes, and
 * one the daemon placed gives way to that of a window.
 */
function withOneLeaf(stored: SharedTab[], tabs: SharedTab[]): SharedTab[] {
  const leavesIn = (of: SharedTab[]) => of.flatMap((tab) => leavesOf(tab.paneTree).map((leaf) => ({
    name: nameOf(leaf.backendSessionId), key: `${tab.id} ${leaf.leafId}`, isPlaced: leaf.leafId.startsWith("pane:owner-") && tab.id === leaf.leafId.replace("pane:", "tab:"),
  })));
  const before = new Set(leavesIn(stored).map(({ name, key }) => `${name} ${key}`));
  const leaves = leavesIn(tabs).map((leaf) => ({ ...leaf, isNew: !before.has(`${leaf.name} ${leaf.key}`) }));
  const spare = new Set(leaves.filter(({ name, isNew, isPlaced }) => {
    const same = leaves.filter((other) => other.name === name);
    const isBrought = same.some((other) => other.isNew && !other.isPlaced) && !same.some((other) => !other.isNew && !other.isPlaced);
    return isBrought ? isPlaced : isNew && same.some((other) => !other.isNew);
  }).map(({ name, key }) => `${name} ${key}`));
  return tabs.flatMap((tab) => {
    if (!tab.paneTree) return [tab];
    const paneTree = mapLeaves(tab.paneTree, (leaf) => (spare.has(`${nameOf(leaf.backendSessionId)} ${tab.id} ${leaf.leafId}`) ? null : leaf));
    return paneTree ? [{ ...tab, paneTree }] : [];
  });
}
const beside = (first: SharedPane, second: SharedPane): SharedPane => ({ type: "split", direction: "horizontal", ratio: 0.5, first, second });

/** `validate_layout_tabs` of the daemon. */
function isAccepted(tabs: SharedTab[]): boolean {
  const isUnique = (ids: string[]) => new Set(ids).size === ids.length && ids.every((id) => id.trim());
  const depth = (pane: SharedPane): number => (pane.type === "leaf" ? 1 : 1 + Math.max(depth(pane.first), depth(pane.second)));
  return tabs.length <= 128 && isUnique(idsOf(tabs)) && tabs.every(({ paneTree }) => {
    const ids = leavesOf(paneTree).map((leaf) => leaf.leafId);
    return !paneTree || (isUnique(ids) && ids.length <= 32 && depth(paneTree) <= 16);
  });
}

/** The panes a window placed and those only the daemon did (`PanesOf` in placement.rs). */
function placedBy(tabs: SharedTab[]) {
  const leaves = tabs.flatMap((tab) => leavesOf(tab.paneTree));
  const isDaemons = (leaf: Leaf) => leaf.leafId.startsWith("pane:owner-");
  const names = (some: Leaf[]) => new Set(some.map((leaf) => nameOf(leaf.backendSessionId)));
  const byWindow = names(leaves.filter((leaf) => !isDaemons(leaf)));
  return { byWindow, byDaemon: new Set([...names(leaves.filter(isDaemons))].filter((name) => !byWindow.has(name))) };
}

// The owner's two projects, and what each document of theirs is about.
const projectIds = ["x", "y"] as const;
type ProjectId = (typeof projectIds)[number];
const rootOf = (project: ProjectId) => `/repo/${project}`;
const row = (path: string, slug?: string): Worktree => ({
  path, head: "", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null,
  ...(slug ? { identity: { wsId: path.split("/").at(-2)!, slug } } : {}),
});
type Place = { key: string; project: ProjectId; worktreeKey: string; row: Worktree; path: string };
const placeOf = (key: string, project: ProjectId, listed: Worktree): Place =>
  ({ key, project, worktreeKey: wireWorktreeKey(listed, rootOf(project), project)!, row: listed, path: listed.path });
const places: readonly Place[] = [
  ...projectIds.flatMap((project) => [
    placeOf(`${project}/main`, project, row(rootOf(project))),
    placeOf(`${project}/feat`, project, row(`${rootOf(project)}/.ferryx-worktrees/${project}/feat`, "feat")),
  ]),
  // Left behind by another project id. The owner names a worktree only in its project's own folder.
  placeOf("x/left", "x", row("/repo/x/.ferryx-worktrees/old/feat")),
];
const placeAt = (project: string, worktreeKey: string) => {
  const place = places.find((each) => each.project === project && each.worktreeKey === worktreeKey);
  if (!place) throw new Error(`no document ${project} ${worktreeKey}`);
  return place;
};

const OPS = [
  "switch worktree", "switch worktree", "switch worktree", "switch worktree", "switch project", "switch project", "switch project",
  "open browser", "open browser", "open terminal", "open terminal", "close browser", "close browser", "close terminal", "close terminal",
  "open browser elsewhere", "open terminal elsewhere", "close browser elsewhere", "close browser elsewhere", "close browser elsewhere", "close session elsewhere",
  "close pane", "close without the layouts", "reorder", "reorder", "rename", "rename", "name terminal", "pin", "split", "split", "ratio",
  "detach pane", "merge tabs", "go offline", "go offline", "come back", "come back", "come back", "restart", "restart without browser tabs",
  "owner restarts", "phone launch", "phone launch", "drop a document", "drop a document",
  "remove worktree", "make worktree again", "make worktree again", "remove project", "add project", "add project",
] as const;
const LOSSES = ["lose an answer", "lose a put", "kill"] as const;
type Op = (typeof OPS)[number] | (typeof LOSSES)[number];
/** `at` names what the step makes, so that dropping another step renames nothing. */
type Step = { at: number; op: Op; device: number; a: number; b: number; gap: number };

function stepsOf(seed: number, extra: readonly Op[]): { devices: number; steps: Step[] } {
  const random = randomFrom(seed);
  const int = (below: number) => Math.floor(random() * below);
  const devices = 2 + int(2);
  const ops: readonly Op[] = [...OPS, ...extra];
  const gaps = [0, 50, 310, 700, 2_000, 6_000, 20_000];
  return {
    devices,
    steps: Array.from({ length: STEPS }, (_, at): Step => ({
      at, op: ops[int(ops.length)], device: int(devices), a: int(1_000), b: int(1_000), gap: gaps[int(gaps.length)],
    })),
  };
}

type LoopOptions = Parameters<typeof import("./layoutSync").createLayoutSyncLoop>[0];

/** What a window's native calls and its loops tell the simulation, set for the device that uses it now. */
type Bridge = {
  invoke: (command: string, args: Record<string, unknown>) => Promise<unknown>;
  /** A loop of the document read the layout to send it. */
  onRead: (workspaceId: string, worktreeKey: string) => void;
  /** The window shows this document now, or had the same content already. */
  onShown: (shared: SharedLayout, isApplied: boolean) => void;
};

/** One window's own copy of the modules, with only the native boundary replaced and its loops watched. */
async function loadWindow() {
  const held: { bridge: Bridge | null } = { bridge: null };
  const listeners = new Map<string, Set<(event: { payload: unknown }) => void>>();
  vi.resetModules();
  vi.doMock("@tauri-apps/api/core", async (importOriginal) => ({
    ...(await importOriginal<typeof import("@tauri-apps/api/core")>()),
    isTauri: () => true,
    invoke: (command: string, args: Record<string, unknown> = {}) => (held.bridge ? held.bridge.invoke(command, args) : new Promise(() => {})),
  }));
  vi.doMock("@tauri-apps/api/event", async (importOriginal) => ({
    ...(await importOriginal<typeof import("@tauri-apps/api/event")>()),
    listen: async (name: string, handler: (event: { payload: unknown }) => void) => {
      const handlers = listeners.get(name) ?? new Set<(event: { payload: unknown }) => void>();
      listeners.set(name, handlers.add(handler));
      return () => { handlers.delete(handler); };
    },
  }));
  // Only a development build keeps copies for a hot reload.
  vi.doMock("./hmrWorkspaceState", () => ({
    getHmrWorkspaceState: () => null, setHmrWorkspaceState: () => {}, clearHmrWorkspaceState: () => {},
  }));
  vi.doMock("./layoutSync", async (importOriginal) => {
    const real = await importOriginal<typeof import("./layoutSync")>();
    // A loop is made right after its document's record was looked up.
    let opened: [workspaceId: string, worktreeKey: string] = ["", ""];
    return {
      ...real,
      publishedFor: (workspaceId: string, worktreeKey: string) => {
        opened = [workspaceId, worktreeKey];
        return real.publishedFor(workspaceId, worktreeKey);
      },
      createLayoutSyncLoop: (options: LoopOptions) => {
        const [workspaceId, worktreeKey] = opened;
        const shown = (shared: SharedLayout, isApplied: boolean) => held.bridge?.onShown({ ...shared, workspaceId, worktreeKey }, isApplied);
        return real.createLayoutSyncLoop({
          ...options,
          readLocal: () => {
            const tabs = options.readLocal();
            if (tabs) held.bridge?.onRead(workspaceId, worktreeKey);
            return tabs;
          },
          onDocument: (shared) => {
            options.onDocument?.(shared);
            shown(shared, false);
          },
          applyRemote: (shared) => {
            const answer = options.applyRemote(shared);
            if (!(answer instanceof Promise)) {
              if (answer) shown(shared, true);
              return answer;
            }
            return answer.then((tabs) => {
              if (tabs) shown(shared, true);
              return tabs;
            });
          },
        });
      },
    };
  });
  const [store, sync, parked, access, restore, memories, snapshots, hosts, persistence, rebind] = await Promise.all([
    import("./workspaceStore"), import("./useLayoutSync"), import("./useParkedLayoutSync"), import("./workspaceOwnerAccess"),
    import("./workspaceRestore"), import("./layoutMemories"), import("./workspaceSnapshotCache"), import("./remoteHostStore"),
    import("../lib/sessionPersistence"), import("../lib/pairedPaneRebind"),
  ]);
  return { held, listeners, ...rebind, ...store, ...sync, ...parked, ...access, ...restore, ...memories, ...snapshots, ...hosts, ...persistence };
}
type WindowModules = Awaited<ReturnType<typeof loadWindow>>;

type Shown = { open: RegisteredProject; projects: readonly RegisteredProject[]; listed: Record<string, Worktree[]> };

/** The part of App that keeps layouts: the store, the restore and both syncs. */
function renderWindow(modules: WindowModules, initial: Shown) {
  return renderHook((shown: Shown) => {
    const { workspaceId } = shown.open;
    const store = modules.useWorkspaceStore({ workspaceId, initialWorktrees: shown.listed[workspaceId] });
    const live = () => store.activity.getState();
    const accessTo = (id: string) => modules.createOwnedWorkspaceAccess(id, {
      isMounted: () => live().workspaceId === id, getState: live, dispatch: store.dispatchWorkspaceAction,
    });
    const isRestored = modules.useWorkspaceRestore({
      workspaceId, recoveredFromHmr: false, enabled: true, restoreWorkspace: store.restoreWorkspace,
      reconcileLocalSessions: () => modules.wakeLocalSessionRecovery(workspaceId),
    }) === "restored";
    const adapter = modules.usePairedLayoutAdapter(shown.open);
    modules.useLayoutSync({
      project: shown.open, projects: shown.projects, state: store.state, dispatch: store.dispatchWorkspaceAction, enabled: isRestored, adapter,
      getState: () => (live().workspaceId === store.state.workspaceId ? live() : store.state),
    });
    modules.useParkedLayoutSync({
      projects: shown.projects, openWorkspaceId: workspaceId, isOpenRegistered: true, state: store.state, listedWorktrees: shown.listed,
      getState: (id) => accessTo(id).getState(), dispatch: (id, action) => accessTo(id).dispatch(action), enabled: true,
    });
    return { store, accessTo };
  }, { initialProps: initial });
}

/** The tree of a tab closed or merged into another; what someone else has in it stays. */
const GONE = "gone";

/** What a person did to one thing, and every edit that the device had been shown by then. */
type Edit = {
  id: number;
  by: string;
  field: "label" | "pinned" | "tree" | "order" | "place";
  target: string;
  value: unknown;
  before: ReadonlySet<number>;
  isMove: boolean;
};
/** The order in which the owner took the edits into a document: of several that nobody replaced knowingly, the first one holds. */
type Ranks = Map<number, number>;
/** A window let go of a worktree that left the listing, with the edits of its own up to `upTo` that the owner never got. */
type LetGo = { by: string; place: Place; upTo: number; unsent: ReadonlySet<number> };
type OwnedSession = {
  name: string; id: string; place: Place; isLive: boolean; isUnclaimed: boolean; isNamed: boolean; isRemoved: boolean; from?: string;
};
/** A put: what its device knew when it left, and what it says of each tab otherwise than the owner's document did. */
type Flight = { place: Place; by: string; known: ReadonlySet<number>; sent: SharedTab[]; onto: SharedTab[] };
/** How often each thing was checked, or was not. */
type Counts = Map<string, number>;
type Verdict = { wrong: string[]; excused: string[]; counts: Counts };
/** The pin and the name a document gives each tab, each as one word to compare. */
const valueWord = (field: "label" | "pinned", id: string, value: unknown) => `${field} ${id} ${String(value)}`;
const valuesOf = (tabs: SharedTab[]) => new Set(tabs.flatMap((tab) => [valueWord("pinned", tab.id, tab.pinned), valueWord("label", tab.id, givenNameOf(tab))]));
/** What one device knows of one document. */
type Known = { seen: Set<number>; read: Set<number>; order: string[]; received: SharedLayout | null };
type Device = {
  id: string;
  isPaired: boolean;
  isOnline: boolean;
  /** Being restarted; nobody can edit then. */
  isBusy: boolean;
  /** Counts its processes: an answer to one that ended reaches nobody. */
  process: number;
  modules: WindowModules;
  projects: Record<ProjectId, RegisteredProject>;
  shown: Shown;
  view: ReturnType<typeof renderWindow> | null;
  file: PersistedWorkspaceSession | null;
  savers: Map<string, ReturnType<typeof setTimeout>>;
  known: Record<string, Known>;
  closing: Set<string>;
  loss: "answer" | "put" | null;
  flights: Set<Flight>;
};

async function simulation(seed: number, count: number, { isQuick = false } = {}) {
  const random = randomFrom(seed ^ 0x5bd1e995);
  const latency = () => {
    const kind = random();
    const amount = random();
    return isQuick || kind < 0.3 ? 0 : Math.floor(amount * (kind < 0.7 ? 200 : kind < 0.95 ? 2_500 : 6_000));
  };
  const crashes: unknown[] = [];
  const run = (work: Promise<unknown>) => { void work.catch((error: unknown) => crashes.push(error)); };

  // What was done, for the check at the end.
  const edits: Edit[] = [];
  const openedTabs = new Set<string>();
  const closedTabs = new Set<string>();
  const closedSessions = new Set<string>();
  /** The puts whose answer never came: the known limit applies to what they changed. */
  const unanswered: Flight[] = [];
  const held = new Set<string>();
  const opened = new Map<string, { by: string; place: Place; at: number }>();
  const letGo: LetGo[] = [];
  /** Browser tabs no document held yet when a restart left all browser tabs out. */
  const unrestored = new Set<string>();
  /** Browser tabs whose document a full store dropped while their worktree was removed. */
  const leftBehind = new Set<string>();
  const closers = new Map<string, string>();
  const closedAt = new Map<string, number>();
  const goneTabs = new Set<string>();
  /** Edits of a tab that whoever made them closed before the owner had them. */
  const givenUp = new Set<number>();
  const story: string[] = [];
  const forced: Counts = new Map();

  // The owner: `put_layout_for`, `remove_panes_of`, the placement and the long poll of the daemon.
  const noDocument = ({ project, worktreeKey }: Place): SharedLayout => ({ workspaceId: project, worktreeKey, revision: 0, tabs: [] });
  const docs = new Map<string, SharedLayout>(places.map((place) => [place.key, noDocument(place)]));
  const docOf = (place: Place) => docs.get(place.key)!;
  let starts = 0;
  let uses = 0;
  /** When each document was last read or written, for the store that is full. */
  const usedAt = new Map<string, number>();
  /** The panes each dropped document showed, until somebody begins it again (`evicted` of the daemon's store). */
  const droppedPanes = new Map<string, string[]>();
  /** The documents the owner began again. What was closed in one before can return, once. */
  const begunAgain = new Set<string>();
  const ranks = new Map<string, Ranks>();
  const missing = new Set<string>();
  const removed = new Set<ProjectId>();
  const isListed = (place: Place) => !missing.has(place.key) && !removed.has(place.project);
  const rowsOf = (project: ProjectId) => places.filter((place) => place.project === project && !missing.has(place.key)).map((place) => place.row);
  let isDown = false;
  /** For a while after its start the owner still restores panes, and its list is not complete. */
  let restoresUntil = 0;
  const isRestoring = () => Date.now() < restoresUntil;
  const sessions = new Map<string, OwnedSession>();
  const history = new Map<string, ReadonlySet<number>>();
  const documents = new Map<string, SharedTab[]>();
  /** Of each window and document: the newest start it had, and what it still said of the dropped one that the one begun instead did not. */
  const carried = new Map<string, { begun: number; values: Set<string> }>();
  /**
   * The values in each document that came over from the dropped one: with a window that had only that one until
   * then, which cannot tell a pin or a name changed since from one that the new document never held.
   */
  const carriedOver = new Map<string, Set<string>>();
  const numberOf = (startId: string | undefined) => Number(startId?.slice("start-".length) ?? 0);
  function hear(device: Device, place: Place, shared: SharedLayout) {
    const begun = numberOf(shared.startId);
    const key = `${device.id} ${place.key}`;
    const had = carried.get(key);
    const raw = documents.get(versionOf(place, shared));
    if (!raw || begun <= (had?.begun ?? 0)) return;
    const said = valuesOf(raw);
    carried.set(key, { begun, values: new Set([...valuesOf([...readShared(device, place), ...shared.tabs])].filter((value) => !said.has(value))) });
  }
  const polls = new Set<() => void>();
  const wake = () => { for (const poll of [...polls]) poll(); };
  const sessionOf = (id: string) => sessions.get(nameOf(id));
  const versionOf = ({ key }: Place, { startId, revision }: Pick<SharedLayout, "startId" | "revision">) => `${key}/${startId}/${revision}`;
  const historyOf = (place: Place, doc: Pick<SharedLayout, "startId" | "revision">) => history.get(versionOf(place, doc)) ?? new Set<number>();

  /** Tells the window of `device` something, unless the news is lost with the connection. */
  function emit(device: Device, name: string, payload: unknown) {
    if (!device.isOnline || isDown || !device.view) return;
    for (const handler of [...device.modules.listeners.get(name) ?? []]) handler({ payload });
  }
  function announce(device: Device, change: { workspaceId: string | null; worktreeKey?: string | null; revision?: number }) {
    const payload = { worktreeKey: null, revision: null, ...change };
    if (device.isPaired) emit(device, "paired_workspace_layout_changed", { ...payload, hostId: hostIdOf(device) });
    else emit(device, "workspace_layout_changed", payload);
  }

  function write(place: Place, tabs: SharedTab[], known: ReadonlySet<number>, by?: Device) {
    const before = docOf(place);
    const said = valuesOf(before.tabs);
    for (const tab of before.tabs) if (tab.paneTree && !tabs.some((other) => other.id === tab.id)) goneTabs.add(tab.id);
    const doc = { ...before, startId: before.startId ?? `start-${starts += 1}`, revision: before.revision + 1, tabs: wire(tabs) };
    docs.set(place.key, doc);
    usedAt.set(place.key, uses += 1);
    for (const tab of doc.tabs) held.add(tab.id);
    documents.set(versionOf(place, doc), doc.tabs);
    const had = by && carried.get(`${by.id} ${place.key}`);
    const over = carriedOver.get(place.key) ?? new Set<string>();
    carriedOver.set(place.key, over);
    for (const value of valuesOf(doc.tabs)) {
      if (!said.has(value)) {
        if (by && begunAgain.has(place.key) && ((had?.begun ?? 0) < numberOf(doc.startId) || had?.values.has(value))) over.add(value);
        else over.delete(value);
      }
      had?.values.delete(value);
    }
    const taken = new Set([...historyOf(place, before), ...known]);
    const rank = ranks.get(place.key) ?? new Map<number, number>();
    for (const id of taken) if (!rank.has(id)) rank.set(id, rank.size);
    ranks.set(place.key, rank);
    history.set(versionOf(place, doc), taken);
    for (const leaf of doc.tabs.flatMap((tab) => leavesOf(tab.paneTree))) {
      const session = sessionOf(leaf.backendSessionId);
      if (session) session.isNamed = true;
    }
    const names = before.revision > 0 ? [] : droppedPanes.get(place.key) ?? [];
    if (before.revision === 0) droppedPanes.delete(place.key);
    for (const name of names) if (!placesOf(doc.tabs).has(name)) run(placeDropped(name, place));
    wake();
    for (const device of devices) announce(device, { workspaceId: place.project, worktreeKey: place.worktreeKey, revision: doc.revision });
  }

  /** The owner has no document there any more; the next write begins it again. */
  function drop(place: Place) {
    for (const tab of docOf(place).tabs) {
      held.delete(tab.id);
      if (!tab.paneTree && missing.has(place.key)) leftBehind.add(tab.id);
    }
    if (docOf(place).revision > 0) droppedPanes.set(place.key, [...placesOf(docOf(place).tabs).keys()]);
    docs.set(place.key, noDocument(place));
    usedAt.delete(place.key);
    ranks.delete(place.key);
    carriedOver.delete(place.key);
    begunAgain.add(place.key);
    wake();
  }

  /** `eviction_victim` of the daemon: of a full store, the longest unused document, one without an open pane first. */
  function leastUsed(): Place | undefined {
    const showsOpen = (place: Place) => Number([...placesOf(docOf(place).tabs).keys()].some((name) => sessions.get(name)?.isLive));
    return places.filter((place) => docOf(place).revision > 0)
      .sort((one, other) => showsOpen(one) - showsOpen(other) || (usedAt.get(one.key) ?? 0) - (usedAt.get(other.key) ?? 0))[0];
  }

  function record(by: string, known: ReadonlySet<number>, field: Edit["field"], target: string, value: unknown, isMove = false): number {
    const id = edits.length;
    edits.push({ id, by, field, target, value, before: new Set(known), isMove });
    return id;
  }

  /** Only the panes of a paired machine are hidden by the daemon here from the moment they are closed. */
  const isHidden = (device: Device, id: string) => device.isPaired && device.closing.has(nameOf(id));

  /** `restore_hidden`: a pane this device is still closing stays in the document until the owner ended it. */
  function restoreHidden(stored: SharedTab[], sent: SharedTab[], hides: (sessionId: string) => boolean): SharedTab[] {
    const tabs = [...sent];
    stored.forEach((tab, position) => {
      const lost = leavesOf(tab.paneTree).filter((leaf) => hides(leaf.backendSessionId));
      if (!tab.paneTree || lost.length === 0) return;
      const index = tabs.findIndex((other) => other.id === tab.id);
      const withLost = (tree: SharedPane | null) => lost.reduce<SharedPane | null>((all, leaf) => (all ? beside(all, leaf) : leaf), tree);
      if (index < 0) {
        tabs.splice(Math.min(position, tabs.length), 0, { ...tab, paneTree: withLost(null) });
        return;
      }
      const visible = withoutSessions([tab], hides)[0]?.paneTree ?? null;
      const shown = tabs[index].paneTree;
      const pinned = tabs[index].pinned || (tab.pinned && visible === null && !tabs[index].unpinned);
      tabs[index] = { ...tabs[index], pinned, paneTree: deepEqualJson(shown, visible) ? tab.paneTree : withLost(shown) };
    });
    return tabs;
  }

  /** `keep_one_place`: takes panes out of the project's other documents, and answers `tabs` without those placed there. */
  function keepOnePlace(place: Place, tabs: SharedTab[]): SharedTab[] {
    const placed = placedBy(tabs);
    const before = placedBy(docOf(place).tabs);
    const elsewhere = new Set<string>();
    for (const other of places) {
      if (other.project !== place.project || other.key === place.key || !isListed(other)) continue;
      const there = placedBy(docOf(other).tabs);
      const isGone = (name: string) => there.byDaemon.has(name)
        && (placed.byWindow.has(name) || (placed.byDaemon.has(name) && !before.byDaemon.has(name)));
      if ([...there.byDaemon].some(isGone)) write(other, withoutSessions(docOf(other).tabs, (id) => isGone(nameOf(id))), new Set());
      for (const name of there.byWindow) elsewhere.add(name);
    }
    return withoutSessions(tabs, (id) => placed.byDaemon.has(nameOf(id)) && elsewhere.has(nameOf(id)));
  }

  const withCurrentIds = (tabs: SharedTab[]) => tabs.map((tab) => ({
    ...tab,
    paneTree: tab.paneTree && mapLeaves(tab.paneTree, (leaf) => ({ ...leaf, backendSessionId: sessionOf(leaf.backendSessionId)?.id ?? leaf.backendSessionId })),
  }));

  type Base = { revision: number; startId: string | undefined };

  function put(device: Device, place: Place, base: Base, tabs: SharedTab[], known: ReadonlySet<number>) {
    const hides = (id: string) => isHidden(device, id);
    const serve = () => wire({ ...docOf(place), tabs: withoutSessions(docOf(place).tabs, hides) });
    usedAt.set(place.key, uses += 1);
    const isBase = docOf(place).revision === base.revision && (!base.startId || base.startId === docOf(place).startId);
    if (!isBase) return { layout: serve(), conflict: true };
    // A pane the loop holds back until the owner confirms it is not in the document yet.
    const shown = readShared(device, place);
    const isHeldBack = (each: Edit) => each.by === device.id && each.field === "place"
      && placesOf(shown).has(each.target) && !placesOf(tabs).has(each.target);
    // A pane that ended for good stays in the document that shows its end and is not brought into another.
    const current = placesOf(docOf(place).tabs);
    const isOver = (session: OwnedSession | undefined) => session !== undefined && (session.isRemoved || (!session.isLive && !current.has(session.name)));
    const kept = withoutSessions(restoreHidden(docOf(place).tabs, withCurrentIds(tabs), hides), (id) => isOver(sessionOf(id)));
    write(place, keepOnePlace(place, withOneLeaf(docOf(place).tabs, kept)), new Set([...known].filter((id) => !isHeldBack(edits[id]))), device);
    return { layout: serve(), conflict: false };
  }

  /** The end of a session, which the owner takes out of every layout unless it was asked not to. */
  function endSession(name: string, removesPanes: boolean) {
    const session = sessions.get(name)!;
    session.isLive = false;
    if (!removesPanes) return;
    session.isRemoved = true;
    for (const place of places) {
      if (placesOf(docOf(place).tabs).has(name)) write(place, withoutSessions(docOf(place).tabs, (id) => nameOf(id) === name), new Set());
    }
  }

  async function placeWithoutDesktop(session: OwnedSession, wait: number) {
    await later(wait);
    while (isDown) await later(1_000);
    if (!session.isNamed) giveTab(session, session.place);
  }

  /** `place_dropped_panes`: a running pane that only the dropped document showed gets a tab in the one begun instead. */
  async function placeDropped(name: string, place: Place) {
    await later(10_000);
    while (isDown) await later(1_000);
    const session = sessions.get(name);
    if (session && !places.some((each) => placesOf(docOf(each).tabs).has(name))) giveTab(session, place);
  }

  function giveTab(session: OwnedSession, place: Place) {
    if (!session.isLive || !isListed(place)) return;
    const tab: SharedTab = {
      id: `tab:owner-${session.id}`, kind: "terminal", label: "Terminal", pinned: false,
      paneTree: { type: "leaf", leafId: `pane:owner-${session.id}`, backendSessionId: session.id },
    };
    write(place, keepOnePlace(place, [...docOf(place).tabs, tab]), new Set());
  }

  function panesChanged() {
    for (const device of devices) {
      if (device.isPaired) emit(device, "paired_host_panes_changed", { hostId: hostIdOf(device) });
      else emit(device, "local_panes_changed", null);
    }
  }
  function openSession(name: string, place: Place, isUnclaimed: boolean) {
    const session: OwnedSession = { name, id: name, place, isLive: true, isUnclaimed, isNamed: false, isRemoved: false };
    sessions.set(name, session);
    run(placeWithoutDesktop(session, isUnclaimed ? latency() : 10_000));
    panesChanged();
    return session;
  }

  const reach = (device: Device) => {
    if (!device.isOnline) throw refused("HOST_UNAVAILABLE");
    if (isDown) throw refused(device.isPaired ? "MACHINE_SERVICE_UNAVAILABLE" : "DAEMON_UNAVAILABLE");
  };

  async function readDocument(device: Device, place: Place, after: number | undefined): Promise<SharedLayout> {
    reach(device);
    await later(latency());
    reach(device);
    const deadline = Date.now() + 25_000;
    // `wait_layout_for`: a document begun again can be back at the revision the window knows.
    const { startId } = docOf(place);
    const isHeld = () => docOf(place).revision === after && docOf(place).startId === startId;
    while (after !== undefined && isHeld() && Date.now() < deadline) {
      await new Promise<void>((resolve) => {
        const timer = setTimeout(done, deadline - Date.now());
        function done() {
          clearTimeout(timer);
          polls.delete(done);
          resolve();
        }
        polls.add(done);
      });
      reach(device);
    }
    if (docOf(place).revision > 0) usedAt.set(place.key, uses += 1);
    const answer = wire({ ...docOf(place), tabs: withoutSessions(docOf(place).tabs, (id) => isHidden(device, id)) });
    await later(latency());
    reach(device);
    return answer;
  }

  async function writeDocument(device: Device, place: Place, base: Base, tabs: SharedTab[]) {
    reach(device);
    const { loss, process } = device;
    device.loss = null;
    const known = new Set(device.known[place.key].read);
    const flight: Flight = { place, by: device.id, known, sent: wire(tabs), onto: docOf(place).tabs };
    device.flights.add(flight);
    await later(latency());
    if (isDown) {
      device.flights.delete(flight);
      throw refused("MACHINE_SERVICE_UNAVAILABLE");
    }
    if (removed.has(place.project)) {
      device.flights.delete(flight);
      throw refused("MACHINE_SERVICE_UNAVAILABLE");
    }
    flight.onto = docOf(place).tabs;
    if (!isAccepted(tabs)) crashes.push(new Error(`the owner refuses ${canonicalJson(tabs)}`));
    // Whoever goes offline, or loses the owner, meanwhile gets no answer.
    const answer = loss === "put" || !device.isOnline ? null : put(device, place, base, flight.sent, known);
    await later(latency());
    device.flights.delete(flight);
    if (answer && !loss && device.isOnline && !isDown && device.process === process) return answer;
    unanswered.push(flight);
    throw refused("TIMEOUT");
  }

  const continuityOf = (session: OwnedSession) => ({
    state: session.from ? (isRestoring() ? "restoring" : "restored") : "none", owned: true,
    ...(session.from ? { recoveredFrom: session.from } : {}),
    ...(!isRestoring() && !session.isNamed ? { awaitsTabIn: session.place.project, unclaimed: session.isUnclaimed } : {}),
  });
  /** A pane being restored has no process yet. */
  const isRunning = (session: OwnedSession) => session.isLive && !(session.from && isRestoring());
  const listedSessions = (device: Device) => [...sessions.values()].filter((session) => session.isLive && !isHidden(device, session.id));
  const localRows = (device: Device) => listedSessions(device).map((session) => ({
    sessionId: session.id, running: isRunning(session), daemonEpoch: EPOCH, worktreePath: session.place.path, workspaceId: session.place.project,
    continuity: continuityOf(session),
  }));
  const proxiesOf = (device: Device) => listedSessions(device).map((session) => ({
    sessionId: `${PROXY}${session.id}`, running: true, daemonEpoch: "9", worktreePath: session.place.path, workspaceId: device.projects[session.place.project].workspaceId,
  }));
  /** An ended session and one that was given another id are gone; the record says how. */
  function goneSession(id: string): Error {
    const session = sessionOf(id);
    if (session && session.isLive && session.id !== id) return refused("SESSION_NOT_FOUND", { replacementSessionId: session.id });
    if (session && !session.isLive) return refused("SESSION_NOT_FOUND", session.isRemoved ? { paneEnded: "closed" } : { paneEnded: "exited", paneMayReturn: false });
    return refused("SESSION_NOT_FOUND", { paneRecord: "none" });
  }
  const isThere = (id: string) => sessionOf(id)?.isLive === true && sessionOf(id)?.id === id;

  async function answerPaired(device: Device, { operation }: PairedHostOperationRequest): Promise<{ kind: string; data: unknown }> {
    if (operation.kind === "layoutGet") {
      const place = placeAt(operation.workspaceId, operation.worktreeKey ?? "");
      return { kind: "layout", data: await readDocument(device, place, operation.afterRevision) };
    }
    if (operation.kind === "layoutPut") {
      const place = placeAt(operation.workspaceId, operation.worktreeKey ?? "");
      const { conflict, layout } = await writeDocument(device, place, { revision: operation.baseRevision, startId: operation.baseStartId }, operation.tabs as SharedTab[]);
      return { kind: conflict ? "layoutConflict" : "layout", data: layout };
    }
    reach(device);
    await later(latency());
    reach(device);
    const target = (sessionId: string) => ({ machineId: MACHINE, daemonEpoch: EPOCH, sessionId });
    const rowOf = (session: OwnedSession) => ({
      target: target(session.id), workspaceId: session.place.project, worktree: null, cwd: session.place.path, cols: 120, rows: 36, running: isRunning(session),
      providerSession: null, startSequence: "0", endSequence: "0", continuity: continuityOf(session),
    });
    switch (operation.kind) {
      case "capabilities":
        return { kind: "capabilities", data: {
          apiVersion: 1, machineId: MACHINE, daemonEpoch: EPOCH, platform: "linux", accessScope: "machine", permission: "control",
          capabilities: ["terminalCreateV1", "layoutSyncV1", "paneContinuityV1"], limits: { directoryEntries: 1000, terminalSessions: 64 },
        } };
      case "sessions":
        return { kind: "sessions", data: {
          revision: "1", completeness: isRestoring() ? "partial" : "complete", unavailableWorkspaceIds: [],
          sessions: listedSessions(device).filter((session) => !operation.workspaceId || session.place.project === operation.workspaceId).map(rowOf),
        } };
      case "session": {
        const { sessionId } = operation;
        if (!isThere(sessionId)) throw goneSession(sessionId);
        return { kind: "session", data: { status: "running", session: rowOf(sessionOf(sessionId)!) } };
      }
      default:
        throw new Error(`unexpected operation ${operation.kind}`);
    }
  }

  async function answer(device: Device, command: string, args: Record<string, unknown>): Promise<unknown> {
    const { workspaceId, worktreeKey = "", sessionId = "" } = args as { workspaceId: string; worktreeKey?: string; sessionId?: string };
    if (command.includes("spawn")) crashes.push(new Error(`${device.id} starts something: ${command}`));
    if (command === "cmd_session_load") return wire(device.file);
    if (device.isPaired) {
      switch (command) {
        case "paired_host_operation": {
          const request = args.request as PairedHostOperationRequest;
          const result = await answerPaired(device, request).catch((error: unknown) => { throw overPairing(error); });
          return { hostId: request.hostId, generation: request.generation, result: wire(result) };
        }
        case "cmd_paired_session_owner": return sessionId.slice(PROXY.length);
        case "cmd_paired_terminal_reattach": {
          reach(device);
          const { target } = args.descriptor as { target: { sessionId: string } };
          if (!isThere(target.sessionId)) throw goneSession(target.sessionId);
          return `${PROXY}${target.sessionId}`;
        }
        // Its own daemon runs the proxies and nothing else.
        case "cmd_terminal_inventory": return { completeness: "complete", sessions: proxiesOf(device) };
        case "cmd_terminal_list": return proxiesOf(device);
        case "cmd_terminal_describe":
          if (!isThere(sessionId.slice(PROXY.length))) throw goneSession(sessionId.slice(PROXY.length));
          return { sessionId, running: true, cwd: sessionOf(sessionId.slice(PROXY.length))!.place.path, daemonEpoch: "9" };
        default: return null;
      }
    }
    switch (command) {
      case "cmd_layout_get": return readDocument(device, placeAt(workspaceId, worktreeKey), args.afterRevision as number | undefined);
      case "cmd_layout_put": return writeDocument(
        device, placeAt(workspaceId, worktreeKey), { revision: args.baseRevision as number, startId: args.baseStartId as string | undefined }, args.tabs as SharedTab[],
      );
      case "cmd_terminal_inventory":
      case "cmd_terminal_list": {
        reach(device);
        await later(latency());
        reach(device);
        const rows = localRows(device);
        return command === "cmd_terminal_list" ? rows : { completeness: isRestoring() ? "partial" : "complete", sessions: rows };
      }
      case "cmd_terminal_describe":
        reach(device);
        if (!isThere(sessionId)) throw goneSession(sessionId);
        return { sessionId, running: isRunning(sessionOf(sessionId)!), cwd: sessionOf(sessionId)!.place.path, daemonEpoch: EPOCH, continuity: continuityOf(sessionOf(sessionId)!) };
      default: return null;
    }
  }

  // The desktops.
  const hostIdOf = (device: Device) => device.modules.remoteHostKey(RELAY, MACHINE);
  const workspaceOf = (device: Device, place: Place) => device.projects[place.project].workspaceId;
  const stateOf = (device: Device, workspaceId: string) => device.view?.result.current.accessTo(workspaceId).getState() ?? null;
  const layoutIn = (state: WorkspaceState | null, place: Place) =>
    state?.activeWorktreePath === place.path ? state.layout : state?.worktreeLayouts?.[place.path];
  /** The owner's session of a pane, whatever the window calls it. */
  const ownerIdOf = (session: TerminalSession | undefined) => {
    const id = session?.ownerSessionId ?? session?.backendSessionId ?? session?.lastBackendSessionId ?? null;
    return id?.startsWith(PROXY) ? id.slice(PROXY.length) : id;
  };
  function sharedIn(device: Device, state: WorkspaceState | null, place: Place): SharedTab[] {
    const layout = layoutIn(state, place);
    if (!state || !layout) return [];
    return inDocumentOrder(
      toSharedLayout(layout, state.sessions, (id) => ownerIdOf(state.sessions[id]), rootOf(place.project)),
      Object.values(layout.tabGroups ?? {}).map((group) => group.tabIds), device.known[place.key].order, layout.activeTabId,
    );
  }
  const readShared = (device: Device, place: Place) => sharedIn(device, stateOf(device, workspaceOf(device, place)), place);
  /** The document on screen. */
  function placeShown(device: Device): Place {
    const project = projectIds.find((id) => device.projects[id] === device.shown.open)!;
    const path = stateOf(device, device.shown.open.workspaceId)?.activeWorktreePath;
    return places.find((place) => place.project === project && place.path === path) ?? places.find((place) => place.project === project)!;
  }

  /** What App writes when every project with a state is saved now. */
  function save(device: Device, only?: string) {
    const { modules } = device;
    let file = device.file;
    for (const project of Object.values(device.projects)) {
      const state = !only || only === project.workspaceId ? stateOf(device, project.workspaceId) : null;
      if (!state || state.worktrees.length === 0 || modules.isWorkspaceUnread(project.workspaceId)) continue;
      const records = modules.captureLayoutRecords(project.workspaceId, state);
      file = wire(modules.withLayoutRecords(
        modules.serializeWorkspaceState(project.workspaceId, project.repoRoot, state, file, project), project.workspaceId, records,
      ));
    }
    if (file) device.file = { ...file, activeWorkspaceId: device.shown.open.workspaceId };
  }

  const bridgeOf = (device: Device): Bridge => {
    const { process } = device;
    const isAlive = () => device.process === process;
    const never = new Promise<never>(() => {});
    const knownOf = (workspaceId: string, worktreeKey: string) => {
      const project = projectIds.find((id) => device.projects[id].workspaceId === workspaceId);
      return project && places.find((place) => place.project === project && place.worktreeKey === worktreeKey);
    };
    return {
      invoke: (command, args) => answer(device, command, args).then(
        (value) => (isAlive() ? value : never),
        (error: unknown) => {
          if (isAlive()) throw error;
          return never;
        },
      ),
      onRead: (workspaceId, worktreeKey) => {
        const place = knownOf(workspaceId, worktreeKey);
        if (!place || !isAlive()) return;
        noteReceived(device, place);
        device.known[place.key].read = new Set(device.known[place.key].seen);
      },
      onShown: (shared, isApplied) => {
        const place = knownOf(shared.workspaceId, shared.worktreeKey ?? "");
        if (!place || !isAlive()) return;
        const known = device.known[place.key];
        hear(device, place, shared);
        if (isApplied) {
          known.received = null;
          known.order = idsOf(shared.tabs);
          for (const id of historyOf(place, shared)) known.seen.add(id);
        } else known.received = shared;
      },
    };
  };
  /** A document with just what the window shows is never applied, but it was seen. */
  function noteReceived(device: Device, place: Place) {
    const known = device.known[place.key];
    const { received } = known;
    if (!received || !deepEqualJson(asRead(received.tabs), readShared(device, place))) return;
    known.received = null;
    known.order = idsOf(received.tabs);
    for (const id of historyOf(place, received)) known.seen.add(id);
  }

  async function openWindow(device: Device) {
    const { modules } = device;
    modules.held.bridge = bridgeOf(device);
    modules.setLayoutSaver((workspaceId, isEdit) => {
      if (isEdit) {
        clearTimeout(device.savers.get(workspaceId));
        device.savers.delete(workspaceId);
        save(device, workspaceId);
        return;
      }
      if (device.savers.has(workspaceId)) return;
      const wait = workspaceId === device.shown.open.workspaceId ? 500 : 2_000;
      device.savers.set(workspaceId, setTimeout(() => {
        device.savers.delete(workspaceId);
        save(device, workspaceId);
      }, wait));
    });
    const paired = { hostId: hostIdOf(device), name: MACHINE, address: RELAY, relayOrigin: RELAY, transport: "relay" as const, machineId: MACHINE,
      authStatus: "paired" as const, grantScope: "machine" as const, generation: "3", online: device.isOnline };
    modules.remoteHostStore.setState((state) => ({
      ...state, nativeStatus: "ready", machineFeaturesEnabled: true, hosts: device.isPaired ? { [paired.hostId]: paired } : {},
    }));
    const live = async () => {
      if (device.isPaired) return proxiesOf(device);
      reach(device);
      return localRows(device);
    };
    await modules.preloadWorkspaceSnapshots(device.shown.projects.map((project) => project.workspaceId), device.file, live, async () => null);
    act(() => { device.view = renderWindow(modules, device.shown); });
    if (device.isPaired) run(watchPaired(device));
  }

  /** `startPairedRemoteWatcher` asks every 30 s about each pane that waits, also one that came with a project added again. */
  async function watchPaired(device: Device) {
    const { process } = device;
    for (;;) {
      await later(30_000);
      if (device.process !== process) return;
      followSessions(device);
    }
  }

  /** Ends the window's process; what it did not save is gone. */
  function closeWindow(device: Device) {
    const { modules } = device;
    device.process += 1;
    device.view?.unmount();
    device.view = null;
    for (const timer of device.savers.values()) clearTimeout(timer);
    device.savers.clear();
    modules.held.bridge = null;
    modules.setLayoutSaver(undefined);
    modules.listeners.clear();
  }

  async function restart(device: Device, { isKilled = false, keepsBrowserTabs = true } = {}) {
    device.isBusy = true;
    // App waits for the puts in flight, and what a killed one had sent gets no answer.
    if (!isKilled) for (const end = Date.now() + 3_000; device.flights.size > 0 && Date.now() < end;) await advance(100);
    if (!isKilled) save(device);
    if (!keepsBrowserTabs) {
      for (const place of places) for (const tab of readShared(device, place)) if (!tab.paneTree && !held.has(tab.id)) unrestored.add(tab.id);
    }
    closeWindow(device);
    device.modules = await loadWindow();
    saveBrowserSettings({ restoreTabsOnLaunch: keepsBrowserTabs });
    await openWindow(device);
    saveBrowserSettings({ restoreTabsOnLaunch: true });
    device.isBusy = false;
    listSoon(device);
  }

  const projectIdOf = (device: Device, project: RegisteredProject) => projectIds.find((id) => device.projects[id] === project)!;
  const lists = (device: Device, project: ProjectId) => device.shown.projects.includes(device.projects[project]);

  /** The window gets the worktrees of its projects, and takes those of the open one into its store. */
  async function list(device: Device) {
    if (!device.isOnline || isDown || device.isBusy || !device.view) return;
    const { process } = device;
    const listed = Object.fromEntries(device.shown.projects.map((project) => [project.workspaceId, rowsOf(projectIdOf(device, project))]));
    if (!deepEqualJson(listed, device.shown.listed)) {
      device.shown = { ...device.shown, listed };
      act(() => device.view!.rerender(device.shown));
    }
    const { open } = device.shown;
    const here = projectIdOf(device, open);
    const rows = listed[open.workspaceId];
    const known = new Set(stateOf(device, open.workspaceId)?.worktrees.map(({ path }) => path));
    if (known.size === rows.length && rows.every(({ path }) => known.has(path))) return;
    await device.view.result.current.store.syncWorktrees(rows);
    const kept = stateOf(device, open.workspaceId);
    for (const place of places) {
      if (place.project !== here || !known.has(place.path) || rows.includes(place.row) || layoutIn(kept, place)) continue;
      if (device.process !== process) continue;
      const sent = ranks.get(place.key);
      const unsent = new Set(edits.filter((each) => each.by === device.id && !sent?.has(each.id)).map(({ id }) => id));
      letGo.push({ by: device.id, place, upTo: edits.length, unsent });
      // A later put of the window does not hold what it let go of.
      device.known[place.key] = nothingKnown();
    }
  }
  function listSoon(device: Device) {
    run(later(latency()).then(() => list(device)));
  }

  /** What a window shows that has every project in its list but those somebody removed in it. */
  function showProjects(device: Device, projects: readonly ProjectId[], open: ProjectId) {
    const shown = projects.map((id) => device.projects[id]);
    device.shown = { open: device.projects[open], projects: shown, listed: Object.fromEntries(projects.map((id) => [device.projects[id].workspaceId, rowsOf(id)])) };
    act(() => device.view!.rerender(device.shown));
  }

  /** `remove_workspace` of the owner: its panes end, its documents go, and no window writes them again until it is added. */
  function removeProject(device: Device, project: ProjectId) {
    const other = projectIds.find((id) => id !== project)!;
    const own = places.filter((place) => place.project === project);
    for (const place of own) {
      for (const tab of [...docOf(place).tabs, ...readShared(device, place)]) {
        goneTabs.add(tab.id);
        if (tab.paneTree || closedTabs.has(tab.id)) continue;
        closedTabs.add(tab.id);
        closers.set(tab.id, device.id);
      }
    }
    for (const session of sessions.values()) {
      if (session.place.project !== project || !session.isLive) continue;
      session.isLive = false;
      session.isRemoved = true;
      closedSessions.add(session.name);
      closers.set(session.name, device.id);
    }
    removed.add(project);
    for (const place of own) drop(place);
    for (const each of devices) for (const place of own) announce(each, { workspaceId: project, worktreeKey: place.worktreeKey, revision: 0 });
    panesChanged();
    for (const each of devices) run(later(latency()).then(() => followSessions(each)));
    const { workspaceId } = device.projects[project];
    showProjects(device, [other], other);
    act(() => device.modules.clearWorkspaceSnapshot(workspaceId));
    for (const place of own) device.known[place.key] = nothingKnown();
  }

  /** A window that shows its tabs until then can give them back. */
  function makeAgain(place: Place) {
    missing.delete(place.key);
    for (const device of devices) for (const tab of readShared(device, place)) leftBehind.delete(tab.id);
  }

  async function openPlace(device: Device, place: Place) {
    if (device.shown.open !== device.projects[place.project]) {
      device.shown = { ...device.shown, open: device.projects[place.project] };
      act(() => device.view!.rerender(device.shown));
      // A project lists its worktrees when it is opened, and only a listed one can be selected.
      listSoon(device);
      await advance(7_000);
    }
    act(() => device.view!.result.current.store.dispatchWorkspaceAction({ type: "SELECT_WORKTREE", path: place.path }));
  }

  /** Somebody adds it on purpose (`RegisterWorkspace`). That the other windows still list it adds nothing. */
  function addProject(device: Device, project: ProjectId) {
    removed.delete(project);
    if (!lists(device, project)) showProjects(device, projectIds, projectIdOf(device, device.shown.open));
  }

  /** Closes reach the owner when it can be reached; until then the device's own daemon keeps them. */
  async function sendCloses(device: Device) {
    for (const name of [...device.closing]) {
      if (!device.isOnline) return;
      await later(latency());
      if (!device.isOnline || isDown) return;
      endSession(name, true);
      await later(latency());
      device.closing.delete(name);
    }
  }

  const nothingKnown = (): Known => ({ seen: new Set(), read: new Set(), order: [], received: null });
  const windows: WindowModules[] = [];
  while (windows.length < count) windows.push(await loadWindow());
  const devices: Device[] = windows.map((modules, index) => {
    const isPaired = index > 0;
    const project = (id: ProjectId, digit: string): RegisteredProject => (isPaired
      ? { workspaceId: `daemon:${digit.repeat(64)}`, repoRoot: rootOf(id), remoteWorkspaceId: id, target: { kind: "pairedDaemon", hostId: modules.remoteHostKey(RELAY, MACHINE) } }
      : { workspaceId: id, repoRoot: rootOf(id) });
    const projects = { x: project("x", "a"), y: project("y", "b") };
    const all = Object.values(projects);
    return {
      id: `desk${index}`, isPaired, isOnline: true, isBusy: false, process: 0, modules, projects,
      shown: { open: all[index % 2], projects: all, listed: Object.fromEntries(all.map((each) => [each.workspaceId, rowsOf(each === projects.x ? "x" : "y")])) },
      view: null, file: null, savers: new Map(),
      known: Object.fromEntries(places.map(({ key }) => [key, nothingKnown()])),
      closing: new Set(), loss: null, flights: new Set(),
    };
  });

  /** One person's action on one device: what it does to the layout there, and what it asks for. */
  function edit(device: Device, place: Place, action: WorkspaceAction): boolean {
    noteReceived(device, place);
    const workspaceId = workspaceOf(device, place);
    const was = stateOf(device, workspaceId);
    if (!was) return false;
    const { seen } = device.known[place.key];
    const before = sharedIn(device, was, place);
    const next = workspaceReducer(was, action);
    if (next === was) return false;
    const after = sharedIn(device, next, place);
    const note = (field: Edit["field"], target: string, value: unknown, isMove = false) => {
      seen.add(record(device.id, seen, field, target, value, isMove));
    };
    const placedBefore = placesOf(before);
    for (const [name, tab] of placesOf(after)) if (placedBefore.get(name) !== tab) note("place", name, tab);
    for (const tab of after) {
      const old = before.find((other) => other.id === tab.id);
      if (!old) note("order", tab.id, idsOf(after), action.type === "DETACH_PANE_TO_TAB");
      if (old && givenNameOf(old) !== givenNameOf(tab)) note("label", tab.id, givenNameOf(tab));
      if (old && old.pinned !== tab.pinned) note("pinned", tab.id, tab.pinned);
      if (tab.paneTree && !deepEqualJson(old?.paneTree, tab.paneTree)) note("tree", tab.id, shapeOf(tab));
    }
    for (const tab of before) {
      if (!tab.paneTree || after.some((other) => other.id === tab.id)) continue;
      const sent = historyOf(place, docOf(place));
      for (const each of edits) {
        if (each.by === device.id && each.target === tab.id && (each.field === "label" || each.field === "pinned") && !sent.has(each.id)) givenUp.add(each.id);
      }
      note("tree", tab.id, GONE);
    }
    if (action.type === "REORDER_TAB") {
      // Of two neighbours that changed places either one can be the moved one.
      const from = idsOf(before).indexOf(action.tabId);
      const passed = Math.abs(from - action.targetIndex) === 1 ? [before[action.targetIndex].id] : [];
      for (const id of [action.tabId, ...passed]) note("order", id, idsOf(after), true);
    }
    if (action.type === "MOVE_TAB_TO_PANE_SPLIT") note("order", action.sourceTabId, idsOf(after), true);
    act(() => device.view!.result.current.accessTo(workspaceId).dispatch(action));
    // App saves once the divider is let go.
    if (action.type === "SET_PANE_RATIO") device.modules.saveLayoutNow(workspaceId);
    const shown = readShared(device, place);
    if (!deepEqualJson(shown, after)) crashes.push(new Error(`${action.type} shows ${canonicalJson(shown)}, not ${canonicalJson(after)}`));
    return true;
  }

  const closeSessions = (device: Device, ids: string[]) => {
    for (const id of ids) {
      closedSessions.add(nameOf(id));
      closers.set(nameOf(id), device.id);
      device.closing.add(nameOf(id));
    }
    run(sendCloses(device));
  };

  /** The app asks about each pane whose process is gone, and moves it to the session named instead. */
  function followSessions(device: Device) {
    if (!device.isOnline || isDown || device.isBusy) return;
    for (const project of Object.values(device.projects)) {
      for (const pane of Object.values(stateOf(device, project.workspaceId)?.sessions ?? {})) {
        if (device.isPaired) run(followPaired(device, project, pane.id));
        else followLocal(device, project, pane);
      }
    }
  }

  const isReplaced = (id: string | null) => Boolean(id && sessionOf(id)?.isLive && sessionOf(id)?.id !== id);

  const isLost = (id: string | null) => Boolean(id && !isThere(id));

  function followLocal(device: Device, { workspaceId }: RegisteredProject, pane: TerminalSession) {
    const from = localPaneSessionId(pane);
    const close: WorkspaceAction = { type: "SESSION_CLOSED", sessionId: pane.id, backendSessionId: pane.backendSessionId };
    if (from && sessionOf(from)?.isRemoved) act(() => device.view!.result.current.accessTo(workspaceId).dispatch(close));
    if (!from || !isReplaced(from)) return;
    const session = sessionOf(from)!;
    const row = { sessionId: session.id, running: isRunning(session), daemonEpoch: EPOCH, continuity: { state: "restored" as const, owned: true, recoveredFrom: from } };
    const action = planLocalPaneUpdate(pane, [row], { from, to: session.id });
    if (action) act(() => device.view!.result.current.accessTo(workspaceId).dispatch(action));
  }

  async function followPaired(device: Device, project: RegisteredProject, sessionId: string) {
    const { modules, process } = device;
    const isAlive = () => device.process === process && device.isOnline;
    const pane = stateOf(device, project.workspaceId)?.sessions[sessionId];
    if (!pane?.backendSessionId || !isLost(ownerIdOf(pane))) return;
    await modules.settleLostPairedPane({
      getState: (id) => stateOf(device, id),
      dispatch: (id, action) => { if (isAlive()) act(() => device.view!.result.current.accessTo(id).dispatch(action)); },
    }, project, { sessionId, backendSessionId: pane.backendSessionId });
  }

  function online(device: Device): boolean {
    if (device.isOnline) return false;
    device.isOnline = true;
    noteOnline(device);
    // Whatever was announced meanwhile is lost.
    announce(device, { workspaceId: null });
    run(sendCloses(device));
    run(later(latency()).then(() => followSessions(device)));
    listSoon(device);
    return true;
  }
  /** The window learns of its paired machine's state. */
  function noteOnline(device: Device) {
    if (!device.isPaired || !device.view) return;
    const hostId = hostIdOf(device);
    act(() => device.modules.remoteHostStore.setState((state) => ({
      ...state, hosts: { ...state.hosts, [hostId]: { ...state.hosts[hostId], online: device.isOnline } },
    })));
  }

  const newSession = (device: Device, place: Place, name: string, at: number): TerminalSession => ({
    id: `front-${at}`, workspaceId: workspaceOf(device, place), cwd: place.path, worktreePath: place.path, worktree: null,
    backendSessionId: device.isPaired ? `${PROXY}${name}` : name, ...(device.isPaired ? { ownerSessionId: name } : {}),
    daemonEpoch: EPOCH, lifecycle: "working", processState: "running",
  });

  /** Plays one step; `null` when there is nothing it could do. */
  async function play({ op, device: index, a, b, at }: Step): Promise<string | null> {
    const device = devices[index % devices.length];
    const who = device.id;
    if (op === "phone launch") {
      const name = `phone-${at}`;
      const place = pick(places.filter(isListed), a)!;
      openSession(name, place, true);
      record("owner", new Set(), "place", name, `tab:owner-${name}`);
      return `the phone opens ${name} in ${place.key}`;
    }
    if (op === "drop a document") {
      // A window of some other project writes one more document than the store holds.
      const place = isDown ? undefined : leastUsed();
      if (!place) return null;
      drop(place);
      return `the owner's store is full and drops ${place.key}`;
    }
    if (op === "owner restarts") {
      if (isDown) return null;
      isDown = true;
      wake();
      run(later(500 + (b % 4_000)).then(() => {
        const replaced = [...sessions.values()].filter((session, position) => session.isLive && (a + position) % 2 === 0);
        for (const session of replaced) {
          session.from = session.id;
          session.id = `${session.name}-r${at}`;
        }
        isDown = false;
        restoresUntil = Date.now() + 6_000;
        for (const place of places) {
          const renamed = withCurrentIds(docOf(place).tabs);
          if (docOf(place).revision > 0 && !deepEqualJson(renamed, docOf(place).tabs)) write(place, renamed, new Set());
        }
        for (const each of devices) {
          announce(each, { workspaceId: null });
          run(sendCloses(each));
          listSoon(each);
        }
        panesChanged();
        run(later(6_000).then(() => {
          panesChanged();
          for (const each of devices) followSessions(each);
        }));
      }));
      return "the owner restarts and gives half of its sessions new ids";
    }
    const here = placeShown(device);
    /** What the sidebar of this window has. */
    const inSidebar = places.filter((place) => device.shown.listed[workspaceOf(device, place)]?.includes(place.row));
    const elsewhere = pick(inSidebar.filter((place) => place !== here), b) ?? here;
    const isElsewhere = op.endsWith("elsewhere");
    const place = isElsewhere ? elsewhere : here;
    const workspaceId = workspaceOf(device, place);
    const tabs = readShared(device, place);
    const browsers = tabs.filter((tab) => tab.kind === "browser");
    const terminals = tabs.filter((tab) => tab.paneTree);
    const splits = terminals.filter((tab) => tab.paneTree?.type === "split");
    // Without its owner a desktop opens no terminal, and its own daemon being the owner, desk0 closes none.
    const isReached = device.isOnline && !isDown;
    const canClose = isReached || (device.isPaired && !device.isOnline);
    const canOpen = isReached && !missing.has(place.key);
    const target = isElsewhere ? { targetWorktreePath: place.path, activate: false } : {};
    const where = `in ${place.key}`;
    switch (op) {
      case "switch worktree": {
        const other = pick(inSidebar.filter((each) => each.project === here.project && each !== here), a);
        if (!other) return null;
        act(() => device.view!.result.current.store.dispatchWorkspaceAction({ type: "SELECT_WORKTREE", path: other.path }));
        return `${who} opens worktree ${other.key}`;
      }
      case "switch project": {
        const other = projectIds.find((id) => id !== here.project)!;
        if (!lists(device, other)) return null;
        device.shown = { ...device.shown, open: device.projects[other] };
        act(() => device.view!.rerender(device.shown));
        listSoon(device);
        return `${who} opens project ${other}`;
      }
      case "remove worktree": {
        if (!isReached || here.worktreeKey === "main" || !isListed(here)) return null;
        for (const session of sessions.values()) {
          if (session.place !== here || !session.isLive) continue;
          closedSessions.add(session.name);
          closers.set(session.name, who);
          endSession(session.name, true);
        }
        missing.add(here.key);
        for (const each of devices) listSoon(each);
        return `${who} removes the worktree ${here.key}`;
      }
      case "make worktree again": {
        const gone = pick(places.filter((each) => missing.has(each.key) && lists(device, each.project)), a);
        if (!gone || !isReached || removed.has(gone.project)) return null;
        makeAgain(gone);
        for (const each of devices) listSoon(each);
        return `${who} makes the worktree ${gone.key} again`;
      }
      case "remove project": {
        const project = pick(projectIds, a)!;
        if (!isReached || removed.size > 0 || device.shown.projects.length < 2) return null;
        removeProject(device, project);
        return `${who} removes project ${project}`;
      }
      case "add project": {
        const project = projectIds.find((id) => removed.has(id) || !lists(device, id));
        if (!project || !isReached) return null;
        addProject(device, project);
        return `${who} adds project ${project}`;
      }
      case "open browser":
      case "open browser elsewhere": {
        const id = `web-${at}`;
        const isDone = edit(device, place, { type: "ADD_TAB_WITH_SESSION", ...target, leafId: `leaf-${at}`, tab: { kind: "browser", id, label: id, browserId: `browser-${at}`, url: `https://${id}.test/`, worktreePath: place.path } });
        if (!isDone) return null;
        openedTabs.add(id);
        opened.set(id, { by: who, place, at: edits.length - 1 });
        return `${who} opens browser tab ${id} ${where}`;
      }
      case "open terminal":
      case "open terminal elsewhere": {
        if (!canOpen || !stateOf(device, workspaceId)) return null;
        const name = `s-${at}`;
        // A terminal is opened in a registered project only.
        addProject(device, place.project);
        openSession(name, place, false);
        const session = newSession(device, place, name, at);
        edit(device, place, { type: "ADD_TAB_WITH_SESSION", ...target, leafId: `leaf-${at}`, tab: { id: `term-${at}`, label: `term-${at}`, sessionId: session.id, worktreePath: place.path }, session });
        return `${who} opens terminal tab term-${at} (${name}) ${where}`;
      }
      case "close browser":
      case "close browser elsewhere": {
        const tab = pick(browsers.filter((each) => !each.pinned), a);
        if (!tab) return null;
        const shown = layoutIn(stateOf(device, workspaceId), place)?.tabs.find((each) => each.id === tab.id);
        if (shown?.kind !== "browser") return null;
        edit(device, place, isElsewhere ? { type: "BROWSER_SESSION_GONE", browserId: shown.browserId } : { type: "CLOSE_TAB", tabId: tab.id });
        closedTabs.add(tab.id);
        closedAt.set(tab.id, edits.length - 1);
        closers.set(tab.id, who);
        return `${who} closes ${tab.id} ${where}`;
      }
      case "close terminal": {
        const tab = pick(terminals.filter((each) => !each.pinned), a);
        if (!tab || !canClose) return null;
        const ids = leavesOf(tab.paneTree).map((leaf) => leaf.backendSessionId);
        edit(device, place, { type: "CLOSE_TAB", tabId: tab.id });
        closeSessions(device, ids);
        return `${who} closes ${tab.id} (${ids}) ${where}`;
      }
      case "close session elsewhere": {
        const leaf = pick(terminals.flatMap((tab) => leavesOf(tab.paneTree)), a);
        const sessions = stateOf(device, workspaceId)?.sessions ?? {};
        const pane = leaf && Object.values(sessions).find((session) => ownerIdOf(session) === leaf.backendSessionId);
        if (!leaf || !pane || !canClose) return null;
        edit(device, place, { type: "SESSION_CLOSED", sessionId: pane.id, backendSessionId: pane.backendSessionId });
        closeSessions(device, [leaf.backendSessionId]);
        return `${who} closes session ${leaf.backendSessionId} ${where}`;
      }
      case "close pane":
      case "close without the layouts": {
        const tab = pick(op === "close pane" ? splits : terminals, a);
        const leaf = pick(leavesOf(tab?.paneTree), b);
        const isBare = op !== "close pane";
        if (!tab || !leaf || !(isBare ? isReached : canClose)) return null;
        edit(device, place, { type: "CLOSE_PANE", tabId: tab.id, leafId: leaf.leafId });
        if (!isBare) closeSessions(device, [leaf.backendSessionId]);
        else {
          closedSessions.add(nameOf(leaf.backendSessionId));
          closers.set(nameOf(leaf.backendSessionId), who);
          endSession(nameOf(leaf.backendSessionId), false);
        }
        return `${who} closes pane ${leaf.backendSessionId} of ${tab.id} ${where}${isBare ? "; the owner leaves the layouts alone" : ""}`;
      }
      case "reorder": {
        const tab = pick(tabs, a);
        if (!tab || !edit(device, place, { type: "REORDER_TAB", tabId: tab.id, targetIndex: b % tabs.length })) return null;
        return `${who} moves ${tab.id} to ${b % tabs.length} ${where}`;
      }
      case "rename":
      case "name terminal": {
        const tab = pick(op === "rename" ? browsers : terminals, a);
        if (!tab) return null;
        const label = tab.customLabel && b % 3 === 0 ? "" : `name-${at}`;
        edit(device, place, { type: "RENAME_TAB", tabId: tab.id, label });
        return `${who} names ${tab.id} "${label}" ${where}`;
      }
      case "pin": {
        const tab = pick(tabs, a);
        if (!tab) return null;
        edit(device, place, { type: "SET_TAB_PINNED", tabId: tab.id, pinned: !tab.pinned });
        return `${who} ${tab.pinned ? "unpins" : "pins"} ${tab.id} ${where}`;
      }
      case "split": {
        const tab = pick(terminals, a);
        const leaf = pick(leavesOf(tab?.paneTree), b);
        if (!tab || !leaf || !canOpen) return null;
        const name = `s-${at}`;
        addProject(device, place.project);
        openSession(name, place, false);
        edit(device, place, {
          type: "SPLIT_PANE", tabId: tab.id, targetLeafId: leaf.leafId, direction: a % 2 ? "horizontal" : "vertical", position: b % 2 ? "first" : "second",
          newLeafId: `leaf-${at}`, session: newSession(device, place, name, at),
        });
        return `${who} splits ${leaf.backendSessionId} of ${tab.id} with ${name} ${where}`;
      }
      case "ratio": {
        const tab = pick(splits, a);
        if (!tab) return null;
        const ratio = (150 + at * 15) / 1_000;
        edit(device, place, { type: "SET_PANE_RATIO", tabId: tab.id, path: "", ratio, isolated: true });
        return `${who} sets the ratio of ${tab.id} to ${ratio} ${where}`;
      }
      case "detach pane": {
        const tab = pick(splits, a);
        const leaf = pick(leavesOf(tab?.paneTree), b);
        if (!tab || !leaf) return null;
        const id = `term-${at}`;
        edit(device, place, { type: "DETACH_PANE_TO_TAB", sourceTabId: tab.id, leafId: leaf.leafId, newTab: { id, label: id, sessionId: "", worktreePath: place.path } });
        return `${who} moves pane ${leaf.backendSessionId} of ${tab.id} to its own tab ${id} ${where}`;
      }
      case "merge tabs": {
        const source = pick(terminals, a);
        const into = pick(terminals.filter((tab) => tab !== source), b);
        const leaf = pick(leavesOf(into?.paneTree), a);
        if (!source || !into || !leaf) return null;
        edit(device, place, {
          type: "MOVE_TAB_TO_PANE_SPLIT", sourceTabId: source.id, targetTabId: into.id, targetLeafId: leaf.leafId,
          direction: "horizontal", position: "second", movedLeafId: `leaf-${at}`,
        });
        return `${who} moves tab ${source.id} into ${into.id} ${where}`;
      }
      case "go offline":
        if (!device.isOnline) return null;
        device.isOnline = false;
        wake();
        noteOnline(device);
        return `${who} goes offline`;
      case "come back":
        return online(device) ? `${who} comes back` : null;
      case "restart":
      case "restart without browser tabs":
        await restart(device, { keepsBrowserTabs: op === "restart" });
        return `${who} restarts${op === "restart" ? "" : " with browser restore turned off"}`;
      case "kill":
        await restart(device, { isKilled: true });
        return `${who} is killed and starts again`;
      case "lose an answer":
      case "lose a put":
        device.loss = op === "lose a put" ? "put" : "answer";
        return `${who} will ${op}`;
    }
  }

  /** What is wrong with the end, what is excused, and how often something was checked or could not be. */
  async function verdict(): Promise<Verdict> {
    const wrong = crashes.map((error) => `crash: ${error instanceof Error ? error.stack : String(error)}`);
    const excused: string[] = [];
    const counts: Counts = new Map(forced);
    const count = (what: string) => { counts.set(what, (counts.get(what) ?? 0) + 1); };
    const skip = (what: string) => count(`not checked: ${what}`);
    /** What a put without an answer can have changed; a flight only speaks for its own document. */
    const isInDoubt = (tabs: string[], own: Edit[], isTouched: (flight: Flight, tab: string) => boolean) => unanswered.some((flight) =>
      tabs.some((tab) => isTouched(flight, tab)) && own.some((each) => each.by === flight.by && !flight.known.has(each.id)));
    const isNewIn = ({ sent, onto }: Flight, id: string) => idsOf(sent).includes(id) && !idsOf(onto).includes(id);
    /** Whether `read` answers something else for the tab in the put than in the document it met. */
    const changes = (read: (tab: SharedTab) => unknown) => (flight: Flight, id: string) => {
      const [sent, onto] = [flight.sent, flight.onto].map((tabs) => tabs.find((tab) => tab.id === id));
      return Boolean(sent) && (!onto || !deepEqualJson(read(sent!), read(onto)));
    };
    /** Whether the tab has just what a put without an answer said, sent again after another device replaced it. */
    const isSentAgain = (id: string, last: Edit[], read: (tab: SharedTab) => unknown) => unanswered.some((flight) => {
      const [sent, now] = [flight.sent, docOf(flight.place).tabs].map((tabs) => tabs.find((tab) => tab.id === id));
      return Boolean(sent && now) && deepEqualJson(read(sent!), read(now!)) && changes(read)(flight, id)
        && last.every((each) => each.by !== flight.by && edits.some((own) => own.by === flight.by && own.target === id && flight.known.has(own.id) && each.before.has(own.id)));
    });
    /** A put without an answer, and a document the owner had to begin again, may bring a closed tab back once or change an order. */
    const judge = (problem: string, tabs: string[], isUnanswered: boolean, isBegunAgain: boolean) => {
      if (isBegunAgain) excused.push(`document begun again, ${problem}`);
      else if (isUnanswered) excused.push(`put without an answer, ${problem}`);
      else if (tabs.some((id) => unrestored.has(id))) excused.push(`not restored, ${problem}`);
      else wrong.push(problem);
    };
    /** Edits nobody sent before their window let go of the worktree, as it was removed. */
    const wasCloseSent = (id: string, place: Place) => edits.some((each) => each.target === id && each.by === closers.get(id) && each.id >= closedAt.get(id)! && ranks.get(place.key)?.has(each.id));
    const wentWithWorktree = (by: string, place: Place, at: number) => letGo.some((gone) => gone.by === by && gone.place === place && at < gone.upTo);
    /** The edits nobody replaced knowingly. One alone has to be there; of several it is the one the owner took first. */
    const standing = (field: Edit["field"], targets: string[], by = (_edit: Edit) => true) => {
      const own = edits.filter((each) => each.field === field && targets.includes(each.target) && !givenUp.has(each.id) && by(each));
      return own.filter((each) => !own.some((other) => other.before.has(each.id)));
    };

    /** Nothing of it is excused: it only says where to look. */
    const begun = (place: Place) => (begunAgain.has(place.key) ? ", in a document that began again" : "");

    const everything = places.flatMap((place) => docOf(place).tabs);
    const leaves = everything.flatMap((tab) => leavesOf(tab.paneTree).map((leaf) => ({ tab: tab.id, name: nameOf(leaf.backendSessionId), id: leaf.backendSessionId })));
    for (const session of sessions.values()) {
      const shown = leaves.filter((leaf) => leaf.name === session.name);
      if (session.isLive && shown.length === 0) wrong.push(`lost: ${session.name} is live and has no tab`);
      if (shown.length > 1) wrong.push(`session: ${session.name} is shown ${shown.length} times`);
      if (session.isLive && shown.some((leaf) => leaf.id !== session.id)) wrong.push(`session: ${session.name} is shown under an old id`);
      if (session.isLive === closedSessions.has(session.name)) wrong.push(`session: ${session.name} was ${session.isLive ? "" : "not "}closed`);
      if (session.isLive && !docOf(session.place).tabs.some((tab) => leavesOf(tab.paneTree).some((leaf) => leaf.backendSessionId === session.id))) {
        wrong.push(`session: ${session.name} is not shown in ${session.place.key} but in ${places.find((place) => placesOf(docOf(place).tabs).has(session.name))?.key}`);
      }
      if (!session.isLive && shown.length > 0) judge(`returned: closed ${session.name}`, [], unanswered.some((flight) => flight.by !== closers.get(session.name)
        && placesOf(flight.sent).has(session.name) && !placesOf(flight.onto).has(session.name)), begunAgain.has(session.place.key));
    }
    const all = idsOf(everything);
    if (new Set(all).size !== all.length) wrong.push(`tabs: one is there twice in ${all}`);
    for (const id of openedTabs) {
      const { by, place, at } = opened.get(id)!;
      count("browser tab");
      // One that is there although it was closed is as its sender had it: what others did to it went with the close.
      if (closedTabs.has(id)) goneTabs.add(id);
      if (closedTabs.has(id) && all.includes(id) && wentWithWorktree(closers.get(id)!, place, closedAt.get(id) ?? Infinity)) excused.push(`unsent with a removed worktree, returned: ${id}`);
      else if (closedTabs.has(id) && all.includes(id) && missing.has(place.key) && !wasCloseSent(id, place)) excused.push(`unsent to a worktree that is still removed, returned: ${id}`);
      else if (closedTabs.has(id) && all.includes(id)) judge(`returned: ${id}`, [id], unanswered.some((flight) => flight.by !== closers.get(id) && isNewIn(flight, id)), begunAgain.has(place.key));
      if (!closedTabs.has(id) && !all.includes(id)) {
        if (removed.has(place.project)) skip("browser tab of a project that is still removed");
        else if (missing.has(place.key) && !held.has(id)) skip("browser tab of a worktree that is still removed, in no document");
        else if (!held.has(id) && wentWithWorktree(by, place, at)) skip("unsent browser tab of a worktree removed in its window");
        else if (leftBehind.has(id) && !held.has(id)) skip("browser tab of a removed worktree whose document a full store dropped before it was made again");
        else if (unrestored.has(id)) skip("browser tab no document held when its window restarted with the restore of browser tabs turned off");
        else wrong.push(`lost: ${id}`);
      }
    }
    for (const tab of everything) if (!openedTabs.has(tab.id) && !tab.paneTree) wrong.push(`tabs: nobody opened ${tab.id}`);
    for (const { tab, name } of leaves) {
      const people = standing("place", [name], (each) => each.by !== "owner");
      const place = people.length > 0 ? people : standing("place", [name]);
      const isPlaced = place[0]?.by === "owner" ? tab.startsWith(String(place[0].value)) : place[0]?.value === tab;
      if (place.length === 1 && !isPlaced) judge(`place: ${name} is in ${tab}, not in ${String(place[0].value)}${begun(sessionOf(name)!.place)}`, [tab], isInDoubt([tab], place, ({ sent, onto }) => placesOf(sent).get(name) !== placesOf(onto).get(name)), false);
    }

    for (const place of places) {
      const doc = docOf(place);
      const ids = idsOf(doc.tabs);
      if (removed.has(place.project)) {
        if (doc.revision > 0) wrong.push(`revived: ${place.key} has a document, and nobody added the project again`);
        skip("document of a project that is still removed");
        continue;
      }
      if (missing.has(place.key)) {
        skip("document of a worktree that is still removed");
        continue;
      }
      count("document");
      for (const device of devices) {
        const state = stateOf(device, workspaceOf(device, place));
        const shown = readShared(device, place);
        const group = Object.values(layoutIn(state, place)?.tabGroups ?? {}).flatMap((each) => each.tabIds);
        if (!deepEqualJson(shown, asRead(doc.tabs)) || !deepEqualJson(group, ids)) {
          wrong.push(`differs: ${device.id} shows ${canonicalJson(shown)} in the order ${group} for ${place.key}, the document holds ${canonicalJson(doc.tabs)}`);
        }
      }
      for (const tab of doc.tabs) {
        const tree = standing("tree", [tab.id]);
        // Whoever closed the tab gave up its name with it, also when another's pane keeps it there.
        const isGivenUp = goneTabs.has(tab.id) || tree.some((each) => each.value === GONE)
          || (tab.paneTree !== null && leavesOf(tab.paneTree).every((leaf) => closedSessions.has(nameOf(leaf.backendSessionId))));
        for (const field of ["label", "pinned"] as const) {
          const what = field === "label" ? "name" : "pin";
          if (isGivenUp) {
            if (edits.some((each) => each.field === field && each.target === tab.id)) skip(`${what} of a tab that left its document`);
            continue;
          }
          const rankOf = ({ id }: Edit) => ranks.get(place.key)?.get(id) ?? Infinity;
          const unsent: unknown[] = [];
          const last = standing(field, [tab.id], (each) => {
            const isGone = rankOf(each) === Infinity && letGo.some((gone) => gone.place === place && gone.unsent.has(each.id));
            if (isGone) unsent.push(each.value);
            return !isGone;
          }).sort((one, other) => rankOf(one) - rankOf(other));
          count(last.length > 1 ? `${what} given by several at once` : what);
          const [value, first] = field === "label" ? [givenNameOf(tab), tab.paneTree ? "" : tab.id] : [tab.pinned, false];
          // In a document that began again an edit its window had not sent goes on top, so the first is not
          // the one that stays. None of them may be lost for another value.
          const isAnyOf = last.length > 1 && begunAgain.has(place.key);
          if (isAnyOf) skip(`which ${what} of several given at once stays in a document that began again`);
          const standingNow = isAnyOf ? last.find((each) => each.value === value) ?? last[0] : last[0];
          const expected = last.length > 0 ? standingNow.value : first;
          // Such a window can still find the edit in its saved file, and then sends it.
          const isSentLater = value !== expected && unsent.includes(value);
          if (unsent.length > 0) skip(`${isSentLater ? "value of an" : "whether a window sends an"} unsent ${what} of a worktree removed in it`);
          const isCarriedOver = value !== expected && carriedOver.get(place.key)?.has(valueWord(field, tab.id, value));
          if (value !== expected && !isSentLater) (isCarriedOver ? excused : wrong).push(`${isCarriedOver ? "carried over from a dropped document, " : ""}${field}: ${tab.id} has ${String(value)}, not ${String(expected)}${last.length > 1 ? `, which the owner took before ${last.slice(1).map((each) => String(each.value)).join(" and ")}` : ""}${begun(place)}`);
        }
        if (tree.length > 1 && !isGivenUp) skip("panes of a tab changed by several at once");
        const shape = shapeOf(tab);
        if (tree.length === 1 && !isGivenUp && panesOf(tree[0].value) === panesOf(shape) && tree[0].value !== shape) {
          judge(`ratio: ${tab.id} is ${shape}, not ${String(tree[0].value)}${begun(place)}`, [tab.id],
            isInDoubt([tab.id], tree, changes(shapeOf)) || isSentAgain(tab.id, tree, shapeOf), false);
        }
      }
      const settledIds = ids.filter((id) => !goneTabs.has(id) && !standing("tree", [id]).some((each) => each.value === GONE));
      settledIds.forEach((first, index) => {
        for (const second of settledIds.slice(index + 1)) {
          const [last, ...others] = standing("order", [first, second]);
          if (!last) continue;
          if (others.length > 0) {
            skip("order of two tabs moved by several at once");
            continue;
          }
          const order = last.value as string[];
          const isBefore = (tabs: SharedTab[]) => idsOf(tabs).indexOf(first) < idsOf(tabs).indexOf(second);
          // A move elsewhere in this worktree at the same time may have taken a neighbour away.
          const isContested = edits.some((each) => each.field === "order" && each.isMove && each.by !== last.by && !each.before.has(last.id) && !last.before.has(each.id)
            && (each.value as string[]).some((id) => order.includes(id)));
          if (isContested || !order.includes(first) || !order.includes(second)) {
            skip(isContested ? "order of two tabs while another moved one beside them" : "order of two tabs the last move had not both");
            continue;
          }
          count("order of two tabs");
          if (order.indexOf(first) > order.indexOf(second)) judge(`order: ${second} is not before ${first} as ${last.by} left it`,
            [first, second], isInDoubt([first], [last], (flight) => isNewIn(flight, first) || isNewIn(flight, second) || isBefore(flight.sent) !== isBefore(flight.onto)), begunAgain.has(place.key));
        }
      });
      // The phone asks by path for a folder without a name here, and then for the main checkout too.
      const isNamed = place.worktreeKey.startsWith("wt:");
      const isMain = place.worktreeKey === "main";
      const read = async (url: string) => {
        const key = new URLSearchParams(url.split("?")[1]).get("worktreeKey") ?? "";
        return { status: 200, body: JSON.stringify({ layout: docOf(placeAt(place.project, key)) }) };
      };
      const phone = await readSharedTabPanes(read, { workspaceId: place.project, worktreeSlug: isNamed ? "feat" : null, worktreePath: isNamed || isMain ? null : place.path });
      const listed = isNamed || isMain ? doc.tabs : [...doc.tabs, ...docOf(placeAt(place.project, "main")).tabs];
      const expected = listed.flatMap((tab) => {
        const panes = leavesOf(tab.paneTree);
        return panes.map((leaf) => ({
          sessionId: leaf.backendSessionId, label: tab.label, ...(tab.customLabel ? { givenName: tab.customLabel } : {}), ...(panes.length > 1 ? { split: true } : {}),
        }));
      });
      if (!deepEqualJson(phone, expected)) wrong.push(`phone: lists ${JSON.stringify(phone)} for ${place.key}, not ${JSON.stringify(expected)}`);
    }
    return { wrong, excused, counts };
  }

  /** Closes once more what returned after it was closed: it may return once, not twice. */
  async function returnedAgain(): Promise<string[]> {
    const isBack = (tab: SharedTab) => (tab.paneTree
      ? leavesOf(tab.paneTree).some((leaf) => closedSessions.has(nameOf(leaf.backendSessionId)))
      : closedTabs.has(tab.id));
    const back = places.filter(isListed).flatMap((place) => docOf(place).tabs.filter(isBack).map((tab) => ({ place, tab })));
    if (back.length === 0) return [];
    const [device] = devices;
    for (const { place, tab } of back) {
      // A pane is closed where it is on screen.
      await openPlace(device, place);
      await advance(2_000);
      for (const leaf of leavesOf(tab.paneTree)) {
        if (closedSessions.has(nameOf(leaf.backendSessionId))) edit(device, place, { type: "CLOSE_PANE", tabId: tab.id, leafId: leaf.leafId });
      }
      const shown = layoutIn(stateOf(device, workspaceOf(device, place)), place)?.tabs.find((each) => each.id === tab.id);
      if (!tab.paneTree && shown?.kind === "browser") edit(device, place, { type: "BROWSER_SESSION_GONE", browserId: shown.browserId });
    }
    await advance(IDLE_MS);
    return places.filter(isListed).flatMap((place) => [
      ...docOf(place).tabs.filter(isBack).map((tab) => `twice: ${tab.id} returned to ${place.key} after it was closed again`),
      ...devices.flatMap((each) => readShared(each, place).filter(isBack).map((tab) => `twice: ${each.id} still shows ${tab.id} in ${place.key}`)),
    ]);
  }

  return {
    story, verdict, returnedAgain,
    async start() {
      for (const place of places) {
        const name = (id: string) => `${id}-${place.key.replace("/", "-")}`;
        const tabs = [web(name("web-a")), terminal(name("term-a"), name("s-a"), name("s-b")), web(name("web-b"))];
        for (const session of [name("s-a"), name("s-b")]) {
          sessions.set(session, { name: session, id: session, place, isLive: true, isUnclaimed: false, isNamed: true, isRemoved: false });
        }
        // Every fourth world begins with one worktree that has no document and no pane.
        if (seed % 4 === 0 && place === places[(seed / 4) % places.length]) {
          for (const session of [name("s-a"), name("s-b")]) sessions.delete(session);
          continue;
        }
        write(place, tabs, new Set());
        for (const tab of tabs) {
          if (tab.paneTree) continue;
          openedTabs.add(tab.id);
          opened.set(tab.id, { by: "owner", place, at: -1 });
        }
      }
      for (const device of devices) await openWindow(device);
      await advance(20_000);
    },
    async step(step: Step) {
      const told = await play(step);
      if (told) story.push(`${String(step.at).padStart(3)}  ${told}, then ${step.gap} ms`);
      await advance(step.gap);
    },
    async settle() {
      for (const device of devices) {
        device.loss = null;
        online(device);
      }
      // By then an owner that restarts is back.
      await advance(10_000);
      // In half of the worlds somebody adds and makes again what is still removed.
      if ((seed >> 1) % 2) {
        for (const project of [...removed]) addProject(devices.find((device) => !lists(device, project)) ?? devices[0], project);
        for (const place of places) if (missing.has(place.key)) makeAgain(place);
      }
      for (const device of devices) {
        for (const project of projectIds) if (!removed.has(project) && !lists(device, project)) addProject(device, project);
        listSoon(device);
      }
      await advance(IDLE_MS);
      // A window gives a dropped document back when its worktree is opened there, not before.
      for (const place of places) {
        if (!isListed(place) || !begunAgain.has(place.key) || docOf(place).revision > 0) continue;
        const shows = devices.filter((each) => readShared(each, place).length > 0);
        if (shows.length > 0) forced.set("dropped document that came back only when its worktree was opened", (forced.get("dropped document that came back only when its worktree was opened") ?? 0) + 1);
        for (const device of new Set([...shows, ...devices])) {
          if (docOf(place).revision > 0) break;
          await openPlace(device, place);
          await advance(IDLE_MS);
        }
      }
    },
    async end() {
      for (const device of devices) closeWindow(device);
      cleanup();
      await advance(0);
      vi.clearAllTimers();
      localStorage.clear();
    },
  };
}

const web = (id: string): SharedTab =>
  ({ id, kind: "browser", label: id, pinned: false, paneTree: null, content: { paneKind: "browser", url: `https://${id}.test/` } });
const terminal = (id: string, ...sessions: string[]): SharedTab => ({
  id, kind: "terminal", label: id, pinned: false,
  paneTree: sessions.map((session): SharedPane => ({ type: "leaf", leafId: `leaf-${session}`, backendSessionId: session })).reduce(beside),
});

type Outcome = Verdict & { story: string[] };

async function playSteps(seed: number, devices: number, steps: Step[], options?: { isQuick: boolean }): Promise<Outcome> {
  vi.setSystemTime(1_000_000);
  const sim = await simulation(seed, devices, options);
  await sim.start();
  for (const step of steps) await sim.step(step);
  await sim.settle();
  const verdict = await sim.verdict();
  const outcome = { ...verdict, wrong: [...verdict.wrong, ...await sim.returnedAgain()], story: sim.story };
  await sim.end();
  return outcome;
}

/** The shortest prefix that fails, without the steps it does not need. */
async function shortest(seed: number, devices: number, steps: Step[], fails: (outcome: Outcome) => boolean): Promise<Outcome> {
  let kept = steps;
  for (let length = 0; length <= steps.length; length += 1) {
    if (!fails(await playSteps(seed, devices, steps.slice(0, length)))) continue;
    kept = steps.slice(0, length);
    break;
  }
  for (let index = kept.length - 1; index >= 0; index -= 1) {
    const fewer = kept.filter((_, position) => position !== index);
    if (fails(await playSteps(seed, devices, fewer))) kept = fewer;
  }
  return playSteps(seed, devices, kept);
}

/** Plays `count` seeds from FROM on; throws with the shortest form of the first seed for each kind of failure. */
async function sweep(count: number, extraOf: (seed: number) => readonly Op[]) {
  const excused: Counts = new Map();
  const counts: Counts = new Map();
  const add = (to: Counts, what: string, more: number) => to.set(what, (to.get(what) ?? 0) + more);
  const failed = new Map<string, number[]>();
  for (let seed = FROM; seed < FROM + count; seed += 1) {
    const { devices, steps } = stepsOf(seed, extraOf(seed));
    const outcome = await playSteps(seed, devices, steps);
    for (const problem of outcome.excused) add(excused, kindOf(problem), 1);
    for (const [what, more] of outcome.counts) add(counts, what, more);
    for (const kind of new Set(outcome.wrong.map(kindOf))) {
      failed.set(kind, [...failed.get(kind) ?? [], seed]);
      console.info(`seed ${seed}: ${outcome.wrong.find((problem) => kindOf(problem) === kind)}`);
    }
  }
  const shown = (some: Counts) => [...some].sort(([one], [other]) => one.localeCompare(other)).map(([what, times]) => `  ${what}: ${times}`);
  console.info([`parked projects simulation: ${count} seeds from ${FROM}`, "checked, and what was not:", ...shown(counts), "excused:", ...shown(excused)].join("\n"));
  const report: string[] = [];
  for (const [kind, seeds] of failed) {
    const [seed] = seeds;
    const { devices, steps } = stepsOf(seed, extraOf(seed));
    const { wrong, story } = await shortest(seed, devices, steps, (outcome) => outcome.wrong.some((problem) => kindOf(problem) === kind));
    report.push(
      `"${kind}" fails for ${seeds.length} of ${count} seeds: ${seeds.slice(0, 100).join(" ")}`,
      `seed ${seed} with ${devices} desktops, shortest failing steps:`, ...story, ...wrong.map((problem) => `  -> ${problem}`),
    );
  }
  if (report.length > 0) throw new Error(report.join("\n"));
}

describe("several desktops with two projects of two worktrees each", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.useFakeTimers();
  });
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
  });

  it("agree on every tab of every worktree once all are back, whatever each did meanwhile", async () => {
    // Odd seeds lose an answer only when a device or the owner goes away before it arrives.
    await sweep(SEEDS, (seed) => (seed % 2 ? [] : LOSSES));
  }, 600_000 * Math.max(1, SEEDS / 100));

  type Listed = [at: number, op: Op, device: number, gap: number, a: number, b: number];
  /** Plays `listed` with a fast owner and expects that nothing went wrong. */
  async function plays(listed: Listed[]) {
    const steps = listed.map(([at, op, device, gap, a, b]): Step => ({ at, op, device, gap, a, b }));
    const { wrong, excused, story } = await playSteps(1, 3, steps, { isQuick: true });
    expect([...story, ...wrong, ...excused]).toEqual(story);
    expect(story).toHaveLength(listed.length);
  }

  it("take a browser tab out everywhere that was closed in a worktree nobody shows", async () => {
    // desk1 shows y/main and closes a tab of x/feat; desk0 and desk2 show x/main.
    await plays([[1, "close browser elsewhere", 1, 5_000, 0, 1], [2, "switch project", 1, 1_000, 0, 0], [3, "switch worktree", 1, 1_000, 0, 0]]);
  });

  it("keep what was closed and opened in parked worktrees offline, across a restart", async () => {
    await plays([[1, "go offline", 1, 1_000, 0, 0], [2, "close browser elsewhere", 1, 1_000, 0, 0], [3, "open browser elsewhere", 1, 1_000, 0, 2],
      [4, "restart", 1, 1_000, 0, 0], [5, "come back", 1, 1_000, 0, 0]]);
  });
});
