import { useEffect, useMemo, useRef, useSyncExternalStore } from "react";

import { createPairedDaemonProjectAdapter, type PairedDaemonProjectAdapter } from "../lib/pairedDaemonProject";
import { extractBrowserErrorCode, navigateBrowser } from "../lib/browserTauri";
import { withUnavailableProjects } from "../lib/effectiveProjects";
import { releaseFilePreview } from "../lib/filePreviewTabRegistry";
import { onPaneContinuityGained } from "../lib/paneContinuity";
import { pairedSessionOwnersVersion, subscribePairedSessionOwners } from "../lib/pairedSessionOwners";
import { isPairedProxySessionId } from "../lib/remoteProject";
import { onLocalPanesChanged, onPairedHostPanesChanged, onWorkspaceLayoutChanged } from "../lib/tauri";
import type { RegisteredProject } from "../lib/types";
import { isSameWorktreePath } from "../components/sidebar/sidebarSupervisor";
import { createLayoutDocument, forgetAdoptedOwners, layoutContentRoot, type LayoutDocument } from "./layoutDocument";
import { ownerWorkspaceId, takenUp, wireWorktreeKey, type LayoutSyncLoop } from "./layoutSync";
import { forgetWorkspace, getLayoutMemory, getLayoutStart, layoutDocumentAt, setLayoutStart, takeOverDocument, updateLayoutMemory } from "./layoutMemories";
import { remoteHostStore } from "./remoteHostStore";
import { isWorkspaceUnread } from "./workspaceRestore";
import type { WorkspaceAction, WorkspaceState } from "./workspaceStore";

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

/** Brings the live objects of followed tabs to what their tab now names. */
export function showFollowed(
  before: WorkspaceState["layout"], after: WorkspaceState["layout"], followed: ReadonlySet<string>, onError: (error: unknown) => void,
): void {
  for (const tab of after.tabs) {
    if (!followed.has(tab.id)) continue;
    const previous = before.tabs.find((candidate) => candidate.id === tab.id);
    if (tab.kind === "browser" && previous?.kind === "browser" && previous.url !== tab.url) {
      // No session yet (BROWSER_NOT_FOUND): it opens at the tab's URL when first shown.
      void navigateBrowser(tab.browserId, tab.url)?.catch((error: unknown) => {
        if (extractBrowserErrorCode(error) !== "BROWSER_NOT_FOUND") onError(error);
      });
    }
    // The pane reopens the preview for the new path once the old one is gone.
    if (tab.kind === "file" && previous?.kind === "file" && previous.path !== tab.path) {
      void releaseFilePreview(tab.previewId).catch(onError);
    }
  }
}

