import type { PairedDaemonProjectAdapter } from "../lib/pairedDaemonProject";
import { isAgentReplacement } from "../lib/agentResume";
import { mapLimit } from "../lib/mapLimit";
import { isPaneEnded, NO_RECORD_REASON, OWNER_ENDED_REASON, paneContinuitySupport, recordedEnd } from "../lib/paneContinuity";
import { localPaneSessionId } from "../lib/localPaneRebind";
import { followOwnerSession, movedToOwnerSession, ownerPaneState, ownerSessionIdOf, readListedPane, settleLostPairedPane, showRefusal } from "../lib/pairedPaneRebind";
import { owningBackendSessionId } from "../lib/pairedSessionOwners";
import { isPairedProxySessionId, isPairedWorkspaceId, isPendingSshSessionId } from "../lib/remoteProject";
import { shellReplacementsSettled } from "../lib/shellReplacement";
import { askAboutLastSession } from "../lib/sshRecovery";
import { describeTerminal, layoutGet, layoutPut, listTerminalInventory, pairedTerminalReattach, toIpcError } from "../lib/tauri";
import type { AgentProviderSession, PaneContinuity, RegisteredProject, TerminalSession, Worktree } from "../lib/types";
import { isSameWorktreePath } from "../components/sidebar/sidebarSupervisor";
import {
  applySharedLayout,
  canShowSharedTab,
  createLayoutSyncLoop,
  createLeafSessionResolver,
  deepEqualJson,
  forEachSharedLeaf,
  inDocumentOrder,
  isHeldPane,
  layoutSyncSessionId,
  leafAgentIdentity,
  mergeLayouts,
  notePublished,
  ownerLayoutSessions,
  publishedFor,
  sessionsShownAt,
  settledWithin,
  toSharedLayout,
  unshownSharedTabs,
  withoutLost,
  withUnshownTabs,
  worktreeLayoutKey,
  type LayoutSyncLoop,
  type LayoutSyncTransport,
  type OwnerSessionList,
  type SharedLayout,
  type SharedLeaf,
  type SharedTab,
  type UnshownSharedTab,
} from "./layoutSync";
import { createLayoutState } from "./layout";
import {
  getLayoutMemory,
  getLayoutStart,
  listWaitOf,
  noteLayoutRead,
  requestLayoutSave,
  runDocumentLoop,
  setLayoutStart,
  takeLateAnswer,
  type DocumentLoop,
  type LayoutMemory,
  type LayoutStart,
} from "./layoutMemories";
import { createStandaloneFollow } from "./standaloneFollow";
import { followLocalPanes, type WorkspaceAction, type WorkspaceState } from "./workspaceStore";

type Layout = WorkspaceState["layout"];

/**
 * The listed live session holding a pane's conversation, skipping one another pane already shows.
 * The host reports the conversation each PTY runs, so a pane whose backend id died with a helper
 * restart finds the session its conversation was re-spawned into.
 */
function findLiveConversationRow<Row extends { target: { sessionId: string }; running: boolean; providerSession: { key: string; id: string } | null }>(
  rows: readonly Row[],
  providerSession: AgentProviderSession,
  boundBackends: ReadonlySet<string>,
): Row | undefined {
  return rows.find((row) =>
    row.running &&
    row.providerSession?.key === providerSession.key &&
    row.providerSession.id === providerSession.id &&
    !boundBackends.has(row.target.sessionId));
}

/**
 * A pane for a leaf this window has never shown. Only the host identity and the conversation the
 * leaf names are known here; the host's session list fills in the rest (epoch, cwd, worktree) so
 * the ordinary attach path can admit it, and nothing is spawned: an unattachable leaf resolves to
 * a pane that says so. A paired pane has nothing to attach to until this computer's daemon has a
 * proxy of it, so it starts as reconnecting whether or not its machine ever answers.
 */
function detachedSession(
  workspaceId: string,
  backendSessionId: string,
  worktreePath: string | null,
  leaf: SharedLeaf,
): TerminalSession {
  return {
    ...leafAgentIdentity(leaf),
    id: layoutSyncSessionId(backendSessionId),
    cwd: worktreePath ?? "",
    workspaceId,
    worktree: null,
    worktreePath: worktreePath ?? undefined,
    backendSessionId,
    lifecycle: "starting",
    processState: "standby",
    ...(isPairedWorkspaceId(workspaceId) ? { remoteConnectionState: "reconnecting" } : {}),
  };
}

function pendingLeafIds(tabs: SharedTab[]): string[] {
  const ids: string[] = [];
  const visit = (pane: SharedTab["paneTree"]): void => {
    if (!pane) return;
    if (pane.type === "split") {
      visit(pane.first);
      visit(pane.second);
    } else if (isPendingSshSessionId(pane.backendSessionId)) {
      ids.push(pane.backendSessionId);
    }
  };
  for (const tab of tabs) visit(tab.paneTree);
  return ids;
}

function layoutSyncHostTransport(workspaceId: string, worktreeKey?: string): LayoutSyncTransport {
  // Leaves of the document held here that still wait for a pane: naming them in the next poll
  // gets an answer if the daemon renamed one since, without a new revision.
  let pending: string[] = [];
  const hold = (doc: SharedLayout): SharedLayout => {
    pending = pendingLeafIds(doc.tabs);
    return doc;
  };
  return {
    get: async (afterRevision) => {
      const doc = await layoutGet(workspaceId, afterRevision, worktreeKey, pending);
      if (doc.workspaceId !== workspaceId) return null;
      // A legacy host answers the workspace-level document; anything else must be our bucket.
      if (worktreeKey !== undefined && doc.worktreeKey !== undefined && doc.worktreeKey !== worktreeKey) return null;
      return hold(doc);
    },
    put: async (baseRevision, tabs, ...start) => {
      const result = await layoutPut(workspaceId, baseRevision, tabs, worktreeKey, ...start);
      // Only a conflict answer replaces the document held here.
      if (result.conflict) hold(result.layout);
      return result;
    },
  };
}

function pairedTransport(
  adapter: PairedDaemonProjectAdapter,
  remoteWorkspaceId: string,
  worktreeKey?: string,
): LayoutSyncTransport {
  return {
    get: async (afterRevision) => {
      const { layout } = await adapter.layoutGet(remoteWorkspaceId, afterRevision ?? undefined, worktreeKey);
      return layout;
    },
    put: (baseRevision, tabs, ...start) => adapter.layoutPut(remoteWorkspaceId, baseRevision, tabs, worktreeKey, ...start),
  };
}

