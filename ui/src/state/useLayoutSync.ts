import { useCallback, useEffect, useMemo, useRef, useSyncExternalStore } from "react";

import { createPairedDaemonProjectAdapter, type PairedDaemonProjectAdapter } from "../lib/pairedDaemonProject";
import { isAgentReplacement } from "../lib/agentResume";
import { extractBrowserErrorCode, navigateBrowser } from "../lib/browserTauri";
import { withUnavailableProjects } from "../lib/effectiveProjects";
import { releaseFilePreview } from "../lib/filePreviewTabRegistry";
import { mapLimit } from "../lib/mapLimit";
import { isPaneEnded, NO_RECORD_REASON, onPaneContinuityGained, OWNER_ENDED_REASON, paneContinuitySupport, recordedEnd } from "../lib/paneContinuity";
import { localPaneSessionId } from "../lib/localPaneRebind";
import { followOwnerSession, movedToOwnerSession, ownerPaneState, ownerSessionIdOf, readListedPane, settleLostPairedPane } from "../lib/pairedPaneRebind";
import { owningBackendSessionId, pairedSessionOwnersVersion, subscribePairedSessionOwners } from "../lib/pairedSessionOwners";
import { isPairedProxySessionId, isPairedWorkspaceId, isPendingSshSessionId } from "../lib/remoteProject";
import { shellReplacementsSettled } from "../lib/shellReplacement";
import { askAboutLastSession } from "../lib/sshRecovery";
import { describeTerminal, layoutGet, layoutPut, listTerminalInventory, onLocalPanesChanged, onPairedHostPanesChanged, pairedTerminalReattach, toIpcError } from "../lib/tauri";
import type { AgentProviderSession, PaneContinuity, RegisteredProject, TerminalSession } from "../lib/types";
import { isSameWorktreePath } from "../components/sidebar/sidebarSupervisor";
import {
  applySharedLayout,
  canShowSharedTab,
  deepEqualJson,
  createLayoutSyncLoop,
  createLeafSessionResolver,
  forEachSharedLeaf,
  inDocumentOrder,
  isHeldPane,
  mergeLayouts,
  ownerLayoutSessions,
  leafAgentIdentity,
  sessionsShownAt,
  settledWithin,
  takenUp,
  toSharedLayout,
  unshownSharedTabs,
  withoutLost,
  withUnshownTabs,
  wireWorktreeKey,
  worktreeLayoutKey,
  type LayoutSyncTransport,
  type OwnerSessionList,
  type SharedLayout,
  type SharedLeaf,
  type SharedTab,
  type UnshownSharedTab,
  notePublished,
  publishedFor,
} from "./layoutSync";
import {
  forgetWorkspace,
  getLayoutMemory,
  getLayoutStart,
  layoutDocumentAt,
  requestLayoutSave,
  runDocumentLoop,
  setLayoutStart,
  takeLateAnswer,
  updateLayoutMemory,
  type DocumentLoop,
  type LayoutMemory,
} from "./layoutMemories";
import { remoteHostStore } from "./remoteHostStore";
import { createStandaloneFollow } from "./standaloneFollow";
import { isWorkspaceUnread } from "./workspaceRestore";
import { followLocalPanes, type WorkspaceAction, type WorkspaceState } from "./workspaceStore";

/**
 * Frontend session minted for a remote leaf this window has never shown. It carries only the
 * host backend identity, so the ordinary attach/retry admission adopts it - the pane is never
 * created by the sync path and no host PTY is ever spawned from it.
 */
const LAYOUT_SYNC_SESSION_PREFIX = "layout-sync:";

export function layoutSyncSessionId(backendSessionId: string): string {
  return `${LAYOUT_SYNC_SESSION_PREFIX}${backendSessionId}`;
}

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

export function layoutSyncHostTransport(workspaceId: string, worktreeKey?: string): LayoutSyncTransport {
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
    put: async (baseRevision, tabs) => {
      const result = await layoutPut(workspaceId, baseRevision, tabs, worktreeKey);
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
    put: (baseRevision, tabs) => adapter.layoutPut(remoteWorkspaceId, baseRevision, tabs, worktreeKey),
  };
}

/**
 * The paired adapter, pinned to the pairing generation this render saw. A new adapter means a
 * new generation, and the loop must restart because every operation is gated on it.
 */
