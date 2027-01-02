import { isTerminalTab, type LayoutState, type PersistedWorkspaceSession, type TerminalSession } from "../lib/types";
import { isSameWorktreePath } from "../components/sidebar/sidebarSupervisor";
import {
  applySharedLayoutToState,
  decodeSharedLayout,
  deepEqualJson,
  forgetPublished,
  inDocumentOrder,
  mergeLayouts,
  publishedRecords,
  recallPublished,
  toSharedLayout,
  withAnswer,
  withEdit,
  withMine,
  withShown,
  type LayoutSyncMemory,
  type ListWait,
  type PublishedContent,
  type SentLayout,
  type SharedLayout,
  type SharedPane,
  type SharedTab,
  type PartedTab,
  type ReplacedValue,
  type ShownPane,
  type UnshownSharedTab,
} from "./layoutSync";
import { createLayoutState } from "./layout";
import { forgetWithSnapshot } from "./workspaceSnapshotCache";
import type { WorkspaceAction, WorkspaceState } from "./workspaceStore";

/** What tells the unsent edits of one document, while a loop syncs it, while none does, and after a restart. */
export type LayoutMemory = LayoutSyncMemory & {
  /** The document's tabs this build cannot show. They are part of `mine` and `seen`. */
  unshown: readonly UnshownSharedTab[];
  /** Of the daemon that `known` came from; `null` when it did not tell. */
  daemonEpoch: string | null;
};

/** The loop that syncs a document now; it answers for the document instead of the stored memory. */
export type DocumentLoop = {
  memory: () => LayoutMemory;
  localChanged: () => void;
  /** `state` is about to be saved with `memory`. */
  onSave?: (state: WorkspaceState) => void;
  /** Resolves once no put is in flight. */
  settled?: () => Promise<void>;
  /** Of a pass: ends it for another loop, and resolves once that one can start. */
  handOver?: () => Promise<void>;
  /** True while the loop has not read the document yet and the owner has not refused it permanently. */
  isAwaitingRead?: () => boolean;
  /** Kept for the next loop of the document. */
  listWait?: ListWait;
};

/** One worktree of a project; without a key, the workspace-level document. */
export type LayoutDocumentId = { workspaceId: string; worktreeKey: string | undefined };

type Entry = {
  /** Where the worktree is on this machine: after a restart nothing names its key until its owner lists it. */
  worktreePath: string | null;
  memory: LayoutMemory | null;
  /** `memory` comes from a saved session, and no layout was compared with it yet (see `takenUp` in layoutSync.ts). */
  isRecalled: boolean;
  loop: DocumentLoop | null;
  /** The loop `memory` is from. A put it sent can still be answered. */
  leftBy: DocumentLoop | null;
  /** See `listWait` in layoutSync.ts. It is not saved: a restart starts it again. */
  listWait?: ListWait;
  /** An edit the loop did not read yet: `mine` stands for `read` until it reads again. */
  edited: { read: SharedTab[]; mine: SharedTab[] } | null;
};

/** By workspace, then by worktree key, which is empty for the workspace-level document. */
const entries = new Map<string, Map<string, Entry>>();

function entryOf({ workspaceId, worktreeKey = "" }: LayoutDocumentId): Entry | undefined {
  return entries.get(workspaceId)?.get(worktreeKey);
}

function addEntry({ workspaceId, worktreeKey = "" }: LayoutDocumentId, entry: Entry): Entry {
  const documents = entries.get(workspaceId) ?? new Map<string, Entry>();
  entries.set(workspaceId, documents.set(worktreeKey, entry));
  return entry;
}

function isAt(entry: Entry, worktreePath: string | null): boolean {
  return entry.worktreePath === null || worktreePath === null
    ? entry.worktreePath === worktreePath
    : isSameWorktreePath(entry.worktreePath, worktreePath);
}

/** The document something is known about for a worktree that may not be listed yet. */
export function layoutDocumentAt(workspaceId: string, worktreePath: string | null): LayoutDocumentId | null {
  const keys = [...entries.get(workspaceId) ?? []].flatMap(([key, entry]) => (isAt(entry, worktreePath) ? [key] : []));
  // Before a managed worktree is listed it can only be named by its path, which is then not its document.
  const worktreeKey = keys.find((key) => !key.startsWith("ext:")) ?? keys[0];
  return worktreeKey === undefined ? null : { workspaceId, worktreeKey };
}

function currentOf(entry: Entry): LayoutMemory | null {
  const memory = entry.loop ? entry.loop.memory() : entry.memory;
  return memory && entry.edited?.read === memory.mine ? withMine(memory, entry.edited.mine) : memory;
}

/** What is known about the unsent edits of a document now, from its loop while one runs. */
export function getLayoutMemory(document: LayoutDocumentId): { memory: LayoutMemory; isRecalled: boolean } | null {
  const entry = entryOf(document);
  const memory = entry && currentOf(entry);
  return memory ? { memory, isRecalled: entry.loop === null && entry.isRecalled } : null;
}