/**
 * Keeps the layout document of the worktree on screen in sync: the host publishes its layout after
 * a local change and long-polls for clients; a paired client long-polls and publishes the same way.
 * Reading and applying the document is in `layoutDocument.ts`.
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
  // The document of the worktree on screen while a loop syncs it.
  const runningRef = useRef<{ document: LayoutDocument; loop: LayoutSyncLoop } | null>(null);
  const shownStartRef = useRef<string | null>(null);
  // What the stored memory of a document without a loop was last compared with.
  const comparedRef = useRef<(Pick<WorkspaceState, "layout" | "sessions"> & { documentKey: string; document: LayoutDocument }) | null>(null);

  const paired = project.target?.kind === "pairedDaemon" ? project : null;
  const isPaired = paired !== null;
  const remoteWorkspaceId = paired?.remoteWorkspaceId;
  const workspaceId = project.workspaceId;
  // The document is scoped to one worktree. A raw path never leaves the machine.
  const activeWorktree = state.worktrees.find((worktree) => isSameWorktreePath(worktree.path, state.activeWorktreePath ?? ""));
  // Worktree rows hydrate after the first layout poll, so on a fresh window the active path is
  // often the only identity available. Without it the key degrades to undefined - the
  // workspace-level bucket, whose document is written by whichever window happened to start
  // first and names tabs with no pane tree, which is what blanks a restored window. The active
  // path alone is enough to derive the same bucket the hydrated row would produce.
  const worktreeRow = activeWorktree ?? (state.activeWorktreePath ? { path: state.activeWorktreePath } : undefined);
  const wireKey = wireWorktreeKey(worktreeRow, project.repoRoot, ownerWorkspaceId(project));
  const localWorktreePath = state.activeWorktreePath ?? activeWorktree?.path ?? null;
  const contentRoot = layoutContentRoot(project.repoRoot, wireKey, localWorktreePath);
  const wireKeyRef = useRef<string | undefined>(wireKey);
  wireKeyRef.current = wireKey;
  const proxyOwnersVersion = useSyncExternalStore(subscribePairedSessionOwners, pairedSessionOwnersVersion);

  const hostId = project.target?.kind === "pairedDaemon" ? project.target.hostId : null;
  const documentKey = JSON.stringify([workspaceId, hostId, remoteWorkspaceId, wireKey, contentRoot]);

  /** The document of the worktree this render shows; `isMounted` turns false once its effect is over. */
  const documentOnScreen = (isMounted: () => boolean): LayoutDocument => createLayoutDocument({
    project,
    worktreePath: localWorktreePath,
    wireKey,
    contentRoot,
    adapter: adapter ?? null,
    getState: () => stateRef.current,
    dispatch: (action) => {
      // Reads before the next render must see what is now shown.
      if (action.type === "RESTORE_WORKSPACE") renderedStateRef.current = action.state;
      dispatchRef.current(action);
    },
    isCurrent: () => {
      if (!isMounted()) return false;
      const live = stateRef.current;
      if (live.workspaceId !== undefined && live.workspaceId !== workspaceId) return false;
      // The store switches worktrees before this hook renders again.
      if (localWorktreePath !== null && live.activeWorktreePath !== localWorktreePath) return false;
      return wireKeyRef.current === wireKey;
    },
    onShown: (before, after, followed) => showFollowed(before, after, followed, (error) => errorRef.current?.(error)),
    onError: (error) => errorRef.current?.(error),
  });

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
    const documentId = runningRef.current ? null : layoutDocumentAt(workspaceId, localWorktreePath);
    const held = documentId && getLayoutMemory(documentId);
    if (documentId && held) {
      setLayoutStart(workspaceId, localWorktreePath, null);
      if (isEmpty && isWorkspaceUnread(workspaceId)) return;
      const compared = held.isRecalled || comparedRef.current?.documentKey !== documentKey ? null : comparedRef.current;
      if (compared?.layout === live.layout && compared.sessions === live.sessions) return;
      const document = compared?.document ?? documentOnScreen(() => true);
      if (!compared) document.recall(held.memory);
      comparedRef.current = { documentKey, document, layout: live.layout, sessions: live.sessions };
      updateLayoutMemory(documentId, {
        ...takenUp(held.memory, document.read(live) ?? [], held.isRecalled),
        unshown: document.unshown(),
      });
      return;
    }
    if (start) {
      if (isReturning) {
        if (isEmpty) return;
        if (start.last.layout !== live.layout || start.last.sessions !== live.sessions) start.parked.push([start.last, live]);
      }
      start.last = live;
      // The saved layout was never read and comes now: what was opened and closed before is not its start.
      if (isEmpty && isWorkspaceUnread(workspaceId)) setLayoutStart(workspaceId, localWorktreePath, null);
    } else if (!isEmpty && !runningRef.current) {
      setLayoutStart(workspaceId, localWorktreePath, { first: live, last: live, parked: [] });
    }
    shownStartRef.current = startKey;
  });

  useEffect(() => {
    if (!enabled) return;
    if (isPaired && (!adapter || !remoteWorkspaceId)) return;
    // Every async continuation below runs after this effect may have been torn down by a
    // workspace switch, a worktree switch or unmount; none of them may dispatch then.
    let cancelled = false;
    const document = documentOnScreen(() => !cancelled);
    const wasAway = shownStartRef.current !== startKey;
    let loop: LayoutSyncLoop | undefined;
    let leave: (() => void) | undefined;
    const open = () => {
      if (cancelled) return;
      comparedRef.current = null;
      ({ loop, leave } = document.openLoop({ wasAway, debounceMs }));
      runningRef.current = { document, loop };
      void loop.start();
    };
    // Two loops never sync one document: a pass still over it ends first.
    const ending = takeOverDocument({ workspaceId, worktreeKey: wireKey });
    if (ending) void ending.then(open);
    else open();
    // The owner may take its first document from here now, which no newer revision announces.
    const stopWatchingSupport = onPaneContinuityGained((gained) => {
      if (!isPaired || gained !== hostId) return;
      loop?.localChanged();
      loop?.panesChanged();
    });
    // A pane opened by a phone, a tool or another desktop is in no document yet.
    let stopWatchingPanes: (() => void) | null = null;
    const isLocal = !project.target || project.target.kind === "local";
    const watchPanes = async () => {
      if (isPaired) return onPairedHostPanesChanged((changed) => { if (changed === hostId) loop?.panesChanged(); });
      return isLocal ? onLocalPanesChanged(() => loop?.panesChanged()) : null;
    };
    void watchPanes().then((unlisten) => {
      if (cancelled) unlisten?.();
      else stopWatchingPanes = unlisten;
    }).catch((error: unknown) => console.warn("Pane changes are not observed", error));
    // A broken event stream may mean the owner restarted at the same revision with a new start id;
    // break any parked long-poll so the loop reads fresh on reconnect instead of waiting for timeout.
    let stopWatchingLayouts: (() => void) | null = null;
    const ownerHost = isPaired ? hostId : null;
    const ownerId = isPaired ? remoteWorkspaceId : workspaceId;
    void onWorkspaceLayoutChanged(({ hostId: changedHost, workspaceId: changedWorkspace, worktreeKey, revision }) => {
      if (changedWorkspace === null) {
        if (changedHost === null || changedHost === ownerHost) loop?.readAgain?.();
        return;
      }
      if (changedHost === ownerHost && changedWorkspace === ownerId && worktreeKey === null && revision === 0) {
        loop?.readAgain?.();
      }
    }).then((unlisten) => {
      if (cancelled) unlisten();
      else stopWatchingLayouts = unlisten;
    }).catch((error: unknown) => console.warn("Layout changes are not observed", error));
    return () => {
      cancelled = true;
      stopWatchingSupport();
      stopWatchingPanes?.();
      stopWatchingLayouts?.();
      runningRef.current = null;
      leave?.();
    };
  }, [adapter, debounceMs, enabled, isPaired, project.repoRoot, contentRoot, documentKey, startKey, hostId, remoteWorkspaceId, wireKey, workspaceId, localWorktreePath]);

  // Runs after the cleanup above, so the memory of a project removed while shown goes too. One that
  // was never listed keeps its saved memory: it can enter the list later, with its saved layout.
  const knownProjectsRef = useRef<readonly RegisteredProject[]>([]);
  useEffect(() => {
    if (!projects) return;
    const known = withUnavailableProjects(knownProjectsRef.current, projects);
    const isKnown = (id: string) => known.some((item) => item.workspaceId === id);
    for (const { workspaceId: before } of knownProjectsRef.current) if (!isKnown(before)) forgetWorkspace(before);
    knownProjectsRef.current = known;
    forgetAdoptedOwners((_proxy, adoptedIn) => !isKnown(adoptedIn));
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
    forgetAdoptedOwners((proxy) => before.proxies.has(proxy) && !proxies.has(proxy));
  }, [state.sessions, state.workspaceId, workspaceId]);

  const seenOwnersVersionRef = useRef(proxyOwnersVersion);
  useEffect(() => {
    const running = runningRef.current;
    if (!running) return;
    const isRenamed = seenOwnersVersionRef.current !== proxyOwnersVersion;
    seenOwnersVersionRef.current = proxyOwnersVersion;
    if (running.document.takeEdit(state.layout, state.sessions, isRenamed)) running.loop.localChanged();
  }, [state.layout, state.sessions, proxyOwnersVersion]);
}
