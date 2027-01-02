import { listen } from "@tauri-apps/api/event";
import { useEffect, useMemo, useReducer, useRef, useSyncExternalStore } from "react";

import type { SidebarModel } from "../components/sidebar/sidebarModel";
import { emptyProjectGroupIds, initialCollapsedProjects } from "../components/sidebar/sidebarRows";
import { sidebarSessionSignals } from "../components/sidebar/sidebarSessionSignals";
import { agentStatesByPath, useSidebarModel } from "../components/sidebar/useSidebarModel";
import type { SidebarSyncStatus } from "../components/sidebar/sidebarSyncStatus";
import { deduplicateSidebarProjects } from "../components/sidebar/sidebarDedup";
import { useAccountSidebarDocument } from "./accountSidebarView";
import { groupProjects } from "./projectGrouping";
import { useSshHosts } from "./sshHosts";
import { remoteHostStore } from "../state/remoteHostStore";
import { useWorkspaceViews } from "../state/workspaceViewSync";
import { loadCollapsedProjects, loadWorktreeOrder, subscribeSidebarPersistence, type LaneOwner, type SidebarLaneLifecycle, type WorktreeOrder } from "./sidebarPersistence";
import { syncDesktopSidebar, toIpcError, type RegisteredProject } from "./tauri";
import type { ActiveAgent, Worktree } from "./types";
import type { ActivitySummary } from "./activity";

/** The daemon owns the revision and the clock only stamps the snapshot, so neither decides "changed". */
function modelContentKey(model: SidebarModel) {
  return JSON.stringify({ ...model, revision: 0, generatedAt: "" });
}

/**
 * Sends each distinct sidebar model once with at most one call in flight; models queued behind a
 * running call collapse to the latest. `resend` forces the next queued publish, even if an older
 * in-flight call succeeds with unchanged content after the resend request.
 */
export function createDesktopSidebarSync() {
  let lastSentKey: string | null = null;
  let pending: SidebarModel | null = null;
  let forceNext = false;
  let running: Promise<void> | null = null;
  let retry: ReturnType<typeof setTimeout> | undefined;
  let retryDelay = 1000;
  let generation = 0;
  const cancel = () => {
    clearTimeout(retry);
    retry = undefined;
    pending = null;
    forceNext = false;
    lastSentKey = null;
    retryDelay = 1000;
    generation += 1;
  };
  const drain = (): Promise<void> => {
    if (running) return running;
    // Install the handle before any path (including dedupe) can complete the worker.
    running = Promise.resolve().then(async () => {
      try {
        while (pending !== null) {
          const snapshot = pending;
          const admittedGeneration = generation;
          pending = null;
          const force = forceNext;
          forceNext = false;
          const key = modelContentKey(snapshot);
          if (!force && key === lastSentKey) continue;
          try {
            await syncDesktopSidebar({ ...snapshot, generatedAt: new Date().toISOString() });
            if (generation === admittedGeneration) lastSentKey = key;
            retryDelay = 1000;
          } catch (error) {
            const { code } = toIpcError(error);
            const retryable = code !== "INVALID_REQUEST" && code !== "PAYLOAD_TOO_LARGE" && code !== "CAPACITY_EXCEEDED";
            if (pending !== null) {
              if (retryable) forceNext = true;
              continue;
            }
            if (generation !== admittedGeneration) return;
            if (retryable) {
              pending = snapshot;
              forceNext = true;
              retry = setTimeout(() => {
                retry = undefined;
                void drain().catch((failure) => console.error("Desktop sidebar retry failed:", failure));
              }, retryDelay);
              retryDelay = Math.min(retryDelay * 2, 30_000);
            }
            throw error;
          }
        }
      } finally {
        running = null;
      }
    });
    return running;
  };
  return Object.assign((model: SidebarModel, resend = false): Promise<void> => {
    clearTimeout(retry);
    retry = undefined;
    retryDelay = 1000;
    if (resend) forceNext = true;
    pending = model;
    return drain();
  }, { cancel });
}

export type DesktopSidebarInput = {
  readonly enabled: boolean;
  readonly projects: RegisteredProject[];
  readonly activeProjectId: string;
  readonly worktrees: readonly Worktree[];
  readonly inactiveProjectWorktrees: Readonly<Record<string, Worktree[]>>;
  readonly emptyWorkspaceIds: readonly string[];
  readonly protectedWorkspaceIds?: ReadonlySet<string>;
  /**
   * The server-owned order and lifecycle state. Published so a remote reader sees the same rows
   * in the same order the desktop does; absent before the owner's first lifecycle read.
   */
  readonly laneOrder?: Readonly<Record<string, readonly string[]>>;
  readonly laneLifecycles?: Readonly<Record<string, SidebarLaneLifecycle>>;
  /** Each project's lane owner once the holder answered with key format 2; keys the rows as the Sidebar does. */
  readonly laneOwners?: Readonly<Record<string, LaneOwner>>;
  /** Local fallback worktree order held in app state before server import or when hub IPC is absent. */
  readonly localWorktreeOrder?: WorktreeOrder;
  /** Why the sidebar is not synced; published as the snapshot's optional `syncStatus`. */
  readonly syncStatus?: SidebarSyncStatus;
  /**
   * The collapsed groups the Sidebar shows while the account document is the source
   * (`useAccountCollapse`); absent, the set this desktop stored is published.
   */
  readonly collapsedGroupIds?: ReadonlySet<string>;
  /** The live-only signals the Sidebar receives; published so the remote shows the same rows. */
  readonly activityByWorktreePath: Readonly<Record<string, ActivitySummary | undefined>>;
  readonly activityByWorktreeKey?: Readonly<Record<string, ActivitySummary | undefined>>;
  readonly unreadWorktreePaths: Readonly<Record<string, boolean>>;
  readonly agents: readonly ActiveAgent[];
};

