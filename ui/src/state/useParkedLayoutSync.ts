import { useEffect, useRef } from "react";

import { isSameWorktreePath } from "../components/sidebar/sidebarSupervisor";
import { isAccountPlaceholderWorkspaceId } from "../lib/effectiveProjects";
import { createPairedDaemonProjectAdapter, type PairedDaemonProjectAdapter } from "../lib/pairedDaemonProject";
import { onHostCapabilities } from "../lib/paneContinuity";
import { onWorkspaceLayoutChanged, type WorkspaceLayoutChange } from "../lib/tauri";
import type { RegisteredProject, Worktree } from "../lib/types";
import { createLayoutDocument, forgetAdoptedOwners, layoutContentRoot, localDaemonEpoch } from "./layoutDocument";
import { documentSettled, hasDocumentLoop, onLayoutEdit, takeOverDocument } from "./layoutMemories";
import { ownerWorkspaceId, settledWithin, wireWorktreeKey } from "./layoutSync";
import { readyPairedHost } from "./pairedProjectWorktrees";
import { remoteHostStore } from "./remoteHostStore";
import { showFollowed } from "./useLayoutSync";
import { isWorkspaceUnread, preloadWorkspaceSnapshots } from "./workspaceRestore";
import { listWorkspaceSnapshots, setWorkspaceSnapshot, subscribeWorkspaceSnapshots } from "./workspaceSnapshotCache";
import { createInitialState, releaseRemovedTabs, type WorkspaceAction, type WorkspaceState } from "./workspaceStore";

const MAX_PASSES = 4;
const MAX_PASSES_PER_PAIRED_HOST = 2;
/** One place stays for this machine: a paired one that does not answer keeps its places for long. */
const MAX_PAIRED_PASSES = MAX_PASSES - 1;
/** A paired machine that did not finish a pass by then no longer holds up the others. Its own share stays the limit for it. */
const SLOW_PASS_MS = 5_000;
const FIRST_RETRY_MS = 5_000;
const LAST_RETRY_MS = 60_000;
const FULL_PASS_AGE_MS = 60_000;
/** How long a put in flight holds up the next loop of its document. Its answer is still taken in later. */
const HAND_OVER_MS = 3_000;

export type UseParkedLayoutSyncOptions = {
  /** Every project of the window, the open one too. */
  projects: readonly RegisteredProject[];
  openWorkspaceId: string;
  /** Whether the daemon knows the open project by now. The others are listed only once it does. */
  isOpenRegistered: boolean;
  /** The state of the open project; its worktree on screen has a loop of its own (`useLayoutSync`). */
  state: Pick<WorkspaceState, "activeWorktreePath" | "worktrees">;
  /** The worktrees of the other projects. */
  listedWorktrees: Readonly<Record<string, readonly Worktree[]>>;
  /** The live state of any project; it has to hold a dispatched action at once. */
  getState: (workspaceId: string) => WorkspaceState | null;
  dispatch: (workspaceId: string, action: WorkspaceAction) => void;
  enabled: boolean;
};

type ParkedDocument = {
  workspaceId: string;
  worktreeKey: string;
  project: RegisteredProject;
  worktree: Worktree;
  worktrees: readonly Worktree[];
  /** The paired machine that owns it, and its pairing generation; `null` for the daemon of this one. */
  host: { hostId: string; generation: string } | null;
};

const keyOf = (workspaceId: string, worktreeKey: string) => JSON.stringify([workspaceId, worktreeKey]);

/**
 * Keeps the layout documents of worktrees that are not on screen in step: a pass over one reads it,
 * applies it to the parked layout and sends what is unsent (see `syncOnce` in layoutSync.ts). Nothing
 * runs between passes. Each document has one place in the queue however often it is asked for.
 */