/** How long a document waits for the daemon's pane rows before it is applied without them. */
const LOCAL_PANE_FOLLOW_TIMEOUT_MS = 5_000;
/** How long the first document waits for a new shell that is being opened in a pane it may replace. */
const SHELL_REPLACEMENT_WAIT_MS = 30_000;

/** Questions about single missing panes: how many at once, and how long one may take. */
const PANE_QUESTION_LIMIT = 4;
const PANE_QUESTION_WAIT_MS = 3_000;
/** After this the list is used as it is; the sync loop drops one that takes longer than 15 s. */
const PANE_QUESTIONS_END_MS = 10_000;

/**
 * What an owner says about a pane its list misses. `crashed`: it ended, but its tab stays until a
 * person closes it. `lost`: it has no trace of the pane.
 */
type MissingPane = "ended" | "crashed" | "kept" | "lost" | "unknown";

/** Asks the local daemon; one that records no ends leaves a missing pane unknown. */
async function missingLocalPane(sessionId: string): Promise<MissingPane> {
  try {
    const details = await describeTerminal(sessionId);
    return details && (details.running || isHeldPane(details.continuity)) ? "kept" : "unknown";
  } catch (error) {
    const { code, details } = toIpcError(error);
    if (code !== "SESSION_NOT_FOUND") return "unknown";
    const end = recordedEnd(details);
    if (end) return end === "crashed" ? "crashed" : "ended";
    return details?.paneRecord === "hibernated" ? "kept" : details?.paneRecord === "none" ? "lost" : "unknown";
  }
}

async function missingPairedPane(
  owner: Pick<PairedDaemonProjectAdapter, "session">, sessionId: string, daemonEpoch: string | undefined,
): Promise<MissingPane> {
  const state = await ownerPaneState(owner, sessionId, daemonEpoch);
  if (state === "exited" || state === "closed") return "ended";
  if (state === "crashed") return "crashed";
  return state === "gone" ? "lost" : "unknown";
}

/** The ids a pane is published under: a change of any of them can change the document. */
function publishedIds(session: TerminalSession | undefined): string {
  return JSON.stringify([session?.backendSessionId ?? null, session?.lastBackendSessionId ?? null, session?.ownerSessionId ?? null]);
}

function publishedIdsMatch(sessions: WorkspaceState["sessions"], prev: ReadonlyMap<string, string>): boolean {
  const ids = Object.keys(sessions);
  return ids.length === prev.size && ids.every((id) => prev.get(id) === publishedIds(sessions[id]));
}

function recordPublishedIds(sessions: WorkspaceState["sessions"], target: Map<string, string>): void {
  target.clear();
  for (const id of Object.keys(sessions)) target.set(id, publishedIds(sessions[id]));
}

/** Of the daemon that listed these running sessions; `null` when that is not clear. */
export function epochOf(epochs: Iterable<string | null | undefined>): string | null {
  const [epoch, ...others] = new Set(epochs);
  return others.length === 0 ? epoch ?? null : null;
}

export async function localDaemonEpoch(): Promise<string | null> {
  const rows = await listTerminalInventory();
  return epochOf(rows.filter((row) => row.running !== false && !isPairedProxySessionId(row.sessionId)).map((row) => row.daemonEpoch));
}

/** For a worktree that no loop keeps on screen: what its panes attach to comes when it is opened. */
export type ParkedScope = {
  worktree: Worktree;
  /** The worktrees the project has now. Its state can be older. */
  worktrees: readonly Worktree[];
  /** Of the daemon that owns the document; `isFresh` asks it now. */
  ownerEpoch: (isFresh: boolean) => Promise<string | null>;
  /**
   * An owner that names no epoch, as the local daemon without a session, may have lost the document or
   * dropped it for lack of room. It gets it back once: `false` the first time this is asked.
   */
  wasGivenBack: () => boolean;
};

/** What a layout document is about, and how the layout it belongs to is read and written. */
export type LayoutDocumentScope = {
  project: RegisteredProject;
  /** Where the worktree is on this machine; `null` for the workspace-level document of what is shown. */
  worktreePath: string | null;
  /** The worktree as the document's owner names it (see `wireWorktreeKey`). */
  wireKey: string | undefined;
  /** What the file paths of the document are relative to (see `layoutContentRoot`). */
  contentRoot: string;
  /** The live state of the project. For a worktree that is not shown it has to hold a dispatched action at once. */
  getState: () => WorkspaceState | null;
  dispatch: (action: WorkspaceAction) => void;
  /** Of the machine that owns a paired project, which has no loop without it. */
  adapter: PairedDaemonProjectAdapter | null;
  /** Asked after every wait: once it is false nothing is read or written any more. */
  isCurrent: () => boolean;
  /** Set for a worktree that is not on screen: its layout is written by itself, and no pane is attached. */
  parked?: ParkedScope;
  /** A document changed the layout; `followed` are the tabs whose content came from it. */
  onShown?: (before: Layout, after: Layout, followed: ReadonlySet<string>) => void;
  onError?: (error: unknown) => void;
};

export type LayoutDocument = {
  /** What this window publishes for the worktree as it is in `state`; `null` when it has no layout there. */
  read: (state: WorkspaceState) => SharedTab[] | null;
  /** Puts what `memory` says about the document beside the layout. */
  recall: (memory: LayoutMemory | null) => void;
  /** The document's tabs this window cannot show; they are published back with the others. */
  unshown: () => UnshownSharedTab[];
  /**
   * Whether the worktree's `layout` publishes something else than when this was last asked or a
   * document was applied. Cheap while neither the layout nor a session's ids changed; `isRenamed` says
   * that an owner's id arrived elsewhere.
   */
  takeEdit: (layout: Layout, sessions: WorkspaceState["sessions"], isRenamed: boolean) => boolean;
  /**
   * Makes the loop that syncs the document, resumed from what is stored about it. The caller starts
   * it, for good or for one pass, and calls `leave` in the end, which stops it and stores what it
   * knows. `wasAway` says that the layout was off screen since its start was last recorded. `handOver`
   * ends a pass once the worktree is opened (see `takeOverDocument`).
   */
  openLoop: (options: { wasAway: boolean; debounceMs?: number; handOver?: () => Promise<void> }) => { loop: LayoutSyncLoop; leave: () => void };
};

