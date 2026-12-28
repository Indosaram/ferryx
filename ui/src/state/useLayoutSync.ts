import { useCallback, useEffect, useMemo, useRef, useSyncExternalStore } from "react";

import {
  createPairedDaemonProjectAdapter,
  type PairedDaemonProjectAdapter,
} from "../lib/pairedDaemonProject";
import { extractBrowserErrorCode, navigateBrowser } from "../lib/browserTauri";
import { releaseFilePreview } from "../lib/filePreviewTabRegistry";
import { isPaneEnded, paneContinuitySupport } from "../lib/paneContinuity";
import { localPaneSessionId } from "../lib/localPaneRebind";
import { followOwnerSession, ownerSessionIdOf } from "../lib/pairedPaneRebind";
import { isPairedProxySessionId } from "../lib/remoteProject";
import { layoutGet, layoutPut, pairedTerminalReattach } from "../lib/tauri";
import type { AgentProviderSession, RegisteredProject, TerminalSession } from "../lib/types";
import { isSameWorktreePath } from "../components/sidebar/sidebarSupervisor";
import {
  applySharedLayout,
  canonicalJson,
  createLayoutSyncLoop,
  createLeafSessionResolver,
  firstSharedTabs,
  forEachSharedLeaf,
  isHeldPane,
  mergeSharedTabs,
  ownerLayoutSessions,
  leafAgentIdentity,
  toSharedLayout,
  unshownSharedTabs,
  withUnshownTabs,
  wireWorktreeKey,
  worktreeLayoutKey,
  type LayoutSyncTransport,
  type SharedLayout,
  type SharedLeaf,
  type SharedTab,
  type UnshownSharedTab,
} from "./layoutSync";
import { remoteHostStore } from "./remoteHostStore";
import { createStandaloneFollow } from "./standaloneFollow";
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
 * a pane that says so.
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
  };
}