export function usePairedLayoutAdapter(project: RegisteredProject): PairedDaemonProjectAdapter | null {
  const hosts = useSyncExternalStore(remoteHostStore.subscribe, () => remoteHostStore.getState().hosts);
  const target = project.target?.kind === "pairedDaemon" ? project.target : null;
  const hostId = target?.hostId;
  const generation = hostId ? hosts[hostId]?.generation : undefined;
  return useMemo(
    () => (hostId && generation ? createPairedDaemonProjectAdapter({ hostId, generation }) : null),
    [hostId, generation],
  );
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

export type UseLayoutSyncOptions = {
  project: RegisteredProject;
  /**
   * Every registered project; what is remembered about one that left the list is dropped, unless a
   * placeholder stands for it. Omitted while the list is not complete.
   */
  projects?: readonly RegisteredProject[];
  state: WorkspaceState;
  /**
   * The live state, for a caller whose `state` is a structure snapshot with stale activity
   * fields: a restore built on that snapshot would roll the activity back.
   */
  getState?: () => WorkspaceState;
  dispatch: (action: WorkspaceAction) => void;
  /** Registration and restore must have completed: sync starts from the first real layout. */
  enabled: boolean;
  adapter?: PairedDaemonProjectAdapter | null;
  onError?: (error: unknown) => void;
  debounceMs?: number;
};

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

/**
 * Keeps one workspace's layout document in sync: the host publishes its layout after a local
 * change and long-polls for clients; a paired client long-polls and publishes the same way.
 * A document only reshapes the local view: a pane that disappears is detached here, and its
 * session record survives so the host PTY is never closed by a remote change.
 */
export function useLayoutSync({
  project,
  projects,
  state,
  getState,
  dispatch,
  enabled,
  adapter,
  onError,
  debounceMs = 300,
}: UseLayoutSyncOptions): void {
  const renderedStateRef = useRef(state);
  renderedStateRef.current = state;
  const getStateRef = useRef(getState);
  getStateRef.current = getState;
  const stateRef = useMemo(() => ({
    get current(): WorkspaceState {
      return getStateRef.current?.() ?? renderedStateRef.current;
    },
  }), []);
  const dispatchRef = useRef(dispatch);
  dispatchRef.current = dispatch;
  const errorRef = useRef(onError);
  errorRef.current = onError;
  const snapshotRef = useRef<string>("");
  const followRef = useRef(createStandaloneFollow());
  // Standalone tabs of the applied document that this window cannot show, published back with it.
  const unshownRef = useRef<UnshownSharedTab[]>([]);
  // The tab order of the document last applied or accepted; this window's groups are read against it.
  const orderRef = useRef<string[]>([]);
  const prevLayoutRef = useRef<WorkspaceState["layout"] | null>(null);
  const prevIdsRef = useRef<Map<string, string>>(new Map());
  const loopRef = useRef<ReturnType<typeof createLayoutSyncLoop> | null>(null);
  const shownStartRef = useRef<string | null>(null);
  // What the stored memory of a document without a loop was last compared with.
  const comparedRef = useRef<(Pick<WorkspaceState, "layout" | "sessions"> & { documentKey: string }) | null>(null);
  // The layout the running loop knows; one saved before the loop read it is saved once more after.
  const readLayoutRef = useRef<WorkspaceState["layout"] | null>(null);

  const paired = project.target?.kind === "pairedDaemon" ? project : null;
  const isPaired = paired !== null;
  const remoteWorkspaceId = paired?.remoteWorkspaceId;
  const workspaceId = project.workspaceId;
  // The document is scoped to one worktree: a managed worktree travels as its identity slug,
  // the main checkout as `main`, an unmanaged external one as a digest. A raw path never does.
  const activeWorktree = state.worktrees.find((worktree) => isSameWorktreePath(worktree.path, state.activeWorktreePath ?? ""));
  // Worktree rows hydrate after the first layout poll, so on a fresh window the active path is
  // often the only identity available. Without it the key degrades to undefined - the
  // workspace-level bucket, whose document is written by whichever window happened to start
  // first and names tabs with no pane tree, which is what blanks a restored window. The active
  // path alone is enough to derive the same bucket the hydrated row would produce.
  const worktreeRow = activeWorktree ?? (state.activeWorktreePath ? { path: state.activeWorktreePath } : undefined);
  const wireKey = wireWorktreeKey(worktreeRow, project.repoRoot);
  const localWorktreePath = state.activeWorktreePath ?? activeWorktree?.path ?? null;
  // An external worktree lies outside the repository, so its document's file paths are relative to it.
  const contentRoot = wireKey?.startsWith("ext:") && localWorktreePath ? localWorktreePath : project.repoRoot;
  const wireKeyRef = useRef<string | undefined>(wireKey);
  wireKeyRef.current = wireKey;
  // The host session behind each local proxy this window adopted. A proxy id is derived from its
  // target, so an entry stays right for as long as a pane shows it.
  const adoptedOwnersRef = useRef<Map<string, { workspaceId: string; owner: string }>>(new Map());
  const proxyOwnersVersion = useSyncExternalStore(subscribePairedSessionOwners, pairedSessionOwnersVersion);
  /**
   * The host session each pane shows, as far as this window knows it. The document always names
   * host sessions, never the local proxy ids adopted for them; a pane without one is published
   * once its owner id arrives.
   */
  const pairedHostBackends = useCallback((sessions: WorkspaceState["sessions"]) => {
    const proxyOf = (session: TerminalSession | undefined) => {
      const id = session?.backendSessionId ?? session?.lastBackendSessionId;
      return isPairedProxySessionId(id) ? id : null;
    };
    const owners = new Map([...adoptedOwnersRef.current].map(([proxy, { owner }]) => [proxy, owner] as const));
    // Two panes on one proxy show one host session, so what one of them knows names both.
    for (const session of Object.values(sessions)) {
      const proxy = proxyOf(session);
      if (proxy && session.ownerSessionId) owners.set(proxy, session.ownerSessionId);
    }
    return (frontendSessionId: string): string | null => {
      const session = sessions[frontendSessionId];
      if (session?.ownerSessionId) return session.ownerSessionId;
      const proxy = proxyOf(session);
      if (!proxy) return null;
      const owner = owners.get(proxy) ?? owningBackendSessionId(frontendSessionId, proxy);
      return owner === proxy ? null : owner;
    };
  }, []);

  /** What this window publishes for `layout`. */
  const readShared = useCallback((layout: WorkspaceState["layout"], sessions: WorkspaceState["sessions"]): SharedTab[] =>
    inDocumentOrder(
      withUnshownTabs(
        followRef.current.outgoing(
          toSharedLayout(layout, sessions, isPaired ? pairedHostBackends(sessions) : undefined, contentRoot),
        ),
        unshownRef.current,
      ),
      Object.values(layout.tabGroups ?? {}).map((group) => group.tabIds),
      orderRef.current,
      layout.activeTabId,
    ), [contentRoot, isPaired, pairedHostBackends]);

  /** Puts what `memory` says about the document beside the layout on screen. */
  const showMemory = useCallback((memory: LayoutMemory | null) => {
    orderRef.current = memory?.mine.map((tab) => tab.id) ?? [];
    unshownRef.current = memory?.unshown.filter(({ tab }) => !canShowSharedTab(tab, { workspaceRoot: contentRoot, workspaceId })) ?? [];
    followRef.current = createStandaloneFollow();
  }, [contentRoot, workspaceId]);

  const hostId = project.target?.kind === "pairedDaemon" ? project.target.hostId : null;
  const documentKey = JSON.stringify([workspaceId, hostId, remoteWorkspaceId, wireKey]);

  // By path: the document's key changes when the first listing names the worktree.
  const startKey = JSON.stringify([workspaceId, localWorktreePath]);

  // The person can edit a layout long before its project is registered, and while its machine is
  // offline. What a first loop's edits count from is kept here; where a loop ran before, also
  // before a restart, its memory is kept in step instead. Depends on neither registration nor
  // restore: the saved panes are on screen before both. An empty layout is no start, as the saved
  // one can follow it.
  useEffect(() => {
    const live = stateRef.current;
    const isReturning = shownStartRef.current !== startKey;
    shownStartRef.current = null;
    if (live.workspaceId !== undefined && live.workspaceId !== workspaceId) return;
    if (localWorktreePath !== null && live.activeWorktreePath !== localWorktreePath) return;
    const isEmpty = live.layout.tabs.length === 0;
    const start = getLayoutStart(workspaceId, localWorktreePath);
    const documentId = loopRef.current ? null : layoutDocumentAt(workspaceId, localWorktreePath);
    const held = documentId && getLayoutMemory(documentId);
    if (documentId && held) {
      setLayoutStart(workspaceId, localWorktreePath, null);
      if (isEmpty && isWorkspaceUnread(workspaceId)) return;
      const compared = comparedRef.current;
      if (compared?.documentKey !== documentKey || held.isRecalled) showMemory(held.memory);
      else if (compared.layout === live.layout && compared.sessions === live.sessions) return;
      comparedRef.current = { documentKey, layout: live.layout, sessions: live.sessions };
      updateLayoutMemory(documentId, {
        ...takenUp(held.memory, readShared(live.layout, live.sessions), held.isRecalled),
        unshown: unshownRef.current,
      });
      return;
    }
    if (start) {
      if (isReturning) {
        if (isEmpty) return;
        start.parked.push([start.last, live]);
      }
      start.last = live;
      // The saved layout was never read and comes now: what was opened and closed before is not its start.
      if (isEmpty && isWorkspaceUnread(workspaceId)) setLayoutStart(workspaceId, localWorktreePath, null);
    } else if (!isEmpty && !loopRef.current) {
      setLayoutStart(workspaceId, localWorktreePath, { first: live, last: live, parked: [] });
    }
    shownStartRef.current = startKey;
  });

  useEffect(() => {
    if (!enabled) return;
    if (isPaired && (!adapter || !remoteWorkspaceId)) return;
    const documentId = { workspaceId, worktreeKey: wireKey };
    const held = getLayoutMemory(documentId);
    // What the owner's list last said, and what it had said when it last answered for this document.
    let listedEpoch: string | null = null;
    let daemonEpoch = held?.memory.daemonEpoch ?? null;
    let isAnswered = false;
    const noteEpochs = (epochs: (string | null | undefined)[]) => {
      const [epoch, ...others] = new Set(epochs);
      listedEpoch = others.length === 0 ? epoch ?? null : null;
      // The first document is asked for before the first list.
      if (isAnswered) daemonEpoch ??= listedEpoch;
    };
    const owner = adapter && remoteWorkspaceId && isPaired
      ? pairedTransport(adapter, remoteWorkspaceId, wireKey)
      : layoutSyncHostTransport(workspaceId, wireKey);
    /** A pane that never had a session is only recognised as replaced once its new one is known. */
    const shellsOpened = async () => {
      const opening = shellReplacementsSettled(Object.keys(stateRef.current.sessions));
      if (opening) await settledWithin(opening, SHELL_REPLACEMENT_WAIT_MS);
    };
    const transport: LayoutSyncTransport = {
      get: async (afterRevision) => {
        const doc = await owner.get(afterRevision);
        if (doc && doc.revision > 0) {
          daemonEpoch = listedEpoch;
          isAnswered = true;
        }
        if (doc && afterRevision === null) await shellsOpened();
        return doc;
      },
      put: async (baseRevision, tabs) => {
        const result = await owner.put(baseRevision, tabs);
        daemonEpoch = listedEpoch;
        isAnswered = true;
        // Another edit was sent meanwhile: this answer is the first document then.
        if (result.conflict && baseRevision === 0) await shellsOpened();
        return result;
      },
    };
    showMemory(held?.memory ?? null);
    comparedRef.current = null;
    // Every async continuation below runs after this effect may have been torn down by a
    // workspace switch, a worktree switch or unmount; none of them may dispatch then.
    let cancelled = false;
    const stillCurrent = (): boolean => {
      if (cancelled) return false;
      const live = stateRef.current;
      if (live.workspaceId !== undefined && live.workspaceId !== workspaceId) return false;
      // The store switches worktrees before this hook renders again.
      if (localWorktreePath !== null && live.activeWorktreePath !== localWorktreePath) return false;
      return wireKeyRef.current === wireKey;
    };

    /**
     * Fills in the host-side identity of panes that appeared from a document. The layout only
     * carries the backend session id, while attaching needs the daemon epoch and the working
     * directory, and both live on the host's session list.
     *
     * `synced` is the state the minting restore dispatched. React may not have committed it yet
     * when the host answers, so `stateRef.current` can still be one state behind and know nothing
     * about these sessions. Enrichment then builds on that dispatched state, so it patches the
     * records the layout actually references and never rewrites the pre-sync layout.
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
      const currentBase = (): WorkspaceState => {
        const live = stateRef.current;
        const committed = [...minted.keys()].every((id) => live.sessions[id] !== undefined);
        return committed
          ? live
          : { ...live, layout: synced.layout, sessions: { ...synced.sessions, ...live.sessions }, worktreeLayouts: synced.worktreeLayouts };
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
          if (!stillCurrent()) return;
          const base = currentBase();
          const patched: Record<string, TerminalSession> = {};
          for (const { id, mintedBackend, described } of results) {
            if (!described) continue;
            const session = base.sessions[id] ?? minted.get(id);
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
          dispatchRef.current({
            type: "RESTORE_WORKSPACE",
            state: { ...base, sessions: { ...base.sessions, ...patched } },
          });
        }).catch((error) => {
          if (cancelled) return;
          errorRef.current?.(error);
        });
        return;
      }
      void adapter.sessions(remoteWorkspaceId).then(async (listed) => {
        if (cancelled) return;
        const rows = new Map(listed.sessions.map((row) => [row.target.sessionId, row]));
        const context = {
          getState: () => (stillCurrent() ? currentBase() : null),
          dispatch: (_workspaceId: string, action: WorkspaceAction) => dispatchRef.current(action),
        };
        // Panes the document moved to another host session keep their frontend session. None waits
        // for another's answer.
        for (const [sessionId, hostSessionId] of moved) {
          if (!stillCurrent()) return;
          const row = rows.get(hostSessionId);
          const session = currentBase().sessions[sessionId];
          if (!session) continue;
          if (row?.running) {
            void followOwnerSession(
              context,
              adapter,
              workspaceId,
              { sessionId, backendSessionId: session.backendSessionId },
              row,
            ).catch((error) => errorRef.current?.(error));
          } else if (session.backendSessionId) {
            void readListedPane(context, adapter, project, { sessionId, backendSessionId: session.backendSessionId,
              owner: row?.target ?? { sessionId: hostSessionId, daemonEpoch: null } }, listed)
              .catch((error) => errorRef.current?.(error));
          }
        }
        if (cancelled || minted.size === 0) return;
        const initial = currentBase();
        const boundBackends = new Set(
          Object.values(initial.sessions).flatMap((session) => (session.backendSessionId ? [session.backendSessionId] : [])),
        );
        const unlisted: Array<{ sessionId: string; backendSessionId: string }> = [];
        const picks: Array<{ id: string; mintedBackend: string | null | undefined; row: (typeof listed.sessions)[number]; rebound: boolean }> = [];
        for (const [id, mintedSession] of minted) {
          const session = initial.sessions[id] ?? mintedSession;
          // Only the minted shape is enriched: a pane that already moved on keeps its state.
          if (session.backendSessionId !== mintedSession.backendSessionId) continue;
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
        if (hostId && paneContinuitySupport(hostId) === true) {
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
            if (!pick.row.running) return null;
            const sessionId = await pairedTerminalReattach({ ...adapter.context, target: pick.row.target });
            const details = await describeTerminal(sessionId).catch(() => null);
            return { sessionId, incarnation: details?.incarnation ?? null };
          }),
        );
        if (!stillCurrent()) return;
        const base = currentBase();
        const patched: Record<string, TerminalSession> = {};
        picks.forEach((pick, index) => {
          const session = base.sessions[pick.id] ?? minted.get(pick.id);
          if (!session || session.backendSessionId !== pick.mintedBackend) return;
          const adoption = adoptions[index];
          if (adoption.status === "rejected") errorRef.current?.(adoption.reason);
          const hostSessionId = pick.row.target.sessionId;
          const proxy = adoption.status === "fulfilled" ? adoption.value : null;
          const proxySessionId = proxy?.sessionId ?? null;
          if (proxySessionId) adoptedOwnersRef.current.set(proxySessionId, { workspaceId, owner: hostSessionId });
          const backendSessionId = proxySessionId ?? (pick.rebound ? hostSessionId : null);
          const row = pick.row;
          const isEnded = !row.running && isPaneEnded(row.continuity);
          const epoch = /^(0|[1-9][0-9]*)$/.test(row.target.daemonEpoch) ? row.target.daemonEpoch : null;
          const providerSession = row.providerSession ?? session.providerSession ?? row.launchProviderSession;
          // The store keeps a pane's binding through a restore, so the new one is dispatched by itself.
          if (backendSessionId && backendSessionId !== session.backendSessionId) {
            dispatchRef.current({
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
        dispatchRef.current({
          type: "RESTORE_WORKSPACE",
          state: { ...base, sessions: { ...base.sessions, ...patched } },
        });
        // A row without a process may not say why: the owner is asked, and the answer shown.
        for (const { id, row } of picks) {
          const backendSessionId = patched[id]?.backendSessionId;
          if (row.running || !backendSessionId) continue;
          void readListedPane(context, adapter, project, { sessionId: id, backendSessionId }, listed)
            .catch((error) => errorRef.current?.(error));
        }
      }).catch((error) => {
        if (cancelled) return;
        errorRef.current?.(error);
      });
    };

    const isLocal = !project.target || project.target.kind === "local";
    /** Whether a leaf names another local session than the one its pane shows. */
    const renamesLocalLeaf = (doc: SharedLayout): boolean => {
      const { layout, sessions } = stateRef.current;
      return [...sessionsShownAt(layout, doc)].some(([leaf, sessionId]) => {
        const current = sessions[sessionId] ? localPaneSessionId(sessions[sessionId]) : null;
        return Boolean(current && leaf.backendSessionId && leaf.backendSessionId !== current);
      });
    };
    const localTabs = () => readShared(stateRef.current.layout, stateRef.current.sessions);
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
      if (!stillCurrent()) return;
      for (const [sessionId, session] of Object.entries(stateRef.current.sessions)) {
        if (!gone.has(localPaneSessionId(session) ?? "") || session.lifecycle === "exited"
          || session.agentType || session.providerSession) continue;
        dispatchRef.current({
          type: "PANE_CONTINUITY", sessionId, backendSessionId: session.backendSessionId,
          continuity, reconnecting: false, ended: true,
        });
      }
    };
    const ownerSessions = async (asked: ReadonlySet<string>): Promise<OwnerSessionList | null> => {
      const started = Date.now();
      if (!isPaired) {
        const listed = await listTerminalInventory();
        noteEpochs(listed.filter((row) => row.running !== false && !isPairedProxySessionId(row.sessionId)).map((row) => row.daemonEpoch));
        const worktrees = stateRef.current.worktrees.map((worktree) => worktree.path);
        const rows = ownerLayoutSessions(listed.map((row) => ({
          target: { sessionId: row.sessionId }, cwd: row.worktreePath ?? "", running: row.running !== false,
          continuity: row.continuity ?? undefined,
        })), wireKey ?? "", project.repoRoot, localWorktreePath, worktrees);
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
      const worktrees = stateRef.current.worktrees.map((worktree) => worktree.path);
      const rows = ownerLayoutSessions(listed.sessions, wireKey ?? "", project.repoRoot, localWorktreePath, worktrees)
        .map((row, index) => ({
          ...row,
          awaitsTab: listed.sessions[index].continuity?.awaitsTabIn === remoteWorkspaceId,
          unclaimed: listed.sessions[index].continuity?.unclaimed,
        }));
      return judgeMissing(rows, listed.completeness === "complete", asked, started, (id) =>
        missingPairedPane(adapter, id, listed.sessions.find((row) => row.target.sessionId === id)?.target.daemonEpoch));
    };
    let received = 0;
    // The local tabs when the oldest still-waiting document arrived.
    let waitingSince: SharedTab[] | null = null;
    const followLocalPanesBounded = () => new Promise<void>((resolve) => {
      const timer = setTimeout(resolve, LOCAL_PANE_FOLLOW_TIMEOUT_MS);
      void followLocalPanes()
        .catch((error: unknown) => errorRef.current?.(error))
        .finally(() => {
          clearTimeout(timer);
          resolve();
        });
    });
    /** Shows `doc` and answers what this window reads back for it. */
    const applyRemote = (doc: SharedLayout): SharedTab[] | undefined | Promise<SharedTab[] | undefined> => {
      const turn = ++received;
      if (cancelled || !isLocal || !renamesLocalLeaf(doc)) {
        waitingSince = null;
        return applyDocument(doc);
      }
      const before = waitingSince ??= localTabs();
      // The daemon's document can arrive before this window followed a restore: move the panes
      // first, or the new id would replace each with a fresh detached session.
      return followLocalPanesBounded().then(() => {
        if (turn !== received || !stillCurrent()) return undefined;
        waitingSince = null;
        // Edits made while the document waited go on top of it.
        const now = localTabs();
        const { view } = mergeLayouts({ base: before, seen: before, mine: now, theirs: doc.tabs });
        let shown: SharedTab[] | undefined = now;
        if (deepEqualJson(view, now)) snapshotRef.current = JSON.stringify(now);
        else shown = applyDocument({ ...doc, tabs: view });
        if (deepEqualJson(view, doc.tabs)) return shown;
        // The loop already holds this document's revision, so the edits publish on top of it.
        loopRef.current?.localChanged();
        return doc.tabs;
      });
    };

    const applyDocument = (doc: SharedLayout): SharedTab[] | undefined => {
      if (!stillCurrent()) return undefined;
      const current = stateRef.current;
      const minted = new Map<string, TerminalSession>();
      const hostBackendOf = pairedHostBackends(current.sessions);
      // A leaf names the host session, so a pane is found by it even while its session does not record it.
      const named = !isPaired ? current.sessions : Object.fromEntries(Object.entries(current.sessions)
        .map(([id, session]) => [id, { ...session, ownerSessionId: hostBackendOf(id) ?? undefined }]));
      const resolveLeaf = createLeafSessionResolver(named, current.layout, doc, (backendSessionId, leaf) => {
        const session = detachedSession(workspaceId, backendSessionId, localWorktreePath, leaf);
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
        ? sessionsShownAt(current.layout, doc)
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
      const follow = followRef.current.incoming(
        doc,
        doc.tabs.some((tab) => tab.content) ? readShared(current.layout, current.sessions) : [],
      );
      const { layout } = applySharedLayout(current.layout, doc, resolveSession, {
        workspaceRoot: contentRoot,
        workspaceId,
        follow,
      });
      unshownRef.current = unshownSharedTabs(doc, layout);
      orderRef.current = doc.tabs.map((tab) => tab.id);
      const sessions = { ...current.sessions, ...Object.fromEntries(minted) };
      for (const [id, ownerSessionId] of moved) sessions[id] = movedToOwnerSession(sessions[id], ownerSessionId);
      // The document is bucketed per worktree, so the parked copy of this worktree keeps the
      // synced layout too: switching away and back must not fall back to a stale tab set.
      const worktreeLayouts = localWorktreePath
        ? { ...(current.worktreeLayouts ?? {}), [worktreeLayoutKey(current.worktreeLayouts, localWorktreePath)]: layout }
        : current.worktreeLayouts;
      // The baseline is what this layout publishes, so applying a document can never replay as
      // a local change (a server-side ratio clamp included) and echo straight back out.
      const shownTabs = readShared(layout, sessions);
      const applied = JSON.stringify(shownTabs);
      const unchanged = applied === snapshotRef.current && current.layout === prevLayoutRef.current;
      snapshotRef.current = applied;
      // A document that already matches the local layout is not a change: dispatching it would
      // replace every tab object on each poll.
      if (unchanged && minted.size === 0 && moved.size === 0) return shownTabs;
      const next: WorkspaceState = { ...current, layout, sessions, worktreeLayouts };
      prevLayoutRef.current = layout;
      recordPublishedIds(sessions, prevIdsRef.current);
      // Reads before the next render must see what is now shown.
      renderedStateRef.current = next;
      dispatchRef.current({ type: "RESTORE_WORKSPACE", state: next });
      showFollowed(current.layout, layout, follow);
      enrichDetached(minted, next, moved);
      return shownTabs;
    };

    /** Brings the live objects of followed tabs to what their tab now names. */
    const showFollowed = (before: WorkspaceState["layout"], after: WorkspaceState["layout"], follow: Set<string>) => {
      for (const tab of after.tabs) {
        if (!follow.has(tab.id)) continue;
        const previous = before.tabs.find((candidate) => candidate.id === tab.id);
        if (tab.kind === "browser" && previous?.kind === "browser" && previous.url !== tab.url) {
          // No session yet (BROWSER_NOT_FOUND): it opens at the tab's URL when first shown.
          void navigateBrowser(tab.browserId, tab.url)?.catch((error: unknown) => {
            if (extractBrowserErrorCode(error) !== "BROWSER_NOT_FOUND") errorRef.current?.(error);
          });
        }
        // The pane reopens the preview for the new path once the old one is gone.
        if (tab.kind === "file" && previous?.kind === "file" && previous.path !== tab.path) {
          void releaseFilePreview(tab.previewId).catch((error: unknown) => errorRef.current?.(error));
        }
      }
    };

    const start = getLayoutStart(workspaceId, localWorktreePath);
    setLayoutStart(workspaceId, localWorktreePath, null);
    const now = stateRef.current;
    const isEdited = start && (start.first.layout !== now.layout || start.first.sessions !== now.sessions);
    // It came back without any tab.
    if (start && shownStartRef.current !== startKey) start.parked.push([start.last, now]);
    const shared = ({ layout, sessions }: WorkspaceState) => readShared(layout, sessions);
    let owesSave = false;
    let leftUnshown: UnshownSharedTab[] | null = null;
    const running: DocumentLoop = {
      memory: () => ({ ...loop.memory(), unshown: leftUnshown ?? unshownRef.current, daemonEpoch }),
      localChanged: () => loop.localChanged(),
      onSave: (saved) => {
        owesSave ||= saved.activeWorktreePath === localWorktreePath && saved.layout !== readLayoutRef.current;
      },
    };
    const loop = createLayoutSyncLoop({
      resume: held?.memory,
      published: publishedFor(workspaceId, wireKey ?? ""),
      onDocument: (doc) => notePublished(workspaceId, wireKey ?? "", doc),
      onPut: () => {
        if (cancelled) takeLateAnswer(documentId, running);
        requestLayoutSave(workspaceId);
      },
      start: held ? (held.isRecalled && stillCurrent() ? shared(now) : undefined) : isEdited
        ? start.parked.reduce((tabs, [before, after]) => withoutLost(tabs, shared(before), shared(after)), shared(start.first))
        : undefined,
      transport,
      isPaired,
      ownerSessions,
      // An SSH target records the end of its pane, which no list of the local daemon shows.
      hasEnded: (backendSessionId) => !isPaired && Object.values(stateRef.current.sessions).some((session) =>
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
        if (!stillCurrent()) return null;
        readLayoutRef.current = stateRef.current.layout;
        if (owesSave) requestLayoutSave(workspaceId);
        owesSave = false;
        return localTabs();
      },
      applyRemote,
      onPublished: (doc) => {
        orderRef.current = doc.tabs.map((tab) => tab.id);
        followRef.current.published(doc);
      },
      onError: (error) => {
        if (!cancelled) errorRef.current?.(error);
      },
      debounceMs,
    });
    loopRef.current = loop;
    const leave = runDocumentLoop(documentId, localWorktreePath, running);
    snapshotRef.current = JSON.stringify(readShared(stateRef.current.layout, stateRef.current.sessions));
    prevLayoutRef.current = stateRef.current.layout;
    recordPublishedIds(stateRef.current.sessions, prevIdsRef.current);
    void loop.start();
    // The owner may take its first document from here now, which no newer revision announces.
    const stopWatchingSupport = onPaneContinuityGained((gained) => {
      if (!isPaired || gained !== hostId) return;
      loop.localChanged();
      loop.panesChanged();
    });
    // A pane opened by a phone, a tool or another desktop is in no document yet.
    let stopWatchingPanes: (() => void) | null = null;
    const watchPanes = async () => {
      if (isPaired) return onPairedHostPanesChanged((changed) => { if (changed === hostId) loop.panesChanged(); });
      return isLocal ? onLocalPanesChanged(() => loop.panesChanged()) : null;
    };
    void watchPanes().then((unlisten) => {
      if (cancelled) unlisten?.();
      else stopWatchingPanes = unlisten;
    }).catch((error: unknown) => console.warn("Pane changes are not observed", error));
    return () => {
      cancelled = true;
      stopWatchingSupport();
      stopWatchingPanes?.();
      loopRef.current = null;
      prevLayoutRef.current = null;
      prevIdsRef.current.clear();
      loop.stop();
      leftUnshown = unshownRef.current;
      leave();
    };
  }, [adapter, debounceMs, enabled, isPaired, pairedHostBackends, readShared, showMemory, project.repoRoot, contentRoot, documentKey, startKey, hostId, remoteWorkspaceId, wireKey, workspaceId, localWorktreePath]);

  // Runs after the cleanup above, so the memory of a project removed while shown goes too. One that
  // was never listed keeps its saved memory: it can enter the list later, with its saved layout.
  const knownProjectsRef = useRef<readonly RegisteredProject[]>([]);
  useEffect(() => {
    if (!projects) return;
    const known = withUnavailableProjects(knownProjectsRef.current, projects);
    const isKnown = (id: string) => known.some((item) => item.workspaceId === id);
    for (const { workspaceId: before } of knownProjectsRef.current) if (!isKnown(before)) forgetWorkspace(before);
    knownProjectsRef.current = known;
    for (const [proxy, { workspaceId: adoptedIn }] of adoptedOwnersRef.current) {
      if (!isKnown(adoptedIn)) adoptedOwnersRef.current.delete(proxy);
    }
  }, [projects, workspaceId]);

  // An adopted proxy is forgotten once the last session that showed it is gone. One that no session
  // has shown yet is still on its way into the store.
  const shownProxiesRef = useRef<{ workspaceId: string; proxies: ReadonlySet<string> } | null>(null);
  useEffect(() => {
    if (state.workspaceId !== undefined && state.workspaceId !== workspaceId) return;
    const proxies = new Set(Object.values(state.sessions)
      .flatMap((session) => [session.backendSessionId, session.lastBackendSessionId])
      .filter((id): id is string => isPairedProxySessionId(id)));
    const before = shownProxiesRef.current;
    shownProxiesRef.current = { workspaceId, proxies };
    if (before?.workspaceId !== workspaceId) return;
    for (const proxy of before.proxies) {
      if (!proxies.has(proxy)) adoptedOwnersRef.current.delete(proxy);
    }
  }, [state.sessions, state.workspaceId, workspaceId]);

  const seenOwnersVersionRef = useRef(proxyOwnersVersion);
  useEffect(() => {
    const loop = loopRef.current;
    if (!loop) return;
    if (
      seenOwnersVersionRef.current === proxyOwnersVersion &&
      state.layout === prevLayoutRef.current &&
      publishedIdsMatch(state.sessions, prevIdsRef.current)
    ) {
      return;
    }
    seenOwnersVersionRef.current = proxyOwnersVersion;
    prevLayoutRef.current = state.layout;
    recordPublishedIds(state.sessions, prevIdsRef.current);
    const key = JSON.stringify(readShared(state.layout, state.sessions));
    if (key === snapshotRef.current) {
      readLayoutRef.current = state.layout;
      return;
    }
    snapshotRef.current = key;
    loop.localChanged();
  }, [state.layout, state.sessions, readShared, proxyOwnersVersion]);
}
