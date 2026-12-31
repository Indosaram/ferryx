import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { saveBrowserSettings } from "../lib/browserSettings";
import { planLocalPaneUpdate } from "../lib/localPaneRebind";
import { serializeWorkspaceState } from "../lib/sessionPersistence";
import type { PersistedWorkspaceSession, TerminalSession, Worktree } from "../lib/types";
import { readSharedTabPanes } from "../remote/remoteSidebarSource";
import {
  captureLayoutRecords,
  getLayoutMemory,
  noteLayoutRemoval,
  runDocumentLoop,
  takeLateAnswer,
  withLayoutRecords,
  type DocumentLoop,
} from "./layoutMemories";
import {
  applySharedLayout,
  canonicalJson,
  createLayoutSyncLoop,
  createLeafSessionResolver,
  deepEqualJson,
  inDocumentOrder,
  mergeLayouts,
  notePublished,
  publishedFor,
  toSharedLayout,
  type LayoutSyncTransport,
  type OwnerSessionList,
  type SharedLayout,
  type SharedPane,
  type SharedTab,
} from "./layoutSync";
import { preloadWorkspaceSnapshots } from "./workspaceRestore";
import { clearWorkspaceSnapshot, getWorkspaceSnapshot } from "./workspaceSnapshotCache";
import { createInitialState, workspaceReducer, type WorkspaceAction, type WorkspaceState } from "./workspaceStore";

/*
 * Several desktops, a phone and their owner in one process. The desktops run the real loop, merge,
 * reducer and save path; only the owner is a model, and it has no merge of its own.
 *
 *   LAYOUT_SIM_SEEDS=5000 LAYOUT_SIM_FROM=1 bun run test src/state/layoutSync.multiDevice.test.ts
 */
const SEEDS = Number(process.env.LAYOUT_SIM_SEEDS ?? 200);
const FROM = Number(process.env.LAYOUT_SIM_FROM ?? 1);
const STEPS = 40;
const ROOT = "/repo/x";
/** Longer than every back-off and wait of the loop together. */
const IDLE_MS = 180_000;

const row = { path: ROOT, head: "", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null } satisfies Worktree;
const wire = <Value,>(value: Value): Value => JSON.parse(JSON.stringify(value)) as Value;
const idsOf = (tabs: readonly { id: string }[]) => tabs.map((tab) => tab.id);
const later = (ms: number) => new Promise<void>((resolve) => { setTimeout(resolve, ms); });
const refused = (code: string) => Object.assign(new Error(code), { code });
const pick = <Item,>(items: readonly Item[], n: number): Item | undefined => items[n % items.length];

function randomFrom(seed: number): () => number {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let mixed = Math.imul(state ^ (state >>> 15), state | 1);
    mixed ^= mixed + Math.imul(mixed ^ (mixed >>> 7), mixed | 61);
    return ((mixed ^ (mixed >>> 14)) >>> 0) / 2 ** 32;
  };
}

const kindOf = (problem: string) => problem.split(":")[0];

type Leaf = Extract<SharedPane, { type: "leaf" }>;
const leavesOf = (pane: SharedPane | null | undefined): Leaf[] =>
  !pane ? [] : pane.type === "leaf" ? [pane] : [...leavesOf(pane.first), ...leavesOf(pane.second)];
const rootRatio = (tab: SharedTab) => (tab.paneTree?.type === "split" ? tab.paneTree.ratio : null);
/** The tab each session is in. */
const placesOf = (tabs: SharedTab[]) => new Map(tabs.flatMap((tab) => leavesOf(tab.paneTree).map((leaf) => [nameOf(leaf.backendSessionId), tab.id] as const)));
/** The panes of a tab and the ratio of its outer split: the same panes keep it, whoever arranged them. */
const shapeOf = (tab: SharedTab) => canonicalJson([leavesOf(tab.paneTree).map((leaf) => nameOf(leaf.backendSessionId)).sort(), rootRatio(tab)]);
const panesOf = (shape: unknown) => canonicalJson((JSON.parse(String(shape)) as unknown[])[0]);

function mapLeaves(pane: SharedPane, change: (leaf: Leaf) => SharedPane | null): SharedPane | null {
  if (pane.type === "leaf") return change(pane);
  const first = mapLeaves(pane.first, change);
  const second = mapLeaves(pane.second, change);
  return first && second ? { ...pane, first, second } : first ?? second;
}
/** `remove_leaves` of the daemon: an emptied tab goes, a split with one side left becomes that side. */
const withoutSessions = (tabs: SharedTab[], isGone: (sessionId: string) => boolean): SharedTab[] => tabs.flatMap((tab) => {
  if (!tab.paneTree) return [tab];
  const paneTree = mapLeaves(tab.paneTree, (leaf) => (isGone(leaf.backendSessionId) ? null : leaf));
  return paneTree ? [{ ...tab, paneTree }] : [];
});
const beside = (first: SharedPane, second: SharedPane): SharedPane => ({ type: "split", direction: "horizontal", ratio: 0.5, first, second });

const OPS = [
  "open browser", "open browser", "open terminal", "open terminal", "close browser", "close browser", "close terminal", "close terminal",
  "close pane", "close without the layouts", "reorder", "reorder", "rename", "rename", "pin", "split", "split", "ratio", "ratio",
  "detach pane", "merge tabs", "go offline", "go offline", "come back", "come back", "come back", "slow apply", "slow apply", "restart", "restart without browser tabs",
  "mount or park", "owner restarts", "phone launch", "phone launch",
] as const;
const LOSSES = ["lose an answer", "lose a put", "kill"] as const;
type Op = (typeof OPS)[number] | (typeof LOSSES)[number] | "owner loses its documents";
/** `at` names what the step makes, so that dropping another step renames nothing. */
type Step = { at: number; op: Op; device: number; a: number; b: number; gap: number };