/** Puts the stored memory of a document without a running loop in step with the layout on screen. */
export function updateLayoutMemory(document: LayoutDocumentId, memory: LayoutMemory): void {
  const entry = entryOf(document);
  if (!entry || entry.loop) return;
  entry.memory = memory;
  entry.isRecalled = false;
  entry.leftBy = null;
}

/**
 * Lets `loop` answer for the document. The returned function ends that and keeps what it leaves; one
 * that another loop followed leaves nothing.
 */
export function runDocumentLoop(document: LayoutDocumentId, worktreePath: string | null, loop: DocumentLoop): () => void {
  const { listWait } = loop;
  addEntry(document, { worktreePath, memory: null, isRecalled: false, loop, leftBy: null, edited: null, listWait });
  return () => {
    const entry = entryOf(document);
    if (entry?.loop !== loop) return;
    addEntry(document, { worktreePath, memory: currentOf(entry), isRecalled: false, loop: null, leftBy: loop, edited: null, listWait });
    noteLayoutRead(document);
  };
}

export function listWaitOf(document: LayoutDocumentId): ListWait {
  return entryOf(document)?.listWait ?? { since: null };
}

export function hasDocumentLoop(document: LayoutDocumentId): boolean {
  return Boolean(entryOf(document)?.loop);
}

/** Ends a running pass over the document; `null` when there is none, so that another loop can start at once. */
export function takeOverDocument(document: LayoutDocumentId): Promise<void> | null {
  return entryOf(document)?.loop?.handOver?.() ?? null;
}

/** Resolves once the last loop of the document has its last answer. */
export async function documentSettled(document: LayoutDocumentId): Promise<void> {
  await entryOf(document)?.leftBy?.settled?.();
}

/**
 * Takes in an answer that a stopped loop got. Once its memory was used, by a next loop or by the
 * layout on screen, only an answer to a put that is still open there says something new.
 */
export function takeLateAnswer(document: LayoutDocumentId, loop: DocumentLoop): void {
  const entry = entryOf(document);
  if (!entry?.memory) return;
  const answered = loop.memory();
  // An edit of the parked layout since is only in the stored `mine`.
  if (entry.leftBy === loop) entry.memory = withMine(answered, entry.memory.mine);
  else if (answered.known) entry.memory = withAnswer(entry.memory, answered.known) ?? entry.memory;
}

/** What a window first showed of a worktree that nothing is known about yet (see `useLayoutSync`). */
export type LayoutStart = {
  first: WorkspaceState;
  /** As last seen on screen. */
  last: WorkspaceState;
  /** What each time off the screen made of it (see `withoutLost`). */
  parked: [before: WorkspaceState, after: WorkspaceState][];
};

/** By workspace, then by worktree path: the document's key changes when the first listing names the worktree. */
const starts = new Map<string, Map<string | null, LayoutStart>>();

export function getLayoutStart(workspaceId: string, worktreePath: string | null): LayoutStart | undefined {
  return starts.get(workspaceId)?.get(worktreePath);
}

export function setLayoutStart(workspaceId: string, worktreePath: string | null, start: LayoutStart | null): void {
  const worktrees = starts.get(workspaceId) ?? new Map<string | null, LayoutStart>();
  if (start) worktrees.set(worktreePath, start);
  else worktrees.delete(worktreePath);
  starts.set(workspaceId, worktrees);
}

export function forgetWorkspace(workspaceId: string): void {
  entries.delete(workspaceId);
  starts.delete(workspaceId);
}

forgetWithSnapshot((workspaceId) => {
  forgetPublished(workspaceId);
  if (workspaceId !== undefined) {
    forgetWorkspace(workspaceId);
    return;
  }
  entries.clear();
  starts.clear();
});

/** The layout of the worktree `entry` is about. A parked copy of the active worktree is not the one shown. */
function layoutAt(state: WorkspaceState, entry: Entry): WorkspaceState["layout"] | undefined {
  if (isAt(entry, state.activeWorktreePath)) return state.layout;
  return Object.entries(state.worktreeLayouts ?? {}).find(([path]) => isAt(entry, path))?.[1];
}

/**
 * What changes a document because a person or a tool asked for that. A listing, a restore or the end
 * of a session is no such change; for `SESSION_CLOSED` the owner removes the pane itself. The file a
 * tab shows (`UPDATE_FILE_TAB`) changes only in the layout on screen, which its loop reads.
 */
const EDITS: ReadonlySet<WorkspaceAction["type"]> = new Set([
  "ADD_TAB_WITH_SESSION", "BROWSER_SESSION_GONE", "CLOSE_PANE", "CLOSE_TAB", "DETACH_PANE_TO_TAB", "EQUALIZE_PANE_RUN",
  "LOCAL_SPLIT_REMOVE", "MOVE_TAB_TO_GROUP", "MOVE_TAB_TO_PANE_SPLIT", "MOVE_TAB_TO_SPLIT", "RENAME_TAB", "REORDER_TAB",
  "SET_PANE_RATIO", "SET_TAB_PINNED", "SPLIT_PANE", "SWAP_PANES", "UPDATE_BROWSER_TAB",
]);