function createParkedLayoutSync(options: () => UseParkedLayoutSyncOptions) {
  let isStopped = false;
  let documents = new Map<string, ParkedDocument>();
  let queue: string[] = [];
  /** By document; `true` once another pass was asked for. */
  const running = new Map<string, { host: string | null; isAskedAgain: boolean; isSlow: boolean; timer?: ReturnType<typeof setTimeout> }>();
  const retries = new Map<string, { timer: ReturnType<typeof setTimeout> | null; failures: number }>();
  const givenBack = new Set<string>();
  const readProjects = new Set<string>();
  let fullPassAt: number | null = null;

  const isOnScreen = ({ workspaceId, worktree }: Pick<ParkedDocument, "workspaceId" | "worktree">) =>
    workspaceId === options().openWorkspaceId
    && isSameWorktreePath(options().getState(workspaceId)?.activeWorktreePath ?? "", worktree.path);

  /** Paired machines that said they share no layouts. They are not asked again until they reconnect or say otherwise. With the pairing generation that said so. */
  const withoutLayouts = new Map<string, string | undefined>();
  // One adapter per pairing, so that what the owner supports is asked once.
  const adapters = new Map<string, { generation: string; adapter: PairedDaemonProjectAdapter }>();
  const adapterOf = ({ hostId, generation }: NonNullable<ParkedDocument["host"]>): PairedDaemonProjectAdapter => {
    const held = adapters.get(hostId);
    if (held?.generation === generation) return held.adapter;
    const adapter = createPairedDaemonProjectAdapter({ hostId, generation });
    adapters.set(hostId, { generation, adapter });
    return adapter;
  };

  // An old epoch does no harm: an owner that then has no document counts as one that lost it.
  const epochs = new Map<string, Promise<string | null>>();
  const ownerEpoch = (host: ParkedDocument["host"], isFresh: boolean): Promise<string | null> => {
    const key = host ? keyOf(host.hostId, host.generation) : "";
    const held = epochs.get(key);
    if (held && !isFresh) return held;
    const asked = host
      ? adapterOf(host).capabilities().then(({ daemonEpoch }) => daemonEpoch)
      : localDaemonEpoch();
    epochs.set(key, asked);
    asked.catch(() => { if (epochs.get(key) === asked) epochs.delete(key); });
    return asked;
  };

  /** The saved layout of a project that joined the list later. Without it a pass would take its tabs for closed ones. */
  const readSaved = (workspaceIds: string[]) => {
    const unread = workspaceIds.filter((id) => !readProjects.has(id));
    if (unread.length === 0) return;
    for (const id of unread) readProjects.add(id);
    void preloadWorkspaceSnapshots(unread).then(reconcile, (error: unknown) => {
      for (const id of unread) readProjects.delete(id);
      console.warn("Saved layouts are not readable yet:", error);
    });
  };

  const listDocuments = (): Map<string, ParkedDocument> => {
    const { projects, state, openWorkspaceId, isOpenRegistered, listedWorktrees, enabled } = options();
    const listed = new Map<string, ParkedDocument>();
    if (!enabled) return listed;
    const unread: string[] = [];
    for (const project of projects) {
      const { workspaceId, target } = project;
      if (isAccountPlaceholderWorkspaceId(workspaceId)) continue;
      const isOpen = workspaceId === openWorkspaceId;
      // Until the first listing nothing says which worktree is on screen.
      if (isOpen && (!isOpenRegistered || !state.activeWorktreePath)) continue;
      const ready = target?.kind === "pairedDaemon" ? readyPairedHost(remoteHostStore.getState(), target.hostId) : null;
      if (target?.kind === "pairedDaemon" && (!ready || !project.remoteWorkspaceId)) continue;
      const worktrees = (isOpen && state.worktrees.length > 0 ? state.worktrees : listedWorktrees[workspaceId]) ?? [];
      if (worktrees.length === 0) continue;
      if (isWorkspaceUnread(workspaceId)) {
        if (!isOpen) unread.push(workspaceId);
        continue;
      }
      const host = ready && { hostId: ready.hostId, generation: ready.generation };
      for (const worktree of worktrees) {
        const worktreeKey = wireWorktreeKey(worktree, project.repoRoot, ownerWorkspaceId(project));
        const document = worktreeKey && { workspaceId, worktreeKey, project, worktree, worktrees, host };
        if (!document || isOnScreen(document)) continue;
        const key = keyOf(workspaceId, document.worktreeKey);
        if (!listed.has(key)) listed.set(key, document);
      }
    }
    readSaved(unread);
    return listed;
  };

  const pass = async (key: string, document: ParkedDocument): Promise<"settled" | "unsettled"> => {
    const { workspaceId, worktreeKey, project, worktree, worktrees, host } = document;
    const isCurrent = () => {
      const now = documents.get(key);
      return !isStopped && now !== undefined && now.host?.generation === host?.generation && !isOnScreen(document);
    };
    await settledWithin(documentSettled(document), HAND_OVER_MS);
    if (!isCurrent() || hasDocumentLoop(document)) return "unsettled";
    // A project nobody opened in this window gets a state with its first document.
    const fresh = options().getState(workspaceId) ? null : createInitialState([...worktrees], workspaceId);
    const getState = () => options().getState(workspaceId) ?? fresh;
    const handOver: { ending: Promise<void> | null } = { ending: null };
    let end!: (outcome: "unsettled") => void;
    const isOver = new Promise<"unsettled">((resolve) => { end = resolve; });
    const { loop, leave } = createLayoutDocument({
      project, worktreePath: worktree.path, wireKey: worktreeKey,
      contentRoot: layoutContentRoot(project.repoRoot, worktreeKey, worktree.path),
      adapter: host && adapterOf(host),
      getState,
      dispatch: (action) => {
        if (fresh && !options().getState(workspaceId)) setWorkspaceSnapshot(workspaceId, fresh);
        options().dispatch(workspaceId, action);
      },
      isCurrent,
      parked: {
        worktree, worktrees,
        ownerEpoch: (isFresh) => ownerEpoch(host, isFresh),
        wasGivenBack: () => givenBack.has(key) || !givenBack.add(key),
      },
      onShown: (before, after, followed) => {
        const state = getState();
        if (state) releaseRemovedTabs(before, state);
        showFollowed(before, after, followed, (error) => console.debug("A parked tab did not follow its document:", error));
      },
      // Nobody waits for a pass: it is tried again.
      onError: (error) => console.debug("A layout off screen is not in step yet:", workspaceId, worktreeKey, error),
    }).openLoop({
      wasAway: true,
      handOver: () => handOver.ending ??= (async () => {
        loop.stop();
        await settledWithin(loop.settled(), HAND_OVER_MS);
        leave();
        end("unsettled");
      })(),
    });
    // A worktree opened meanwhile does not wait for the answer of a read.
    const outcome = await Promise.race([loop.syncOnce(), isOver]);
    if (handOver.ending) await handOver.ending;
    else leave();
    return outcome;
  };

  const ask = (key: string, isFirst = false) => {
    if (!documents.has(key)) return;
    const now = running.get(key);
    if (now) {
      now.isAskedAgain = true;
      return;
    }
    clearTimeout(retries.get(key)?.timer ?? undefined);
    if (isFirst) queue = [key, ...queue.filter((queued) => queued !== key)];
    else if (!queue.includes(key)) queue.push(key);
  };

  const finish = (key: string, outcome: "settled" | "unsettled") => {
    const isAskedAgain = running.get(key)?.isAskedAgain === true;
    clearTimeout(running.get(key)?.timer);
    running.delete(key);
    if (isStopped) return;
    if (isAskedAgain) retries.delete(key);
    if (isAskedAgain) ask(key, true);
    else if (outcome === "settled" || !documents.has(key) || withoutLayouts.has(documents.get(key)?.host?.hostId ?? "")) retries.delete(key);
    else {
      const failures = retries.get(key)?.failures ?? 0;
      retries.set(key, {
        failures: failures + 1,
        timer: setTimeout(() => {
          ask(key);
          runQueued();
        }, Math.min(FIRST_RETRY_MS * 2 ** failures, LAST_RETRY_MS)),
      });
    }
    runQueued();
  };

  const runQueued = () => {
    for (const key of [...queue]) {
      const counted = [...running.values()].filter((other) => !other.isSlow);
      if (isStopped || counted.length >= MAX_PASSES) return;
      const document = documents.get(key);
      if (!document || isOnScreen(document) || withoutLayouts.has(document.host?.hostId ?? "")) {
        queue = queue.filter((queued) => queued !== key);
        continue;
      }
      // The loop of a worktree that just left the screen ends with the next render.
      if (hasDocumentLoop(document)) continue;
      const host = document.host?.hostId ?? null;
      if (host && (counted.filter((other) => other.host).length >= MAX_PAIRED_PASSES
        || [...running.values()].filter((other) => other.host === host).length >= MAX_PASSES_PER_PAIRED_HOST)) continue;
      queue = queue.filter((queued) => queued !== key);
      const started: Exclude<ReturnType<typeof running.get>, undefined> = { host, isAskedAgain: false, isSlow: false };
      if (host) started.timer = setTimeout(() => {
        started.isSlow = true;
        runQueued();
      }, SLOW_PASS_MS);
      running.set(key, started);
      void pass(key, document).catch((error: unknown) => {
        console.warn("A layout off screen could not be synced:", document.workspaceId, document.worktreeKey, error);
        return "unsettled" as const;
      }).then((outcome) => finish(key, outcome));
    }
  };

  /** Asks for a pass over every document that can be synced now and could not before. */
  function reconcile(): void {
    if (isStopped) return;
    for (const [hostId, { generation }] of adapters) {
      if (readyPairedHost(remoteHostStore.getState(), hostId)?.generation === generation) continue;
      adapters.delete(hostId);
    }
    for (const [hostId, generation] of withoutLayouts) {
      const ready = readyPairedHost(remoteHostStore.getState(), hostId);
      if (ready?.generation === generation) continue;
      withoutLayouts.delete(hostId);
    }
    const before = documents;
    documents = listDocuments();
    if (fullPassAt === null && documents.size > 0) fullPassAt = Date.now();
    for (const [key, document] of documents) {
      const held = before.get(key);
      if (!held || held.host?.generation !== document.host?.generation) ask(key);
    }
    for (const key of before.keys()) {
      if (documents.has(key)) continue;
      clearTimeout(retries.get(key)?.timer ?? undefined);
      retries.delete(key);
    }
    for (const document of before.values()) if (isOnScreen(document)) void takeOverDocument(document);
    runQueued();
  }

  return {
    reconcile,
    /** A document changed at its owner; without a workspace, any of that machine or of all may have. */
    changed({ hostId, workspaceId, worktreeKey }: WorkspaceLayoutChange): void {
      for (const [key, document] of [...documents]) {
        const documentHost = document.host?.hostId ?? null;
        if (workspaceId === null) {
          if (hostId === null || hostId === documentHost) ask(key);
          continue;
        }
        const ownerId = document.host ? document.project.remoteWorkspaceId : document.workspaceId;
        if (documentHost === hostId && ownerId === workspaceId && (worktreeKey === null || document.worktreeKey === worktreeKey)) ask(key, true);
      }
      runQueued();
    },
    answered(hostId: string, capabilities: readonly string[]): void {
      if (!capabilities.includes("layoutSyncV1")) {
        withoutLayouts.set(hostId, readyPairedHost(remoteHostStore.getState(), hostId)?.generation);
        return;
      }
      if (!withoutLayouts.delete(hostId)) return;
      // Its adapter remembers the old answer.
      adapters.delete(hostId);
      for (const [key, document] of documents) if (document.host?.hostId === hostId) ask(key);
      runQueued();
    },
    edited({ workspaceId, worktreeKey }: { workspaceId: string; worktreeKey: string | undefined }): void {
      ask(keyOf(workspaceId, worktreeKey ?? ""), true);
      runQueued();
    },
    /** Catches up with owners that announce nothing. */
    focused(): void {
      readProjects.clear();
      reconcile();
      if (fullPassAt === null || Date.now() - fullPassAt <= FULL_PASS_AGE_MS) return;
      fullPassAt = Date.now();
      for (const key of documents.keys()) ask(key);
      runQueued();
    },
    stop(): void {
      isStopped = true;
      for (const { timer } of retries.values()) clearTimeout(timer ?? undefined);
      for (const { timer } of running.values()) clearTimeout(timer);
    },
  };
}

