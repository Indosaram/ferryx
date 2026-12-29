// Follows each project's view document on the daemon that owns its panes: the worktree order and
// the unread and needs-input marks every desktop of that owner shares.
import { useSyncExternalStore } from "react";

import { createPairedDaemonProjectAdapter, PairedOperationError } from "../lib/pairedDaemonProject";
import { workspaceViewGet, workspaceViewPut, type RegisteredProject } from "../lib/tauri";
import type { PaneMarkRead, WorkspaceView } from "../lib/workspaceView";
import type { RemoteHostState } from "./remoteHostStore";

export type ViewChange = { worktreeOrder?: string[]; read: PaneMarkRead[] };

export interface WorkspaceViewTransport {
  /** `null`: the owner has no `workspaceViewV1`. With `afterRevision` it parks until a change. */
  read(afterRevision?: number): Promise<WorkspaceView | null>;
  write(baseRevision: number, change: ViewChange): Promise<{ view: WorkspaceView; conflict: boolean }>;
}

export type ViewOwner = {
  /** This desktop's workspace id. */
  readonly workspaceId: string;
  /** Changes when the owner does (another pairing), which restarts the follow. */
  readonly ownerKey: string;
  readonly connect: () => WorkspaceViewTransport;
};

export type WorkspaceViewSnapshot = {
  /** By desktop workspace id; a workspace whose owner has no view document is absent. */
  readonly views: Readonly<Record<string, WorkspaceView>>;
  /** The non-empty owner orders, the sidebar's input. */
  readonly orders: Readonly<Record<string, readonly string[]>>;
  /** Worktree paths with an unread mark in a pane this window has a layout for. */
  readonly unreadKeys: Readonly<Record<string, boolean>>;
};

const UNSUPPORTED_REPROBE_MS = 10 * 60_000;
const RECONNECT_MAX_MS = 30_000;
const MIN_POLL_INTERVAL_MS = 1_000;
const MAX_WRITE_ROUNDS = 4;

type Follow = {
  readonly ownerKey: string;
  readonly transport: WorkspaceViewTransport;
  view?: WorkspaceView;
  /** Settles with the owner's first answer, or when the follow stops. */
  readonly answered: Promise<void>;
  readonly noteAnswered: () => void;
  /** A dropped order shown while its write waits or is in flight. */
  pendingOrder?: string[];
  /** The order shown before the first drag that still waits for the owner's first answer. */
  draggedFrom?: readonly string[];
  writes: Promise<void>;
  importing: boolean;
  stopped: boolean;
  wake?: () => void;
};

/** Whether two orders agree on the rows both name. */
function isSameOrder(one: readonly string[], other: readonly string[]): boolean {
  const shared = one.filter((key) => other.includes(key));
  const others = other.filter((key) => one.includes(key));
  return shared.length === others.length && shared.every((key, index) => key === others[index]);
}