/** Edits that come in bursts, as each step of a drag, and what a page changes by itself. They are saved with the next save. */
const REPEATED_EDITS: ReadonlySet<WorkspaceAction["type"]> = new Set(["SET_PANE_RATIO", "UPDATE_BROWSER_TAB"]);

/**
 * Call once `after` can be read. What `action` removed from or changed in a layout nobody reads, or
 * did not read yet, is applied to the stored `mine` too. A restart then tells it from what was lost or
 * rewritten, and it is sent.
 */
export function noteLayoutRemoval(action: WorkspaceAction, workspaceId: string, before: WorkspaceState, after: WorkspaceState): void {
  if (!EDITS.has(action.type)) return;
  const isSavedNow = !REPEATED_EDITS.has(action.type);
  const edited: string[] = [];
  for (const [worktreeKey, entry] of entries.get(workspaceId) ?? []) {
    const to = layoutAt(after, entry);
    // The first tab of a worktree makes its layout.
    const from = layoutAt(before, entry) ?? (to && createLayoutState());
    const memory = currentOf(entry);
    if (!from || !to || from === to || !memory) continue;
    const order = memory.mine.map((tab) => tab.id);
    const read = (layout: WorkspaceState["layout"], { sessions }: WorkspaceState) => inDocumentOrder(
      toSharedLayout(layout, sessions), Object.values(layout.tabGroups ?? {}).map((group) => group.tabIds), order, layout.activeTabId,
    );
    const last = read(from, before);
    const now = read(to, after);
    if (deepEqualJson(last, now)) continue;
    const mine = withEdit(memory.mine, last, now);
    if (entry.loop) {
      entry.edited = { read: entry.loop.memory().mine, mine };
      entry.loop.localChanged();
    } else {
      // The owner may have restarted a session since a loop read the layout.
      entry.memory = { ...withMine(memory, mine), shownSince: withShown(memory.shownSince ?? [], memory.seen, last, now) };
    }
    // The layout on screen is saved with this in any case.
    if (!isSavedNow && (!entry.loop || entry.loop.handOver)) requestLayoutSave(workspaceId);
    edited.push(worktreeKey);
  }
  // The app can end before any later save. A layout without a document yet is saved too.
  if (isSavedNow && (before.layout !== after.layout || before.worktreeLayouts !== after.worktreeLayouts)) saveLayout?.(workspaceId, true);
  for (const worktreeKey of edited) for (const listener of editListeners) listener({ workspaceId, worktreeKey });
}

const editListeners = new Set<(document: LayoutDocumentId) => void>();

/** Tells which document an edit changed, of the layout on screen too. */
export function onLayoutEdit(listener: (document: LayoutDocumentId) => void): () => void {
  editListeners.add(listener);
  return () => { editListeners.delete(listener); };
}

const readListeners = new Set<(document: LayoutDocumentId) => void>();

/** Tells when a document's sync loop read from its owner, failed permanently, or stopped. */
export function onLayoutRead(listener: (document: LayoutDocumentId) => void): () => void {
  readListeners.add(listener);
  return () => { readListeners.delete(listener); };
}

/** Notifies listeners that a document is no longer waiting on an unread sync loop. */
export function noteLayoutRead(document: LayoutDocumentId): void {
  for (const listener of readListeners) listener(document);
}

/** Every document of a workspace that is remembered here may hold edits to send now. */
export function announceLayoutEdits(workspaceId: string): void {
  for (const worktreeKey of [...entries.get(workspaceId)?.keys() ?? []]) {
    for (const listener of editListeners) listener({ workspaceId, worktreeKey });
  }
}

let saveLayout: ((workspaceId: string, isEdit?: boolean) => void) | undefined;

/** `save` writes the layout of a workspace and its records soon, and an edit of a person at once. */
export function setLayoutSaver(save: typeof saveLayout): void {
  saveLayout = save;
}

/** What is known about unsent edits changed without the layout, so nothing else saves it. */
export function requestLayoutSave(workspaceId: string): void {
  saveLayout?.(workspaceId);
}

/** The end of a burst of edits, as when a divider is let go. */
export function saveLayoutNow(workspaceId: string): void {
  saveLayout?.(workspaceId, true);
}

/** How many of the sessions a document named are saved; those still shown are named again when read. */
const MAX_SAVED_NAMES = 1_000;

type SavedMemory = Omit<LayoutMemory, "doubted" | "named"> & { doubted: string[]; named: string[]; worktreePath: string | null };