/** A proxy adopted for a project that is not open is forgotten with the last session that showed it. */
function watchParkedOwners(openWorkspaceId: () => string): () => void {
  const seen = new Map<string, WorkspaceState["sessions"]>();
  return subscribeWorkspaceSnapshots(() => {
    const listed = new Set([...listWorkspaceSnapshots()].map(([workspaceId]) => workspaceId));
    for (const workspaceId of seen.keys()) if (!listed.has(workspaceId)) seen.delete(workspaceId);
    for (const [workspaceId, { sessions }] of listWorkspaceSnapshots()) {
      if (workspaceId === openWorkspaceId() || seen.get(workspaceId) === sessions) continue;
      seen.set(workspaceId, sessions);
      const shown = new Set(Object.values(sessions).flatMap((session) => [session.backendSessionId, session.lastBackendSessionId]));
      forgetAdoptedOwners((proxy, adoptedIn) => adoptedIn === workspaceId && !shown.has(proxy));
    }
  });
}

export function useParkedLayoutSync(options: UseParkedLayoutSyncOptions): void {
  const optionsRef = useRef(options);
  optionsRef.current = options;
  const syncRef = useRef<ReturnType<typeof createParkedLayoutSync> | null>(null);
  const { enabled, projects, openWorkspaceId, isOpenRegistered, listedWorktrees } = options;
  const { activeWorktreePath, worktrees } = options.state;

  useEffect(() => {
    if (!enabled) return;
    const created = createParkedLayoutSync(() => optionsRef.current);
    syncRef.current = created;
    let unlisten: (() => void) | null = null;
    let isOver = false;
    void onWorkspaceLayoutChanged(created.changed).then((stop) => {
      if (isOver) stop();
      else unlisten = stop;
    }).catch((error: unknown) => console.warn("Layout changes are not announced here:", error));
    const stopEdits = onLayoutEdit(created.edited);
    const stopCapabilities = onHostCapabilities(created.answered);
    const stopHosts = remoteHostStore.subscribe(created.reconcile);
    const stopOwners = watchParkedOwners(() => optionsRef.current.openWorkspaceId);
    window.addEventListener("focus", created.focused);
    return () => {
      isOver = true;
      syncRef.current = null;
      created.stop();
      unlisten?.();
      stopEdits();
      stopCapabilities();
      stopHosts();
      stopOwners();
      window.removeEventListener("focus", created.focused);
    };
  }, [enabled]);

  useEffect(() => {
    syncRef.current?.reconcile();
  }, [enabled, projects, openWorkspaceId, isOpenRegistered, activeWorktreePath, worktrees, listedWorktrees]);
}
