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
/** The name a person can give a tab: a terminal's stands beside its automatic title, a browser tab has one name. */
const givenNameOf = (tab: SharedTab) => (tab.paneTree ? tab.customLabel ?? "" : tab.label);
/** A document as a window reads it back: a name taken back is no name. */
const asRead = (tabs: SharedTab[]) => tabs.map(({ customLabel, unpinned: _mark, ...tab }) => (customLabel ? { ...tab, customLabel } : tab));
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

const OPS = [
  "open browser", "open browser", "open terminal", "open terminal", "close browser", "close browser", "close terminal", "close terminal",
  "close pane", "close without the layouts", "reorder", "reorder", "rename", "rename", "name terminal", "name terminal", "pin", "split", "split", "ratio", "ratio",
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
  /** What it was there before. */
  from?: unknown;
  before: ReadonlySet<number>;
  isMove: boolean;
};

/** One session of the owner. It keeps its first id as its name when a restart gives it another. */
type OwnedSession = { name: string; id: string; isLive: boolean; isUnclaimed: boolean; isNamed: boolean; isRemoved: boolean; from?: string };
const nameOf = (sessionId: string) => sessionId.replace(/-r\d+$/, "");

/** A put: what its device knew when it left, and what it says of each tab otherwise than the owner's document did. */
type Flight = { by: string; known: ReadonlySet<number>; isKilled: boolean; hasArrived: boolean; sent: SharedTab[]; onto: SharedTab[] };
/** What a document says of its tabs and panes, each as one word to compare. */
const wordsOf = (tabs: SharedTab[]) => new Set(tabs.flatMap((tab) =>
  [tabWord(tab.id), nameWord(tab.id, givenNameOf(tab)), ...leavesOf(tab.paneTree).map((leaf) => paneWord(nameOf(leaf.backendSessionId)))]));
const tabWord = (id: string) => `tab ${id}`;
const paneWord = (name: string) => `pane ${name}`;
const nameWord = (id: string, name: string) => `name ${id} ${name}`;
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
  /** Which document it last had: the number of losses before that one began, and the write it had of it. */
  heard: number;
  saw: number;
  /** In which document the owner answered each revision last, for an owner that names no start. */
  answered: Map<number, number>;
  /** What it still shows of the lost document that the one begun instead did not say when it came here. */
  carried: Set<string>;
  read: Set<number>;
  closing: Set<string>;
  applyWait: number;
  /** How long each answer of the owner is on its way here at least. */
  answerWait: number;
  loss: "answer" | "put" | null;
  flights: Set<Flight>;
  run: { edited: () => void; announced: () => void; panesChanged: () => void; end: () => Promise<void> } | null;
};