const hasUnsentEdit = ({ seen, mine, unanswered }: LayoutMemory): boolean =>
  unanswered.length > 0 || !deepEqualJson(seen ?? [], mine);

/** What is saved beside the layout of a workspace. */
export type LayoutRecords = { sharedContent?: Record<string, PublishedContent>; layoutMemory?: Record<string, SavedMemory> };

/**
 * The records of `workspaceId` for a save of `state`. Take them when the save is asked for: they
 * describe the layout of that moment, not the one of when the file is written.
 */
export function captureLayoutRecords(workspaceId: string, state: WorkspaceState): LayoutRecords {
  const sharedContent = publishedRecords(workspaceId);
  const layoutMemory = Object.fromEntries([...entries.get(workspaceId) ?? []].flatMap(([worktreeKey, entry]): [string, SavedMemory][] => {
    entry.loop?.onSave?.(state);
    const memory = currentOf(entry);
    // A deleted worktree is in no listing, and its layout is not saved either. It is kept here, and an
    // unsent edit in the file too, as a listing can be wrong for a while.
    const isGone = entry.worktreePath !== null && !isAt(entry, state.activeWorktreePath)
      && !state.worktrees.some((worktree) => isAt(entry, worktree.path));
    return memory && (!isGone || hasUnsentEdit(memory))
      ? [[worktreeKey, {
        ...memory,
        doubted: [...memory.doubted],
        named: [...memory.named].slice(-MAX_SAVED_NAMES),
        worktreePath: entry.worktreePath,
      }]]
      : [];
  }));
  return {
    ...(Object.keys(sharedContent).length > 0 ? { sharedContent } : {}),
    ...(Object.keys(layoutMemory).length > 0 ? { layoutMemory } : {}),
  };
}

/** `session` with the records of the one workspace whose layout it holds anew; the others keep theirs, as they keep their layout. */
export function withLayoutRecords(session: PersistedWorkspaceSession, workspaceId: string, records: LayoutRecords): PersistedWorkspaceSession {
  return { ...session, workspaces: { ...session.workspaces, [workspaceId]: { ...session.workspaces[workspaceId], ...records } } };
}

function invalid(what: string): never {
  throw new Error(`INVALID_LAYOUT_MEMORY:${what}`);
}

function decodeTabs(value: unknown): SharedTab[] {
  return decodeSharedLayout({ workspaceId: "saved", revision: 0, tabs: value }).tabs;
}

function decodeList<Item>(value: unknown, item: (raw: unknown) => Item, what: string): Item[] {
  return Array.isArray(value) ? value.map(item) : invalid(what);
}

const decodeText = (value: unknown): string => (typeof value === "string" ? value : invalid("text"));
const decodeCount = (value: unknown): number => (Number.isSafeInteger(value) && (value as number) >= 0 ? value as number : invalid("count"));

/** Throws on anything a loop could not have left: half a memory could turn a loss into a close. */
function decodeLayoutMemory(value: unknown): Pick<SavedRecord, "memory" | "worktreePath"> {
  if (!value || typeof value !== "object") invalid("memory");
  const saved = value as Record<keyof SavedMemory, unknown>;
  const known: SharedLayout | null = saved.known === null ? null : decodeSharedLayout(saved.known);
  const memory: LayoutMemory = {
    known,
    seen: saved.seen === null ? null : decodeTabs(saved.seen),
    unanswered: decodeList(saved.unanswered, (raw): SentLayout => {
      const { revision, tabs, mine, isUnreached } = raw as Record<keyof SentLayout, unknown>;
      return { revision: decodeCount(revision), tabs: decodeText(tabs), mine: decodeTabs(mine), ...(isUnreached === true ? { isUnreached } : {}) };
    }, "unanswered"),
    mine: decodeTabs(saved.mine),
    doubted: new Set(decodeList(saved.doubted, decodeText, "doubted")),
    named: new Set(decodeList(saved.named, decodeText, "named")),
    ...(saved.shownSince === undefined ? {} : { shownSince: decodeList(saved.shownSince, (raw): ShownPane => {
      const [key, backendSessionId] = Array.isArray(raw) ? raw : invalid("shownSince");
      return [decodeText(key), decodeText(backendSessionId)];
    }, "shownSince") }),
    ...(saved.order === undefined ? {} : { order: decodeList(saved.order, decodeText, "order") }),
    ...(saved.absent === undefined ? {} : { absent: decodeList(saved.absent, decodeText, "absent") }),
    ...(saved.absentAmong === undefined ? {} : { absentAmong: decodeList(saved.absentAmong, decodeText, "absentAmong") }),
    ...(saved.movedHere === undefined ? {} : { movedHere: decodeList(saved.movedHere, decodeText, "movedHere") }),
    ...(saved.seenOrder === undefined ? {} : { seenOrder: decodeList(saved.seenOrder, decodeText, "seenOrder") }),
    ...(saved.parted === undefined ? {} : { parted: decodeList(saved.parted, (raw): PartedTab => {
      const { before, now, isEdited } = raw as Record<keyof PartedTab, unknown>;
      const [from, to] = decodeTabs([before, now]);
      return from && to ? { before: from, now: to, isEdited: isEdited === true } : invalid("parted");
    }, "parted") }),
    ...(saved.replaced === undefined ? {} : { replaced: decodeList(saved.replaced, (raw): ReplacedValue => {
      const [tabId, field, value] = Array.isArray(raw) ? raw : invalid("replaced");
      if (field === "pinned" ? typeof value !== "boolean" : !["label", "customLabel", "panes", "place"].includes(field) || typeof value !== "string") invalid("replaced");
      if (field === "panes") decodeTabs([{ id: "panes", kind: "terminal", label: "", pinned: false, paneTree: JSON.parse(value) }]);
      return [decodeText(tabId), field, value];
    }, "replaced") }),
    unshown: decodeList(saved.unshown, (raw): UnshownSharedTab => {
      const { index, tab } = raw as Record<keyof UnshownSharedTab, unknown>;
      return { index: decodeCount(index), tab: decodeTabs([tab])[0] ?? invalid("unshown") };
    }, "unshown"),
    daemonEpoch: saved.daemonEpoch === null ? null : decodeText(saved.daemonEpoch),
  };
  return { memory, worktreePath: saved.worktreePath === null ? null : decodeText(saved.worktreePath) };
}