/** Publishes the model the desktop sidebar renders, from the same builder hook the Sidebar calls. */
export function useDesktopSidebarPublisher(input: DesktopSidebarInput) {
  const send = useMemo(createDesktopSidebarSync, []);
  const publish = (model: SidebarModel, resend = false) => {
    void send(model, resend).catch((error) => console.error("Desktop sidebar publish failed:", error));
  };
  const { enabled, projects, activeProjectId, worktrees, inactiveProjectWorktrees, laneOrder, laneLifecycles, laneOwners, localWorktreeOrder, syncStatus, collapsedGroupIds, protectedWorkspaceIds } = input;
  const { hosts } = useSshHosts();
  const remoteState = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState);
  const dedupedProjects = useMemo(
    () => deduplicateSidebarProjects(projects, hosts, remoteState, protectedWorkspaceIds),
    [projects, hosts, remoteState, protectedWorkspaceIds],
  );
  const { orders: ownerOrders, unreadKeys: ownerUnreadKeys } = useWorkspaceViews();
  const accountKeyOf = useAccountSidebarDocument().view?.keyOf;
  const [persistenceVersion, bumpPersistence] = useReducer((version: number) => version + 1, 0);
  useEffect(() => {
    const unsubscribe = subscribeSidebarPersistence(bumpPersistence);
    window.addEventListener("storage", bumpPersistence);
    return () => {
      unsubscribe();
      window.removeEventListener("storage", bumpPersistence);
    };
  }, []);
  // The caller derives this list on every render; key on its content so identical lists do not rebuild.
  const emptyKey = input.emptyWorkspaceIds.join("\n");
  // The Sidebar holds these in React state and persists every change; read them back from storage.
  // The server-owned order comes from the caller (`input.laneOrder`), because it is not in storage
  // at all once the one-time import landed, and so does the account's collapsed set.
  const persisted = useMemo(() => {
    const emptyGroupIds = emptyProjectGroupIds(groupProjects(dedupedProjects), emptyKey === "" ? [] : emptyKey.split("\n"));
    return {
      worktreeOrder: localWorktreeOrder ?? loadWorktreeOrder(),
      ownerOrders,
      ...(accountKeyOf ? { accountKeyOf } : {}),
      collapsedGroupIds: collapsedGroupIds ??
        initialCollapsedProjects({ stored: loadCollapsedProjects(), projects: dedupedProjects, activeProjectId, emptyGroupIds }),
      ...(laneOrder ? { laneOrder } : {}),
      ...(laneLifecycles ? { laneLifecycles } : {}),
      ...(laneOwners ? { laneOwners } : {}),
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps -- persistenceVersion invalidates the storage reads inside
  }, [dedupedProjects, activeProjectId, emptyKey, persistenceVersion, laneOrder, laneLifecycles, laneOwners, localWorktreeOrder, collapsedGroupIds, ownerOrders, accountKeyOf]);
  const built = useSidebarModel({ projects, activeProjectId, worktrees, inactiveProjectWorktrees, ...(syncStatus ? { syncStatus } : {}), ...(protectedWorkspaceIds ? { protectedWorkspaceIds } : {}) }, persisted).model;
  const { activityByWorktreePath, activityByWorktreeKey, unreadWorktreePaths, agents } = input;
  const model = useMemo(() => enabled
    ? {
        ...built,
        signals: sidebarSessionSignals(built, {
          activityByWorktreePath,
          activityByWorktreeKey,
          unreadWorktreePaths,
          unreadWorktreeKeys: ownerUnreadKeys,
          agentStateByPath: agentStatesByPath(agents.map((agent) => [agent.worktreePath, agent] as const)),
        }),
      }
    : null, [activityByWorktreeKey, activityByWorktreePath, agents, built, enabled, unreadWorktreePaths, ownerUnreadKeys]);

  const modelRef = useRef(model);
  modelRef.current = model;
  useEffect(() => {
    if (model) publish(model);
  }, [model]);

  useEffect(() => {
    if (!enabled) return;
    if (modelRef.current) publish(modelRef.current, true);
    let disposed = false;
    let unlisten: (() => void) | undefined;
    // The bridge emits this whenever the daemon event stream (re)connects; the daemon may have lost the snapshot.
    void listen("desktop_local_projects_resync", () => {
      if (modelRef.current) publish(modelRef.current, true);
    }).then((stop) => {
      if (disposed) stop(); else {
        unlisten = stop;
        if (modelRef.current) publish(modelRef.current, true);
      }
    });
    return () => {
      disposed = true;
      unlisten?.();
      send.cancel();
    };
  }, [enabled]);
}