function stepsOf(seed: number, extra: readonly Op[]): { devices: number; steps: Step[] } {
  const random = randomFrom(seed);
  const int = (below: number) => Math.floor(random() * below);
  const devices = 2 + int(3);
  const ops: readonly Op[] = [...OPS, ...extra];
  const gaps = [0, 50, 310, 700, 2_000, 6_000, 20_000];
  return {
    devices,
    steps: Array.from({ length: STEPS }, (_, at): Step => ({
      at, op: ops[int(ops.length)], device: int(devices), a: int(1_000), b: int(1_000), gap: gaps[int(gaps.length)],
    })),
  };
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

/** One session of the owner. It keeps its first id as its name when a restart gives it another. */
type OwnedSession = { name: string; id: string; isLive: boolean; isUnclaimed: boolean; isNamed: boolean; isRemoved: boolean; from?: string };
const nameOf = (sessionId: string) => sessionId.replace(/-r\d+$/, "");

type Flight = { isKilled: boolean; changed: string[] };
type Device = {
  id: string;
  isPaired: boolean;
  isOnline: boolean;
  isMounted: boolean;
  /** Being stopped, restarted or handed over; nobody can edit then. */
  isBusy: boolean;
  state: WorkspaceState;
  order: string[];
  snapshot: string;
  seen: Set<number>;
  read: Set<number>;
  closing: Set<string>;
  applyWait: number;
  loss: "answer" | "put" | null;
  flights: Set<Flight>;
  run: { edited: () => void; announced: () => void; panesChanged: () => void; end: () => Promise<void> } | null;
};

function simulation(seed: number, count: number, { isQuick = false } = {}) {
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
  /** The tabs of puts whose answer never came: the one known limit applies to them. */
  const unansweredTabs = new Set<string>();
  /** Edits of browser tabs, and of places between them, not sent yet when a restart left all browser tabs out. */
  const unrestored = new Set<string>();
  /** Tabs that left the document with their last pane, so that whoever puts one back starts it anew. */
  const goneTabs = new Set<string>();
  const story: string[] = [];

  // The owner: `put_layout_for`, `remove_panes_of`, the placement and the long poll of the daemon.
  let doc: SharedLayout = { workspaceId: "x", worktreeKey: "main", revision: 0, tabs: [] };
  let generation = 0;
  let isDown = false;
  const sessions = new Map<string, OwnedSession>();
  const history = new Map<string, ReadonlySet<number>>();
  const polls = new Set<() => void>();
  const wake = () => { for (const poll of [...polls]) poll(); };
  const sessionOf = (id: string) => sessions.get(nameOf(id));
  const historyOf = (revision: number) => history.get(`${generation}/${revision}`) ?? new Set<number>();

  function write(tabs: SharedTab[], known: ReadonlySet<number>) {
    for (const tab of doc.tabs) if (tab.paneTree && !tabs.some((other) => other.id === tab.id)) goneTabs.add(tab.id);
    doc = { ...doc, revision: doc.revision + 1, tabs: wire(tabs) };
    history.set(`${generation}/${doc.revision}`, new Set([...historyOf(doc.revision - 1), ...known]));
    for (const leaf of doc.tabs.flatMap((tab) => leavesOf(tab.paneTree))) {
      const session = sessionOf(leaf.backendSessionId);
      if (session) session.isNamed = true;
    }
    wake();
    for (const device of devices) if (device.isOnline) device.run?.announced();
  }

  function record(by: string, known: ReadonlySet<number>, field: Edit["field"], target: string, value: unknown, isMove = false): number {
    const id = edits.length;
    edits.push({ id, by, field, target, value, before: new Set(known), isMove });
    return id;
  }

  /** `restore_hidden`: a pane this device is still closing stays in the document until the owner ended it. */
  function restoreHidden(sent: SharedTab[], isHidden: (sessionId: string) => boolean): SharedTab[] {
    const tabs = [...sent];
    doc.tabs.forEach((tab, position) => {
      const lost = leavesOf(tab.paneTree).filter((leaf) => isHidden(leaf.backendSessionId));
      if (!tab.paneTree || lost.length === 0) return;
      const index = tabs.findIndex((other) => other.id === tab.id);
      if (index < 0) {
        tabs.splice(Math.min(position, tabs.length), 0, { ...tab, paneTree: lost.reduce<SharedPane | null>((tree, leaf) => (tree ? beside(tree, leaf) : leaf), null) });
        return;
      }
      const visible = withoutSessions([tab], isHidden)[0]?.paneTree ?? null;
      const shown = tabs[index].paneTree;
      tabs[index] = {
        ...tabs[index],
        paneTree: deepEqualJson(shown, visible) ? tab.paneTree : lost.reduce<SharedPane | null>((tree, leaf) => (tree ? beside(tree, leaf) : leaf), shown),
      };
    });
    return tabs;
  }

  function put(device: Device, baseRevision: number, tabs: SharedTab[], known: ReadonlySet<number>) {
    const isHidden = (id: string) => device.closing.has(nameOf(id));
    const serve = () => wire({ ...doc, tabs: withoutSessions(doc.tabs, isHidden) });
    if (doc.revision !== baseRevision) return { layout: serve(), conflict: true };
    const current = tabs.map((tab) => ({
      ...tab,
      paneTree: tab.paneTree && mapLeaves(tab.paneTree, (leaf) => ({ ...leaf, backendSessionId: sessionOf(leaf.backendSessionId)?.id ?? leaf.backendSessionId })),
    }));
    // A pane the loop holds back until the owner confirms it is not in the document yet.
    const shown = readShared(device);
    const isHeldBack = (each: Edit) => each.by === device.id && each.field === "place"
      && placesOf(shown).has(each.target) && !placesOf(tabs).has(each.target);
    write(
      withoutSessions(restoreHidden(current, isHidden), (id) => sessionOf(id)?.isRemoved === true),
      new Set([...known].filter((id) => !isHeldBack(edits[id]))),
    );
    return { layout: serve(), conflict: false };
  }

  /** The end of a session, which the owner takes out of every layout unless it was asked not to. */
  function endSession(name: string, removesPanes: boolean) {
    const session = sessions.get(name)!;
    session.isLive = false;
    if (!removesPanes) return;
    session.isRemoved = true;
    if (placesOf(doc.tabs).has(name)) write(withoutSessions(doc.tabs, (id) => nameOf(id) === name), new Set());
  }

  async function placeWithoutDesktop(session: OwnedSession, wait: number) {
    await later(wait);
    while (isDown) await later(1_000);
    if (session.isNamed || !session.isLive) return;
    write([...doc.tabs, {
      id: `tab:owner-${session.id}`, kind: "terminal", label: "Terminal", pinned: false,
      paneTree: { type: "leaf", leafId: `pane:owner-${session.id}`, backendSessionId: session.id },
    }], new Set());
  }

  function openSession(name: string, isUnclaimed: boolean) {
    const session: OwnedSession = { name, id: name, isLive: true, isUnclaimed, isNamed: false, isRemoved: false };
    sessions.set(name, session);
    run(placeWithoutDesktop(session, isUnclaimed ? latency() : 10_000));
    for (const device of devices) if (device.isOnline) device.run?.panesChanged();
    return session;
  }

  const reach = (device: Device) => {
    if (!device.isOnline) throw refused("HOST_UNAVAILABLE");
    if (isDown) throw refused("MACHINE_SERVICE_UNAVAILABLE");
  };

  const transportOf = (device: Device): LayoutSyncTransport => ({
    get: async (after) => {
      reach(device);
      await later(latency());
      reach(device);
      const deadline = Date.now() + 25_000;
      while (after !== null && doc.revision === after && Date.now() < deadline) {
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
      const answer = wire({ ...doc, tabs: withoutSessions(doc.tabs, (id) => device.closing.has(nameOf(id))) });
      await later(latency());
      reach(device);
      return answer;
    },
    put: async (baseRevision, tabs) => {
      reach(device);
      const { loss } = device;
      device.loss = null;
      const flight: Flight = { isKilled: false, changed: [] };
      device.flights.add(flight);
      const known = new Set(device.read);
      await later(latency());
      if (isDown) {
        device.flights.delete(flight);
        throw refused("MACHINE_SERVICE_UNAVAILABLE");
      }
      flight.changed = tabs.filter((tab) => !deepEqualJson(tab, doc.tabs.find((other) => other.id === tab.id))).map((tab) => tab.id);
      const answer = loss === "put" ? null : put(device, baseRevision, tabs, known);
      await later(latency());
      device.flights.delete(flight);
      if (!loss && !flight.isKilled) return answer!;
      for (const id of flight.changed) unansweredTabs.add(id);
      if (flight.isKilled) await new Promise(() => {});
      throw refused("TIMEOUT");
    },
  });

  const listOf = async (device: Device, asked: ReadonlySet<string>): Promise<OwnerSessionList> => {
    reach(device);
    await later(latency());
    reach(device);
    const list = {
      rows: [...sessions.values()].filter((session) => session.isLive && !device.closing.has(session.name)).map((session) => ({
        sessionId: session.id, running: true, held: false, inWorktree: true, awaitsTab: !session.isNamed, unclaimed: session.isUnclaimed,
        ...(session.from ? { recoveredFrom: session.from } : {}),
      })),
      complete: true,
      ended: new Set([...asked].filter((id) => sessionOf(id)?.isLive === false)),
    };
    await later(latency());
    reach(device);
    return list;
  };

  // The desktops: what useLayoutSync does around the loop, without a window.
  const newSession = (device: Device, backendSessionId: string, id = `layout-sync:${backendSessionId}`): TerminalSession => ({
    id, workspaceId: device.id, cwd: ROOT, worktreePath: ROOT, worktree: null, backendSessionId, lifecycle: "working", processState: "running",
  });
  const groupsOf = (state: WorkspaceState) => Object.values(state.layout.tabGroups ?? {}).map((group) => group.tabIds);
  const readShared = (device: Device) => inDocumentOrder(
    toSharedLayout(device.state.layout, device.state.sessions, undefined, ROOT), groupsOf(device.state), device.order, device.state.layout.activeTabId,
  );

  function dispatch(device: Device, action: WorkspaceAction) {
    const before = device.state;
    device.state = workspaceReducer(before, action);
    if (!device.isMounted) noteLayoutRemoval(action, device.id, before, device.state);
    const now = JSON.stringify(readShared(device));
    if (now === device.snapshot) return;
    device.snapshot = now;
    device.run?.edited();
  }

  /** Moves the panes here to the sessions the owner restored them as. */
  function followSessions(device: Device) {
    for (const pane of Object.values(device.state.sessions)) {
      const session = pane.backendSessionId ? sessionOf(pane.backendSessionId) : undefined;
      if (!session?.from || session.id === pane.backendSessionId) continue;
      const action = planLocalPaneUpdate(pane, [{
        sessionId: session.id, running: session.isLive, daemonEpoch: "7", continuity: { state: "restored", owned: true, recoveredFrom: session.from },
      }], { from: pane.backendSessionId!, to: session.id });
      if (action) dispatch(device, action);
    }
  }

  /** One loop on the memory the last one left, as one effect of useLayoutSync runs it. */
  function openLoop(device: Device) {
    const document = { workspaceId: device.id, worktreeKey: "main" };
    const held = getLayoutMemory(document);
    device.order = idsOf(held?.memory.mine ?? []);
    let isOver = false;
    let received = 0;
    let waitingSince: SharedTab[] | null = null;
    const apply = (shared: SharedLayout): SharedTab[] | undefined => {
      if (isOver) return undefined;
      followSessions(device);
      const { state } = device;
      const minted: Record<string, TerminalSession> = {};
      const resolve = createLeafSessionResolver(state.sessions, state.layout, shared, (backendSessionId) => {
        const session = newSession(device, backendSessionId);
        minted[session.id] = session;
        return session.id;
      });
      const { layout } = applySharedLayout(state.layout, shared, resolve, { workspaceRoot: ROOT, workspaceId: device.id });
      device.order = idsOf(shared.tabs);
      device.state = workspaceReducer(state, { type: "RESTORE_WORKSPACE", state: { ...state, layout, sessions: { ...state.sessions, ...minted } } });
      device.seen = new Set([...device.seen, ...historyOf(shared.revision)]);
      const shown = readShared(device);
      device.snapshot = JSON.stringify(shown);
      return shown;
    };
    const applyRemote = async (shared: SharedLayout): Promise<SharedTab[] | undefined> => {
      const turn = ++received;
      const wait = device.applyWait;
      device.applyWait = 0;
      if (wait === 0) {
        waitingSince = null;
        return apply(shared);
      }
      const before = waitingSince ??= readShared(device);
      await later(wait);
      if (turn !== received || isOver) return undefined;
      waitingSince = null;
      const now = readShared(device);
      const { view } = mergeLayouts({ base: before, seen: before, mine: now, theirs: shared.tabs });
      const shown = apply({ ...shared, tabs: view });
      if (deepEqualJson(view, shared.tabs)) return shown;
      loop.localChanged();
      return shared.tabs;
    };
    const running: DocumentLoop = {
      memory: () => ({ ...loop.memory(), unshown: [], daemonEpoch: "7" }),
      localChanged: () => loop.localChanged(),
    };
    const loop = createLayoutSyncLoop({
      resume: held?.memory,
      start: held?.isRecalled ? readShared(device) : undefined,
      published: publishedFor(device.id, "main"),
      onDocument: (shared) => notePublished(device.id, "main", shared),
      onPut: () => { if (isOver) takeLateAnswer(document, running); },
      transport: transportOf(device),
      isPaired: device.isPaired,
      ownerSessions: (asked) => listOf(device, asked),
      canSeed: () => true,
      placesTabless: () => true,
      readLocal: () => {
        if (isOver) return null;
        device.read = new Set(device.seen);
        return readShared(device);
      },
      applyRemote,
      onPublished: (shared) => { device.order = idsOf(shared.tabs); },
    });
    const leave = runDocumentLoop(document, ROOT, running);
    device.snapshot = JSON.stringify(readShared(device));
    return {
      loop,
      end: () => {
        if (isOver) return loop.settled();
        loop.stop();
        leave();
        isOver = true;
        return loop.settled();
      },
    };
  }

  function mount(device: Device) {
    const { loop, end } = openLoop(device);
    run(loop.start());
    device.run = { edited: loop.localChanged, announced: () => {}, panesChanged: loop.panesChanged, end };
  }

  /** A layout nobody looks at: one pass for each edit, announcement and thing left over, one at a time. */
  function park(device: Device) {
    let isOver = false;
    let isWanted = false;
    let current: ReturnType<typeof openLoop> | null = null;
    const pass = async () => {
      isWanted = true;
      if (current) return;
      while (isWanted && !isOver) {
        isWanted = false;
        current = openLoop(device);
        const outcome = await current.loop.syncOnce();
        await current.end();
        if (outcome === "unsettled") passAfter(device.isOnline ? 3_000 : 20_000);
      }
      current = null;
    };
    const passAfter = (ms: number) => run(later(ms).then(() => (isOver ? undefined : pass())));
    device.run = {
      edited: () => {
        current?.loop.localChanged();
        passAfter(300);
      },
      announced: () => passAfter(latency()),
      panesChanged: () => {},
      end: async () => {
        isOver = true;
        await current?.end();
      },
    };
    passAfter(0);
  }
  const follow = (device: Device) => (device.isMounted ? mount(device) : park(device));

  async function restart(device: Device, { isKilled = false, keepsBrowserTabs = true } = {}) {
    device.isBusy = true;
    const settled = device.run!.end();
    if (isKilled) {
      for (const flight of device.flights) {
        flight.isKilled = true;
        for (const id of flight.changed) unansweredTabs.add(id);
      }
    } else await settled;
    device.run = null;
    if (!keepsBrowserTabs) {
      const sent = historyOf(doc.revision);
      for (const each of edits) {
        if (each.by === device.id && !sent.has(each.id) && (each.field === "order" || openedTabs.has(each.target))) unrestored.add(`${each.field}: ${each.target}`);
      }
    }
    // What App saves and reads back.
    saveBrowserSettings({ restoreTabsOnLaunch: keepsBrowserTabs });
    const saved: PersistedWorkspaceSession = wire(withLayoutRecords(
      serializeWorkspaceState(device.id, ROOT, device.state), device.id, captureLayoutRecords(device.id, device.state),
    ));
    clearWorkspaceSnapshot(device.id);
    const live = [...sessions.values()].filter((session) => session.isLive).map((session) => ({
      sessionId: session.id, running: true, daemonEpoch: "7", worktreePath: ROOT, workspaceId: device.id,
      ...(session.from ? { continuity: { state: "restored" as const, owned: true, recoveredFrom: session.from } } : {}),
    }));
    await preloadWorkspaceSnapshots([device.id], saved, async () => (device.isOnline && !isDown ? live : null), async () => null);
    saveBrowserSettings({ restoreTabsOnLaunch: true });
    device.state = getWorkspaceSnapshot(device.id)!;
    device.applyWait = 0;
    follow(device);
    device.isBusy = false;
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

  const devices: Device[] = Array.from({ length: count }, (_, index) => ({
    id: `desk${index}`, isPaired: index > 0, isOnline: true, isMounted: index === 0 || index % 2 === 1, isBusy: false,
    state: createInitialState([row], `desk${index}`), order: [], snapshot: "[]", seen: new Set(), read: new Set(), closing: new Set(),
    applyWait: 0, loss: null, flights: new Set(), run: null,
  }));

  /** One person's action on one device: what it does to the layout there, and what it asks for. */
  function edit(device: Device, action: WorkspaceAction): { before: SharedTab[]; after: SharedTab[] } | null {
    const before = readShared(device);
    const next = workspaceReducer(device.state, action);
    if (next === device.state) return null;
    // Known before the loop reads it.
    const was = device.state;
    device.state = next;
    const after = readShared(device);
    device.state = was;
    const note = (field: Edit["field"], target: string, value: unknown, isMove = false) => {
      device.seen.add(record(device.id, device.seen, field, target, value, isMove));
    };
    const placedBefore = placesOf(before);
    for (const [name, tab] of placesOf(after)) if (placedBefore.get(name) !== tab) note("place", name, tab);
    for (const tab of after) {
      const old = before.find((other) => other.id === tab.id);
      if (!old) note("order", tab.id, idsOf(after), action.type === "DETACH_PANE_TO_TAB");
      if (old && old.label !== tab.label) note("label", tab.id, tab.label);
      if (old && old.pinned !== tab.pinned) note("pinned", tab.id, tab.pinned);
      if (tab.paneTree && !deepEqualJson(old?.paneTree, tab.paneTree)) note("tree", tab.id, shapeOf(tab));
    }
    for (const tab of before) if (tab.paneTree && !after.some((other) => other.id === tab.id)) note("tree", tab.id, GONE);
    if (action.type === "REORDER_TAB") {
      // Of two neighbours that changed places either one can be the moved one.
      const from = idsOf(before).indexOf(action.tabId);
      const passed = Math.abs(from - action.targetIndex) === 1 ? [before[action.targetIndex].id] : [];
      for (const id of [action.tabId, ...passed]) note("order", id, idsOf(after), true);
    }
    if (action.type === "MOVE_TAB_TO_PANE_SPLIT") note("order", action.sourceTabId, idsOf(after), true);
    dispatch(device, action);
    return { before, after };
  }

  const closeSessions = (device: Device, ids: string[]) => {
    for (const id of ids) {
      closedSessions.add(nameOf(id));
      device.closing.add(nameOf(id));
    }
    run(sendCloses(device));
  };

  /** Plays one step; `null` when there is nothing it could do. */
  function play({ op, device: index, a, b, at }: Step): string | null {
    const device = devices[index % devices.length];
    if (op === "phone launch") {
      const name = `phone-${at}`;
      openSession(name, true);
      record("owner", new Set(), "place", name, `tab:owner-${name}`);
      return `the phone opens ${name}`;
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
        if (replaced.length > 0 && doc.revision > 0) {
          write(doc.tabs.map((tab) => ({
            ...tab, paneTree: tab.paneTree && mapLeaves(tab.paneTree, (leaf) => ({ ...leaf, backendSessionId: sessionOf(leaf.backendSessionId)?.id ?? leaf.backendSessionId })),
          })), new Set());
        }
        for (const each of devices) {
          run(sendCloses(each));
          run(later(latency()).then(() => { if (each.isOnline && !each.isBusy) followSessions(each); }));
        }
      }));
      return "the owner restarts and gives half of its sessions new ids";
    }
    if (op === "owner loses its documents") {
      generation += 1;
      doc = { ...doc, revision: 0, tabs: [] };
      wake();
      for (const each of devices) if (each.isOnline) each.run?.announced();
      return op;
    }
    if (device.isBusy) return null;
    // In a layout that is not on screen a tab can only be opened or closed.
    if (!device.isMounted && ["reorder", "rename", "pin", "split", "ratio", "detach pane", "merge tabs"].includes(op)) return null;
    const tabs = readShared(device);
    const browsers = tabs.filter((tab) => tab.kind === "browser");
    const terminals = tabs.filter((tab) => tab.paneTree);
    const splits = terminals.filter((tab) => tab.paneTree?.type === "split");
    // Without its owner a desktop opens no terminal, and its own daemon being the owner, desk0 closes none.
    const isReached = device.isOnline && !isDown;
    const canClose = isReached || (device.isPaired && !device.isOnline);
    const who = device.id;
    switch (op) {
      case "open browser": {
        const id = `web-${at}`;
        openedTabs.add(id);
        edit(device, { type: "ADD_TAB_WITH_SESSION", leafId: `leaf-${at}`, tab: { kind: "browser", id, label: id, browserId: `browser-${at}`, url: `https://${id}.test/` } });
        return `${who} opens browser tab ${id}`;
      }
      case "open terminal": {
        if (!isReached) return null;
        const name = `s-${at}`;
        openSession(name, false);
        const session = newSession(device, name, `front-${at}`);
        edit(device, { type: "ADD_TAB_WITH_SESSION", leafId: `leaf-${at}`, tab: { id: `term-${at}`, label: `term-${at}`, sessionId: session.id }, session });
        return `${who} opens terminal tab term-${at} (${name})`;
      }
      case "close browser": {
        const tab = pick(browsers.filter((each) => !each.pinned), a);
        if (!tab) return null;
        closedTabs.add(tab.id);
        edit(device, { type: "CLOSE_TAB", tabId: tab.id });
        return `${who} closes ${tab.id}`;
      }
      case "close terminal": {
        const tab = pick(terminals.filter((each) => !each.pinned), a);
        if (!tab || !canClose) return null;
        const ids = leavesOf(tab.paneTree).map((leaf) => leaf.backendSessionId);
        edit(device, { type: "CLOSE_TAB", tabId: tab.id });
        closeSessions(device, ids);
        return `${who} closes ${tab.id} (${ids})`;
      }
      case "close pane":
      case "close without the layouts": {
        const tab = pick(op === "close pane" ? splits : terminals, a);
        const leaf = pick(leavesOf(tab?.paneTree), b);
        const isBare = op !== "close pane";
        if (!tab || !leaf || !(isBare ? isReached : canClose)) return null;
        // Often another desktop is just moving that very pane, and neither knows of the other.
        const mover = isBare && b % 4 > 0 ? devices.find((other) => other !== device && other.isMounted && !other.isBusy
          && readShared(other).some((each) => each.id === tab.id && each.paneTree?.type === "split" && leavesOf(each.paneTree).some(({ leafId }) => leafId === leaf.leafId))) : undefined;
        if (mover) edit(mover, { type: "DETACH_PANE_TO_TAB", sourceTabId: tab.id, leafId: leaf.leafId, newTab: { id: `term-${at}`, label: `term-${at}`, sessionId: "" } });
        edit(device, { type: "CLOSE_PANE", tabId: tab.id, leafId: leaf.leafId });
        if (!isBare) closeSessions(device, [leaf.backendSessionId]);
        else {
          closedSessions.add(nameOf(leaf.backendSessionId));
          endSession(nameOf(leaf.backendSessionId), false);
        }
        const moved = mover ? `${mover.id} moves pane ${leaf.backendSessionId} to its own tab term-${at}, while ` : "";
        return `${moved}${who} closes pane ${leaf.backendSessionId} in ${tab.id}${isBare ? "; the owner leaves the layouts alone" : ""}`;
      }
      case "reorder": {
        const tab = pick(tabs, a);
        if (!tab || !edit(device, { type: "REORDER_TAB", tabId: tab.id, targetIndex: b % tabs.length })) return null;
        return `${who} moves ${tab.id} to ${b % tabs.length}`;
      }
      case "rename": {
        // A terminal's own name stays in its window (customLabel): only a browser tab's travels.
        const tab = pick(browsers, a);
        if (!tab) return null;
        edit(device, { type: "RENAME_TAB", tabId: tab.id, label: `name-${at}` });
        return `${who} renames ${tab.id} to name-${at}`;
      }
      case "pin": {
        const tab = pick(tabs, a);
        if (!tab) return null;
        edit(device, { type: "SET_TAB_PINNED", tabId: tab.id, pinned: !tab.pinned });
        return `${who} ${tab.pinned ? "unpins" : "pins"} ${tab.id}`;
      }
      case "split": {
        const tab = pick(terminals, a);
        const leaf = pick(leavesOf(tab?.paneTree), b);
        if (!tab || !leaf || !isReached) return null;
        const name = `s-${at}`;
        openSession(name, false);
        edit(device, {
          type: "SPLIT_PANE", tabId: tab.id, targetLeafId: leaf.leafId, direction: a % 2 ? "horizontal" : "vertical", position: b % 2 ? "first" : "second",
          newLeafId: `leaf-${at}`, session: newSession(device, name, `front-${at}`),
        });
        return `${who} splits ${leaf.backendSessionId} of ${tab.id} with ${name}`;
      }
      case "ratio": {
        const tab = pick(splits, a);
        if (!tab) return null;
        const ratio = (150 + at * 15) / 1_000;
        edit(device, { type: "SET_PANE_RATIO", tabId: tab.id, path: "", ratio, isolated: true });
        return `${who} sets the ratio of ${tab.id} to ${ratio}`;
      }
      case "detach pane": {
        const tab = pick(splits, a);
        const leaf = pick(leavesOf(tab?.paneTree), b);
        if (!tab || !leaf) return null;
        const id = `term-${at}`;
        edit(device, { type: "DETACH_PANE_TO_TAB", sourceTabId: tab.id, leafId: leaf.leafId, newTab: { id, label: id, sessionId: "" } });
        return `${who} moves pane ${leaf.backendSessionId} of ${tab.id} to its own tab ${id}`;
      }
      case "merge tabs": {
        const source = pick(terminals, a);
        const target = pick(terminals.filter((tab) => tab !== source), b);
        const leaf = pick(leavesOf(target?.paneTree), a);
        if (!source || !target || !leaf) return null;
        edit(device, {
          type: "MOVE_TAB_TO_PANE_SPLIT", sourceTabId: source.id, targetTabId: target.id, targetLeafId: leaf.leafId,
          direction: "horizontal", position: "second", movedLeafId: `leaf-${at}`,
        });
        return `${who} moves tab ${source.id} into ${target.id}`;
      }
      case "go offline":
        if (!device.isOnline) return null;
        device.isOnline = false;
        wake();
        return `${who} goes offline`;
      case "come back":
        return online(device) ? `${who} comes back` : null;
      case "slow apply":
        device.applyWait = 200 + (a % 4_500);
        return `${who} needs ${device.applyWait} ms to show the next document`;
      case "restart":
      case "restart without browser tabs":
        run(restart(device, { keepsBrowserTabs: op === "restart" }));
        return `${who} ${op}s`.replace("restart without browser tabss", "restarts with browser restore turned off");
      case "kill":
        run(restart(device, { isKilled: true }));
        return `${who} is killed and starts again`;
      case "mount or park": {
        device.isBusy = true;
        device.isMounted = !device.isMounted;
        run(device.run!.end().then(() => {
          follow(device);
          device.isBusy = false;
        }));
        return `${who} ${device.isMounted ? "shows" : "parks"} the layout`;
      }
      case "lose an answer":
      case "lose a put":
        device.loss = op === "lose a put" ? "put" : "answer";
        return `${who} will ${op}`;
    }
  }

  function online(device: Device): boolean {
    if (device.isOnline) return false;
    device.isOnline = true;
    if (!device.isBusy) followSessions(device);
    device.run?.announced();
    run(sendCloses(device));
    return true;
  }

  async function settle() {
    for (const device of devices) {
      device.loss = null;
      online(device);
    }
    await vi.advanceTimersByTimeAsync(IDLE_MS);
  }

  /** What is wrong with the end, and what is only the known limit of a put without an answer. */
  async function verdict(): Promise<{ wrong: string[]; excused: string[] }> {
    const wrong = crashes.map((error) => `crash: ${error instanceof Error ? error.stack : String(error)}`);
    const excused: string[] = [];
    const hasUnrestoredOrder = [...unrestored].some((each) => kindOf(each) === "order");
    const judge = (problem: string, ...tabs: string[]) => {
      if (tabs.some((id) => unansweredTabs.has(id))) excused.push(problem);
      // A move that is lost can show in the order of any two tabs.
      else if (tabs.some((id) => unrestored.has(`${kindOf(problem)}: ${id}`)) || (kindOf(problem) === "order" && hasUnrestoredOrder)) excused.push(`not restored, ${problem}`);
      else wrong.push(problem);
    };

    for (const device of devices) {
      const shown = readShared(device);
      const group = groupsOf(device.state).flat();
      if (!deepEqualJson(shown, doc.tabs) || !deepEqualJson(group, idsOf(doc.tabs))) {
        wrong.push(`differs: ${device.id} shows ${canonicalJson(shown)} in the order ${group}, the document holds ${canonicalJson(doc.tabs)}`);
      }
    }
    const leaves = doc.tabs.flatMap((tab) => leavesOf(tab.paneTree).map((leaf) => ({ tab: tab.id, name: nameOf(leaf.backendSessionId), id: leaf.backendSessionId })));
    for (const session of sessions.values()) {
      const shown = leaves.filter((leaf) => leaf.name === session.name);
      if (session.isLive && shown.length === 0) wrong.push(`lost: ${session.name} is live and has no tab`);
      if (shown.length > 1) wrong.push(`session: ${session.name} is shown ${shown.length} times`);
      if (session.isLive && shown.some((leaf) => leaf.id !== session.id)) wrong.push(`session: ${session.name} is shown under an old id`);
      if (session.isLive === closedSessions.has(session.name)) wrong.push(`session: ${session.name} was ${session.isLive ? "" : "not "}closed`);
      if (!session.isLive && shown.length > 0) judge(`returned: closed ${session.name}`, ...shown.map((leaf) => leaf.tab));
    }
    const ids = idsOf(doc.tabs);
    if (new Set(ids).size !== ids.length) wrong.push(`tabs: one is there twice in ${ids}`);
    for (const id of openedTabs) {
      if (closedTabs.has(id) && ids.includes(id)) judge(`returned: ${id}`, id);
      if (!closedTabs.has(id) && !ids.includes(id)) {
        if (unrestored.has(`order: ${id}`)) excused.push(`not restored, lost: ${id}`);
        else wrong.push(`lost: ${id}`);
      }
    }
    for (const id of ids) if (!openedTabs.has(id) && !doc.tabs.find((tab) => tab.id === id)?.paneTree) wrong.push(`tabs: nobody opened ${id}`);

    /** The edits nobody replaced knowingly. One alone has to be there; of several the first accepted one wins. */
    const standing = (field: Edit["field"], targets: string[], by = (_edit: Edit) => true) => {
      const own = edits.filter((each) => each.field === field && targets.includes(each.target) && by(each));
      return own.filter((each) => !own.some((other) => other.before.has(each.id)));
    };
    for (const tab of doc.tabs) {
      const tree = standing("tree", [tab.id]);
      // Whoever closed the tab gave up its name with it, also when another's pane keeps it there.
      const isGivenUp = goneTabs.has(tab.id) || tree.some((each) => each.value === GONE);
      for (const field of isGivenUp ? [] : ["label", "pinned"] as const) {
        const last = standing(field, [tab.id]);
        if (last.length > 0 && !last.some((each) => each.value === tab[field])) {
          judge(`${field}: ${tab.id} has ${String(tab[field])}, not ${last.map((each) => String(each.value)).join(" or ")}`, tab.id);
        }
      }
      const shape = shapeOf(tab);
      if (tree.length === 1 && !isGivenUp && panesOf(tree[0].value) === panesOf(shape) && tree[0].value !== shape) {
        judge(`ratio: ${tab.id} is ${shape}, not ${String(tree[0].value)}`, tab.id);
      }
    }
    for (const { tab, name } of leaves) {
      const people = standing("place", [name], (each) => each.by !== "owner");
      const place = people.length > 0 ? people : standing("place", [name]);
      const isThere = place[0]?.by === "owner" ? tab.startsWith(String(place[0].value)) : place[0]?.value === tab;
      if (place.length === 1 && !isThere) judge(`place: ${name} is in ${tab}, not in ${String(place[0].value)}`, tab, String(place[0].value));
    }
    const settledIds = ids.filter((id) => !goneTabs.has(id) && !standing("tree", [id]).some((each) => each.value === GONE));
    settledIds.forEach((first, index) => {
      for (const second of settledIds.slice(index + 1)) {
        const [last, ...others] = standing("order", [first, second]);
        if (!last || others.length > 0) continue;
        const order = last.value as string[];
        // A move elsewhere at the same time may have taken a neighbour away.
        const isContested = edits.some((each) => each.field === "order" && each.isMove && each.by !== last.by && !each.before.has(last.id) && !last.before.has(each.id));
        if (isContested || !order.includes(first) || !order.includes(second)) continue;
        if (order.indexOf(first) > order.indexOf(second)) judge(`order: ${second} is not before ${first} as ${last.by} left it`, first, second);
      }
    });

    const asked: string[] = [];
    const phone = await readSharedTabPanes(async (path) => {
      asked.push(path);
      return { status: 200, body: JSON.stringify({ layout: doc }) };
    }, { workspaceId: "x", worktreeSlug: null, worktreePath: null });
    const expected = doc.tabs.flatMap((tab) => {
      const panes = leavesOf(tab.paneTree);
      return panes.map((leaf) => ({ sessionId: leaf.backendSessionId, label: panes.length === 1 ? tab.label : null }));
    });
    if (!deepEqualJson(phone, expected)) wrong.push(`phone: lists ${JSON.stringify(phone)} for ${asked.join()}, not ${JSON.stringify(expected)}`);
    return { wrong, excused };
  }

  return {
    devices, edit, readShared, story,
    async start(tabs: SharedTab[] | null) {
      if (tabs) write(tabs, new Set());
      for (const tab of tabs ?? []) {
        if (!tab.paneTree) openedTabs.add(tab.id);
        for (const leaf of leavesOf(tab.paneTree)) {
          sessions.set(leaf.backendSessionId, { name: leaf.backendSessionId, id: leaf.backendSessionId, isLive: true, isUnclaimed: false, isNamed: true, isRemoved: false });
        }
      }
      devices.forEach(follow);
      await vi.advanceTimersByTimeAsync(20_000);
    },
    async step(step: Step) {
      const told = play(step);
      if (told) story.push(`${String(step.at).padStart(3)}  ${told}, then ${step.gap} ms`);
      await vi.advanceTimersByTimeAsync(step.gap);
    },
    settle,
    verdict,
    async end() {
      for (const device of devices) run(device.run?.end() ?? Promise.resolve());
      await vi.advanceTimersByTimeAsync(0);
      vi.clearAllTimers();
      clearWorkspaceSnapshot();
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
const FIRST = [web("web-a"), terminal("term-a", "s-a", "s-b"), web("web-b")];

type Outcome = { wrong: string[]; excused: string[]; story: string[] };

async function playSteps(seed: number, devices: number, steps: Step[]): Promise<Outcome> {
  vi.setSystemTime(1_000_000);
  const sim = simulation(seed, devices);
  // Every fourth world begins without a document.
  await sim.start(seed % 4 === 0 ? null : FIRST);
  for (const step of steps) await sim.step(step);
  await sim.settle();
  const outcome = { ...(await sim.verdict()), story: sim.story };
  await sim.end();
  return outcome;
}

/** The shortest prefix that fails, without the steps it does not need. */
async function shortest(seed: number, devices: number, steps: Step[], fails: (outcome: Outcome) => boolean): Promise<Outcome> {
  let kept = steps;
  for (let length = 1; length <= steps.length; length += 1) {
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
async function sweep(count: number, extraOf: (seed: number) => readonly Op[], counted: readonly string[] = []) {
  const excused = new Map<string, number>();
  const failed = new Map<string, number[]>();
  for (let seed = FROM; seed < FROM + count; seed += 1) {
    const { devices, steps } = stepsOf(seed, extraOf(seed));
    const outcome = await playSteps(seed, devices, steps);
    const isCounted = (problem: string) => counted.includes(kindOf(problem));
    for (const problem of [...outcome.excused, ...outcome.wrong.filter(isCounted)]) {
      excused.set(kindOf(problem), (excused.get(kindOf(problem)) ?? 0) + 1);
    }
    for (const kind of new Set(outcome.wrong.filter((problem) => !isCounted(problem)).map(kindOf))) {
      failed.set(kind, [...failed.get(kind) ?? [], seed]);
    }
  }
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
  return Object.fromEntries(excused);
}

describe("several desktops and a phone on one layout", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it("agree on every tab once all are back, whatever each did meanwhile", async () => {
    // Odd seeds deliver every answer: there only the unsent edits of a restart without browser tabs are excused.
    const excused = await sweep(SEEDS, (seed) => (seed % 2 ? [] : LOSSES));
    console.info(`multi-device simulation: ${SEEDS} seeds from ${FROM}; excused after puts without an answer or restarts without browser tabs: ${JSON.stringify(excused)}`);
  }, 60_000 * Math.max(1, SEEDS / 200));

  const contests: [name: string, tabId: string, action: (by: string) => WorkspaceAction, read: (tab: SharedTab) => unknown, values: [first: unknown, second: unknown]][] = [
    ["name", "web-a", (by) => ({ type: "RENAME_TAB", tabId: "web-a", label: by }), (tab) => tab.label, ["desk0", "desk1"]],
    ["ratio", "term-a", (by) => ({ type: "SET_PANE_RATIO", tabId: "term-a", path: "", ratio: by === "desk0" ? 0.3 : 0.7, isolated: true }), rootRatio, [0.3, 0.7]],
  ];
  it.each(contests)("take the %s that the owner accepted first when two change it", async (_name, tabId, action, read, values) => {
    for (const winner of [0, 1]) {
      const sim = simulation(1, 3, { isQuick: true });
      await sim.start(FIRST);
      const loser = sim.devices[1 - winner];
      loser.isOnline = false;
      // The later writer edits first: the owner's order counts, not the clock.
      sim.edit(loser, action(loser.id));
      await vi.advanceTimersByTimeAsync(5_000);
      sim.edit(sim.devices[winner], action(sim.devices[winner].id));
      await vi.advanceTimersByTimeAsync(5_000);
      await sim.settle();
      expect((await sim.verdict()).wrong).toEqual([]);
      for (const device of sim.devices) expect(read(sim.readShared(device).find((tab) => tab.id === tabId)!)).toBe(values[winner]);
      await sim.end();
    }
  });

  it("still agree when the owner lost its documents", async () => {
    // Which tabs were closed or changed is gone with the documents, so only these are counted apart.
    const counts = await sweep(Math.ceil(SEEDS / 5), () => ["owner loses its documents"], ["returned", "lost", "label", "pinned", "ratio", "place", "order"]);
    console.info(`multi-device simulation: after an owner lost its documents: ${JSON.stringify(counts)}`);
  }, 60_000 * Math.max(1, SEEDS / 200));
});