function pendingLeafIds(tabs: SharedTab[]): string[] {
  const ids: string[] = [];
  const visit = (pane: SharedTab["paneTree"]): void => {
    if (!pane) return;
    if (pane.type === "split") {
      visit(pane.first);
      visit(pane.second);
    } else if (pane.backendSessionId.startsWith("ssh-pending:")) {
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

export type UseLayoutSyncOptions = {
  project: RegisteredProject;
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

function backendIdsMatch(
  sessions: WorkspaceState["sessions"],
  prev: ReadonlyMap<string, string | null>,
): boolean {
  let count = 0;
  for (const id in sessions) {
    if (!Object.prototype.hasOwnProperty.call(sessions, id)) continue;
    count += 1;
    if (!prev.has(id) || prev.get(id) !== (sessions[id]?.backendSessionId ?? null)) {
      return false;
    }
  }
  return count === prev.size;
}

function recordBackendIds(
  sessions: WorkspaceState["sessions"],
  target: Map<string, string | null>,
): void {
  target.clear();
  for (const id in sessions) {
    if (!Object.prototype.hasOwnProperty.call(sessions, id)) continue;
    target.set(id, sessions[id]?.backendSessionId ?? null);
  }
}

/**
 * Keeps one workspace's layout document in sync: the host publishes its layout after a local
 * change and long-polls for clients; a paired client long-polls and publishes the same way.
 * A document only reshapes the local view: a pane that disappears is detached here, and its
 * session record survives so the host PTY is never closed by a remote change.
 */
export function useLayoutSync({
  project,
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
  const prevLayoutRef = useRef<WorkspaceState["layout"] | null>(null);
  const prevBackendIdsRef = useRef<Map<string, string | null>>(new Map());
  const loopRef = useRef<ReturnType<typeof createLayoutSyncLoop> | null>(null);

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
  // Host session ids of panes adopted through a local paired proxy, keyed by frontend id.
  const adoptedHostIdsRef = useRef<Map<string, string>>(new Map());
  // The document always names host sessions, never the local proxy ids adopted for them. A
  // minted pane's frontend id carries its host id, so this also holds across a remount.
  const pairedHostBackends = useCallback(
    (sessions: WorkspaceState["sessions"]) =>
      (frontendSessionId: string): string | null => {
        const followed = sessions[frontendSessionId]?.ownerSessionId;
        if (followed) return followed;
        const adopted = adoptedHostIdsRef.current.get(frontendSessionId);
        if (adopted) return adopted;
        const backend = sessions[frontendSessionId]?.backendSessionId;
        return frontendSessionId.startsWith(LAYOUT_SYNC_SESSION_PREFIX) && isPairedProxySessionId(backend)
          ? frontendSessionId.slice(LAYOUT_SYNC_SESSION_PREFIX.length)
          : null;
      },
    [],
  );

  useEffect(() => {
    if (!enabled) return;
    if (isPaired && (!adapter || !remoteWorkspaceId)) return;
    const transport = adapter && remoteWorkspaceId && isPaired
      ? pairedTransport(adapter, remoteWorkspaceId, wireKey)
      : layoutSyncHostTransport(workspaceId, wireKey);
    const readShared = (layout: WorkspaceState["layout"], sessions: WorkspaceState["sessions"]): SharedTab[] =>
      withUnshownTabs(
        followRef.current.outgoing(
          toSharedLayout(layout, sessions, isPaired ? pairedHostBackends(sessions) : undefined, contentRoot),
        ),
        unshownRef.current,
      );
    unshownRef.current = [];
    followRef.current = createStandaloneFollow();
    // Every async continuation below runs after this effect may have been torn down by a
    // workspace switch, a worktree switch or unmount; none of them may dispatch then.
    let cancelled = false;
    const stillCurrent = (): boolean => {
      if (cancelled) return false;
      if (stateRef.current.workspaceId !== undefined && stateRef.current.workspaceId !== workspaceId) return false;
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
      if (!adapter || !remoteWorkspaceId || (minted.size === 0 && moved.size === 0)) return;
      // Builds on the dispatched state until React has committed it (see above).
      const currentBase = (): WorkspaceState => {
        const live = stateRef.current;
        const committed = [...minted.keys()].every((id) => live.sessions[id] !== undefined);
        return committed
          ? live
          : { ...live, layout: synced.layout, sessions: { ...synced.sessions, ...live.sessions }, worktreeLayouts: synced.worktreeLayouts };
      };
      void adapter.sessions(remoteWorkspaceId).then(async (listed) => {
        if (cancelled) return;
        const rows = new Map(listed.sessions.map((row) => [row.target.sessionId, row]));
        // Panes the document moved to another host session keep their frontend session.
        for (const [sessionId, hostSessionId] of moved) {
          if (!stillCurrent()) return;
          const row = rows.get(hostSessionId);
          const session = currentBase().sessions[sessionId];
          if (!row || !session) continue;
          if (row.running) {
            await followOwnerSession(
              {
                getState: () => (stillCurrent() ? currentBase() : null),
                dispatch: (_workspaceId, action) => dispatchRef.current(action),
              },
              adapter,
              workspaceId,
              { sessionId, backendSessionId: session.backendSessionId },
              row,
            ).catch((error) => errorRef.current?.(error));
          } else if (row.continuity && session.backendSessionId) {
            dispatchRef.current({
              type: "PANE_CONTINUITY", sessionId, backendSessionId: session.backendSessionId,
              continuity: row.continuity, ownerSessionId: hostSessionId, reconnecting: row.continuity.state === "restoring",
              ended: isPaneEnded(row.continuity),
            });
          }
        }
        if (cancelled || minted.size === 0) return;
        const initial = currentBase();
        const boundBackends = new Set(
          Object.values(initial.sessions).flatMap((session) => (session.backendSessionId ? [session.backendSessionId] : [])),
        );
        const picks: Array<{ id: string; mintedBackend: string | null | undefined; row: (typeof listed.sessions)[number]; rebound: boolean }> = [];
        for (const [id, mintedSession] of minted) {
          const session = initial.sessions[id] ?? mintedSession;
          // Only the minted shape is enriched: a pane that already moved on keeps its state.
          if (session.backendSessionId !== mintedSession.backendSessionId) continue;
          let row = session.backendSessionId ? rows.get(session.backendSessionId) : undefined;
          let rebound = false;
          if (!row) {
            if (!session.providerSession) continue;
            row = findLiveConversationRow(listed.sessions, session.providerSession, boundBackends);
            if (!row) continue;
            boundBackends.add(row.target.sessionId);
            rebound = true;
          }
          picks.push({ id, mintedBackend: mintedSession.backendSessionId, row, rebound });
        }
        if (picks.length === 0) return;
        // A paired window attaches through a local proxy of the host PTY: adopt one for each pane
        // (never spawning) so the ordinary attach path can show it. A pane whose adoption fails
        // keeps the host identity and its unattached state.
        const adoptions = await Promise.allSettled(
          // There is nothing to attach to while the owner keeps a pane without a process; the
          // paired watcher attaches it once the owner's row runs.
          picks.map((pick) => pick.row.continuity && !pick.row.running
            ? Promise.resolve(null)
            : pairedTerminalReattach({ ...adapter.context, target: pick.row.target })),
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
          const proxySessionId = adoption.status === "fulfilled" ? adoption.value : null;
          if (proxySessionId) adoptedHostIdsRef.current.set(pick.id, hostSessionId);
          const backendSessionId = proxySessionId ?? (pick.rebound ? hostSessionId : null);
          const row = pick.row;
          const epoch = /^(0|[1-9][0-9]*)$/.test(row.target.daemonEpoch) ? row.target.daemonEpoch : null;
          const providerSession = row.providerSession ?? session.providerSession ?? row.launchProviderSession;
          patched[pick.id] = {
            ...session,
            ...(backendSessionId ? { backendSessionId } : {}),
            cwd: row.cwd || session.cwd,
            worktree: row.worktree ?? session.worktree,
            ...(epoch ? { daemonEpoch: epoch } : {}),
            ...(providerSession ? { providerSession } : {}),
            ...(row.agentType ? { agentType: row.agentType } : {}),
            ...(row.continuity ? { continuity: row.continuity, ownerSessionId: hostSessionId } : {}),
            lifecycle: row.running ? "working" : row.continuity?.state === "restoring" ? "starting" : "exited",
            processState: row.running ? "running" : "standby",
            remoteConnectionState: "disconnected",
          };
        });
        if (Object.keys(patched).length === 0) return;
        dispatchRef.current({
          type: "RESTORE_WORKSPACE",
          state: { ...base, sessions: { ...base.sessions, ...patched } },
        });
      }).catch((error) => {
        if (cancelled) return;
        errorRef.current?.(error);
      });
    };

    const isLocal = !project.target || project.target.kind === "local";
    /** Whether a leaf names another local session than the one its pane shows. */
    const renamesLocalLeaf = (doc: SharedLayout): boolean => {
      const { layout, sessions } = stateRef.current;
      const shown = new Map(
        Object.values(layout.layoutsByTabId ?? {}).flatMap((tab) => Object.entries(tab?.sessionIdsByLeafId ?? {}))
          .map(([leafId, sessionId]) => {
            const session = sessions[sessionId];
            return [leafId, session ? localPaneSessionId(session) : null] as const;
          }),
      );
      return doc.tabs.some((tab) => {
        let renamed = false;
        if (tab.paneTree) {
          forEachSharedLeaf(tab.paneTree, (leaf) => {
            const current = shown.get(leaf.leafId);
            if (current && leaf.backendSessionId && leaf.backendSessionId !== current) renamed = true;
          });
        }
        return renamed;
      });
    };
    const localTabs = () => readShared(stateRef.current.layout, stateRef.current.sessions);
    /**
     * The first document of this worktree for an owner whose own window never wrote one. Only an
     * owner that restores panes takes it, and only from a complete session list.
     */
    const firstDocument = async (local: SharedTab[]): Promise<SharedTab[] | null> => {
      const hostId = project.target?.kind === "pairedDaemon" ? project.target.hostId : null;
      if (!adapter || !remoteWorkspaceId || !wireKey || !hostId || paneContinuitySupport(hostId) === false) return [];
      // Not negotiated yet, like a partial list below: asked again later.
      if (paneContinuitySupport(hostId) !== true) return null;
      const listed = await adapter.sessions(remoteWorkspaceId);
      if (listed.completeness !== "complete") return null;
      const { layout, sessions } = stateRef.current;
      const dead = new Set(Object.values(layout.layoutsByTabId ?? {})
        .flatMap((tab) => Object.entries(tab?.sessionIdsByLeafId ?? {}))
        .filter(([, id]) => {
          const session = sessions[id];
          return (session?.lifecycle === "exited" || session?.lifecycle === "failed")
            && !ownerSessionIdOf(session) && !adoptedHostIdsRef.current.has(id);
        })
        .map(([leafId]) => leafId));
      return firstSharedTabs(local, ownerLayoutSessions(listed.sessions, wireKey, project.repoRoot), dead);
    };
    const liveSessions = async (): Promise<ReadonlySet<string> | null> => {
      if (!adapter || !remoteWorkspaceId) return null;
      const listed = await adapter.sessions(remoteWorkspaceId);
      if (listed.completeness !== "complete") return null;
      return new Set(listed.sessions
        .filter((row) => row.running || isHeldPane(row.continuity))
        .flatMap((row) => [row.target.sessionId, ...(row.continuity?.recoveredFrom ? [row.continuity.recoveredFrom] : [])]));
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
    const applyRemote = (doc: SharedLayout): void | Promise<void> => {
      const turn = ++received;
      if (cancelled || !isLocal || !renamesLocalLeaf(doc)) {
        waitingSince = null;
        return applyDocument(doc);
      }
      const before = waitingSince ??= localTabs();
      // The daemon's document can arrive before this window followed a restore: move the panes
      // first, or the new id would replace each with a fresh detached session.
      return followLocalPanesBounded().then(() => {
        if (turn !== received || !stillCurrent()) return;
        waitingSince = null;
        // Edits made while the document waited go on top of it.
        const now = localTabs();
        const tabs = mergeSharedTabs(before, now, doc.tabs);
        if (canonicalJson(tabs) === canonicalJson(now)) snapshotRef.current = JSON.stringify(now);
        else applyDocument({ ...doc, tabs });
        // The loop already holds this document's revision, so the edits publish on top of it.
        if (canonicalJson(tabs) !== canonicalJson(doc.tabs)) loopRef.current?.localChanged();
      });
    };

    const applyDocument = (doc: SharedLayout) => {
      if (cancelled) return;
      const current = stateRef.current;
      if (current.workspaceId !== undefined && current.workspaceId !== workspaceId) return;
      if (wireKeyRef.current !== wireKey) return;
      const minted = new Map<string, TerminalSession>();
      const resolveLeaf = createLeafSessionResolver(current.sessions, current.layout, doc, (backendSessionId, leaf) => {
        const session = detachedSession(workspaceId, backendSessionId, localWorktreePath, leaf);
        minted.set(session.id, session);
        return session.id;
      });
      // A host that restores panes can name a new session for a leaf this window already shows:
      // the leaf's own frontend session moves there instead of being replaced.
      const moved = new Map<string, string>();
      const hostId = project.target?.kind === "pairedDaemon" ? project.target.hostId : null;
      const boundByLeafId = new Map(
        hostId && paneContinuitySupport(hostId) === true
          ? Object.values(current.layout.layoutsByTabId ?? {}).flatMap((tab) => Object.entries(tab?.sessionIdsByLeafId ?? {}))
          : [],
      );
      const resolveSession: typeof resolveLeaf = (backendSessionId, leaf) => {
        const resolved = resolveLeaf(backendSessionId, leaf);
        const bound = current.sessions[boundByLeafId.get(leaf.leafId) ?? ""];
        const shown = bound && (ownerSessionIdOf(bound) ?? adoptedHostIdsRef.current.get(bound.id));
        // A leaf that resolves to no session has nothing to move to.
        if (resolved === null || !bound || !shown || shown === backendSessionId || moved.has(bound.id)) return resolved;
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
      const sessions = { ...current.sessions, ...Object.fromEntries(minted) };
      for (const [id, ownerSessionId] of moved) sessions[id] = { ...sessions[id], ownerSessionId };
      // The document is bucketed per worktree, so the parked copy of this worktree keeps the
      // synced layout too: switching away and back must not fall back to a stale tab set.
      const worktreeLayouts = localWorktreePath
        ? { ...(current.worktreeLayouts ?? {}), [worktreeLayoutKey(current.worktreeLayouts, localWorktreePath)]: layout }
        : current.worktreeLayouts;
      // The baseline is what this layout publishes, so applying a document can never replay as
      // a local change (a server-side ratio clamp included) and echo straight back out.
      const applied = JSON.stringify(readShared(layout, sessions));
      const unchanged = applied === snapshotRef.current;
      snapshotRef.current = applied;
      // A document that already matches the local layout is not a change: dispatching it would
      // replace every tab object on each poll.
      if (unchanged && minted.size === 0 && moved.size === 0) return;
      const next: WorkspaceState = { ...current, layout, sessions, worktreeLayouts };
      prevLayoutRef.current = layout;
      recordBackendIds(sessions, prevBackendIdsRef.current);
      dispatchRef.current({ type: "RESTORE_WORKSPACE", state: next });
      showFollowed(current.layout, layout, follow);
      enrichDetached(minted, next, moved);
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

    const loop = createLayoutSyncLoop({
      transport,
      isPaired,
      ...(isPaired ? { firstDocument, liveSessions } : {}),
      readLocal: localTabs,
      applyRemote,
      onPublished: (doc) => followRef.current.published(doc),
      onError: (error) => {
        if (!cancelled) errorRef.current?.(error);
      },
      debounceMs,
    });
    loopRef.current = loop;
    snapshotRef.current = JSON.stringify(readShared(stateRef.current.layout, stateRef.current.sessions));
    prevLayoutRef.current = stateRef.current.layout;
    recordBackendIds(stateRef.current.sessions, prevBackendIdsRef.current);
    void loop.start();
    return () => {
      cancelled = true;
      loopRef.current = null;
      prevLayoutRef.current = null;
      prevBackendIdsRef.current.clear();
      loop.stop();
    };
  }, [adapter, debounceMs, enabled, isPaired, pairedHostBackends, project.repoRoot, contentRoot, remoteWorkspaceId, wireKey, workspaceId, localWorktreePath]);

  useEffect(() => {
    const loop = loopRef.current;
    if (!loop) return;
    if (
      state.layout === prevLayoutRef.current &&
      backendIdsMatch(state.sessions, prevBackendIdsRef.current)
    ) {
      return;
    }
    prevLayoutRef.current = state.layout;
    recordBackendIds(state.sessions, prevBackendIdsRef.current);
    const shared: SharedTab[] = withUnshownTabs(
      followRef.current.outgoing(toSharedLayout(
        state.layout,
        state.sessions,
        isPaired ? pairedHostBackends(state.sessions) : undefined,
        contentRoot,
      )),
      unshownRef.current,
    );
    const key = JSON.stringify(shared);
    if (key === snapshotRef.current) return;
    snapshotRef.current = key;
    loop.localChanged();
  }, [state.layout, state.sessions, contentRoot, isPaired, pairedHostBackends]);
}