type SavedRecord = { document: LayoutDocumentId; memory: LayoutMemory; worktreePath: string | null };

/** The memories saved for one workspace; a damaged one counts as none. */
function savedMemories(saved: PersistedWorkspaceSession, workspaceId: string): SavedRecord[] {
  const stored: unknown = saved.workspaces[workspaceId]?.layoutMemory;
  if (!stored || typeof stored !== "object") return [];
  return Object.entries(stored).flatMap(([worktreeKey, value]): SavedRecord[] => {
    try {
      return [{ document: { workspaceId, worktreeKey }, ...decodeLayoutMemory(value) }];
    } catch (error) {
      console.warn(`The saved layout edits of ${workspaceId} (${worktreeKey || "workspace"}) are unreadable:`, error);
      return [];
    }
  });
}

/** Whether `saved` holds an edit of a layout of the workspace that its owner did not get. */
export function hasSavedUnsentEdit(saved: PersistedWorkspaceSession, workspaceId: string): boolean {
  return savedMemories(saved, workspaceId).some(({ memory }) => hasUnsentEdit(memory));
}

/** Whether anything of a document was seen or edited here, and not just looked for. */
function isKnown(entry: Entry): boolean {
  const memory = currentOf(entry);
  return memory !== null && (memory.mine.length > 0 || memory.unanswered.length > 0 || (memory.known?.tabs.length ?? 0) > 0);
}

/** Takes in the memories saved for one workspace. What this window knows already is newer. */
export function recallLayoutMemories(saved: PersistedWorkspaceSession, workspaceId: string): void {
  for (const { document, memory, worktreePath } of savedMemories(saved, workspaceId)) {
    const here = entryOf(document);
    // A pass that is still looking for the document must not answer for it any more; another loop does.
    if (here && (isKnown(here) || (here.loop && !takeOverDocument(document)))) continue;
    addEntry(document, { memory, worktreePath, isRecalled: true, loop: null, leftBy: null, edited: null });
  }
}

/** Takes in every record of a saved session. */
export function recallLayoutRecords(saved: PersistedWorkspaceSession): void {
  recallPublished(saved);
  for (const workspaceId of Object.keys(saved.workspaces ?? {})) recallLayoutMemories(saved, workspaceId);
}

export type ClosedWindowMergeOptions = {
  /** Pruned plain state from the closed window's saved file, used to adopt worktrees missing here. */
  closedState?: WorkspaceState;
  /** Plain sessions from the closed window's saved file, used to populate newly added panes. */
  closedSessions?: Readonly<Record<string, TerminalSession>>;
  /** Activity records (including title) from the closed window's saved file, keyed by closed session id. */
  closedActivity?: WorkspaceState["activityBySessionId"];
};

export type ClosedWindowMergeResult =
  | {
    /** A running sync loop for an unsent document has not read from its owner yet. */
    waiting: true;
  }
  | {
    waiting?: false;
    state: WorkspaceState;
    /** Session ids minted or adopted for panes added from the closed window. */
    mintedSessionIds: string[];
    /** Notifies running sync loops after the caller has dispatched the merged state. */
    notifyLoops: () => void;
  };

function sharedPaneLeafIds(pane: SharedPane | null | undefined): string[] {
  if (!pane) return [];
  return pane.type === "leaf" ? [pane.leafId] : [...sharedPaneLeafIds(pane.first), ...sharedPaneLeafIds(pane.second)];
}