/** An external worktree lies outside the repository, so its document's file paths are relative to it. */
export function layoutContentRoot(repoRoot: string, wireKey: string | undefined, worktreePath: string | null): string {
  return wireKey?.startsWith("ext:") && worktreePath ? worktreePath : repoRoot;
}

/**
 * The host session behind each local proxy adopted in this window, for the next loop of a document
 * too. A proxy id is derived from its target, so an entry stays right for as long as a pane shows it.
 */
const adoptedOwners = new Map<string, { workspaceId: string; owner: string }>();

export function forgetAdoptedOwners(isOver: (proxySessionId: string, workspaceId: string) => boolean): void {
  for (const [proxy, { workspaceId }] of adoptedOwners) if (isOver(proxy, workspaceId)) adoptedOwners.delete(proxy);
}

/**
 * The host session each pane shows, as far as this window knows it. The document always names
 * host sessions, never the local proxy ids adopted for them; a pane without one is published
 * once its owner id arrives.
 */
function hostSessions(sessions: WorkspaceState["sessions"]): (frontendSessionId: string) => string | null {
  const proxyOf = (session: TerminalSession | undefined) => {
    const id = session?.backendSessionId ?? session?.lastBackendSessionId;
    return isPairedProxySessionId(id) ? id : null;
  };
  const owners = new Map([...adoptedOwners].map(([proxy, { owner }]) => [proxy, owner] as const));
  // Two panes on one proxy show one host session, so what one of them knows names both.
  for (const session of Object.values(sessions)) {
    const proxy = proxyOf(session);
    if (proxy && session.ownerSessionId) owners.set(proxy, session.ownerSessionId);
  }
  return (frontendSessionId) => {
    const session = sessions[frontendSessionId];
    if (session?.ownerSessionId) return session.ownerSessionId;
    const proxy = proxyOf(session);
    if (!proxy) return null;
    const owner = owners.get(proxy) ?? owningBackendSessionId(frontendSessionId, proxy);
    return owner === proxy ? null : owner;
  };
}

/**
 * One layout document and the layout of its worktree in this window, shown or parked: reads what the
 * window publishes for it and applies what its owner sends. A document only reshapes the local view:
 * a pane that disappears is detached here, and its session record survives so the host PTY is never
 * closed by a remote change.
 */