export function createWorkspaceViewStore() {
  const follows = new Map<string, Follow>();
  const listeners = new Set<() => void>();
  let snapshot: WorkspaceViewSnapshot = { views: {}, orders: {}, unreadKeys: {} };

  const notify = () => {
    for (const listener of [...listeners]) listener();
  };

  const publish = () => {
    const views: Record<string, WorkspaceView> = {};
    const orders: Record<string, readonly string[]> = {};
    for (const [workspaceId, follow] of follows) {
      if (!follow.view) continue;
      const view = follow.pendingOrder && follow.view.worktreeOrder
        ? { ...follow.view, worktreeOrder: follow.pendingOrder }
        : follow.view;
      views[workspaceId] = view;
      if (view.worktreeOrder && view.worktreeOrder.length > 0) orders[workspaceId] = view.worktreeOrder;
    }
    const sameOrders = JSON.stringify(orders) === JSON.stringify(snapshot.orders);
    // An owner that answers "unsupported" changes nothing, and subscribers must not re-render for it.
    const ids = Object.keys(views);
    if (sameOrders && ids.length === Object.keys(snapshot.views).length
      && ids.every((id) => views[id] === snapshot.views[id])) return;
    snapshot = { ...snapshot, views, orders: sameOrders ? snapshot.orders : orders };
    notify();
  };

  const pause = (follow: Follow, ms: number) =>
    new Promise<void>((resolve) => {
      const timer = setTimeout(resolve, ms);
      follow.wake = () => {
        clearTimeout(timer);
        resolve();
      };
    });

  const run = async (follow: Follow) => {
    let after: number | undefined;
    let backoff = MIN_POLL_INTERVAL_MS;
    while (!follow.stopped) {
      try {
        const startedAt = Date.now();
        const view = await follow.transport.read(after);
        if (follow.stopped) return;
        if (!view) {
          follow.view = undefined;
          after = undefined;
          follow.noteAnswered();
          publish();
          await pause(follow, UNSUPPORTED_REPROBE_MS);
          continue;
        }
        const unchanged = view.revision === after;
        after = view.revision;
        backoff = MIN_POLL_INTERVAL_MS;
        if (!unchanged) {
          follow.view = view;
          follow.noteAnswered();
          publish();
        } else if (Date.now() - startedAt < MIN_POLL_INTERVAL_MS) {
          await pause(follow, MIN_POLL_INTERVAL_MS);
        }
      } catch (error) {
        if (follow.stopped) return;
        console.warn("Workspace view read failed:", error);
        await pause(follow, backoff);
        backoff = Math.min(backoff * 2, RECONNECT_MAX_MS);
      }
    }
  };

  const stop = (follow: Follow) => {
    follow.stopped = true;
    follow.wake?.();
    follow.noteAnswered();
  };

  /** Compare-and-set, rebuilt against the returned document after a conflict. Ordered per workspace. */
  const write = (follow: Follow, changeFor: (view: WorkspaceView) => ViewChange | null): Promise<void> => {
    const next = follow.writes.then(async () => {
      for (let round = 0; round < MAX_WRITE_ROUNDS; round += 1) {
        if (follow.stopped || !follow.view) return;
        const change = changeFor(follow.view);
        if (!change) return;
        const result = await follow.transport.write(follow.view.revision, change);
        if (follow.stopped) return;
        // A late answer must not replace a newer view the long poll already delivered.
        if (result.conflict || !follow.view || result.view.revision >= follow.view.revision) {
          follow.view = result.view;
          publish();
        }
        if (!result.conflict) return;
      }
      throw new Error("Workspace view write kept conflicting");
    });
    follow.writes = next.catch(() => undefined);
    return next;
  };

  return {
    subscribe(listener: () => void): () => void {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    getSnapshot: () => snapshot,

    /** Follows exactly these owners. */
    follow(owners: readonly ViewOwner[]): void {
      const wanted = new Map(owners.map((owner) => [owner.workspaceId, owner]));
      let dropped = false;
      for (const [workspaceId, follow] of follows) {
        if (wanted.get(workspaceId)?.ownerKey === follow.ownerKey) continue;
        stop(follow);
        follows.delete(workspaceId);
        dropped = true;
      }
      for (const [workspaceId, owner] of wanted) {
        if (follows.has(workspaceId)) continue;
        let noteAnswered = () => {};
        const answered = new Promise<void>((resolve) => { noteAnswered = resolve; });
        const follow: Follow = {
          ownerKey: owner.ownerKey,
          transport: owner.connect(),
          answered,
          noteAnswered,
          writes: Promise.resolve(),
          importing: false,
          stopped: false,
        };
        follows.set(workspaceId, follow);
        void run(follow);
      }
      if (dropped) publish();
    },

    /**
     * A drag. Ignored without an owner order: an older owner, or a hub holds it. One made before the
     * owner's first answer is kept, and sent after it only if the owner still has the rows in the
     * order they were dragged from (`fromKeys`): another desktop's newer order wins.
     */
    async reorder(workspaceId: string, rowKeys: readonly string[], fromKeys: readonly string[]): Promise<void> {
      const follow = follows.get(workspaceId);
      if (!follow || (follow.view && !follow.view.worktreeOrder)) return;
      // The owner refuses repeated keys.
      const keys = [...new Set(rowKeys)];
      // A second early drag starts from the first one's result, which the owner never saw.
      const from = follow.view ? null : follow.draggedFrom ??= [...new Set(fromKeys)];
      follow.pendingOrder = keys;
      publish();
      try {
        if (from) await follow.answered;
        await write(follow, (view) => {
          if (!view.worktreeOrder) return null;
          if (from && (follow.pendingOrder !== keys || !isSameOrder(from, view.worktreeOrder))) return null;
          return { worktreeOrder: keys, read: [] };
        });
      } finally {
        if (follow.pendingOrder === keys) {
          follow.pendingOrder = undefined;
          follow.draggedFrom = undefined;
          publish();
        }
      }
    },

    /** Hands this desktop's local order to an owner that stores none. */
    async importOrder(workspaceId: string, rowKeys: readonly string[]): Promise<void> {
      const keys = [...new Set(rowKeys)];
      const follow = follows.get(workspaceId);
      if (!follow || follow.importing || keys.length === 0 || follow.view?.worktreeOrder?.length !== 0) return;
      follow.importing = true;
      try {
        await write(follow, (view) => (view.worktreeOrder?.length === 0 ? { worktreeOrder: keys, read: [] } : null));
      } finally {
        follow.importing = false;
      }
    },

    /** Marks the episode a viewed pane shows as read; a newer episode stays unread. */
    async markRead(workspaceId: string, leafId: string): Promise<void> {
      const follow = follows.get(workspaceId);
      const seen = follow?.view?.marks.find((mark) => mark.leafId === leafId && mark.readAt === undefined);
      if (!follow || !seen) return;
      const read = { leafId, episodeId: seen.episodeId };
      await write(follow, (view) =>
        view.marks.some((mark) => mark.leafId === leafId && mark.episodeId === read.episodeId && mark.readAt === undefined)
          ? { read: [read] }
          : null);
    },

    setUnreadKeys(unreadKeys: Readonly<Record<string, boolean>>): void {
      const keys = Object.keys(unreadKeys);
      if (keys.length === Object.keys(snapshot.unreadKeys).length && keys.every((key) => snapshot.unreadKeys[key])) return;
      snapshot = { ...snapshot, unreadKeys };
      notify();
    },
  };
}

export type WorkspaceViewStore = ReturnType<typeof createWorkspaceViewStore>;

export const workspaceViewStore = createWorkspaceViewStore();

export function useWorkspaceViews(): WorkspaceViewSnapshot {
  return useSyncExternalStore(workspaceViewStore.subscribe, workspaceViewStore.getSnapshot);
}

/** Local and SSH projects are read through this machine's daemon; paired ones through their host. */
export function viewOwnersOf(projects: readonly RegisteredProject[], remoteState: RemoteHostState): ViewOwner[] {
  return projects.flatMap((project): ViewOwner[] => {
    const { workspaceId, target, remoteWorkspaceId } = project;
    if (target?.kind !== "pairedDaemon") {
      return [{ workspaceId, ownerKey: "local", connect: () => localViewTransport(workspaceId) }];
    }
    const hostId = target.hostId;
    const generation = remoteState.hosts[hostId]?.generation;
    if (!generation || !remoteWorkspaceId) return [];
    return [{
      workspaceId,
      ownerKey: `${hostId}\0${generation}\0${remoteWorkspaceId}`,
      connect: () => pairedViewTransport(hostId, generation, remoteWorkspaceId),
    }];
  });
}

function localViewTransport(workspaceId: string): WorkspaceViewTransport {
  return {
    read: (afterRevision) => workspaceViewGet(workspaceId, afterRevision),
    write: (baseRevision, change) => workspaceViewPut(workspaceId, baseRevision, change),
  };
}

function pairedViewTransport(hostId: string, generation: string, remoteWorkspaceId: string): WorkspaceViewTransport {
  const adapter = createPairedDaemonProjectAdapter({ hostId, generation });
  return {
    async read(afterRevision) {
      try {
        return await adapter.viewGet(remoteWorkspaceId, afterRevision);
      } catch (error) {
        if (error instanceof PairedOperationError && error.code === "UNSUPPORTED_CAPABILITY") return null;
        throw error;
      }
    },
    write: (baseRevision, change) => adapter.viewPut(remoteWorkspaceId, baseRevision, change),
  };
}