function pruneSharedPane(pane: SharedPane | null | undefined, keepLeafIds: ReadonlySet<string>): SharedPane | undefined {
  if (!pane) return undefined;
  if (pane.type === "leaf") return keepLeafIds.has(pane.leafId) ? pane : undefined;
  const first = pruneSharedPane(pane.first, keepLeafIds);
  const second = pruneSharedPane(pane.second, keepLeafIds);
  if (first && second) return { ...pane, first, second };
  return first ?? second;
}

/** Cuts `closedBase` down to the tabs and panes that exist in `localTabs`. */
function cutBaseToLocal(closedBase: readonly SharedTab[], localTabs: readonly SharedTab[]): SharedTab[] {
  const localById = new Map(localTabs.map((tab) => [tab.id, tab]));
  return closedBase.flatMap((tab): SharedTab[] => {
    const local = localById.get(tab.id);
    if (!local) return [];
    if (!tab.paneTree) return [tab];
    const localLeafIds = new Set(sharedPaneLeafIds(local.paneTree));
    const paneTree = pruneSharedPane(tab.paneTree, localLeafIds);
    return paneTree ? [{ ...tab, paneTree }] : [];
  });
}

function adoptClosedWorktreeLayout(
  closedLayout: LayoutState,
  closedState: WorkspaceState,
  closedActivity: WorkspaceState["activityBySessionId"],
  state: WorkspaceState,
  mintedSessionIds: string[],
): {
  layout: LayoutState;
  sessions: Record<string, TerminalSession>;
  activityBySessionId: WorkspaceState["activityBySessionId"];
} {
  const referenced = new Set<string>();
  for (const tab of closedLayout.tabs) {
    if (isTerminalTab(tab) && tab.sessionId) referenced.add(tab.sessionId);
    const tabLayout = closedLayout.layoutsByTabId?.[tab.id];
    for (const sessionId of Object.values(tabLayout?.sessionIdsByLeafId ?? {})) {
      if (sessionId) referenced.add(sessionId);
    }
    for (const content of Object.values(tabLayout?.contentsByLeafId ?? {})) {
      if (content.kind === "terminal" && content.sessionId) referenced.add(content.sessionId);
    }
  }
  const idMap = new Map<string, string>();
  const sessions = { ...state.sessions };
  let activity = state.activityBySessionId;
  for (const oldId of referenced) {
    const source = closedState.sessions[oldId];
    if (!source) continue;
    const newId = sessions[oldId] ? `session:${crypto.randomUUID()}` : oldId;
    idMap.set(oldId, newId);
    mintedSessionIds.push(newId);
    sessions[newId] = newId === oldId
      ? source
      : {
        ...source,
        id: newId,
        ...(source.attachTuple
          ? { attachTuple: { ...source.attachTuple, frontendSessionId: newId, paneIdentity: newId, bindingKey: "" } }
          : {}),
      };
    const sourceActivity = closedActivity?.[oldId];
    if (sourceActivity) {
      activity = { ...(activity ?? {}), [newId]: sourceActivity };
    }
  }
  const mapId = (id: string) => idMap.get(id) ?? id;
  const layout: LayoutState = {
    ...closedLayout,
    tabs: closedLayout.tabs.map((tab) =>
      (isTerminalTab(tab) && idMap.has(tab.sessionId) ? { ...tab, sessionId: mapId(tab.sessionId) } : tab)),
    layoutsByTabId: Object.fromEntries(
      Object.entries(closedLayout.layoutsByTabId ?? {}).map(([tabId, tabLayout]) => [
        tabId,
        {
          ...tabLayout,
          sessionIdsByLeafId: Object.fromEntries(
            Object.entries(tabLayout.sessionIdsByLeafId ?? {}).map(([leafId, sid]) => [leafId, sid ? mapId(sid) : sid]),
          ),
          ...(tabLayout.contentsByLeafId
            ? {
              contentsByLeafId: Object.fromEntries(
                Object.entries(tabLayout.contentsByLeafId).map(([leafId, content]) => [
                  leafId,
                  content.kind === "terminal" && content.sessionId ? { ...content, sessionId: mapId(content.sessionId) } : content,
                ]),
              ),
            }
            : {}),
        },
      ]),
    ),
  };
  return { layout, sessions, activityBySessionId: activity };
}

/**
 * Merges unsent layout edits from a closed window's saved session into this window's own state and
 * memories for `workspaceId`, using the existing `mergeLayouts` rules so neither window's edits are
 * dropped. Returns the updated state, minted session ids and a callback to notify running loops
 * after the caller dispatches the merged state, or `null` when nothing changed.
 */