export function createLayoutDocument(scope: LayoutDocumentScope): LayoutDocument {
  const { project, worktreePath, wireKey, contentRoot, adapter, parked } = scope;
  const { workspaceId } = project;
  const hostId = project.target?.kind === "pairedDaemon" ? project.target.hostId : null;
  const isPaired = hostId !== null;
  const isLocal = !project.target || project.target.kind === "local";
  const remoteWorkspaceId = isPaired ? project.remoteWorkspaceId : undefined;
  const documentId = { workspaceId, worktreeKey: wireKey };

  let follow = createStandaloneFollow();
  // Standalone tabs of the applied document that this window cannot show, published back with it.
  let unshown: UnshownSharedTab[] = [];
  // The tab order of the document last applied or accepted; this window's groups are read against it.
  let order: string[] = [];
  // What was last published or applied, and the layout and ids it was read from.
  let snapshot = "";
  let lastLayout: Layout | null = null;
  const lastIds = new Map<string, string>();
  // The layout the loop knows; one saved before the loop read it is saved once more after.
  let readLayout: Layout | null = null;
  let loop: LayoutSyncLoop | null = null;

  const isShown = (state: WorkspaceState): boolean =>
    worktreePath === null || isSameWorktreePath(state.activeWorktreePath ?? "", worktreePath);
  const heldLayout = (state: WorkspaceState): Layout | undefined =>
    worktreePath === null || isShown(state)
      ? state.layout
      : state.worktreeLayouts?.[worktreeLayoutKey(state.worktreeLayouts, worktreePath)];
  // A listed worktree that was never opened has no layout yet. One whose layout goes away later was
  // left out by a listing, and nobody closed its tabs.
  const opening = parked && scope.getState();
  let emptyLayout = opening && !heldLayout(opening) ? createLayoutState() : undefined;
  const layoutIn = (state: WorkspaceState): Layout | undefined => heldLayout(state) ?? emptyLayout;
  /** Writes a parked layout; the layout on screen stays the same object. */
  const writeParked = (worktree: Worktree, layout: Layout, sessions: WorkspaceState["sessions"]) => {
    emptyLayout = undefined;
    scope.dispatch({ type: "APPLY_PARKED_LAYOUT", worktree, layout, sessions });
    requestLayoutSave(workspaceId);
  };
  /** Adds what the owner knows about sessions of `base`. */
  const writeSessions = (base: WorkspaceState, sessions: WorkspaceState["sessions"]) => {
    const layout = layoutIn(base);
    if (!parked) scope.dispatch({ type: "RESTORE_WORKSPACE", state: { ...base, sessions: { ...base.sessions, ...sessions } } });
    else if (layout) writeParked(parked.worktree, layout, sessions);
  };
  /**
   * `state` with `layout` in this worktree. The document is bucketed per worktree, so the parked copy
   * of a shown worktree keeps the synced layout too: switching away and back must not fall back to a
   * stale tab set.
   */
  const withLayout = (state: WorkspaceState, layout: Layout, sessions: WorkspaceState["sessions"]): WorkspaceState => ({
    ...state,
    layout: isShown(state) ? layout : state.layout,
    sessions,
    worktreeLayouts: worktreePath
      ? { ...(state.worktreeLayouts ?? {}), [worktreeLayoutKey(state.worktreeLayouts, worktreePath)]: layout }
      : state.worktreeLayouts,
  });
  const sessionsNow = (): WorkspaceState["sessions"] => scope.getState()?.sessions ?? {};

  const readShared = (layout: Layout, sessions: WorkspaceState["sessions"]): SharedTab[] =>
    inDocumentOrder(
      withUnshownTabs(
        follow.outgoing(toSharedLayout(layout, sessions, isPaired ? hostSessions(sessions) : undefined, contentRoot)),
        unshown,
      ),
      Object.values(layout.tabGroups ?? {}).map((group) => group.tabIds),
      order,
      layout.activeTabId,
    );
  const read = (state: WorkspaceState): SharedTab[] | null => {
    const layout = layoutIn(state);
    return layout ? readShared(layout, state.sessions) : null;
  };
  const localTabs = (): SharedTab[] | null => {
    const state = scope.getState();
    return state && read(state);
  };
  const recall = (memory: LayoutMemory | null) => {
    order = memory?.mine.map((tab) => tab.id) ?? [];
    unshown = memory?.unshown.filter(({ tab }) => !canShowSharedTab(tab, { workspaceRoot: contentRoot, workspaceId })) ?? [];
    follow = createStandaloneFollow();
  };

  // What the owner's list last said, and what it had said when it last answered for this document.
  let listedEpoch: string | null = null;
  let daemonEpoch: string | null = null;
  let isAnswered = false;
  /** Of the daemon that gave the document the loop holds; what is saved beside that document. */
  let knownEpoch: string | null = null;
  /** The document of which a save was asked for. */
  let saved: SharedLayout | null = null;
  const noteEpochs = (epochs: (string | null | undefined)[]) => {
    if (parked) return;
    listedEpoch = epochOf(epochs);
    // The first document is asked for before the first list.
    if (!isAnswered) return;
    daemonEpoch ??= listedEpoch;
    knownEpoch ??= daemonEpoch;
  };
  const ownerEpochNow = async (): Promise<string | null> => {
    if (parked) return parked.ownerEpoch(true);
    return adapter ? (await adapter.capabilities()).daemonEpoch : localDaemonEpoch();
  };
  const owner = adapter && remoteWorkspaceId
    ? pairedTransport(adapter, remoteWorkspaceId, wireKey)
    : layoutSyncHostTransport(workspaceId, wireKey);
  /** A pane that never had a session is only recognised as replaced once its new one is known. */
  const shellsOpened = async () => {
    const opening = shellReplacementsSettled(Object.keys(sessionsNow()));
    if (opening) await settledWithin(opening, SHELL_REPLACEMENT_WAIT_MS);
  };
  const transport: LayoutSyncTransport = {
    get: async (afterRevision) => {
      if (parked) listedEpoch ??= await parked.ownerEpoch(false).catch(() => null);
      const doc = await owner.get(afterRevision);
      if (doc && doc.revision > 0) {
        daemonEpoch = listedEpoch;
        isAnswered = true;
        // The same document from a daemon that took over with it.
        const held = loop?.memory().known;
        if (held && held.revision === doc.revision && held.startId === doc.startId && deepEqualJson(held.tabs, doc.tabs)) knownEpoch = daemonEpoch;
      }
      if (doc && afterRevision === null) await shellsOpened();
      return doc;
    },
    put: async (baseRevision, tabs, ...start) => {
      const result = await owner.put(baseRevision, tabs, ...start);
      // `onPut` asks for that save.
      if (!result.conflict) saved = { ...result.layout, tabs };
      daemonEpoch = listedEpoch;
      isAnswered = true;
      // Another edit was sent meanwhile: this answer is the first document then.
      if (result.conflict && baseRevision === 0) await shellsOpened();
      return result;
    },
  };

  /**
   * Fills in the host-side identity of panes that appeared from a document. The layout only
   * carries the backend session id, while attaching needs the daemon epoch and the working
   * directory, and both live on the host's session list.
   *
   * `synced` is the state the minting restore dispatched. While its worktree is shown, React may
   * not have committed it yet when the host answers, so `getState` can still be one state behind
   * and know nothing about these sessions. Enrichment then builds on that dispatched state, so it
   * patches the records the layout actually references and never rewrites the pre-sync layout.
   *
   * A minted agent pane whose backend the host does not list names a dead backend (a remote
   * helper restart re-spawns conversations under new ids). It is rebound to the listed live
   * session that holds the same conversation, unless another pane already shows that session.
   * Nothing is spawned here: with no such live session the pane keeps its unattached state.
   */
  const enrichDetached = (
    minted: Map<string, TerminalSession>,
    synced: WorkspaceState,
    moved: ReadonlyMap<string, string>,
  ) => {
    if (minted.size === 0 && moved.size === 0) return;
    // Builds on the dispatched state until React has committed it (see above).
    const currentBase = (): WorkspaceState | null => {
      const live = scope.getState();
      if (!live || !isShown(live) || [...minted.keys()].every((id) => live.sessions[id] !== undefined)) return live;
      const layout = layoutIn(synced);
      return layout ? withLayout(live, layout, { ...synced.sessions, ...live.sessions }) : live;
    };
    if (!adapter || !remoteWorkspaceId) {
      if (minted.size === 0) return;
      // A local host window minting a `layout-sync:` pane (e.g. a pane spawned via mobile,
      // supervisor, or another window) hydrates its live agent and conversation identity directly
      // from the local daemon instead of leaving agentType/providerSession empty until the next
      // agent-state push.
      if (typeof describeTerminal !== "function") return;
      const localTargets = [...minted.entries()].filter(([, s]) => Boolean(s.backendSessionId));
      if (localTargets.length === 0) return;
      void Promise.all(
        localTargets.map(async ([id, mintedSession]) => {
          const described = await describeTerminal(mintedSession.backendSessionId!).catch(() => null);
          return { id, mintedBackend: mintedSession.backendSessionId, described };
        }),
      ).then((results) => {
        const base = scope.isCurrent() ? currentBase() : null;
        if (!base) return;
        const patched: Record<string, TerminalSession> = {};
        for (const { id, mintedBackend, described } of results) {
          if (!described) continue;
          const session = base.sessions[id];
          if (!session || session.backendSessionId !== mintedBackend) continue;
          const released = described.running && described.agentReleased === true;
          const replaced = Boolean(
            !released
            && described.agentType
            && session.agentType
            && isAgentReplacement(session.agentType, described.agentType),
          );
          const nextAgentType = released
            ? null
            : (replaced ? described.agentType : (described.agentType ?? session.agentType));
          const nextProviderSession = released
            ? null
            : (described.providerSession ?? (replaced ? null : session.providerSession));
          const clearLegacyAgentSession = released || (replaced && !described.providerSession);
          const nextAgentSessionId = clearLegacyAgentSession ? null : session.agentSessionId;
          const nextCwd = described.cwd || session.cwd;
          const nextEpoch = described.daemonEpoch ?? session.daemonEpoch;
          const nextIncarnation = described.incarnation ?? session.incarnation;
          if (
            nextAgentType === session.agentType
            && nextProviderSession === session.providerSession
            && nextAgentSessionId === session.agentSessionId
            && nextCwd === session.cwd
            && nextEpoch === session.daemonEpoch
            && nextIncarnation === session.incarnation
          ) {
            continue;
          }
          patched[id] = {
            ...session,
            cwd: nextCwd,
            ...(nextEpoch !== undefined ? { daemonEpoch: nextEpoch } : {}),
            ...(nextIncarnation !== undefined ? { incarnation: nextIncarnation } : {}),
            ...(nextAgentType !== undefined ? { agentType: nextAgentType } : {}),
            ...(nextProviderSession !== undefined ? { providerSession: nextProviderSession } : {}),
            ...(clearLegacyAgentSession ? { agentSessionId: null } : {}),
          };
        }
        if (Object.keys(patched).length === 0) return;
        writeSessions(base, patched);
      }).catch((error) => {
        if (!scope.isCurrent()) return;
        scope.onError?.(error);
      });
      return;
    }
    // The paired watcher, or opening the worktree, moves a parked pane and settles one that is not listed.
    if (parked && minted.size === 0) return;
    void adapter.sessions(remoteWorkspaceId).then(async (listed) => {
      if (!scope.isCurrent()) return;
      const rows = new Map(listed.sessions.map((row) => [row.target.sessionId, row]));
      const context = {
        getState: () => (scope.isCurrent() ? currentBase() : null),
        dispatch: (_workspaceId: string, action: WorkspaceAction) => scope.dispatch(action),
      };
      // Panes the document moved to another host session keep their frontend session. None waits
      // for another's answer.
      for (const [sessionId, hostSessionId] of parked ? [] : moved) {
        if (!scope.isCurrent()) return;
        const row = rows.get(hostSessionId);
        const session = currentBase()?.sessions[sessionId];
        if (!session) continue;
        if (row?.running) {
          void followOwnerSession(
            context,
            adapter,
            workspaceId,
            { sessionId, backendSessionId: session.backendSessionId },
            row,
          ).catch((error) => scope.onError?.(error));
        } else if (session.backendSessionId) {
          void readListedPane(context, adapter, project, { sessionId, backendSessionId: session.backendSessionId,
            owner: row?.target ?? { sessionId: hostSessionId, daemonEpoch: null } }, listed)
            .catch((error) => scope.onError?.(error));
        }
      }
      const initial = scope.isCurrent() ? currentBase() : null;
      if (!initial || minted.size === 0) return;
      const boundBackends = new Set(
        Object.values(initial.sessions).flatMap((session) => (session.backendSessionId ? [session.backendSessionId] : [])),
      );
      const unlisted: Array<{ sessionId: string; backendSessionId: string }> = [];
      const picks: Array<{ id: string; mintedBackend: string | null | undefined; row: (typeof listed.sessions)[number]; rebound: boolean }> = [];
      for (const [id, mintedSession] of minted) {
        const session = initial.sessions[id];
        // Only the minted shape is enriched: a pane that already moved on keeps its state.
        if (!session || session.backendSessionId !== mintedSession.backendSessionId) continue;
        let row = session.backendSessionId ? rows.get(session.backendSessionId) : undefined;
        let rebound = false;
        if (!row) {
          row = session.providerSession
            ? findLiveConversationRow(listed.sessions, session.providerSession, boundBackends)
            : undefined;
          if (!row) {
            if (session.backendSessionId) unlisted.push({ sessionId: id, backendSessionId: session.backendSessionId });
            continue;
          }
          boundBackends.add(row.target.sessionId);
          rebound = true;
        }
        picks.push({ id, mintedBackend: mintedSession.backendSessionId, row, rebound });
      }
      // The list does not say what became of a pane it lacks; an owner that keeps records does.
      if (!parked && hostId && paneContinuitySupport(hostId) === true) {
        for (const pane of unlisted) {
          void settleLostPairedPane({ ...context, ownerFor: () => adapter }, project, pane);
        }
      }
      if (picks.length === 0) return;
      // A paired window attaches through a local proxy of the host PTY: adopt one for each pane
      // (never spawning) so the ordinary attach path can show it. A pane whose adoption fails
      // keeps the host identity, and the paired watcher adopts it later.
      const adoptions = await Promise.allSettled(
        // There is nothing to attach to while the owner keeps a pane without a process; the
        // paired watcher attaches it once the owner's row runs.
        picks.map(async (pick) => {
          if (parked || !pick.row.running) return null;
          const sessionId = await pairedTerminalReattach({ ...adapter.context, target: pick.row.target });
          const details = await describeTerminal(sessionId).catch(() => null);
          return { sessionId, incarnation: details?.incarnation ?? null };
        }),
      );
      const base = scope.isCurrent() ? currentBase() : null;
      if (!base) return;
      const patched: Record<string, TerminalSession> = {};
      picks.forEach((pick, index) => {
        const session = base.sessions[pick.id];
        if (!session || session.backendSessionId !== pick.mintedBackend) return;
        const adoption = adoptions[index];
        if (adoption.status === "rejected") scope.onError?.(adoption.reason);
        const hostSessionId = pick.row.target.sessionId;
        const proxy = adoption.status === "fulfilled" ? adoption.value : null;
        const proxySessionId = proxy?.sessionId ?? null;
        if (proxySessionId) adoptedOwners.set(proxySessionId, { workspaceId, owner: hostSessionId });
        const backendSessionId = proxySessionId ?? (pick.rebound ? hostSessionId : null);
        const row = pick.row;
        const isEnded = !row.running && isPaneEnded(row.continuity);
        const epoch = /^(0|[1-9][0-9]*)$/.test(row.target.daemonEpoch) ? row.target.daemonEpoch : null;
        const providerSession = row.providerSession ?? session.providerSession ?? row.launchProviderSession;
        // The store keeps a pane's binding through a restore, so the new one is dispatched by itself.
        if (backendSessionId && backendSessionId !== session.backendSessionId) {
          scope.dispatch({
            type: "REBIND_SESSION_BACKEND", sessionId: pick.id, backendSessionId, cwd: row.cwd,
            daemonEpoch: row.target.daemonEpoch, incarnation: proxy?.incarnation ?? null, clearAgent: false,
          });
        }
        patched[pick.id] = {
          ...session,
          ...(backendSessionId ? { backendSessionId } : {}),
          ...(proxy?.incarnation ? { incarnation: proxy.incarnation } : {}),
          cwd: row.cwd || session.cwd,
          worktree: row.worktree ?? session.worktree,
          ...(epoch ? { daemonEpoch: epoch } : {}),
          ...(providerSession ? { providerSession } : {}),
          ...(row.agentType ? { agentType: row.agentType } : {}),
          ...(row.continuity ? { continuity: row.continuity } : {}),
          ...(row.continuity || !proxySessionId || pick.rebound || session.ownerSessionId ? { ownerSessionId: hostSessionId } : {}),
          lifecycle: row.running ? "working" : isEnded ? "exited" : "starting",
          processState: row.running ? "running" : "standby",
          // The proxy's own status corrects this; one that is attached already announces nothing.
          remoteConnectionState: proxySessionId ? "connected" : isEnded ? "disconnected" : "reconnecting",
        };
      });
      if (Object.keys(patched).length === 0) return;
      writeSessions(base, patched);
      if (parked) return;
      // The pane outlives this document, which another one replaces once the worktree is listed.
      const paneContext = {
        ...context,
        getState: () => {
          if (scope.isCurrent()) return currentBase();
          const live = scope.getState();
          return live?.workspaceId === workspaceId ? live : null;
        },
      };
      picks.forEach(({ id }, index) => {
        const adoption = adoptions[index];
        if (patched[id] && adoption.status === "fulfilled" && adoption.value) void showRefusal(paneContext, workspaceId, id);
      });
      // A row without a process may not say why: the owner is asked, and the answer shown.
      for (const { id, row } of picks) {
        const backendSessionId = patched[id]?.backendSessionId;
        if (row.running || !backendSessionId) continue;
        void readListedPane(context, adapter, project, { sessionId: id, backendSessionId }, listed)
          .catch((error) => scope.onError?.(error));
      }
    }).catch((error) => {
      if (!scope.isCurrent()) return;
      scope.onError?.(error);
    });
  };

  /** Only an owner that restores panes takes a worktree's first document from here. */
  const canSeed = (): boolean | null =>
    !wireKey || !hostId ? false : paneContinuitySupport(hostId) ?? null;
  // Questions not answered yet, and when each pane was last asked about.
  const openQuestions = new Map<string, Promise<MissingPane>>();
  const askedAt = new Map<string, number>();
  let questions = 0;
  // Panes a complete list missed without a trace of them. The first time can be a handover.
  const missedOnce = new Set<string>();
  /** What the owner says about each of `missing`; a pane without an answer in time is left out. */
  const askAbout = async (
    missing: string[], until: number, ask: (sessionId: string) => Promise<MissingPane>,
  ): Promise<Map<string, MissingPane>> => {
    const answers = new Map<string, MissingPane>();
    const order = [...missing].sort((a, b) => (askedAt.get(a) ?? 0) - (askedAt.get(b) ?? 0));
    await mapLimit(order, PANE_QUESTION_LIMIT, async (sessionId) => {
      const left = Math.min(PANE_QUESTION_WAIT_MS, until - Date.now());
      // An unanswered question still counts against the limit.
      if (left <= 0 || (!openQuestions.has(sessionId) && openQuestions.size >= PANE_QUESTION_LIMIT)) return;
      askedAt.set(sessionId, ++questions);
      const question = openQuestions.get(sessionId) ?? ask(sessionId)
        .catch((): MissingPane => "unknown")
        .finally(() => openQuestions.delete(sessionId));
      openQuestions.set(sessionId, question);
      if (await settledWithin(question, left)) answers.set(sessionId, await question);
    });
    return answers;
  };
  const judgeMissing = async (
    rows: OwnerSessionList["rows"], complete: boolean, asked: ReadonlySet<string>, started: number,
    ask: (sessionId: string) => Promise<MissingPane>,
  ): Promise<OwnerSessionList & { crashed: ReadonlySet<string> }> => {
    const there = new Set(rows.flatMap((row) => (row.running || row.held ? [row.sessionId, row.recoveredFrom] : [])));
    const answers = await askAbout([...asked].filter((id) => !there.has(id)), started + PANE_QUESTIONS_END_MS, ask);
    const named = (state: MissingPane) => [...answers].flatMap(([id, answer]) => (answer === state ? [id] : []));
    for (const id of asked) if (there.has(id)) missedOnce.delete(id);
    const missed = complete ? named("lost") : [];
    const lost = new Set(missed.filter((id) => missedOnce.has(id)));
    for (const id of missed) missedOnce.add(id);
    return {
      // A partial list can hold rows nobody vouches for, so none of them gets a tab.
      rows: [
        ...rows.map((row) => ({ ...row, awaitsTab: complete && row.awaitsTab })),
        ...named("kept").map((sessionId) => ({ sessionId, running: false, held: true, inWorktree: false })),
      ],
      complete,
      ended: new Set(named("ended")),
      crashed: new Set(named("crashed")),
      lost,
    };
  };
  /** A plain shell without a process says why, and can be closed. An agent can still be resumed. */
  const showEnded = (gone: ReadonlySet<string>, continuity: PaneContinuity) => {
    if (!scope.isCurrent()) return;
    for (const [sessionId, session] of Object.entries(sessionsNow())) {
      if (!gone.has(localPaneSessionId(session) ?? "") || session.lifecycle === "exited"
        || session.agentType || session.providerSession) continue;
      scope.dispatch({
        type: "PANE_CONTINUITY", sessionId, backendSessionId: session.backendSessionId,
        continuity, reconnecting: false, ended: true,
      });
    }
  };
  const ownerSessions = async (asked: ReadonlySet<string>): Promise<OwnerSessionList | null> => {
    const started = Date.now();
    const listedWorktrees = () => (parked?.worktrees ?? scope.getState()?.worktrees ?? []).map((worktree) => worktree.path);
    if (!isPaired) {
      const listed = await listTerminalInventory();
      noteEpochs(listed.filter((row) => row.running !== false && !isPairedProxySessionId(row.sessionId)).map((row) => row.daemonEpoch));
      const rows = ownerLayoutSessions(listed.map((row) => ({
        target: { sessionId: row.sessionId }, cwd: row.worktreePath ?? "", running: row.running !== false,
        continuity: row.continuity ?? undefined,
      })), wireKey ?? "", project.repoRoot, worktreePath, listedWorktrees());
      const list = await judgeMissing(
        // One daemon lists the panes of every project here, and a directory can belong to two of them.
        rows.map((row, index) => ({
          ...row,
          awaitsTab: Boolean(listed[index].worktreePath) && listed[index].continuity?.awaitsTabIn === workspaceId,
          unclaimed: listed[index].continuity?.unclaimed,
        })),
        // The local daemon cannot say that it knows every session of an SSH target.
        isLocal && listed.completeness !== "partial",
        asked, started, missingLocalPane,
      );
      if (list.lost?.size) showEnded(list.lost, { state: "interrupted", owned: false, reason: NO_RECORD_REASON });
      if (list.crashed.size) showEnded(list.crashed, { state: "none", owned: true, reason: OWNER_ENDED_REASON, mayReturn: true });
      return list;
    }
    if (!adapter || !remoteWorkspaceId) return null;
    const listed = await adapter.sessions(remoteWorkspaceId);
    noteEpochs(listed.sessions.filter((row) => row.running).map((row) => row.target.daemonEpoch));
    const rows = ownerLayoutSessions(listed.sessions, wireKey ?? "", project.repoRoot, worktreePath, listedWorktrees())
      .map((row, index) => ({
        ...row,
        awaitsTab: listed.sessions[index].continuity?.awaitsTabIn === remoteWorkspaceId,
        unclaimed: listed.sessions[index].continuity?.unclaimed,
      }));
    return judgeMissing(rows, listed.completeness === "complete", asked, started, (id) =>
      missingPairedPane(adapter, id, listed.sessions.find((row) => row.target.sessionId === id)?.target.daemonEpoch));
  };

  /** Whether a leaf names another local session than the one its pane shows. */
  const renamesLocalLeaf = (doc: SharedLayout): boolean => {
    const state = scope.getState();
    const layout = state && layoutIn(state);
    if (!layout) return false;
    return [...sessionsShownAt(layout, doc)].some(([leaf, sessionId]) => {
      const session = state.sessions[sessionId];
      const current = session ? localPaneSessionId(session) : null;
      return Boolean(current && leaf.backendSessionId && leaf.backendSessionId !== current);
    });
  };

  let received = 0;
  // The local tabs when the oldest still-waiting document arrived.
  let waitingSince: SharedTab[] | null = null;
  const followLocalPanesBounded = () => new Promise<void>((resolve) => {
    const timer = setTimeout(resolve, LOCAL_PANE_FOLLOW_TIMEOUT_MS);
    void followLocalPanes()
      .catch((error: unknown) => scope.onError?.(error))
      .finally(() => {
        clearTimeout(timer);
        resolve();
      });
  });
  /** Shows `doc` and answers what this window reads back for it; nothing when it was not shown. */
  const applyRemote = (doc: SharedLayout): SharedTab[] | undefined | Promise<SharedTab[] | undefined> => {
    const turn = ++received;
    if (!isLocal || !scope.isCurrent() || !renamesLocalLeaf(doc)) {
      waitingSince = null;
      return applyDocument(doc);
    }
    const before = waitingSince ??= localTabs();
    if (!before) return undefined;
    // The daemon's document can arrive before this window followed a restore: move the panes
    // first, or the new id would replace each with a fresh detached session.
    return followLocalPanesBounded().then(() => {
      // Edits made while the document waited go on top of it.
      const now = turn === received && scope.isCurrent() ? localTabs() : null;
      if (!now) return undefined;
      waitingSince = null;
      const { view } = mergeLayouts({ base: before, seen: before, mine: now, theirs: doc.tabs });
      let shown: SharedTab[] | undefined = now;
      if (deepEqualJson(view, now)) snapshot = JSON.stringify(now);
      else shown = applyDocument({ ...doc, tabs: view });
      if (deepEqualJson(view, doc.tabs)) return shown;
      // The loop already holds this document's revision, so the edits publish on top of it.
      loop?.localChanged();
      return doc.tabs;
    });
  };

  const applyDocument = (doc: SharedLayout): SharedTab[] | undefined => {
    const current = scope.isCurrent() ? scope.getState() : null;
    const before = current && layoutIn(current);
    if (!before) return undefined;
    const minted = new Map<string, TerminalSession>();
    const hostBackendOf = hostSessions(current.sessions);
    // A leaf names the host session, so a pane is found by it even while its session does not record it.
    const named = !isPaired ? current.sessions : Object.fromEntries(Object.entries(current.sessions)
      .map(([id, session]) => [id, { ...session, ownerSessionId: hostBackendOf(id) ?? undefined }]));
    const resolveLeaf = createLeafSessionResolver(named, before, doc, (backendSessionId, leaf) => {
      const session = detachedSession(workspaceId, backendSessionId, worktreePath, leaf);
      minted.set(session.id, session);
      return session.id;
    });
    // A host that restores panes can name a new session for a leaf this window already shows:
    // the leaf's own frontend session moves there instead of being replaced.
    const moved = new Map<string, string>();
    const namedHere = new Set<string>();
    for (const { paneTree } of doc.tabs) {
      if (paneTree) forEachSharedLeaf(paneTree, (leaf) => { namedHere.add(leaf.backendSessionId); });
    }
    const boundAt = hostId && paneContinuitySupport(hostId) === true
      ? sessionsShownAt(before, doc)
      : new Map<SharedLeaf, string>();
    const resolveSession: typeof resolveLeaf = (backendSessionId, leaf) => {
      const resolved = resolveLeaf(backendSessionId, leaf);
      const bound = current.sessions[boundAt.get(leaf) ?? ""];
      const shown = bound && (hostBackendOf(bound.id) ?? ownerSessionIdOf(bound));
      // A leaf that resolves to no session has nothing to move to.
      if (resolved === null || !bound || !shown || shown === backendSessionId || moved.has(bound.id)) return resolved;
      // Its own session has another place in the document.
      if (namedHere.has(shown)) return resolved;
      if (resolved !== bound.id && !minted.delete(resolved)) return resolved;
      moved.set(bound.id, backendSessionId);
      return bound.id;
    };
    // Only a document with standalone content needs the local tabs to compare against.
    const followed = follow.incoming(
      doc,
      doc.tabs.some((tab) => tab.content) ? readShared(before, current.sessions) : [],
    );
    const { layout } = applySharedLayout(before, doc, resolveSession, {
      workspaceRoot: contentRoot,
      workspaceId,
      follow: followed,
    });
    unshown = unshownSharedTabs(doc, layout);
    order = doc.tabs.map((tab) => tab.id);
    const sessions = { ...current.sessions, ...Object.fromEntries(minted) };
    for (const [id, ownerSessionId] of moved) sessions[id] = movedToOwnerSession(sessions[id], ownerSessionId);
    // The baseline is what this layout publishes, so applying a document can never replay as
    // a local change (a server-side ratio clamp included) and echo straight back out.
    const shownTabs = readShared(layout, sessions);
    const applied = JSON.stringify(shownTabs);
    const unchanged = applied === snapshot && before === lastLayout;
    snapshot = applied;
    // A document that already matches the local layout is not a change: dispatching it would
    // replace every tab object on each poll.
    if (unchanged && minted.size === 0 && moved.size === 0) return shownTabs;
    const next = withLayout(current, layout, sessions);
    lastLayout = layout;
    recordPublishedIds(sessions, lastIds);
    if (parked) {
      writeParked(parked.worktree, layout, Object.fromEntries([...minted.keys(), ...moved.keys()].map((id) => [id, sessions[id]])));
      saved = doc;
    } else {
      scope.dispatch({ type: "RESTORE_WORKSPACE", state: next });
    }
    scope.onShown?.(before, layout, followed);
    enrichDetached(minted, next, moved);
    return shownTabs;
  };

  const takeEdit: LayoutDocument["takeEdit"] = (layout, sessions, isRenamed) => {
    if (!isRenamed && layout === lastLayout && publishedIdsMatch(sessions, lastIds)) return false;
    lastLayout = layout;
    recordPublishedIds(sessions, lastIds);
    const key = JSON.stringify(readShared(layout, sessions));
    if (key === snapshot) {
      readLayout = layout;
      return false;
    }
    snapshot = key;
    return true;
  };

  /**
   * The layout this window's edits count from (see `start` in layoutSync.ts). The record of a first
   * layout is used up by whichever loop of the document comes first.
   */
  const takeStart = (held: ReturnType<typeof getLayoutMemory>, wasAway: boolean): SharedTab[] | undefined => {
    const now = scope.getState();
    const layout = now && layoutIn(now);
    if (!layout) return undefined;
    const start = getLayoutStart(workspaceId, worktreePath);
    setLayoutStart(workspaceId, worktreePath, null);
    if (held) return held.isRecalled && scope.isCurrent() ? readShared(layout, now.sessions) : undefined;
    if (!start || (layoutIn(start.first) === layout && start.first.sessions === now.sessions)) return undefined;
    const shared = (state: WorkspaceState) => read(state) ?? [];
    // What the layout came back without was not closed by anyone.
    const parked: LayoutStart["parked"] = wasAway ? [...start.parked, [start.last, now]] : start.parked;
    return parked.reduce((tabs, [before, after]) => withoutLost(tabs, shared(before), shared(after)), shared(start.first));
  };

  const openLoop: LayoutDocument["openLoop"] = ({ wasAway, debounceMs, handOver }) => {
    const held = getLayoutMemory(documentId);
    daemonEpoch = held?.memory.daemonEpoch ?? null;
    recall(held?.memory ?? null);
    const start = takeStart(held, wasAway);
    let hasLeft = false;
    let owesSave = false;
    knownEpoch = daemonEpoch;
    saved = held?.memory.known ?? null;
    const listWait = listWaitOf(documentId);
    let opened: LayoutSyncLoop | undefined;
    const running: DocumentLoop = {
      memory: () => ({ ...created.memory(), unshown, daemonEpoch: knownEpoch }),
      localChanged: () => created.localChanged(),
      onSave: (saved) => {
        const layout = layoutIn(saved);
        owesSave ||= layout !== undefined && layout !== readLayout;
      },
      settled: () => created.settled(),
      handOver,
      isAwaitingRead: () => created.isAwaitingRead(),
      listWait,
    };
    const created = createLayoutSyncLoop({
      resume: held?.memory,
      published: publishedFor(workspaceId, wireKey ?? ""),
      onDocument: (doc) => {
        notePublished(workspaceId, wireKey ?? "", doc);
        noteLayoutRead(documentId);
        knownEpoch = daemonEpoch;
        // A document the layout already equals changes nothing else that is saved.
        if (doc.revision !== (saved?.revision ?? 0) || doc.startId !== saved?.startId || JSON.stringify(doc.tabs) !== JSON.stringify(saved?.tabs ?? [])) requestLayoutSave(workspaceId);
        saved = doc;
      },
      onPut: () => {
        if (hasLeft) takeLateAnswer(documentId, running);
        requestLayoutSave(workspaceId);
      },
      start,
      transport,
      isPaired,
      ownerSessions,
      // An SSH target records the end of its pane, which no list of the local daemon shows.
      hasEnded: (backendSessionId) => !isPaired && Object.values(sessionsNow()).some((session) =>
        session.lifecycle === "exited" && session.continuity?.reason === OWNER_ENDED_REASON && !session.continuity.mayReturn
        && localPaneSessionId(session) === backendSessionId),
      // Only an SSH machine itself records the end of its session.
      isOver: async (backendSessionId) => {
        if (isPaired || isLocal) return false;
        const answer = askAboutLastSession(backendSessionId);
        if (!(await settledWithin(answer, PANE_QUESTION_WAIT_MS))) return false;
        return ["ended", "expired", "legacyLost"].includes((await answer).kind);
      },
      ...(isPaired ? { canSeed } : {}),
      placesTabless: () => wireKey !== undefined && (isPaired ? canSeed() === true : isLocal),
      readLocal: () => {
        const state = scope.isCurrent() ? scope.getState() : null;
        const layout = state && layoutIn(state);
        if (!layout) return null;
        readLayout = layout;
        if (owesSave) requestLayoutSave(workspaceId);
        owesSave = false;
        return readShared(layout, state.sessions);
      },
      applyRemote,
      onPublished: (doc) => {
        order = doc.tabs.map((tab) => tab.id);
        follow.published(doc);
      },
      onError: (error) => {
        if (!hasLeft) {
          if (opened?.isAwaitingRead() === false) noteLayoutRead(documentId);
          scope.onError?.(error);
        }
      },
      debounceMs,
      ownerEpoch: () => listedEpoch,
      listWait,
      isSameOwner: async () => {
        listedEpoch = await ownerEpochNow().catch(() => null);
        daemonEpoch = listedEpoch;
        return listedEpoch !== null && listedEpoch === knownEpoch;
      },
      ...(parked ? {
        isEvicted: async () => {
          listedEpoch = await parked.ownerEpoch(true);
          return listedEpoch === null ? parked.wasGivenBack() : listedEpoch === knownEpoch;
        },
      } : {}),
    });
    opened = created;
    loop = created;
    const leave = runDocumentLoop(documentId, worktreePath, running);
    const state = scope.getState();
    lastLayout = (state && layoutIn(state)) ?? null;
    snapshot = JSON.stringify(state && read(state));
    recordPublishedIds(state?.sessions ?? {}, lastIds);
    return {
      loop: created,
      leave: () => {
        hasLeft = true;
        created.stop();
        leave();
      },
    };
  };

  return { read, recall, unshown: () => unshown, takeEdit, openLoop };
}