function simulation(seed: number, count: number, { isQuick = false, dropsNames: isOldOwner = false, namesStarts = false } = {}) {
  let dropsNames = isOldOwner;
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
  /** Every tab a document held, as far as the owner did not lose it since. */
  const held = new Set<string>();
  /**
   * Browser tabs that no document held and no other window showed when a restart left all browser tabs out, and those
   * that no window showed since such a restart when the documents were lost.
   */
  const unrestored = new Set<string>();
  /** Who closed a tab or a session. */
  const closers = new Map<string, string>();
  /**
   * What was closed or edited since the documents were lost last, with the write that whoever did it had then.
   */
  const closedSinceLoss = new Map<string, number>();
  const editedSinceLoss = new Map<number, number>();
  const begunIn = new Map<string, number>();
  const writeOf = new Map<string, number>();
  /**
   * The write that brought each word of the document there last, and whether it came over from the lost one: with
   * a window that had only that one until then, which cannot tell a tab that was closed or named since from one
   * that the new document never held.
   */
  const broughtBy = new Map<string, { at: number; isCarried: boolean }>();
  /** The accepted limit: `word` came over from the lost document, unseen by whoever closed or named its tab since. */
  const isCarriedOver = (word: string, saw: number | undefined) => {
    const brought = broughtBy.get(word);
    return saw === undefined ? undefined : brought !== undefined && brought.isCarried && brought.at > saw;
  };
  /** The same for a name that never got into the document, as one that came over was there first; it can have another by now. */
  const carriedNames = new Map<string, number>();
  const isNameCarriedOver = (edit: Edit, name: string) => {
    const saw = editedSinceLoss.get(edit.id);
    return isCarriedOver(nameWord(edit.target, name), saw)
      || (saw !== undefined && (carriedNames.get(edit.target) ?? 0) > saw && !broughtBy.has(nameWord(edit.target, String(edit.value))));
  };
  const sawOf = (who: string) => devices.find((each) => each.id === who)?.saw ?? 0;
  /** Tabs that left the document with their last pane, so that whoever puts one back starts it anew. */
  const goneTabs = new Set<string>();
  /** Edits that whoever made them took back, or closed the tab of, before the owner had them. */
  const givenUp = new Set<number>();
  /** The document write that first had an edit: of two made at once the earlier one wins. */
  const accepted = new Map<number, number>();
  let writes = 0;
  /** What the check has no answer for, by reason. */
  const skipped: Record<string, number> = {};
  const skip = (what: string) => { skipped[what] = (skipped[what] ?? 0) + 1; };
  const story: string[] = [];

  // The owner: `put_layout_for`, `remove_panes_of`, the placement and the long poll of the daemon.
  let doc: SharedLayout = { workspaceId: "x", worktreeKey: "main", revision: 0, tabs: [] };
  let generation = 0;
  let isDown = false;
  /** For a while after its start the owner still restores panes, and its list is not complete. */
  let restoresUntil = 0;
  const isRestoring = () => Date.now() < restoresUntil;
  const sessions = new Map<string, OwnedSession>();
  const history = new Map<string, ReadonlySet<number>>();
  const polls = new Set<() => void>();
  const wake = () => { for (const poll of [...polls]) poll(); };
  const sessionOf = (id: string) => sessions.get(nameOf(id));
  const documents = new Map<string, SharedTab[]>();
  /** The panes of the document that was lost, until somebody begins it again. */
  let droppedPanes: string[] = [];
  /** The tab each window had each pane in when the document was lost last, as `pane tab`. */
  let shownAtLoss = new Set<string>();
  /** Browser tabs that a window had until it restarted without them. */
  const leftOut = new Set<string>();
  let starts = 0;
  const historyOf = (revision: number) => history.get(`${generation}/${revision}`) ?? new Set<number>();

  function write(tabs: SharedTab[], known: ReadonlySet<number>, by?: Device) {
    const wasLost = generation > 0 && doc.revision === 0;
    const said = wordsOf(doc.tabs);
    for (const tab of doc.tabs) if (tab.paneTree && !tabs.some((other) => other.id === tab.id)) goneTabs.add(tab.id);
    // An owner of an earlier version does not know the field.
    const named = dropsNames ? tabs.map(({ customLabel: _dropped, ...tab }) => tab) : tabs;
    const kept = namesStarts ? named : named.map(({ unpinned: _dropped, ...tab }) => tab);
    const dropped = doc.revision === 0 ? droppedPanes : [];
    if (doc.revision === 0) droppedPanes = [];
    const startId = namesStarts ? doc.startId ?? `start-${starts += 1}` : undefined;
    if (startId) begunIn.set(startId, generation);
    doc = { ...doc, ...(startId ? { startId } : {}), revision: doc.revision + 1, tabs: wire(kept) };
    for (const name of dropped) if (!placesOf(doc.tabs).has(name)) run(placeDropped(name));
    for (const tab of doc.tabs) held.add(tab.id);
    writes += 1;
    writeOf.set(`${generation}/${doc.revision}`, writes);
    for (const word of wordsOf(doc.tabs)) {
      if (!said.has(word)) broughtBy.set(word, { at: writes, isCarried: by !== undefined && (wasLost || by.carried.has(word)) });
      by?.carried.delete(word);
    }
    for (const tab of doc.tabs) {
      const brought = broughtBy.get(nameWord(tab.id, givenNameOf(tab)));
      if (brought?.at === writes && brought.isCarried) carriedNames.set(tab.id, writes);
    }
    for (const id of known) if (!accepted.has(id)) accepted.set(id, writes);
    documents.set(`${generation}/${doc.revision}`, doc.tabs);
    history.set(`${generation}/${doc.revision}`, new Set([...historyOf(doc.revision - 1), ...known]));
    for (const leaf of doc.tabs.flatMap((tab) => leavesOf(tab.paneTree))) {
      const session = sessionOf(leaf.backendSessionId);
      if (session) session.isNamed = true;
    }
    wake();
    for (const device of devices) if (device.isOnline) device.run?.announced();
  }

  function record(by: string, known: ReadonlySet<number>, field: Edit["field"], target: string, value: unknown, isMove = false, from?: unknown): number {
    const id = edits.length;
    edits.push({ id, by, field, target, value, from, before: new Set(known), isMove });
    if (generation > 0) editedSinceLoss.set(id, sawOf(by));
    return id;
  }

  /** An edit that leads back to what the device had from the owner is none, and neither are those before it. */
  function takeBack(device: Device, last: Edit) {
    const isSame = (each: Edit) => each.field === last.field && each.isMove === last.isMove && (last.field === "order" || each.target === last.target);
    const unsent = edits.filter((each) => each.by === device.id && isSame(each) && !givenUp.has(each.id) && !accepted.has(each.id)
      && ![...device.flights].some((flight) => flight.known.has(each.id)));
    const [first] = unsent;
    if (!first || !unsent.includes(last) || !deepEqualJson(first.from, last.value)) return;
    const isChangedElsewhere = edits.some((each) => each.by !== device.id && isSame(each) && last.before.has(each.id) && !first.before.has(each.id));
    if (!isChangedElsewhere) for (const each of unsent) givenUp.add(each.id);
  }

  /** Only the panes of a paired machine are hidden by the daemon here from the moment they are closed. */
  const isHidden = (device: Device, id: string) => device.isPaired && device.closing.has(nameOf(id));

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
        pinned: tabs[index].pinned || (tab.pinned && visible === null && !tabs[index].unpinned),
        paneTree: deepEqualJson(shown, visible) ? tab.paneTree : lost.reduce<SharedPane | null>((tree, leaf) => (tree ? beside(tree, leaf) : leaf), shown),
      };
    });
    return tabs;
  }

  function put(device: Device, baseRevision: number, tabs: SharedTab[], known: ReadonlySet<number>, baseStartId?: string) {
    const hides = (id: string) => isHidden(device, id);
    const serve = () => wire({ ...doc, tabs: withoutSessions(doc.tabs, hides) });
    if (doc.revision !== baseRevision || (baseStartId && doc.startId !== baseStartId)) {
      // What the document says already when an edit gets here is settled, whatever is done to it next.
      const latest = Math.max(0, ...[...historyOf(doc.revision)].map((id) => accepted.get(id) ?? 0));
      for (const tab of doc.tabs) for (const field of ["label", "pinned"] as const) {
        const sent = [...known].filter((id) => edits[id].by === device.id && edits[id].field === field && edits[id].target === tab.id);
        const value = sent.length > 0 && edits[sent.at(-1)!].value;
        if (sent.length > 0 && value === (field === "label" ? givenNameOf(tab) : tab.pinned)) for (const id of sent) if (!accepted.has(id)) accepted.set(id, latest + 0.5);
      }
      return { layout: serve(), conflict: true };
    }
    // `keep_names`: a writer that does not say a name does not take it away.
    const storedName = (id: string) => doc.tabs.find((other) => other.id === id)?.customLabel;
    const current = tabs.map((tab) => ({
      ...tab,
      ...(tab.customLabel === undefined && storedName(tab.id) !== undefined ? { customLabel: storedName(tab.id) } : {}),
      paneTree: tab.paneTree && mapLeaves(tab.paneTree, (leaf) => ({ ...leaf, backendSessionId: sessionOf(leaf.backendSessionId)?.id ?? leaf.backendSessionId })),
    }));
    // A pane the loop holds back until the owner confirms it is not in the document yet.
    const shown = readShared(device);
    const isHeldBack = (each: Edit) => each.by === device.id && each.field === "place"
      && placesOf(shown).has(each.target) && !placesOf(tabs).has(each.target);
    // A pane that ended for good stays in the document that shows its end and is not brought into another.
    const named = placesOf(doc.tabs);
    const isOver = (session: OwnedSession | undefined) => session !== undefined && (session.isRemoved || (!session.isLive && !named.has(session.name)));
    write(
      withOneLeaf(doc.tabs, withoutSessions(restoreHidden(current, hides), (id) => isOver(sessionOf(id)))),
      new Set([...known].filter((id) => !isHeldBack(edits[id]))),
      device,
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
    if (!session.isNamed) giveTab(session);
  }

  /** `place_dropped_panes`: a running pane that only the lost document showed gets a tab in the one begun instead. */
  async function placeDropped(name: string) {
    await later(10_000);
    while (isDown) await later(1_000);
    const session = sessions.get(name);
    if (session && !placesOf(doc.tabs).has(name)) giveTab(session);
  }

  function giveTab(session: OwnedSession) {
    if (!session.isLive) return;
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
      const { startId } = doc;
      while (after !== null && doc.revision === after && doc.startId === startId && Date.now() < deadline) {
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
      const answer = wire({ ...doc, tabs: withoutSessions(doc.tabs, (id) => isHidden(device, id)) });
      const from = generation;
      await later(Math.max(latency(), device.answerWait));
      reach(device);
      device.answered.set(answer.revision, from);
      return answer;
    },
    put: async (baseRevision, tabs, baseStartId) => {
      reach(device);
      const { loss } = device;
      device.loss = null;
      const known = new Set(device.read);
      const flight: Flight = { by: device.id, known, isKilled: false, hasArrived: false, sent: wire(tabs), onto: doc.tabs };
      device.flights.add(flight);
      await later(latency());
      if (isDown) {
        device.flights.delete(flight);
        throw refused("MACHINE_SERVICE_UNAVAILABLE");
      }
      flight.onto = doc.tabs;
      if (!isAccepted(tabs)) crashes.push(new Error(`the owner refuses ${canonicalJson(tabs)}`));
      // Whoever goes offline, or loses the owner, meanwhile gets no answer.
      const answer = loss === "put" || !device.isOnline ? null : put(device, baseRevision, tabs, known, baseStartId);
      flight.hasArrived = answer?.conflict === false;
      const from = generation;
      await later(Math.max(latency(), device.answerWait));
      device.flights.delete(flight);
      if (answer && !loss && device.isOnline && !isDown && !flight.isKilled) {
        device.answered.set(answer.layout.revision, from);
        return answer;
      }
      unanswered.push(flight);
      if (flight.isKilled) await new Promise(() => {});
      throw refused("TIMEOUT");
    },
  });

  const listOf = async (device: Device, asked: ReadonlySet<string>): Promise<OwnerSessionList> => {
    reach(device);
    await later(latency());
    reach(device);
    const list = {
      rows: [...sessions.values()].filter((session) => session.isLive && !isHidden(device, session.id)).map((session) => ({
        // A pane being restored has no process yet.
        sessionId: session.id, running: !(session.from && isRestoring()), held: Boolean(session.from) && isRestoring(), inWorktree: true,
        awaitsTab: !isRestoring() && !session.isNamed, unclaimed: session.isUnclaimed,
        ...(session.from ? { recoveredFrom: session.from } : {}),
      })),
      complete: !isRestoring(),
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
    for (const { backendSessionId } of Object.values(device.state.sessions)) {
      const session = backendSessionId ? sessionOf(backendSessionId) : undefined;
      if (session?.from && session.id !== backendSessionId) followSession(device, backendSessionId!, session.id);
    }
  }

  function followSession(device: Device, from: string, to: string) {
    for (const pane of Object.values(device.state.sessions)) {
      if (pane.backendSessionId !== from) continue;
      const action = planLocalPaneUpdate(pane, [{
        sessionId: to, running: sessionOf(to)?.isLive === true, daemonEpoch: "7", continuity: { state: "restored", owned: true, recoveredFrom: from },
      }], { from, to });
      if (action) dispatch(device, action);
    }
  }

  /** Moves a pane to the session `shared` names in its place, unless its own has another place there (`applyDocument`). */
  function followLeaves(device: Device, shared: SharedLayout) {
    const named = new Set(shared.tabs.flatMap((tab) => leavesOf(tab.paneTree).map((leaf) => leaf.backendSessionId)));
    const shown = new Map(readShared(device).flatMap((tab) => leavesOf(tab.paneTree).map((leaf) => [`${tab.id} ${leaf.leafId}`, leaf.backendSessionId] as const)));
    for (const tab of shared.tabs) {
      for (const leaf of leavesOf(tab.paneTree)) {
        const from = shown.get(`${tab.id} ${leaf.leafId}`);
        if (from && from !== leaf.backendSessionId && !named.has(from)) followSession(device, from, leaf.backendSessionId);
      }
    }
  }

  /** Notes which document a window has now that showed `before`; an empty one is none. What a restart left out comes back from its memory. */
  function hear(device: Device, shared: SharedLayout, before: SharedTab[]) {
    if (shared.revision === 0) return;
    const from = (shared.startId === undefined ? device.answered.get(shared.revision) : begunIn.get(shared.startId)) ?? generation;
    const document = `${from}/${shared.revision}`;
    const now = wordsOf([...shared.tabs, ...readShared(device)]);
    if (from > device.heard) {
      const said = wordsOf(documents.get(document) ?? []);
      device.carried = new Set([...wordsOf(before), ...now].filter((word) => !said.has(word)));
    }
    device.heard = from;
    device.saw = writeOf.get(document) ?? 0;
    for (const word of device.carried) if (!now.has(word)) device.carried.delete(word);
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
      const before = readShared(device);
      // The local window waits for its own daemon's news; a paired one can have the document first.
      if (device.isPaired) followLeaves(device, shared);
      else followSessions(device);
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
      // An edit that the document has already, or that another device's came before, is settled now.
      const latest = Math.max(0, ...[...historyOf(shared.revision)].map((id) => accepted.get(id) ?? 0));
      for (const tab of documents.get(`${generation}/${shared.revision}`) ?? []) for (const field of ["label", "pinned"] as const) {
        const own = edits.filter((each) => each.by === device.id && each.field === field && each.target === tab.id && !givenUp.has(each.id) && !accepted.has(each.id));
        const valueOf = (each: SharedTab | undefined) => each && (field === "label" ? givenNameOf(each) : each.pinned);
        const value = own.at(-1)?.value;
        // One whose tab is not shown any more waits for its return.
        const shownTab = shared.tabs.find((each) => each.id === tab.id);
        if (own.length > 0 && shownTab && (value === valueOf(tab) || value !== valueOf(shownTab))) for (const each of own) accepted.set(each.id, latest + 0.5);
      }
      device.seen = new Set([...device.seen, ...historyOf(shared.revision)]);
      hear(device, shared, before);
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
      onPublished: (shared) => {
        device.order = idsOf(shared.tabs);
        hear(device, shared, readShared(device));
      },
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
        unanswered.push(flight);
      }
    } else await settled;
    device.run = null;
    if (!keepsBrowserTabs) {
      const elsewhere = new Set(devices.filter((other) => other !== device).flatMap((other) => idsOf(readShared(other))));
      for (const tab of readShared(device)) {
        if (tab.paneTree) continue;
        leftOut.add(tab.id);
        if (!held.has(tab.id) && !elsewhere.has(tab.id)) unrestored.add(tab.id);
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
    state: createInitialState([row], `desk${index}`), order: [], snapshot: "[]", seen: new Set(), heard: 0, saw: 0, answered: new Map(), carried: new Set(), read: new Set(), closing: new Set(),
    applyWait: 0, answerWait: 0, loss: null, flights: new Set(), run: null,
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
    const note = (field: Edit["field"], target: string, value: unknown, isMove = false, from?: unknown) => {
      const id = record(device.id, device.seen, field, target, value, isMove, from);
      device.seen.add(id);
      return edits[id];
    };
    const placedBefore = placesOf(before);
    for (const [name, tab] of placesOf(after)) if (placedBefore.get(name) !== tab) note("place", name, tab, false, placedBefore.get(name));
    for (const tab of after) {
      const old = before.find((other) => other.id === tab.id);
      if (!old) note("order", tab.id, idsOf(after), action.type === "DETACH_PANE_TO_TAB", idsOf(before));
      if (old && givenNameOf(old) !== givenNameOf(tab)) takeBack(device, note("label", tab.id, givenNameOf(tab), false, givenNameOf(old)));
      if (old && old.pinned !== tab.pinned) takeBack(device, note("pinned", tab.id, tab.pinned, false, old.pinned));
      if (tab.paneTree && !deepEqualJson(old?.paneTree, tab.paneTree)) {
        const change = note("tree", tab.id, shapeOf(tab), false, old && shapeOf(old));
        // A pane taken out and put back is a new one.
        if (action.type === "SET_PANE_RATIO") takeBack(device, change);
      }
    }
    for (const tab of before) {
      if (!tab.paneTree || after.some((other) => other.id === tab.id)) continue;
      const sent = historyOf(doc.revision);
      for (const each of edits) {
        if (each.by === device.id && each.target === tab.id && (each.field === "label" || each.field === "pinned") && !sent.has(each.id)) givenUp.add(each.id);
      }
      // A move of it that was not sent ends with it, like its name.
      const moves = edits.filter((each) => each.by === device.id && each.field === "order" && each.isMove && each.target === tab.id && !sent.has(each.id));
      for (const each of edits) if (moves.some((move) => move.by === each.by && move.isMove === each.isMove && each.field === "order" && deepEqualJson(move.value, each.value))) givenUp.add(each.id);
      note("tree", tab.id, GONE);
    }
    if (action.type === "REORDER_TAB") {
      // Of two neighbours that changed places either one can be the moved one.
      const from = idsOf(before).indexOf(action.tabId);
      const passed = Math.abs(from - action.targetIndex) === 1 ? [before[action.targetIndex].id] : [];
      // One dropped where it was did not move: closing it later must not take back the move before it.
      if (!deepEqualJson(idsOf(before), idsOf(after))) {
        const moves = [action.tabId, ...passed].map((id) => note("order", id, idsOf(after), true, idsOf(before)));
        takeBack(device, moves.at(-1)!);
      }
    }
    if (action.type === "MOVE_TAB_TO_PANE_SPLIT") note("order", action.sourceTabId, idsOf(after), true, idsOf(before));
    dispatch(device, action);
    return { before, after };
  }

  const noteClose = (id: string, who: string) => {
    closers.set(id, who);
    if (generation > 0) closedSinceLoss.set(id, sawOf(who));
  };
  const closeSessions = (device: Device, ids: string[]) => {
    for (const id of ids) {
      closedSessions.add(nameOf(id));
      noteClose(nameOf(id), device.id);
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
        restoresUntil = Date.now() + 6_000;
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
      const shownIds = new Set(devices.flatMap((each) => idsOf(readShared(each))));
      for (const { id } of doc.tabs) if (leftOut.has(id) && !shownIds.has(id)) unrestored.add(id);
      held.clear();
      closedSinceLoss.clear();
      editedSinceLoss.clear();
      broughtBy.clear();
      carriedNames.clear();
      shownAtLoss = new Set(devices.flatMap((each) => [...placesOf(readShared(each))].map(([name, tab]) => `${name} ${tab}`)));
      if (doc.revision > 0) droppedPanes = [...placesOf(doc.tabs).keys()];
      doc = { workspaceId: doc.workspaceId, worktreeKey: doc.worktreeKey, revision: 0, tabs: [] };
      wake();
      for (const each of devices) if (each.isOnline) each.run?.announced();
      return op;
    }
    if (device.isBusy) return null;
    // In a layout that is not on screen a tab can only be opened or closed.
    if (!device.isMounted && ["reorder", "rename", "name terminal", "pin", "split", "ratio", "detach pane", "merge tabs"].includes(op)) return null;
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
        noteClose(tab.id, who);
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
          noteClose(nameOf(leaf.backendSessionId), who);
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
        const tab = pick(browsers, a);
        if (!tab) return null;
        // Two people now and then give the same name.
        const label = b % 4 === 0 ? "same" : `name-${at}`;
        edit(device, { type: "RENAME_TAB", tabId: tab.id, label });
        return `${who} renames ${tab.id} to ${label}`;
      }
      case "name terminal": {
        const tab = pick(terminals, a);
        if (!tab) return null;
        const label = tab.customLabel && b % 3 === 0 ? "" : b % 4 === 0 ? "same" : `name-${at}`;
        edit(device, { type: "RENAME_TAB", tabId: tab.id, label });
        return label ? `${who} names ${tab.id} ${label}` : `${who} takes the name of ${tab.id} back`;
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
  /** What is left of `all` (edits of one value) as the owner got them one after another. */
  function winnerOf(all: Edit[], tried: Edit[]): Edit[] {
    const order = (each: Edit) => accepted.get(each.id) ?? Infinity;
    let winner: Edit | undefined;
    const sorted = [...tried].sort((left, right) => order(left) - order(right) || left.id - right.id);
    for (const each of sorted) {
      // What a device changed several times before the owner had it is one edit, from what was there first.
      const batch = sorted.find((other) => order(other) === order(each) && other.by === each.by)!;
      if (!winner || each.before.has(winner.id) || deepEqualJson(batch.from, winner.value)) winner = each;
    }
    return winner ? [winner] : all;
  }

  async function verdict(): Promise<{ wrong: string[]; excused: string[]; skipped: Record<string, number> }> {
    const wrong = crashes.map((error) => `crash: ${error instanceof Error ? error.stack : String(error)}`);
    const excused: string[] = [];
    /**
     * An owner that took a put but never answered it, and has another device's document by now: what the
     * put brought there first stays when another device closed it, and what another device set back to
     * just what the sender's document said before looks as if the put had never arrived. Nothing else
     * is excused, and no edit made since.
     */
    const arrived = unanswered.filter((flight) => flight.hasArrived);
    const isNewIn = ({ sent, onto }: Flight, id: string) => idsOf(sent).includes(id) && !idsOf(onto).includes(id);
    /**
     * Whether the document has what such a put said of `targets`, sent again after `last` set it back:
     * `read` answers it for a document, `valueOf` for an edit.
     */
    const isSentAgain = (targets: string[], last: Edit[], read: (tabs: SharedTab[]) => unknown, valueOf: (each: Edit) => unknown) => arrived.some((flight) =>
      deepEqualJson(read(flight.sent), read(doc.tabs)) && last.every((each) => each.by !== flight.by
        && deepEqualJson(valueOf(each), read(flight.onto)) && !deepEqualJson(valueOf(each), read(flight.sent))
        && edits.some((own) => own.by === flight.by && own.field === each.field && targets.includes(own.target) && flight.known.has(own.id) && each.before.has(own.id))));
    const inTab = (id: string, read: (tab: SharedTab) => unknown) => (tabs: SharedTab[]) => {
      const tab = tabs.find((other) => other.id === id);
      return tab ? read(tab) : null;
    };
    /** With the documents went which names and closes there were, but of those given since only what came over from the lost one. */
    const judge = (problem: string, tabs: string[], isExcused: boolean, isCarried?: boolean) => {
      if (isExcused) excused.push(problem);
      else if (tabs.some((id) => unrestored.has(id))) excused.push(`not restored, ${problem}`);
      else wrong.push(`${isCarried === undefined ? "" : isCarried ? CARRIED_OVER : "since the documents were lost, "}${problem}`);
    };

    for (const device of devices) {
      const shown = readShared(device);
      const group = groupsOf(device.state).flat();
      if (!deepEqualJson(shown, asRead(doc.tabs)) || !deepEqualJson(group, idsOf(doc.tabs))) {
        wrong.push(`differs: ${device.id} shows ${canonicalJson(shown)} in the order ${group}, the document holds ${canonicalJson(doc.tabs)}`);
      }
    }
    const leaves = doc.tabs.flatMap((tab) => leavesOf(tab.paneTree).map((leaf) => ({ tab: tab.id, name: nameOf(leaf.backendSessionId), id: leaf.backendSessionId })));
    for (const session of sessions.values()) {
      const shown = leaves.filter((leaf) => leaf.name === session.name);
      if (session.isLive && shown.length === 0) wrong.push(`unplaced: ${session.name} is live and has no tab`);
      if (shown.length > 1) wrong.push(`session: ${session.name} is shown ${shown.length} times`);
      if (session.isLive && shown.some((leaf) => leaf.id !== session.id)) wrong.push(`session: ${session.name} is shown under an old id`);
      if (session.isLive === closedSessions.has(session.name)) wrong.push(`session: ${session.name} was ${session.isLive ? "" : "not "}closed`);
      if (!session.isLive && shown.length > 0) judge(`returned: closed ${session.name}`, [], arrived.some((flight) => flight.by !== closers.get(session.name)
        && placesOf(flight.sent).has(session.name) && !placesOf(flight.onto).has(session.name)), isCarriedOver(paneWord(session.name), closedSinceLoss.get(session.name)));
    }
    const ids = idsOf(doc.tabs);
    if (new Set(ids).size !== ids.length) wrong.push(`tabs: one is there twice in ${ids}`);
    for (const id of openedTabs) {
      // One that is there although it was closed is as its sender had it: what others did to it went with the close.
      if (closedTabs.has(id)) goneTabs.add(id);
      if (closedTabs.has(id) && ids.includes(id)) judge(`returned: ${id}`, [id], arrived.some((flight) => flight.by !== closers.get(id) && isNewIn(flight, id)), isCarriedOver(tabWord(id), closedSinceLoss.get(id)));
      if (!closedTabs.has(id) && !ids.includes(id)) {
        if (unrestored.has(id)) excused.push(`not restored, lost: ${id}`);
        else wrong.push(`lost: ${id}`);
      }
    }
    for (const id of ids) if (!openedTabs.has(id) && !doc.tabs.find((tab) => tab.id === id)?.paneTree) wrong.push(`tabs: nobody opened ${id}`);

    /** The edits nobody replaced knowingly. */
    const standing = (field: Edit["field"], targets: string[], by = (_edit: Edit) => true) => {
      const own = edits.filter((each) => each.field === field && targets.includes(each.target) && !givenUp.has(each.id) && by(each));
      return own.filter((each) => !own.some((other) => other.before.has(each.id)));
    };
    for (const tab of doc.tabs) {
      const tree = standing("tree", [tab.id]);
      // Whoever closed the tab gave up its name with it, also when another's pane keeps it there.
      const isGivenUp = closedTabs.has(tab.id) || tree.some((each) => each.value === GONE);
      for (const field of ["label", "pinned"] as const) {
        const all = standing(field, [tab.id]);
        if (isGivenUp) {
          if (all.length > 0) skip(`${field} of a closed tab`);
          continue;
        }
        // Of several the one the owner had first wins, until someone changes what it says.
        const won = all.length < 2 ? all : winnerOf(all, edits.filter((each) => each.field === field && !each.isMove && each.target === tab.id && !givenUp.has(each.id)));
        // Whoever closed the tab knowing what it says ended that too, although another's pane starts the tab anew.
        const last = won.filter((each) => !edits.some((close) => close.field === "tree" && close.target === tab.id
          && close.value === GONE && close.before.has(each.id)));
        if (last.length < won.length) skip(`${field} that a close ended`);
        const read = field === "label" ? givenNameOf : (each: SharedTab) => each.pinned;
        const value = read(tab);
        if (last.length > 0 && !last.some((each) => each.value === value)) {
          judge(`${field}: ${tab.id} has ${String(value)}, not ${last.map((each) => String(each.value)).join(" or ")}`,
            [tab.id], isSentAgain([tab.id], last, inTab(tab.id, read), (each) => each.value),
            field === "label" && last.every((each) => editedSinceLoss.has(each.id)) ? last.every((each) => isNameCarriedOver(each, givenNameOf(tab))) : undefined);
        }
      }
      const shape = shapeOf(tab);
      if (tree.length > 1 && !isGivenUp && rootRatio(tab) !== null) skip("ratio of a tab two arranged");
      if (tree.length === 1 && !isGivenUp && panesOf(tree[0].value) === panesOf(shape) && tree[0].value !== shape) {
        judge(`ratio: ${tab.id} is ${shape}, not ${String(tree[0].value)}`, [tab.id],
          isSentAgain([tab.id], tree, inTab(tab.id, shapeOf), (each) => each.value));
      }
    }
    for (const { tab, name } of leaves) {
      const people = standing("place", [name], (each) => each.by !== "owner");
      const place = people.length > 0 ? people : standing("place", [name]);
      const isThere = place[0]?.by === "owner" ? tab.startsWith(String(place[0].value)) : place[0]?.value === tab;
      const placeIn = (tabs: SharedTab[]) => placesOf(tabs).get(name);
      if (place.length > 1) skip("place of a pane two moved");
      // A pane went to another tab and back. A window that had seen only the first move when the document was lost
      // cannot tell that the tab it left is the newer one, and with the document went the only record of it.
      const isBackUnseen = place.length === 1 && shownAtLoss.has(`${name} ${tab}`) && edits.some((each) => each.field === "place"
        && each.target === name && each.from === place[0].value && place[0].before.has(each.id));
      if (place.length === 1 && !isThere && isBackUnseen) excused.push(`moved back unseen, place: ${name} is in ${tab}`);
      else if (place.length === 1 && !isThere) judge(`place: ${name} is in ${tab}, not in ${String(place[0].value)}`, [tab],
        isSentAgain([name], place, placeIn, (each) => each.value));
    }
    const settledIds = ids.filter((id) => !goneTabs.has(id) && !standing("tree", [id]).some((each) => each.value === GONE));
    settledIds.forEach((first, index) => {
      for (const second of settledIds.slice(index + 1)) {
        const [last, ...others] = standing("order", [first, second]);
        if (others.length > 0) skip("order of tabs two placed");
        if (!last || others.length > 0) continue;
        const order = last.value as string[];
        const isBefore = (tabs: SharedTab[]) => idsOf(tabs).indexOf(first) < idsOf(tabs).indexOf(second);
        // A move of one of them at the same time.
        const isContested = devices.some((device) => {
          const moves = device.id === last.by ? [] : edits.filter((each) => each.field === "order" && each.isMove && !givenUp.has(each.id)
            && each.by === device.id && !each.before.has(last.id) && !last.before.has(each.id));
          const moved = new Set(moves.map((each) => each.target));
          const among = [...settledIds, ...moved];
          const spans = [...moves.map((each) => [each.from, each.value]), ...(moves.length > 1 ? [[moves[0].from, moves.at(-1)!.value]] : [])];
          for (const [from, to] of spans) for (const id of maybeMoved(from as string[], to as string[], among)) moved.add(id);
          return moved.has(first) || moved.has(second);
        });
        if (isContested) skip("order of tabs another moved");
        if (isContested || !order.includes(first) || !order.includes(second)) continue;
        if (order.indexOf(first) > order.indexOf(second)) judge(`order: ${second} is not before ${first} as ${last.by} left it`,
          [first, second], isSentAgain([first, second], [last], (tabs) => (idsOf(tabs).includes(first) && idsOf(tabs).includes(second) ? isBefore(tabs) : null), () => false));
      }
    });

    const asked: string[] = [];
    const phone = await readSharedTabPanes(async (path) => {
      asked.push(path);
      return { status: 200, body: JSON.stringify({ layout: doc }) };
    }, { workspaceId: "x", worktreeSlug: null, worktreePath: null });
    const expected = doc.tabs.flatMap((tab) => {
      const panes = leavesOf(tab.paneTree);
      return panes.map((leaf) => ({
        sessionId: leaf.backendSessionId, label: tab.label, ...(tab.customLabel ? { givenName: tab.customLabel } : {}), ...(panes.length > 1 ? { split: true } : {}),
      }));
    });
    if (!deepEqualJson(phone, expected)) wrong.push(`phone: lists ${JSON.stringify(phone)} for ${asked.join()}, not ${JSON.stringify(expected)}`);
    return { wrong, excused, skipped };
  }

  return {
    devices, edit, readShared, story, document: () => doc, open: follow,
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
    /** The owner is replaced by another version of it, which keeps names or drops them. */
    replaceOwner(isOld: boolean) { dropsNames = isOld; },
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

type Outcome = { wrong: string[]; excused: string[]; skipped: Record<string, number>; story: string[] };

async function playSteps(seed: number, devices: number, steps: Step[], namesStarts = false): Promise<Outcome> {
  vi.setSystemTime(1_000_000);
  const sim = simulation(seed, devices, { namesStarts });
  // Every fourth world begins without a document.
  await sim.start(seed % 4 === 0 ? null : FIRST);
  for (const step of steps) await sim.step(step);
  await sim.settle();
  const outcome = { ...(await sim.verdict()), story: sim.story };
  await sim.end();
  return outcome;
}

/** The shortest prefix that fails, without the steps it does not need. */
async function shortest(seed: number, devices: number, steps: Step[], namesStarts: boolean, fails: (outcome: Outcome) => boolean): Promise<Outcome> {
  let kept = steps;
  for (let length = 1; length <= steps.length; length += 1) {
    if (!fails(await playSteps(seed, devices, steps.slice(0, length), namesStarts))) continue;
    kept = steps.slice(0, length);
    break;
  }
  for (let index = kept.length - 1; index >= 0; index -= 1) {
    const fewer = kept.filter((_, position) => position !== index);
    if (fails(await playSteps(seed, devices, fewer, namesStarts))) kept = fewer;
  }
  return playSteps(seed, devices, kept, namesStarts);
}

/**
 * The tabs of `among` that may have moved between two orders. The document tells no more than both: of
 * two that changed places either one did.
 */
function maybeMoved(from: readonly string[], to: readonly string[], among: readonly string[]): string[] {
  const places = to.filter((id) => from.includes(id) && among.includes(id)).map((id) => ({ id, at: from.indexOf(id) }));
  /** How many can have stayed in place. */
  const stayed = (list: typeof places) => {
    const runs: number[] = [];
    list.forEach(({ at }, index) => runs.push(1 + Math.max(0, ...runs.filter((_, before) => before < index && list[before].at < at))));
    return Math.max(0, ...runs);
  };
  const most = stayed(places);
  return places.filter((place) => stayed(places.filter((other) => other !== place)) === most).map(({ id }) => id);
}

/**
 * Which tabs were closed or changed is gone with the documents of an owner that lost them, so only these are
 * counted apart, and of what was closed or named since only what a window with nothing but the lost document
 * brought back (`isCarriedOver`). A running session and an open browser tab have to be there all the same, each pane in its tab.
 */
const CARRIED_OVER = "since the documents were lost, carried over from the lost one, ";
const LOST_WITH_DOCUMENTS = ["returned", "label", "pinned", "ratio", "order", `${CARRIED_OVER}returned`, `${CARRIED_OVER}label`];

/** Plays `count` seeds from FROM on; throws with the shortest form of the first seed for each kind of failure. */
async function sweep(count: number, extraOf: (seed: number) => readonly Op[], counted: readonly string[] = [], namesStarts = false) {
  const excused = new Map<string, number>();
  const skipped = new Map<string, number>();
  const failed = new Map<string, number[]>();
  for (let seed = FROM; seed < FROM + count; seed += 1) {
    const { devices, steps } = stepsOf(seed, extraOf(seed));
    const outcome = await playSteps(seed, devices, steps, namesStarts);
    for (const [what, times] of Object.entries(outcome.skipped)) skipped.set(what, (skipped.get(what) ?? 0) + times);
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
    const { wrong, story } = await shortest(seed, devices, steps, namesStarts, (outcome) => outcome.wrong.some((problem) => kindOf(problem) === kind));
    report.push(
      `"${kind}" fails for ${seeds.length} of ${count} seeds: ${seeds.slice(0, 100).join(" ")}`,
      `seed ${seed} with ${devices} desktops, shortest failing steps:`, ...story, ...wrong.map((problem) => `  -> ${problem}`),
    );
  }
  if (report.length > 0) throw new Error(report.join("\n"));
  return { excused: Object.fromEntries(excused), skipped: Object.fromEntries(skipped) };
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
    // Odd seeds lose an answer only when a device or the owner goes away before it arrives.
    const { excused, skipped } = await sweep(SEEDS, (seed) => (seed % 2 ? [] : LOSSES), [], true);
    console.info(`multi-device simulation: ${SEEDS} seeds from ${FROM}; excused after puts without an answer or restarts without browser tabs: ${JSON.stringify(excused)}; not judged: ${JSON.stringify(skipped)}`);
  }, 60_000 * Math.max(1, SEEDS / 200));

  type Listed = [at: number, op: Op, device: number, gap: number, a: number, b: number];
  const asSteps = (listed: Listed[]) => listed.map(([at, op, device, gap, a, b]): Step => ({ at, op, device, gap, a, b }));

  /** Plays `listed` with a fast owner and expects that nothing went wrong. */
  async function plays(count: number, listed: Listed[]) {
    vi.setSystemTime(1_000_000);
    const sim = simulation(1, count, { isQuick: true });
    await sim.start(FIRST);
    for (const each of asSteps(listed)) await sim.step(each);
    await sim.settle();
    const { wrong, excused } = await sim.verdict();
    await sim.end();
    expect([...sim.story, ...wrong, ...excused]).toEqual(sim.story);
    return sim.story;
  }

  it("keep a resize made while the owner restarts and gives a pane of the tab a new id", async () => {
    const story = await plays(2, [[1, "go offline", 1, 1_000, 0, 0], [2, "ratio", 1, 1_000, 0, 0], [3, "owner restarts", 0, 10_000, 0, 0], [4, "come back", 1, 1_000, 0, 0]]);
    expect(story).toHaveLength(4);
  });

  it("keep a resize made offline in a tab where a pane was closed offline too", async () => {
    const story = await plays(2, [[1, "split", 0, 5_000, 0, 1], [2, "go offline", 1, 1_000, 0, 0], [3, "ratio", 1, 1_000, 0, 0], [4, "close pane", 1, 1_000, 0, 1], [5, "come back", 1, 1_000, 0, 0]]);
    expect(story).toHaveLength(5);
  });

  it("keep a pane the phone opened where it was moved, across an owner restart and the return of a desktop", async () => {
    const story = await plays(2, [[1, "phone launch", 0, 12_000, 0, 0], [2, "go offline", 1, 1_000, 0, 0], [3, "split", 0, 2_000, 1, 0], [4, "detach pane", 0, 2_000, 1, 0],
      [5, "owner restarts", 0, 10_000, 0, 0], [6, "come back", 1, 1_000, 0, 0]]);
    expect(story).toHaveLength(6);
  });

  it.each<[string, Listed]>([
    ["name", [4, "rename", 1, 1_000, 0, 0]],
    ["name of a terminal", [4, "name terminal", 1, 1_000, 0, 1]],
    ["pin", [4, "pin", 1, 1_000, 1, 0]],
    ["order", [4, "reorder", 1, 1_000, 0, 3]],
    ["ratio", [4, "ratio", 1, 1_000, 0, 0]],
  ])("keep an offline change of the %s against an owner that came back with a lower revision", async (_what, change) => {
    for (const between of [[], [[5, "restart", 1, 1_000, 0, 0]]] satisfies Listed[][]) {
      const story = await plays(2, [[1, "open browser", 0, 2_000, 0, 0], [2, "open browser", 0, 2_000, 0, 0], [3, "go offline", 1, 1_000, 0, 0], change, ...between,
        [6, "owner loses its documents", 0, 5_000, 0, 0], [7, "come back", 1, 1_000, 0, 0]]);
      expect(story).toHaveLength(6 + between.length);
    }
  });

  // The shortest steps that once failed, with the latencies of their seed.
  const found: [what: string, seed: number, devices: number, steps: Listed[]][] = [
    ["keep a resize that meets a restart of the owner", 461, 3, [
      [28, "owner restarts", 0, 0, 885, 446], [37, "ratio", 0, 20000, 622, 27],
    ]],
    ["follow an owner that lost its documents and got to the same revision again", 768, 3, [
      [0, "go offline", 2, 2000, 940, 849], [4, "owner loses its documents", 2, 6000, 276, 441], [20, "restart without browser tabs", 0, 0, 180, 982],
      [25, "close terminal", 0, 20000, 401, 300], [36, "owner loses its documents", 2, 2000, 843, 351], [39, "open browser", 0, 50, 257, 816],
    ]],
    ["keep a pin on a tab that a desktop and the owner placed at once", 841, 4, [
      [0, "come back", 0, 6000, 624, 372], [1, "close browser", 3, 700, 833, 551], [2, "ratio", 2, 310, 765, 775],
      [4, "phone launch", 2, 2000, 551, 248], [5, "close pane", 1, 50, 590, 204], [6, "open terminal", 1, 0, 392, 56],
      [7, "open terminal", 2, 2000, 101, 569], [8, "close terminal", 2, 0, 781, 972], [9, "phone launch", 2, 310, 448, 382],
      [10, "phone launch", 0, 0, 438, 589], [11, "phone launch", 3, 50, 337, 973], [12, "ratio", 0, 6000, 588, 841], [33, "pin", 1, 0, 986, 233],
    ]],
    ["follow an owner that lost its documents several times", 1031, 4, [
      [1, "phone launch", 2, 50, 130, 570], [3, "open browser", 0, 2000, 536, 519], [4, "pin", 0, 2000, 905, 560], [5, "pin", 3, 0, 61, 891],
      [6, "owner loses its documents", 3, 6000, 122, 99], [10, "close terminal", 3, 6000, 104, 197],
      [14, "owner loses its documents", 2, 700, 767, 911], [15, "pin", 1, 700, 711, 749], [16, "close terminal", 2, 50, 219, 587],
      [18, "mount or park", 3, 700, 628, 887], [22, "close browser", 1, 310, 855, 824], [23, "come back", 2, 700, 223, 878],
      [24, "owner loses its documents", 0, 6000, 684, 362], [27, "open terminal", 2, 2000, 143, 127],
      [29, "owner loses its documents", 3, 700, 932, 202], [33, "open browser", 0, 700, 833, 359],
    ]],
    ["keep a moved phone pane in its tab", 4090, 4, [
      [0, "slow apply", 3, 20000, 772, 242], [2, "phone launch", 2, 700, 153, 370], [3, "lose an answer", 0, 20000, 907, 674],
      [5, "lose an answer", 0, 20000, 215, 102], [6, "reorder", 1, 310, 103, 0], [7, "kill", 3, 310, 318, 260], [8, "rename", 0, 50, 362, 687],
      [9, "merge tabs", 1, 50, 874, 252], [10, "phone launch", 0, 700, 863, 968], [11, "close browser", 0, 700, 207, 662],
      [12, "reorder", 3, 6000, 514, 178], [13, "slow apply", 3, 50, 781, 269], [16, "close without the layouts", 2, 6000, 185, 482],
      [18, "phone launch", 2, 2000, 863, 39], [24, "owner restarts", 2, 2000, 598, 696], [38, "detach pane", 1, 50, 616, 22],
    ]],
    ["keep a pane closed in a parked layout that another desktop moved before an owner restart", 13943, 2, [
      [0, "open browser", 1, 700, 785, 818], [2, "open terminal", 1, 2000, 245, 152], [3, "split", 1, 20000, 149, 749],
      [6, "mount or park", 0, 0, 367, 296], [9, "open browser", 1, 700, 514, 614], [10, "restart without browser tabs", 1, 2000, 338, 130],
      [12, "split", 1, 50, 158, 768], [13, "go offline", 0, 20000, 643, 298], [14, "merge tabs", 1, 310, 852, 773],
      [18, "owner restarts", 1, 2000, 718, 563], [21, "come back", 0, 50, 727, 881], [22, "close without the layouts", 0, 50, 878, 834],
    ]],
    ["keep a pane closed that another desktop moved after several owner restarts", 16032, 4, [
      [3, "open terminal", 0, 0, 784, 910], [4, "reorder", 1, 6000, 351, 264], [5, "pin", 0, 0, 721, 255], [6, "merge tabs", 1, 20000, 381, 545],
      [7, "restart", 2, 2000, 810, 861], [9, "lose a put", 0, 2000, 526, 368], [10, "split", 0, 700, 782, 900],
      [11, "close terminal", 2, 310, 29, 179], [12, "rename", 3, 50, 193, 213], [14, "kill", 1, 700, 77, 31],
      [15, "restart without browser tabs", 3, 50, 410, 483], [16, "come back", 3, 6000, 366, 862], [17, "owner restarts", 1, 700, 882, 609],
      [20, "rename", 0, 20000, 155, 357], [21, "owner restarts", 3, 50, 479, 871], [24, "kill", 0, 20000, 532, 778], [26, "split", 0, 310, 655, 722],
      [28, "owner restarts", 2, 20000, 262, 318], [33, "owner restarts", 3, 2000, 244, 697], [34, "close without the layouts", 2, 0, 360, 855],
    ]],
    ["keep a pane closed whose close was only met by a lost put", 18718, 2, [
      [1, "split", 0, 50, 360, 166], [5, "go offline", 0, 20000, 918, 76], [8, "lose a put", 0, 0, 316, 964],
      [11, "close without the layouts", 1, 20000, 47, 681], [12, "close browser", 0, 20000, 19, 772], [31, "come back", 0, 50, 57, 1],
      [34, "restart without browser tabs", 0, 20000, 114, 588],
    ]],
    ["keep a pane closed that the owner placed before this desktop could", 20795, 3, [
      [19, "open terminal", 2, 50, 415, 300], [23, "go offline", 2, 310, 217, 446], [26, "close pane", 2, 20000, 663, 62],
      [31, "come back", 2, 0, 796, 194], [33, "close without the layouts", 2, 6000, 823, 223],
    ]],
    ["keep browser tabs that a restart did not restore where they were when their neighbour moves", 3163, 3, [
      [9, "close terminal", 2, 310, 214, 570], [15, "open terminal", 2, 50, 130, 503], [16, "phone launch", 1, 20000, 119, 533],
      [19, "open browser", 1, 20000, 736, 348], [23, "restart without browser tabs", 1, 50, 146, 941], [36, "reorder", 1, 50, 334, 843],
    ]],
    ["keep browser tabs before the tab whose neighbour moved", 4785, 4, [
      [2, "phone launch", 3, 0, 225, 912], [3, "detach pane", 1, 20000, 63, 841], [4, "go offline", 0, 310, 334, 796],
      [14, "restart without browser tabs", 0, 6000, 834, 153], [16, "reorder", 0, 20000, 735, 641],
    ]],
    ["keep a move beside a tab that the last document lacked", 2841, 2, [
      [0, "close without the layouts", 1, 310, 225, 738], [1, "restart without browser tabs", 0, 2000, 991, 861], [5, "split", 1, 310, 20, 654],
      [6, "close pane", 1, 50, 935, 680], [7, "split", 0, 700, 32, 206], [8, "open terminal", 1, 6000, 555, 865],
      [9, "go offline", 0, 20000, 684, 184], [10, "reorder", 0, 0, 743, 106], [23, "reorder", 0, 20000, 162, 863],
    ]],
    ["keep a pane closed that was moved and restarted before this desktop knew of either", 14295, 2, [
      [0, "open terminal", 0, 2000, 683, 733], [2, "close browser", 0, 50, 14, 381], [3, "reorder", 0, 2000, 311, 740],
      [4, "merge tabs", 0, 50, 759, 116], [5, "close terminal", 0, 0, 805, 470], [7, "split", 1, 2000, 412, 915],
      [8, "ratio", 0, 20000, 964, 458], [9, "close without the layouts", 0, 310, 288, 182], [14, "close browser", 0, 0, 940, 803],
      [15, "reorder", 1, 310, 140, 51], [16, "open terminal", 1, 0, 851, 689], [18, "pin", 1, 2000, 191, 211],
      [22, "restart", 0, 700, 945, 47], [23, "open terminal", 1, 20000, 964, 614], [24, "reorder", 0, 2000, 965, 394],
      [25, "rename", 1, 20000, 43, 116], [26, "slow apply", 1, 2000, 750, 605], [28, "restart without browser tabs", 0, 310, 449, 770],
      [29, "restart without browser tabs", 1, 2000, 29, 5], [30, "split", 1, 700, 596, 510], [31, "merge tabs", 0, 700, 939, 671],
      [32, "split", 0, 700, 119, 55], [33, "split", 0, 310, 946, 578], [35, "restart", 1, 50, 924, 220],
      [36, "come back", 1, 700, 313, 391], [37, "owner restarts", 1, 2000, 444, 438], [38, "close without the layouts", 0, 310, 749, 582],
    ]],
    ["keep what was opened last at the end when an answer about a move was lost", 1001142, 2, [
      [0, "open terminal", 1, 0, 113, 970], [2, "split", 0, 20000, 622, 105], [3, "open browser", 0, 2000, 810, 300],
      [6, "reorder", 1, 310, 481, 929], [7, "split", 1, 700, 74, 341], [8, "go offline", 1, 0, 209, 85],
      [9, "mount or park", 1, 6000, 797, 192], [10, "lose an answer", 0, 6000, 701, 3], [24, "open browser", 1, 700, 343, 249],
    ]],
    ["keep a tab in its place when the one moved around it was closed", 9526, 4, [
      [0, "restart", 3, 0, 593, 793], [1, "name terminal", 3, 6000, 692, 569], [3, "reorder", 0, 700, 87, 514],
      [4, "open browser", 2, 310, 387, 37], [5, "open terminal", 2, 700, 841, 105], [6, "go offline", 1, 2000, 450, 189],
      [9, "kill", 3, 700, 745, 68], [10, "close without the layouts", 2, 2000, 708, 182], [14, "kill", 3, 0, 880, 199],
      [15, "close terminal", 3, 2000, 33, 44], [16, "pin", 0, 20000, 684, 105], [17, "restart without browser tabs", 0, 2000, 439, 146],
      [24, "close browser", 0, 700, 34, 314], [25, "mount or park", 2, 2000, 262, 886], [26, "close without the layouts", 3, 50, 368, 620],
      [27, "lose a put", 3, 0, 947, 709], [29, "go offline", 0, 6000, 939, 11], [31, "restart without browser tabs", 2, 0, 359, 336],
      [32, "reorder", 3, 310, 143, 824], [33, "go offline", 3, 20000, 156, 94], [34, "close browser", 2, 310, 22, 889],
      [35, "open browser", 2, 0, 449, 63],
    ]],
    ["keep every running pane in its tab when an answer about a move is lost and the owner restarts", 5001098, 3, [
      [0, "come back", 0, 20000, 576, 372], [2, "detach pane", 0, 2000, 745, 498], [6, "restart without browser tabs", 0, 310, 754, 936],
      [7, "lose an answer", 1, 6000, 403, 19], [8, "go offline", 1, 6000, 160, 121], [9, "phone launch", 0, 6000, 205, 624],
      [10, "come back", 1, 310, 731, 519], [11, "reorder", 1, 310, 459, 860], [12, "close pane", 0, 2000, 739, 221],
      [13, "detach pane", 1, 310, 859, 476], [14, "split", 1, 20000, 849, 706], [15, "name terminal", 1, 0, 368, 820],
      [16, "reorder", 0, 6000, 426, 204], [18, "lose an answer", 0, 0, 334, 389], [19, "come back", 1, 20000, 652, 358],
      [21, "merge tabs", 0, 310, 750, 398], [22, "ratio", 0, 2000, 684, 579], [23, "owner restarts", 2, 0, 199, 803],
      [24, "merge tabs", 0, 700, 194, 795],
    ]],
    ["keep a pane that was moved twice while an answer was lost and the owner restarted", 5001284, 3, [
      [1, "reorder", 2, 310, 418, 183], [2, "go offline", 2, 310, 933, 610], [4, "come back", 0, 2000, 145, 376],
      [5, "close browser", 1, 310, 930, 705], [7, "ratio", 2, 310, 509, 567], [8, "ratio", 1, 310, 776, 955],
      [9, "restart without browser tabs", 2, 310, 365, 945], [10, "ratio", 0, 2000, 866, 120], [12, "slow apply", 0, 310, 581, 933],
      [13, "ratio", 0, 2000, 557, 455], [14, "ratio", 1, 2000, 140, 162], [16, "merge tabs", 1, 700, 306, 837],
      [18, "ratio", 0, 310, 475, 576], [20, "close browser", 1, 310, 188, 637], [23, "kill", 1, 0, 374, 614],
      [25, "phone launch", 1, 0, 246, 536], [26, "lose a put", 1, 310, 785, 823], [27, "open terminal", 1, 50, 325, 454],
      [28, "phone launch", 2, 2000, 444, 989], [29, "rename", 2, 2000, 927, 934], [31, "reorder", 0, 310, 349, 429],
      [32, "phone launch", 0, 310, 98, 613], [33, "open terminal", 0, 700, 744, 380], [35, "merge tabs", 0, 0, 207, 791],
      [37, "come back", 0, 700, 335, 335], [38, "close browser", 2, 2000, 388, 546], [39, "detach pane", 0, 700, 582, 395],
      [41, "owner restarts", 2, 700, 905, 390], [42, "close terminal", 2, 310, 891, 582],
    ]],
    ["keep a pane that was moved offline and followed only one of two owner restarts", 5002275, 2, [
      [0, "go offline", 0, 6000, 631, 324], [2, "detach pane", 0, 6000, 164, 364], [5, "reorder", 1, 700, 639, 352],
      [6, "go offline", 1, 20000, 59, 209], [7, "close pane", 1, 20000, 767, 375], [9, "come back", 1, 50, 848, 404],
      [11, "ratio", 0, 6000, 234, 792], [14, "merge tabs", 0, 700, 393, 497], [15, "rename", 1, 0, 354, 301],
      [16, "restart", 1, 310, 91, 907], [17, "name terminal", 0, 6000, 13, 354], [20, "open terminal", 0, 2000, 841, 365],
      [21, "come back", 1, 20000, 349, 348], [22, "reorder", 1, 20000, 785, 240], [24, "restart without browser tabs", 1, 6000, 828, 127],
      [25, "owner restarts", 0, 0, 552, 900], [26, "go offline", 1, 6000, 428, 619], [31, "mount or park", 1, 310, 53, 942],
      [36, "owner restarts", 1, 50, 298, 960], [37, "mount or park", 1, 700, 68, 22],
    ]],
    ["leave a phone pane where another desktop put it back while this one was away", 5001546, 3, [
      [3, "lose an answer", 0, 0, 22, 459], [6, "restart without browser tabs", 2, 700, 680, 715], [7, "phone launch", 1, 20000, 153, 122],
      [8, "go offline", 1, 50, 283, 869], [9, "close pane", 0, 20000, 355, 503], [10, "open terminal", 2, 6000, 161, 65],
      [11, "merge tabs", 0, 700, 146, 671], [13, "owner restarts", 1, 700, 324, 368], [14, "name terminal", 2, 310, 403, 180],
      [15, "open terminal", 2, 700, 730, 608], [16, "mount or park", 2, 700, 475, 838], [17, "open terminal", 0, 0, 261, 291],
      [20, "detach pane", 0, 20000, 882, 402], [22, "name terminal", 2, 310, 634, 630], [24, "go offline", 0, 700, 297, 507],
      [25, "restart", 2, 6000, 881, 645], [27, "restart", 2, 0, 75, 691], [29, "owner restarts", 2, 20000, 134, 643],
      [31, "close terminal", 2, 0, 505, 294], [35, "merge tabs", 2, 700, 529, 657],
    ]],
    ["leave a phone pane where another desktop put it back over several owner restarts", 5002580, 4, [
      [1, "phone launch", 3, 20000, 965, 683], [2, "detach pane", 3, 2000, 159, 14], [3, "ratio", 2, 6000, 906, 511],
      [4, "split", 3, 310, 420, 143], [5, "owner restarts", 2, 310, 936, 720], [6, "ratio", 3, 6000, 197, 323],
      [7, "open browser", 0, 310, 270, 443], [8, "open terminal", 3, 310, 546, 570], [9, "detach pane", 2, 310, 336, 792],
      [10, "lose an answer", 2, 2000, 582, 715], [11, "owner restarts", 3, 310, 267, 711], [12, "kill", 3, 2000, 307, 968],
      [13, "reorder", 0, 310, 937, 917], [14, "detach pane", 1, 0, 625, 49], [15, "come back", 1, 2000, 941, 812],
      [17, "phone launch", 3, 50, 879, 438], [18, "detach pane", 2, 700, 855, 75], [19, "restart without browser tabs", 0, 50, 425, 775],
      [21, "merge tabs", 3, 50, 197, 294], [22, "owner restarts", 3, 700, 318, 322],
    ]],
    ["keep a new tab behind one that was closed here but stays for another pane", 5006675, 2, [
      [0, "phone launch", 1, 2000, 194, 403], [1, "open browser", 1, 50, 363, 604], [2, "rename", 0, 20000, 629, 723],
      [3, "name terminal", 0, 310, 694, 410], [4, "reorder", 0, 2000, 163, 984], [5, "split", 0, 700, 683, 805],
      [8, "phone launch", 1, 0, 483, 929], [9, "open browser", 1, 700, 679, 537], [11, "close terminal", 1, 0, 519, 557],
      [13, "ratio", 0, 6000, 546, 547], [22, "split", 1, 50, 940, 97],
    ]],
    ["keep a move past a tab that a desktop and the owner placed at once", 5008960, 2, [
      [1, "phone launch", 0, 0, 121, 820], [2, "open terminal", 1, 20000, 752, 276], [3, "name terminal", 1, 700, 107, 443],
      [4, "go offline", 1, 0, 976, 597], [7, "phone launch", 1, 6000, 431, 114], [8, "close terminal", 0, 310, 235, 714],
      [9, "lose a put", 1, 20000, 802, 267], [14, "pin", 0, 20000, 593, 298], [15, "phone launch", 0, 310, 140, 949],
      [16, "phone launch", 1, 700, 662, 639], [20, "reorder", 0, 20000, 194, 295],
    ]],
    ["keep a second move when the answer about the first was lost and another desktop wrote", 5012681, 2, [
      [0, "phone launch", 0, 50, 608, 979], [1, "restart", 0, 6000, 105, 708], [2, "go offline", 1, 2000, 954, 350],
      [3, "open browser", 0, 50, 258, 274], [4, "open browser", 0, 310, 528, 237], [5, "go offline", 0, 700, 385, 674],
      [8, "come back", 1, 50, 864, 115], [9, "split", 0, 310, 329, 488], [10, "close browser", 1, 0, 425, 264],
      [13, "phone launch", 1, 50, 489, 281], [14, "reorder", 0, 20000, 634, 41], [16, "detach pane", 1, 310, 793, 494],
      [17, "ratio", 0, 310, 710, 456], [18, "close without the layouts", 0, 6000, 473, 939], [19, "open browser", 0, 0, 653, 738],
      [20, "split", 1, 2000, 264, 74], [23, "reorder", 1, 700, 62, 331], [24, "phone launch", 1, 20000, 249, 559],
      [25, "close browser", 0, 310, 339, 11], [27, "reorder", 1, 310, 942, 246], [28, "split", 1, 6000, 971, 185],
      [29, "come back", 0, 2000, 550, 373], [30, "restart", 0, 700, 616, 652], [31, "go offline", 0, 0, 285, 287],
      [32, "reorder", 0, 2000, 927, 461], [33, "pin", 1, 0, 126, 52],
    ]],
    ["keep a move to the front when the answer about another was lost", 5003243, 2, [
      [1, "go offline", 1, 2000, 404, 199], [3, "restart without browser tabs", 1, 50, 701, 555], [4, "restart", 0, 2000, 631, 552],
      [5, "reorder", 1, 2000, 424, 869], [6, "restart without browser tabs", 0, 0, 28, 721], [7, "open browser", 0, 310, 626, 745],
      [8, "come back", 1, 310, 720, 802], [9, "pin", 1, 6000, 813, 641], [10, "restart", 0, 0, 928, 547],
      [12, "open terminal", 0, 0, 75, 75], [14, "reorder", 1, 0, 655, 825], [15, "open browser", 0, 700, 670, 482],
      [17, "go offline", 1, 0, 352, 495], [21, "reorder", 1, 6000, 31, 452],
    ]],
    ["keep moving a tab whose first move was saved without an answer", 5001481, 2, [
      [0, "restart without browser tabs", 0, 2000, 221, 647], [2, "open browser", 1, 2000, 922, 585],
      [3, "restart without browser tabs", 0, 20000, 413, 591], [4, "open terminal", 0, 20000, 719, 861], [5, "go offline", 1, 310, 527, 960],
      [6, "restart without browser tabs", 0, 20000, 89, 999], [7, "come back", 0, 6000, 864, 462], [10, "open terminal", 0, 310, 213, 126],
      [11, "reorder", 0, 310, 403, 368], [12, "go offline", 0, 310, 8, 706], [17, "come back", 1, 2000, 982, 404],
      [18, "open browser", 1, 700, 38, 208], [29, "reorder", 0, 6000, 800, 298],
    ]],
    ["keep a new tab behind one that outlived the tab moved past it", 3277, 3, [
      [1, "split", 1, 50, 700, 876], [2, "close browser", 2, 20000, 615, 238], [3, "open browser", 0, 310, 412, 772],
      [6, "mount or park", 2, 20000, 675, 374], [10, "reorder", 1, 700, 899, 306], [13, "go offline", 1, 50, 519, 868],
      [16, "close browser", 1, 700, 477, 26], [21, "reorder", 1, 310, 46, 259], [37, "close browser", 1, 20000, 198, 281],
      [39, "detach pane", 1, 310, 438, 328],
    ]],
    ["keep a move of a tab whose own put got no answer", 18987, 3, [
      [0, "open browser", 0, 50, 987, 877], [2, "rename", 2, 2000, 443, 433], [3, "go offline", 0, 50, 807, 882],
      [4, "reorder", 0, 2000, 819, 797], [5, "phone launch", 2, 700, 881, 577],
    ]],
    ["keep a new tab where it was opened beside a tab moved and closed", 5000779, 2, [
      [3, "close terminal", 1, 310, 110, 560], [4, "pin", 1, 20000, 96, 976], [5, "close terminal", 1, 6000, 937, 261],
      [6, "reorder", 1, 50, 154, 863], [8, "open browser", 0, 700, 95, 369], [9, "name terminal", 0, 20000, 333, 442],
      [10, "go offline", 1, 700, 993, 303], [16, "reorder", 1, 2000, 723, 680], [22, "close browser", 1, 50, 307, 443],
      [32, "open browser", 1, 0, 480, 265], [34, "close browser", 1, 700, 288, 468],
    ]],
    ["keep two new tabs behind a third after moves of tabs that were closed", 5017699, 2, [
      [4, "open browser", 1, 20000, 146, 941], [5, "go offline", 1, 310, 642, 575], [6, "open browser", 1, 700, 212, 527],
      [17, "pin", 1, 20000, 924, 930], [20, "close browser", 1, 50, 306, 872], [21, "reorder", 1, 2000, 761, 595],
      [22, "close browser", 1, 6000, 264, 951], [23, "open browser", 1, 50, 263, 444], [25, "open browser", 1, 6000, 570, 297],
      [34, "close browser", 1, 2000, 819, 798], [35, "restart", 0, 50, 751, 51],
    ]],
    ["keep a move past a tab whose only pane is not confirmed yet", 22000374, 3, [
      [2, "pin", 1, 50, 198, 371], [4, "rename", 2, 310, 514, 103], [5, "close browser", 1, 310, 404, 247], [6, "rename", 1, 20000, 777, 483],
      [8, "come back", 1, 6000, 93, 534], [9, "rename", 0, 2000, 81, 457], [10, "close pane", 1, 20000, 514, 502], [14, "reorder", 0, 50, 966, 361],
      [15, "split", 0, 0, 964, 365], [16, "open terminal", 2, 700, 152, 724], [17, "detach pane", 0, 0, 190, 449], [18, "slow apply", 0, 700, 436, 383],
      [19, "close browser", 2, 700, 956, 295], [24, "owner restarts", 0, 310, 339, 395],
    ]],
    ["keep a new tab behind a moved one although another brought back the tab between", 20005982, 4, [
      [0, "reorder", 0, 0, 797, 445], [1, "pin", 1, 0, 231, 928], [2, "split", 0, 50, 174, 344], [3, "name terminal", 0, 700, 105, 951],
      [4, "close terminal", 1, 2000, 378, 987], [5, "open browser", 3, 0, 429, 665], [6, "detach pane", 0, 700, 409, 143], [7, "open browser", 0, 0, 341, 399], [8, "split", 3, 0, 292, 98],
    ]],
    ["keep the name of a tab that was without a pane for a while", 20024437, 3, [
      [0, "open browser", 1, 2000, 439, 459], [2, "restart without browser tabs", 1, 50, 512, 476], [3, "slow apply", 1, 310, 996, 340], [5, "go offline", 1, 0, 559, 882],
      [10, "open browser", 0, 310, 120, 252], [15, "detach pane", 0, 50, 547, 216], [20, "detach pane", 1, 2000, 883, 677], [21, "mount or park", 2, 0, 409, 137],
      [22, "name terminal", 1, 700, 794, 153], [24, "go offline", 0, 20000, 806, 702], [27, "merge tabs", 0, 50, 93, 79], [30, "rename", 2, 6000, 533, 553],
    ]],
    ["keep the name of a tab that was without a pane while two puts were lost", 20006180, 2, [
      [2, "restart", 0, 20000, 254, 606], [3, "rename", 1, 20000, 474, 893], [14, "open browser", 0, 700, 925, 216], [15, "kill", 1, 6000, 42, 161],
      [17, "open terminal", 1, 700, 139, 635], [19, "reorder", 1, 2000, 546, 474], [20, "restart", 1, 0, 531, 150], [22, "close browser", 0, 310, 690, 935],
      [23, "split", 0, 310, 910, 923], [24, "kill", 0, 20000, 656, 752], [25, "go offline", 1, 700, 547, 457], [30, "detach pane", 1, 0, 562, 104],
      [31, "restart without browser tabs", 0, 0, 57, 677], [33, "ratio", 0, 0, 575, 723], [34, "lose a put", 1, 2000, 443, 714], [35, "name terminal", 1, 700, 298, 281],
      [36, "detach pane", 0, 310, 509, 505], [39, "merge tabs", 0, 700, 831, 80],
    ]],
    ["show no tab that ended before the owner lost its documents", 21000100, 4, [
      [2, "ratio", 1, 2000, 929, 189], [6, "open terminal", 3, 2000, 580, 717], [8, "close without the layouts", 1, 2000, 814, 193], [11, "go offline", 2, 2000, 426, 243],
      [14, "close terminal", 1, 20000, 595, 19], [18, "mount or park", 0, 50, 236, 646], [20, "owner loses its documents", 0, 20000, 78, 243],
    ]],
    ["show no phone pane that ended after the owner lost its documents", 20030940, 3, [
      [2, "come back", 0, 2000, 738, 488], [3, "split", 1, 2000, 936, 732], [4, "name terminal", 1, 700, 436, 376], [9, "owner loses its documents", 1, 700, 162, 284],
      [15, "mount or park", 0, 310, 689, 248], [20, "come back", 0, 6000, 152, 763], [21, "close terminal", 1, 310, 611, 50], [29, "restart", 1, 20000, 587, 248],
      [30, "rename", 0, 20000, 251, 401], [31, "name terminal", 0, 20000, 184, 951], [32, "phone launch", 1, 6000, 915, 583], [34, "owner loses its documents", 1, 50, 506, 834],
      [35, "close without the layouts", 0, 6000, 696, 396], [38, "close browser", 2, 0, 320, 600],
    ]],
    ["keep a move made while away beside tabs merged since", 13237, 4, [
      [0, "name terminal", 0, 20000, 753, 988], [1, "pin", 1, 20000, 5, 355], [2, "merge tabs", 1, 20000, 607, 760],
      [3, "open terminal", 2, 310, 883, 337], [5, "go offline", 0, 6000, 601, 206], [6, "owner restarts", 3, 20000, 186, 108],
      [16, "phone launch", 0, 50, 911, 248], [22, "detach pane", 0, 2000, 313, 424], [24, "reorder", 0, 310, 615, 77], [33, "split", 1, 310, 46, 680],
      [34, "come back", 3, 310, 51, 774], [35, "restart without browser tabs", 0, 0, 768, 763], [36, "close terminal", 1, 0, 742, 300],
      [37, "detach pane", 3, 2000, 622, 452], [38, "merge tabs", 0, 2000, 777, 668],
    ]],
    ["move a tab before one closed since although another moved the first one", 20003362, 3, [
      [4, "go offline", 1, 700, 379, 740], [6, "split", 0, 20000, 850, 295], [11, "reorder", 1, 6000, 320, 274], [13, "open browser", 2, 0, 261, 276],
      [15, "slow apply", 1, 6000, 330, 819], [20, "go offline", 2, 310, 579, 853], [23, "come back", 0, 50, 679, 547],
      [26, "open browser", 2, 20000, 970, 979], [28, "close terminal", 1, 0, 659, 364], [32, "reorder", 0, 50, 720, 771],
      [34, "open browser", 0, 2000, 241, 783],
    ]],
    ["keep a move of a tab while another desktop moved its neighbour", 20005472, 4, [
      [0, "come back", 3, 20000, 630, 326], [1, "phone launch", 1, 700, 113, 52], [2, "name terminal", 1, 700, 781, 265],
      [3, "open terminal", 3, 20000, 435, 440], [4, "open terminal", 0, 6000, 919, 951], [6, "kill", 2, 310, 851, 192],
      [7, "restart", 1, 20000, 584, 719], [8, "close browser", 2, 20000, 429, 436], [10, "split", 0, 310, 884, 288],
      [11, "open terminal", 2, 6000, 798, 106], [12, "phone launch", 3, 6000, 757, 271], [13, "open terminal", 3, 6000, 946, 900],
      [16, "detach pane", 3, 310, 421, 168], [17, "close without the layouts", 0, 0, 549, 930], [18, "go offline", 3, 6000, 136, 699],
      [20, "open browser", 2, 0, 784, 403], [21, "reorder", 1, 20000, 375, 754], [23, "reorder", 0, 2000, 361, 894], [33, "reorder", 3, 50, 796, 282],
    ]],
    ["keep the places of several tabs moved before a restart without them", 20014190, 2, [
      [1, "open browser", 1, 700, 135, 512], [4, "slow apply", 0, 20000, 595, 369], [5, "split", 1, 310, 851, 236],
      [8, "come back", 1, 6000, 53, 790], [9, "close browser", 0, 2000, 988, 4], [10, "phone launch", 0, 310, 904, 294],
      [14, "go offline", 1, 310, 409, 149], [22, "restart without browser tabs", 1, 0, 492, 341], [26, "reorder", 1, 310, 507, 304],
      [34, "reorder", 1, 20000, 302, 681],
    ]],
    ["send a move again that the document of another write got ahead of", 22006118, 4, [
      [0, "open browser", 3, 700, 166, 385], [2, "kill", 0, 6000, 97, 523], [3, "owner restarts", 0, 2000, 971, 753],
      [4, "close without the layouts", 2, 6000, 210, 144], [6, "ratio", 1, 20000, 114, 817], [7, "slow apply", 0, 2000, 669, 598],
      [8, "owner restarts", 1, 20000, 617, 69], [9, "close terminal", 1, 310, 446, 423], [11, "open browser", 0, 20000, 997, 850],
      [12, "open browser", 3, 6000, 680, 794], [13, "phone launch", 3, 6000, 925, 597], [14, "phone launch", 2, 6000, 70, 944],
      [15, "lose a put", 2, 6000, 986, 298], [16, "split", 0, 700, 897, 333], [17, "close browser", 2, 700, 453, 108],
      [18, "close terminal", 3, 6000, 92, 211], [19, "open terminal", 0, 0, 332, 618], [20, "kill", 0, 310, 675, 645], [21, "pin", 2, 700, 686, 745],
      [22, "reorder", 3, 310, 384, 497], [23, "mount or park", 1, 50, 462, 381], [24, "close terminal", 2, 20000, 253, 832],
    ]],
    ["put a tab beside one that was closed since", 22007293, 2, [
      [0, "owner restarts", 1, 700, 942, 730], [1, "mount or park", 1, 20000, 23, 148], [2, "name terminal", 0, 310, 990, 108],
      [3, "open terminal", 1, 310, 831, 217], [6, "come back", 0, 700, 630, 683], [7, "close terminal", 0, 2000, 900, 109],
      [8, "open browser", 0, 2000, 845, 733], [9, "close browser", 0, 0, 526, 172], [10, "open browser", 1, 700, 483, 103],
      [12, "go offline", 1, 50, 838, 164], [13, "slow apply", 1, 700, 196, 223], [21, "open browser", 1, 2000, 407, 915],
      [22, "split", 0, 700, 116, 360], [23, "close terminal", 1, 50, 351, 827], [24, "phone launch", 1, 20000, 494, 603],
      [25, "close terminal", 0, 2000, 981, 912], [27, "mount or park", 1, 20000, 908, 897], [28, "come back", 0, 20000, 241, 599],
      [29, "mount or park", 1, 0, 749, 614], [30, "come back", 1, 310, 814, 548], [31, "reorder", 1, 700, 508, 193], [32, "split", 0, 700, 902, 372],
    ]],
    ["keep the places among tabs a restart could not restore", 22008821, 4, [
      [0, "open terminal", 3, 20000, 121, 31], [3, "phone launch", 2, 2000, 642, 512], [4, "merge tabs", 1, 2000, 139, 862],
      [8, "open browser", 3, 50, 844, 821], [9, "close terminal", 2, 50, 954, 296], [13, "open terminal", 1, 310, 649, 771],
      [14, "come back", 2, 20000, 369, 43], [17, "close without the layouts", 3, 700, 554, 382], [22, "open terminal", 1, 0, 57, 919],
      [24, "close terminal", 3, 2000, 918, 895], [25, "owner restarts", 2, 20000, 261, 352], [29, "close terminal", 1, 20000, 847, 833],
      [30, "open terminal", 3, 50, 595, 16], [33, "restart without browser tabs", 3, 50, 279, 972], [34, "reorder", 3, 0, 507, 582],
      [35, "reorder", 3, 6000, 235, 816],
    ]],
    ["keep a pin that the one who brings the tab back never saw", 22019375, 4, [
      [0, "restart", 0, 50, 679, 46], [1, "open browser", 1, 700, 228, 805], [2, "close browser", 2, 20000, 730, 247],
      [3, "merge tabs", 1, 20000, 124, 805], [4, "open browser", 0, 700, 463, 981], [5, "split", 1, 0, 601, 920], [6, "slow apply", 0, 0, 465, 872],
      [7, "name terminal", 3, 2000, 805, 659], [8, "restart without browser tabs", 3, 2000, 124, 690], [9, "go offline", 1, 50, 494, 9],
      [10, "open terminal", 2, 0, 678, 806], [13, "close pane", 1, 310, 796, 272], [14, "close browser", 3, 310, 502, 774],
      [15, "ratio", 1, 20000, 478, 186], [16, "close without the layouts", 3, 2000, 552, 836], [17, "close browser", 0, 310, 844, 665],
      [19, "pin", 0, 6000, 545, 102],
    ]],
    ["clear a name while away of a tab that left the document", 41000753, 2, [
      [1, "open terminal", 1, 50, 191, 899], [2, "open terminal", 1, 50, 277, 991], [4, "phone launch", 1, 20000, 316, 127],
      [5, "close terminal", 1, 20000, 931, 850], [6, "mount or park", 1, 20000, 971, 905], [8, "open terminal", 1, 20000, 652, 577],
      [10, "close terminal", 0, 20000, 446, 357], [11, "mount or park", 1, 20000, 758, 800], [12, "close terminal", 0, 310, 37, 968],
      [15, "pin", 1, 20000, 325, 147], [16, "name terminal", 0, 6000, 141, 752], [18, "split", 1, 700, 363, 370],
      [19, "phone launch", 1, 700, 859, 904], [20, "close pane", 1, 700, 45, 694], [22, "reorder", 0, 700, 608, 617], [23, "split", 1, 700, 4, 471],
      [24, "go offline", 1, 20000, 423, 549], [25, "open browser", 1, 700, 650, 526], [29, "name terminal", 1, 50, 160, 963],
    ]],
    ["keep a name cleared long ago cleared for one who was away", 41018387, 4, [
      [0, "name terminal", 0, 700, 657, 89], [2, "merge tabs", 1, 2000, 593, 194], [4, "open terminal", 2, 2000, 573, 523],
      [5, "go offline", 1, 310, 222, 862], [6, "name terminal", 0, 0, 1, 915], [7, "restart", 3, 2000, 435, 439],
      [8, "pin", 3, 0, 9, 884], [9, "pin", 2, 6000, 539, 234], [10, "phone launch", 0, 0, 155, 428],
      [12, "restart without browser tabs", 3, 20000, 80, 17], [16, "merge tabs", 2, 20000, 187, 765], [18, "close pane", 3, 310, 980, 209],
      [19, "reorder", 2, 2000, 603, 997], [20, "close browser", 3, 2000, 291, 972], [23, "ratio", 2, 2000, 181, 990],
      [25, "close pane", 1, 0, 760, 354], [31, "rename", 3, 0, 92, 202], [33, "slow apply", 2, 6000, 266, 633],
      [34, "merge tabs", 3, 6000, 374, 826], [36, "split", 3, 310, 172, 367], [37, "close pane", 2, 50, 816, 89],
      [38, "open browser", 0, 700, 956, 71],
    ]],
    ["keep a swap of two tabs that no document named yet", 42, 3, [
      [0, "go offline", 1, 0, 852, 669], [1, "ratio", 0, 310, 624, 865], [2, "close without the layouts", 2, 0, 745, 307],
      [3, "ratio", 2, 310, 610, 3], [4, "mount or park", 0, 0, 592, 31], [6, "close terminal", 2, 50, 487, 809],
      [8, "close without the layouts", 1, 700, 209, 303], [9, "owner restarts", 1, 50, 204, 284], [10, "open terminal", 1, 2000, 680, 693],
      [11, "open terminal", 2, 0, 431, 942], [12, "close browser", 0, 310, 360, 481], [13, "phone launch", 0, 0, 719, 934],
      [15, "kill", 1, 310, 916, 433], [17, "split", 2, 2000, 695, 994], [18, "pin", 1, 310, 295, 100],
      [19, "rename", 2, 310, 904, 93], [20, "mount or park", 0, 310, 972, 178], [24, "open browser", 2, 2000, 635, 875],
      [27, "open browser", 0, 2000, 993, 572], [28, "close terminal", 0, 50, 560, 292], [30, "phone launch", 0, 310, 495, 610],
      [33, "close browser", 0, 0, 42, 577], [34, "split", 1, 700, 712, 912], [35, "split", 0, 700, 867, 525],
      [36, "phone launch", 1, 700, 146, 618], [38, "owner restarts", 2, 0, 743, 53], [39, "close terminal", 1, 2000, 676, 760],
      [45, "reorder", 0, 310, 47, 290],
    ]],
    ["keep the move of a tab that no document named yet", 41013491, 4, [
      [0, "split", 1, 310, 466, 904], [2, "rename", 2, 50, 268, 381], [3, "open terminal", 2, 2000, 767, 887],
      [4, "ratio", 1, 50, 624, 183], [5, "phone launch", 3, 50, 431, 324], [6, "open terminal", 0, 310, 63, 340],
      [8, "ratio", 3, 310, 684, 53], [10, "owner restarts", 0, 700, 917, 728], [12, "split", 1, 310, 322, 576],
      [13, "reorder", 0, 700, 817, 73], [14, "phone launch", 1, 50, 955, 901], [16, "close browser", 1, 20000, 743, 320],
      [17, "restart without browser tabs", 3, 50, 321, 671], [18, "owner restarts", 2, 310, 15, 202], [19, "ratio", 3, 310, 403, 449],
      [20, "open browser", 1, 310, 19, 779], [21, "phone launch", 0, 700, 579, 965], [22, "open terminal", 1, 6000, 865, 775],
      [23, "name terminal", 1, 0, 401, 314], [24, "close pane", 1, 50, 608, 359], [25, "restart", 3, 0, 2, 658],
      [27, "phone launch", 1, 700, 313, 665], [28, "come back", 2, 50, 249, 641], [29, "close browser", 3, 310, 878, 678],
      [30, "go offline", 0, 2000, 971, 615], [33, "phone launch", 3, 0, 269, 346], [34, "rename", 0, 700, 251, 531],
      [35, "phone launch", 2, 0, 813, 174], [36, "reorder", 1, 310, 10, 82],
    ]],
  ];
  it.each(found)("%s (seed %i)", async (_what, seed, devices, listed) => {
    const { wrong, story } = await playSteps(seed, devices, asSteps(listed));
    const counted = listed.some(([, op]) => op === "owner loses its documents") ? LOST_WITH_DOCUMENTS : [];
    expect([...story, ...wrong.filter((problem) => !counted.includes(kindOf(problem)))]).toEqual(story);
  });

  it.each([
    ["", async () => {}],
    [", after a restart", async (sim: ReturnType<typeof simulation>) => { await sim.step({ at: 9, op: "restart", device: 1, a: 0, b: 0, gap: 1_000 }); }],
  ] as const)("know their own put although its answer was lost%s", async (_when, between) => {
    const changes: [what: string, first: WorkspaceAction, second: WorkspaceAction, isWrittenBetween: boolean, end: (tabs: SharedTab[]) => unknown, expected: unknown][] = [
      ["a second name", { type: "RENAME_TAB", tabId: "web-a", label: "one" }, { type: "RENAME_TAB", tabId: "web-a", label: "two" }, false,
        (tabs) => tabs.find((tab) => tab.id === "web-a")?.label, "two"],
      ["the close of a new tab", { type: "ADD_TAB_WITH_SESSION", tab: { kind: "browser", id: "web-new", label: "new", browserId: "new", url: "https://new.test/" } },
        { type: "CLOSE_TAB", tabId: "web-new" }, true, (tabs) => idsOf(tabs), ["web-a", "term-a", "web-b"]],
    ];
    for (const [what, first, second, isWrittenBetween, end, expected] of changes) {
      const sim = simulation(1, 2, { isQuick: true });
      await sim.start(FIRST);
      const [other, device] = sim.devices;
      device.answerWait = 2_000;
      sim.edit(device, first);
      await vi.advanceTimersByTimeAsync(1_000);
      expect(sim.document().revision, what).toBe(2);
      device.isOnline = false;
      await vi.advanceTimersByTimeAsync(2_000);
      if (isWrittenBetween) sim.edit(other, { type: "RENAME_TAB", tabId: "web-b", label: "other" });
      await vi.advanceTimersByTimeAsync(1_000);
      await between(sim);
      sim.edit(device, second);
      device.answerWait = 0;
      await sim.settle();
      expect(end(sim.document().tabs), what).toEqual(expected);
      for (const each of sim.devices) expect(sim.readShared(each), what).toEqual(sim.document().tabs);
      await sim.end();
    }
  });

  it("take in an answer that comes after the loop that asked was stopped", async () => {
    const sim = simulation(1, 2, { isQuick: true });
    await sim.start(FIRST);
    const [other, device] = sim.devices;
    device.answerWait = 5_000;
    sim.edit(device, { type: "RENAME_TAB", tabId: "web-a", label: "one" });
    await vi.advanceTimersByTimeAsync(1_000);
    const ended = device.run!.end();
    await vi.advanceTimersByTimeAsync(5_000);
    await ended;
    device.isOnline = false;
    device.answerWait = 0;
    sim.edit(other, { type: "RENAME_TAB", tabId: "web-b", label: "other" });
    await vi.advanceTimersByTimeAsync(1_000);
    sim.open(device);
    sim.edit(device, { type: "RENAME_TAB", tabId: "web-a", label: "two" });
    await sim.settle();
    expect(sim.document().tabs.map((tab) => tab.label)).toEqual(["two", "term-a", "other"]);
    await sim.end();
  });

  it("keep what was changed in a browser tab that a restart did not restore", async () => {
    const story = await plays(2, [[1, "open browser", 0, 2_000, 0, 0], [2, "go offline", 1, 1_000, 0, 0], [3, "rename", 1, 0, 0, 0], [4, "pin", 1, 0, 2, 0],
      [5, "reorder", 1, 1_000, 3, 0], [6, "restart without browser tabs", 1, 1_000, 0, 0], [7, "restart", 1, 1_000, 0, 0], [8, "close browser", 0, 1_000, 2, 0], [9, "come back", 1, 1_000, 0, 0]]);
    expect(story).toHaveLength(9);
  });

  it("share the name a person gives a terminal tab, and that it was taken back", async () => {
    const sim = simulation(1, 3, { isQuick: true });
    await sim.start(FIRST);
    const names = () => sim.devices.map((device) => {
      const tab = device.state.layout.tabs.find((each) => each.id === "term-a");
      return tab && "customLabel" in tab ? tab.customLabel : undefined;
    });
    sim.edit(sim.devices[1], { type: "RENAME_TAB", tabId: "term-a", label: "server logs" });
    await sim.settle();
    expect(names()).toEqual(["server logs", "server logs", "server logs"]);
    expect(sim.document().tabs[1]).toMatchObject({ label: "term-a", customLabel: "server logs" });
    sim.edit(sim.devices[0], { type: "RENAME_TAB", tabId: "term-a", label: "" });
    await sim.settle();
    expect(names()).toEqual([undefined, undefined, undefined]);
    expect((await sim.verdict()).wrong).toEqual([]);
    await sim.end();
  });

  it("leave a phone pane where another desktop put it back when one that did nothing returns after an owner restart", async () => {
    for (const idle of [0, 1]) {
      const sim = simulation(1, 3, { isQuick: true });
      const act = async (device: number, action: (tabs: SharedTab[]) => WorkspaceAction) => {
        sim.edit(sim.devices[device], action(sim.readShared(sim.devices[device])));
        await vi.advanceTimersByTimeAsync(5_000);
      };
      const paneOf = (tabs: SharedTab[], id: string, session: string) =>
        leavesOf(tabs.find((tab) => tab.id === id)?.paneTree).find((leaf) => nameOf(leaf.backendSessionId) === session)!.leafId;
      const intoPhoneTab = (source: string, beside: string) => (tabs: SharedTab[]): WorkspaceAction => ({
        type: "MOVE_TAB_TO_PANE_SPLIT", sourceTabId: source, targetTabId: "tab:owner-phone-1", targetLeafId: paneOf(tabs, "tab:owner-phone-1", beside),
        direction: "horizontal", position: "second", movedLeafId: `leaf-${source}`,
      });
      await sim.start(FIRST);
      await sim.step({ at: 1, op: "phone launch", device: 0, a: 0, b: 0, gap: 15_000 });
      await sim.step({ at: 2, op: "open terminal", device: 2, a: 0, b: 0, gap: 5_000 });
      await act(2, intoPhoneTab("term-2", "phone-1"));
      await act(idle, (tabs) => ({
        type: "DETACH_PANE_TO_TAB", sourceTabId: "tab:owner-phone-1", leafId: paneOf(tabs, "tab:owner-phone-1", "phone-1"), newTab: { id: "term-5", label: "term-5", sessionId: "" },
      }));
      await sim.step({ at: 6, op: "go offline", device: idle, a: 0, b: 0, gap: 1_000 });
      await sim.step({ at: 7, op: "owner restarts", device: 0, a: 0, b: 0, gap: 20_000 });
      await act(2, intoPhoneTab("term-5", "s-2"));
      const { tabs } = sim.document();
      expect(placesOf(tabs).get("phone-1")).toBe("tab:owner-phone-1");
      await sim.settle();
      expect(sim.document().tabs).toEqual(tabs);
      const { wrong, excused } = await sim.verdict();
      expect([...wrong, ...excused]).toEqual([]);
      await sim.end();
    }
  });

  it("keep the name of a terminal cleared although the owner lost its documents before", async () => {
    const sim = simulation(1, 2, { isQuick: true });
    await sim.start(FIRST);
    const name = async (device: number, label: string) => {
      sim.edit(sim.devices[device], { type: "RENAME_TAB", tabId: "term-a", label });
      await vi.advanceTimersByTimeAsync(5_000);
    };
    await name(0, "old name");
    await name(0, "older name");
    await sim.step({ at: 1, op: "go offline", device: 1, a: 0, b: 0, gap: 1_000 });
    await sim.step({ at: 2, op: "owner loses its documents", device: 0, a: 0, b: 0, gap: 5_000 });
    await name(0, "");
    await sim.settle();
    for (const device of sim.devices) expect(sim.readShared(device)[1]).not.toHaveProperty("customLabel");
    await sim.end();
  });

  it("share the names given before an owner was replaced by one that keeps them, without a restart of the app", async () => {
    const sim = simulation(1, 3, { isQuick: true, dropsNames: true });
    await sim.start(FIRST);
    const names = () => [...sim.devices.map((device) => sim.readShared(device)), sim.document().tabs].map((tabs) => tabs[1].customLabel);
    sim.edit(sim.devices[0], { type: "RENAME_TAB", tabId: "term-a", label: "logs" });
    await sim.settle();
    expect(names()).toEqual(["logs", undefined, undefined, undefined]);
    // Newer, older again, newer again: a name given meanwhile is there in the end as well.
    for (const isOld of [false, true, false]) {
      sim.replaceOwner(isOld);
      await sim.step({ at: 1, op: "owner restarts", device: 0, a: 0, b: 0, gap: 0 });
      await sim.settle();
      if (isOld) sim.edit(sim.devices[1], { type: "RENAME_TAB", tabId: "term-a", label: "other logs" });
      else expect(new Set(names()).size).toBe(1);
      await sim.settle();
    }
    expect(names()[0]).toBeTruthy();
    const { revision } = sim.document();
    await vi.advanceTimersByTimeAsync(600_000);
    expect(sim.document().revision).toBe(revision);
    await sim.end();
  });

  it("keep a terminal's name at hand when the owner is too old to store it, without writing again and again", async () => {
    const sim = simulation(1, 3, { isQuick: true, dropsNames: true });
    await sim.start(FIRST);
    sim.edit(sim.devices[0], { type: "RENAME_TAB", tabId: "term-a", label: "logs" });
    sim.edit(sim.devices[1], { type: "RENAME_TAB", tabId: "term-a", label: "other logs" });
    await sim.settle();
    const { revision } = sim.document();
    await vi.advanceTimersByTimeAsync(600_000);
    expect(sim.document().revision).toBe(revision);
    expect(sim.readShared(sim.devices[0])[1].customLabel).toBe("logs");
    expect(sim.readShared(sim.devices[1])[1].customLabel).toBe("other logs");
    await sim.end();
  });

  const contests: [name: string, tabId: string, action: (by: string) => WorkspaceAction, read: (tab: SharedTab) => unknown, values: [first: unknown, second: unknown]][] = [
    ["name", "web-a", (by) => ({ type: "RENAME_TAB", tabId: "web-a", label: by }), (tab) => tab.label, ["desk0", "desk1"]],
    ["name of a terminal", "term-a", (by) => ({ type: "RENAME_TAB", tabId: "term-a", label: by }), (tab) => tab.customLabel, ["desk0", "desk1"]],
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

  const pin = (pinned: boolean): WorkspaceAction => ({ type: "SET_TAB_PINNED", tabId: "web-a", pinned });
  const rename = (tabId: string, label: string): WorkspaceAction => ({ type: "RENAME_TAB", tabId, label });
  const move = (tabId: string, targetIndex: number): WorkspaceAction => ({ type: "REORDER_TAB", tabId, targetIndex });
  const resize = (ratio: number): WorkspaceAction => ({ type: "SET_PANE_RATIO", tabId: "term-a", path: "", ratio, isolated: true });
  const equalEdits: [what: string, away: WorkspaceAction[], other: WorkspaceAction][] = [
    ["a pin", [pin(true), pin(false)], pin(true)],
    ["a terminal's name", [rename("term-a", "X"), rename("term-a", "")], rename("term-a", "X")],
    ["a terminal's first name", [rename("term-a", "X"), rename("term-a", "Y")], rename("term-a", "X")],
    ["a browser tab's name", [rename("web-a", "X"), rename("web-a", "web-a")], rename("web-a", "X")],
    ["a ratio", [resize(0.3), resize(0.5)], resize(0.3)],
    ["a move", [move("web-a", 2), move("web-a", 0)], move("web-a", 2)],
  ];
  it.each(equalEdits)("keep %s although a desktop that was away made the same edit and changed it again", async (_what, away, other) => {
    for (const who of [0, 1]) for (const between of [null, "restart", "mount or park"] as const) {
      const sim = simulation(1, 3, { isQuick: true });
      await sim.start(FIRST);
      await sim.step({ at: 1, op: "go offline", device: who, a: 0, b: 0, gap: 1_000 });
      for (const action of away) {
        sim.edit(sim.devices[who], action);
        await vi.advanceTimersByTimeAsync(5_000);
      }
      if (between) await sim.step({ at: 2, op: between, device: who, a: 0, b: 0, gap: 3_000 });
      sim.edit(sim.devices[1 - who], other);
      await vi.advanceTimersByTimeAsync(5_000);
      const { tabs } = sim.document();
      await sim.settle();
      expect(sim.document().tabs).toEqual(tabs);
      expect((await sim.verdict()).wrong).toEqual([]);
      await sim.end();
    }
  });

  it("keep a move that a split and a new tab for the old pane follow at once while another desktop writes", async () => {
    for (const gap of [50, 200, 400]) for (const when of ["before", "between", "after"]) {
      const sim = simulation(1, 2, { isQuick: true });
      await sim.start([web("web-a"), terminal("term-a", "s-b")]);
      const write = (now: string) => { if (now === when) sim.edit(sim.devices[1], rename("web-a", "other")); };
      write("before");
      if (when === "before") await vi.advanceTimersByTimeAsync(100);
      sim.edit(sim.devices[0], move("web-a", 1));
      write("between");
      await vi.advanceTimersByTimeAsync(gap);
      await sim.step({ at: 2, op: "split", device: 0, a: 0, b: 0, gap });
      await sim.step({ at: 3, op: "detach pane", device: 0, a: 0, b: 0, gap: 0 });
      write("after");
      await sim.settle();
      expect(idsOf(sim.document().tabs), `${gap} ms, ${when}`).toEqual(["term-a", "term-3", "web-a"]);
      expect((await sim.verdict()).wrong).toEqual([]);
      await sim.end();
    }
  });

  it("still agree when the owner lost its documents", async () => {
    const { excused: counts } = await sweep(Math.ceil(SEEDS / 5), () => ["owner loses its documents"], LOST_WITH_DOCUMENTS, true);
    console.info(`multi-device simulation: after an owner lost its documents: ${JSON.stringify(counts)}`);
  }, 60_000 * Math.max(1, SEEDS / 200));

  // Such an owner takes a put onto the lost document for one onto the new document of the same number,
  // and that can leave out a tab or pane only the new one shows.
  it("still agree when an older owner, which names no start of a document, lost its documents", async () => {
    const { excused: counts } = await sweep(Math.ceil(SEEDS / 5), () => ["owner loses its documents"], [...LOST_WITH_DOCUMENTS, "place", "lost", "unplaced"]);
    console.info(`multi-device simulation: after an older owner lost its documents: ${JSON.stringify(counts)}`);
  }, 60_000 * Math.max(1, SEEDS / 200));
});