export function mergeClosedWindowEdits(
  closed: PersistedWorkspaceSession,
  workspaceId: string,
  state: WorkspaceState,
  options?: ClosedWindowMergeOptions,
): ClosedWindowMergeResult | null {
  let nextState = state;
  let changed = false;
  const mintedSessionIds: string[] = [];
  const loopsToNotify: DocumentLoop[] = [];
  const closedSessionList = Object.values(options?.closedSessions ?? options?.closedState?.sessions ?? {});
  const closedActivity = options?.closedActivity ?? options?.closedState?.activityBySessionId;
  const findClosedSession = (minted: TerminalSession): TerminalSession | undefined =>
    closedSessionList.find((candidate) =>
      (Boolean(minted.backendSessionId) && candidate.backendSessionId === minted.backendSessionId)
      || (Boolean(minted.ownerSessionId) && candidate.ownerSessionId === minted.ownerSessionId));
  const enrichMinted = (
    appliedSessions: Record<string, TerminalSession>,
    appliedActivity: WorkspaceState["activityBySessionId"],
    mintedSessions: readonly TerminalSession[],
  ): { sessions: Record<string, TerminalSession>; activityBySessionId: WorkspaceState["activityBySessionId"] } => {
    if (mintedSessions.length === 0) return { sessions: appliedSessions, activityBySessionId: appliedActivity };
    const sessions = { ...appliedSessions };
    let activity = appliedActivity;
    for (const minted of mintedSessions) {
      mintedSessionIds.push(minted.id);
      const source = findClosedSession(minted);
      if (!source) continue;
      sessions[minted.id] = {
        ...source,
        id: minted.id,
        ...(minted.agentType && !source.agentType ? { agentType: minted.agentType } : {}),
        ...(minted.providerSession && !source.providerSession ? { providerSession: minted.providerSession } : {}),
        ...(source.attachTuple
          ? { attachTuple: { ...source.attachTuple, frontendSessionId: minted.id, paneIdentity: minted.id, bindingKey: "" } }
          : {}),
      };
      const sourceActivity = closedActivity?.[source.id];
      if (sourceActivity) {
        activity = { ...(activity ?? {}), [minted.id]: sourceActivity };
      }
    }
    return { sessions, activityBySessionId: activity };
  };

  const unsentRecords = savedMemories(closed, workspaceId).filter(({ memory }) => hasUnsentEdit(memory));
  for (const { document, worktreePath } of unsentRecords) {
    const entry = entryOf(document);
    if (!entry?.loop || entry.loop.handOver) continue;
    const hereMemory = currentOf(entry);
    const hasKnownMemory = Boolean(hereMemory && (hereMemory.known !== null || isKnown(entry)));
    if (hasKnownMemory) continue;
    const targetPath = entry.worktreePath ?? worktreePath;
    const isActive = targetPath === null
      ? state.activeWorktreePath === null
      : state.activeWorktreePath !== null && isSameWorktreePath(state.activeWorktreePath, targetPath);
    const parkedEntry = isActive
      ? undefined
      : Object.entries(state.worktreeLayouts ?? {}).find(([path]) =>
        targetPath === null ? false : isSameWorktreePath(path, targetPath));
    const targetLayout = isActive ? state.layout : parkedEntry?.[1];
    const isEmptyLayout = !targetLayout || targetLayout.tabs.length === 0;
    if (isEmptyLayout && entry.loop.isAwaitingRead?.() !== false) {
      return { waiting: true };
    }
  }

  for (const { document, memory: closedMemory, worktreePath } of unsentRecords) {
    const entry = entryOf(document);
    const targetPath = entry?.worktreePath ?? worktreePath;
    const isActive = targetPath === null
      ? nextState.activeWorktreePath === null
      : nextState.activeWorktreePath !== null && isSameWorktreePath(nextState.activeWorktreePath, targetPath);
    const parkedEntry = isActive
      ? undefined
      : Object.entries(nextState.worktreeLayouts ?? {}).find(([path]) =>
        targetPath === null ? false : isSameWorktreePath(path, targetPath));
    const targetLayout = isActive ? nextState.layout : parkedEntry?.[1];
    const hereMemory = entry ? currentOf(entry) : null;
    const hasKnownMemory = Boolean(hereMemory && (hereMemory.known !== null || isKnown(entry!)));
    const isEmptyLayout = !targetLayout || targetLayout.tabs.length === 0;
    if (isEmptyLayout && !hasKnownMemory && (!entry?.loop || takeOverDocument(document))) {
      const closedState = options?.closedState;
      if (closedState && targetPath !== null) {
        const closedLayout = closedState.activeWorktreePath !== null && isSameWorktreePath(closedState.activeWorktreePath, targetPath)
          ? closedState.layout
          : Object.entries(closedState.worktreeLayouts ?? {}).find(([path]) => isSameWorktreePath(path, targetPath))?.[1];
        if (closedLayout) {
          const adopted = adoptClosedWorktreeLayout(closedLayout, closedState, closedActivity, nextState, mintedSessionIds);
          const hasWorktree = nextState.worktrees.some((row) => isSameWorktreePath(row.path, targetPath));
          const worktreeRow = hasWorktree
            ? null
            : closedState.worktrees.find((row) => isSameWorktreePath(row.path, targetPath))
              ?? { path: targetPath, head: "", branch: null, bare: false, detached: false, locked: null, prunable: null };
          nextState = {
            ...nextState,
            sessions: adopted.sessions,
            ...(adopted.activityBySessionId !== undefined ? { activityBySessionId: adopted.activityBySessionId } : {}),
            ...(worktreeRow ? { worktrees: [...nextState.worktrees, worktreeRow] } : {}),
            ...(isActive
              ? { layout: adopted.layout }
              : { worktreeLayouts: { ...nextState.worktreeLayouts, [parkedEntry?.[0] ?? targetPath]: adopted.layout } }),
          };
        }
      }
      addEntry(document, {
        worktreePath: targetPath,
        memory: closedMemory,
        isRecalled: true,
        loop: null,
        leftBy: null,
        edited: null,
      });
      changed = true;
      continue;
    }
    // Start from what the closed window's edits were made against; when this window has a layout
    // but no sync memory of the document, cut the closed base down to tabs and panes present here
    // so missing tabs are added while renames on overlapping tabs still apply.
    const closedBase = closedMemory.known?.tabs ?? closedMemory.seen ?? [];
    const localTabs = hasKnownMemory ? hereMemory!.mine : (targetLayout ? toSharedLayout(targetLayout, nextState.sessions) : []);
    const baseTabs = hasKnownMemory ? closedBase : cutBaseToLocal(closedBase, localTabs);
    const merged = mergeLayouts({
      base: baseTabs,
      seen: closedMemory.seen,
      mine: closedMemory.mine,
      theirs: localTabs,
      order: closedMemory.order,
      seenOrder: closedMemory.seenOrder,
      movedHere: closedMemory.movedHere,
      shownSince: closedMemory.shownSince,
      parted: closedMemory.parted,
      replaced: closedMemory.replaced,
      offered: closedMemory.unanswered.map((sent) => sent.mine),
      arrivable: closedMemory.unanswered.filter((sent) => !sent.isUnreached).map((sent) => sent.mine),
    });
    const mergedTabs = hasKnownMemory
      ? merged.tabs
      : (() => {
        const localById = new Map(localTabs.map((tab) => [tab.id, tab]));
        const seenById = new Map((closedMemory.seen ?? closedMemory.mine).map((tab) => [tab.id, tab]));
        const mineById = new Map(closedMemory.mine.map((tab) => [tab.id, tab]));
        return merged.tabs.map((tab) => {
          const local = localById.get(tab.id);
          if (!local || local.customLabel !== undefined || tab.customLabel === undefined) return tab;
          const closedSeen = seenById.get(tab.id);
          const closedMine = mineById.get(tab.id);
          if ((closedMine?.customLabel ?? "") === (closedSeen?.customLabel ?? "")) {
            const { customLabel: _unchanged, ...rest } = tab;
            return rest;
          }
          return tab;
        });
      })();
    if (deepEqualJson(mergedTabs, localTabs)) continue;
    if (targetLayout) {
      const revision = hereMemory?.known?.revision ?? closedMemory.known?.revision ?? 0;
      const doc: SharedLayout = { workspaceId, revision, tabs: mergedTabs };
      if (isActive) {
        const applied = applySharedLayoutToState(nextState, doc);
        const enriched = enrichMinted(applied.state.sessions, applied.state.activityBySessionId, applied.mintedSessions);
        nextState = {
          ...applied.state,
          sessions: enriched.sessions,
          ...(enriched.activityBySessionId !== undefined ? { activityBySessionId: enriched.activityBySessionId } : {}),
        };
      } else if (parkedEntry) {
        const applied = applySharedLayoutToState({ ...nextState, layout: parkedEntry[1] }, doc);
        const enriched = enrichMinted(applied.state.sessions, nextState.activityBySessionId, applied.mintedSessions);
        nextState = {
          ...nextState,
          sessions: enriched.sessions,
          ...(enriched.activityBySessionId !== undefined ? { activityBySessionId: enriched.activityBySessionId } : {}),
          worktreeLayouts: { ...nextState.worktreeLayouts, [parkedEntry[0]]: applied.state.layout },
        };
      }
    }
    if (entry?.loop) {
      entry.edited = { read: entry.loop.memory().mine, mine: mergedTabs };
      loopsToNotify.push(entry.loop);
    } else if (entry && hasKnownMemory) {
      entry.memory = withMine(hereMemory!, mergedTabs);
    } else {
      addEntry(document, {
        worktreePath: targetPath,
        memory: withMine(closedMemory, mergedTabs),
        isRecalled: true,
        loop: null,
        leftBy: null,
        edited: null,
      });
    }
    changed = true;
  }
  return changed
    ? {
      state: nextState,
      mintedSessionIds,
      notifyLoops: () => {
        for (const loop of loopsToNotify) loop.localChanged();
      },
    }
    : null;
}
