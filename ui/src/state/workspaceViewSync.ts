// Follows each project's view document on the daemon that owns its panes: the worktree order and
// the unread and needs-input marks every desktop of that owner shares.
import { useSyncExternalStore } from "react";

import { createPairedDaemonProjectAdapter, PairedOperationError } from "../lib/pairedDaemonProject";
import { isStructuredIpcError, workspaceViewGet, workspaceViewPut, type RegisteredProject } from "../lib/tauri";
import { isOwnerUnreached, type PaneMarkRead, type WorkspaceView } from "../lib/workspaceView";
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
  /** Whether a shown order still waits for an owner that could not be reached. */
  readonly unsentOrder: boolean;
  /** Whether an owner refused the last dropped order. */
  readonly refusedOrder: boolean;
};

const UNSUPPORTED_REPROBE_MS = 10 * 60_000;
const RECONNECT_MAX_MS = 30_000;
const MIN_POLL_INTERVAL_MS = 1_000;
const MAX_WRITE_ROUNDS = 4;

type Follow = {
  readonly ownerKey: string;
  readonly transport: WorkspaceViewTransport;
  view?: WorkspaceView;
  /**
   * The last read failed, so `view` may not be the document its owner answers with next: an equal
   * revision proves nothing until it is read again.
   */
  stale?: boolean;
  /** Episodes read here whose write did not reach the owner, by leaf; sent again with its next answer. */
  readonly unsentReads: Map<string, string>;
  /** Settles with the owner's first answer, or when the follow stops. */
  readonly answered: Promise<void>;
  readonly noteAnswered: () => void;
  /** A dropped order shown while its write waits, is in flight or could not reach the owner. */
  pendingOrder?: string[];
  /** The order shown before the first drag that the owner has not answered. */
  draggedFrom?: readonly string[];
  /** Orders sent since then whose answer was lost: the owner may hold any of them. */
  unanswered?: (readonly string[])[];
  /** The write of `pendingOrder` failed; it is sent again with the owner's next answer. */
  unsent?: boolean;
  /** The owner refused the last dropped order; said until the next drag. */
  refused?: boolean;
  writes: Promise<void>;
  importing: boolean;
  stopped: boolean;
  wake?: () => void;
};

class ViewWriteConflict extends Error {}

/** Whether the owner answered a write with no, instead of not being reached or not ready. */
function isRefusal(error: unknown): boolean {
  if (error instanceof ViewWriteConflict) return true;
  const code = error instanceof PairedOperationError || isStructuredIpcError(error) ? error.code : null;
  return code === "INVALID_REQUEST";
}

/** Whether two orders agree on the rows both name. */
function isSameOrder(one: readonly string[], other: readonly string[]): boolean {
  const shared = one.filter((key) => other.includes(key));
  const others = other.filter((key) => one.includes(key));
  return shared.length === others.length && shared.every((key, index) => key === others[index]);
}

export function createWorkspaceViewStore() {
  const follows = new Map<string, Follow>();
  const listeners = new Set<() => void>();
  let snapshot: WorkspaceViewSnapshot = { views: {}, orders: {}, unreadKeys: {}, unsentOrder: false, refusedOrder: false };

  const notify = () => {
    for (const listener of [...listeners]) listener();
  };

  const publish = () => {
    const views: Record<string, WorkspaceView> = {};
    const orders: Record<string, readonly string[]> = {};
    for (const [workspaceId, follow] of follows) {
      if (!follow.view) {
        // The owner has not been reached yet: a drag is shown while it waits.
        if (follow.stale && follow.pendingOrder) orders[workspaceId] = follow.pendingOrder;
        continue;
      }
      const view = follow.pendingOrder
        ? { ...follow.view, worktreeOrder: follow.pendingOrder }
        : follow.view;
      views[workspaceId] = view;
      if (view.worktreeOrder.length > 0) orders[workspaceId] = view.worktreeOrder;
    }
    const sameOrders = JSON.stringify(orders) === JSON.stringify(snapshot.orders);
    // An owner that answers "unsupported" changes nothing, and subscribers must not re-render for it.
    const ids = Object.keys(views);
    const unsentOrder = [...follows.values()].some((follow) =>
      follow.unsent === true || (follow.stale === true && follow.pendingOrder !== undefined));
    const refusedOrder = [...follows.values()].some((follow) => follow.refused === true);
    if (sameOrders && unsentOrder === snapshot.unsentOrder && refusedOrder === snapshot.refusedOrder && ids.length === Object.keys(snapshot.views).length
      && ids.every((id) => views[id] === snapshot.views[id])) return;
    snapshot = { ...snapshot, views, orders: sameOrders ? snapshot.orders : orders, unsentOrder, refusedOrder };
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
        follow.stale = false;
        if (!view) {
          follow.view = undefined;
          if (follow.unsent) settle(follow);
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
        }
        if (follow.unsent && follow.pendingOrder) {
          follow.unsent = false;
          void deliver(follow, follow.pendingOrder, true).catch((error: unknown) => {
            console.warn("The owner refused a worktree order:", error);
          });
        }
        for (const [leafId, episodeId] of [...follow.unsentReads]) {
          follow.unsentReads.delete(leafId);
          void sendRead(follow, { leafId, episodeId }).catch((error: unknown) => {
            console.warn("The owner refused a read mark:", error);
          });
        }
        if (unchanged && Date.now() - startedAt < MIN_POLL_INTERVAL_MS) {
          await pause(follow, MIN_POLL_INTERVAL_MS);
        }
      } catch (error) {
        if (follow.stopped) return;
        console.warn("Workspace view read failed:", error);
        // Ask for whatever the owner holds: its revision may equal that of another document.
        after = undefined;
        follow.stale = true;
        publish();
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
        if (follow.stale) {
          const current = await follow.transport.read();
          if (follow.stopped || !current) return;
          follow.view = current;
          follow.stale = false;
          publish();
        }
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
      throw new ViewWriteConflict("Workspace view write kept conflicting");
    });
    follow.writes = next.catch(() => undefined);
    return next;
  };

  /** Marks one episode as read. A write that did not reach the owner waits for its next answer. */
  const sendRead = async (follow: Follow, read: PaneMarkRead): Promise<void> => {
    try {
      await write(follow, (view) =>
        view.marks.some((mark) => mark.leafId === read.leafId && mark.episodeId === read.episodeId && mark.readAt === undefined)
          ? { read: [read] }
          : null);
    } catch (error) {
      if (!isOwnerUnreached(error)) throw error;
      follow.unsentReads.set(read.leafId, read.episodeId);
    }
  };

  /** Ends a drag: from here on the owner's document is what is shown. */
  const settle = (follow: Follow) => {
    follow.pendingOrder = undefined;
    follow.draggedFrom = undefined;
    follow.unanswered = undefined;
    follow.unsent = false;
  };

  /**
   * Sends a dropped order, which is shown until the owner has it, refuses it or, when it is only
   * sent late (`ifUnmoved`), has another desktop's order by then. An unreachable owner leaves it
   * shown and unsent. Rejects when the owner refuses it.
   */
  const deliver = async (follow: Follow, keys: string[], ifUnmoved: boolean): Promise<void> => {
    let unsent = false;
    let sent = false as boolean;
    try {
      if (ifUnmoved) await follow.answered;
      await write(follow, (view) => {
        const ours = [follow.draggedFrom ?? [], ...(follow.unanswered ?? [])];
        if (ifUnmoved && (follow.pendingOrder !== keys || !ours.some((order) => isSameOrder(order, view.worktreeOrder)))) return null;
        sent = true;
        return { worktreeOrder: keys, read: [] };
      });
      // A newer drag that is still waiting was made from an order the owner now has.
      if (sent && follow.pendingOrder && follow.pendingOrder !== keys) {
        follow.draggedFrom = keys;
        follow.unanswered = undefined;
      }
    } catch (error) {
      if (isRefusal(error)) {
        if (follow.pendingOrder === keys) follow.refused = true;
        throw error;
      }
      console.warn("Worktree order not sent; it waits for its owner:", error);
      unsent = true;
      const known = follow.unanswered ?? [];
      if (sent && follow.pendingOrder && !known.some((order) => order.join("\0") === keys.join("\0"))) follow.unanswered = [...known, keys];
    } finally {
      if (follow.pendingOrder === keys) {
        if (unsent) follow.unsent = true;
        else settle(follow);
        publish();
      }
    }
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
          unsentReads: new Map(),
          writes: Promise.resolve(),
          importing: false,
          stopped: false,
        };
        follows.set(workspaceId, follow);
        void run(follow);
      }
      if (dropped) publish();
    },

    /** A later drag that no owner has to store worked, so an earlier refusal is out of date. */
    clearRefusedOrder(): void {
      for (const follow of follows.values()) follow.refused = false;
      publish();
    },

    /**
     * A drag, ignored for an older owner. One made while the owner cannot be reached is kept, and sent with its next answer
     * only if the owner still has the rows in the order they were dragged from (`fromKeys`):
     * another desktop's newer order wins. Rejects when the owner refuses the order.
     */
    async reorder(workspaceId: string, rowKeys: readonly string[], fromKeys: readonly string[]): Promise<void> {
      for (const other of follows.values()) other.refused = false;
      const follow = follows.get(workspaceId);
      if (!follow) {
        publish();
        return;
      }
      // The owner refuses repeated keys.
      const keys = [...new Set(rowKeys)];
      const ifUnmoved = !follow.view || follow.unsent === true || follow.stale === true;
      // A second drag starts from the first one's result, which the owner may never have seen.
      // The owner's own order is compared later, not the shown one, which this desktop's pins change.
      const held = follow.view?.worktreeOrder;
      follow.draggedFrom ??= [...new Set(held?.length ? held : fromKeys)];
      follow.pendingOrder = keys;
      follow.unsent = false;
      publish();
      await deliver(follow, keys, ifUnmoved);
    },

    /** Hands this desktop's local order to an owner that stores none. */
    async importOrder(workspaceId: string, rowKeys: readonly string[]): Promise<void> {
      const keys = [...new Set(rowKeys)];
      const follow = follows.get(workspaceId);
      if (!follow || follow.importing || keys.length === 0 || follow.view?.worktreeOrder.length !== 0) return;
      follow.importing = true;
      try {
        await write(follow, (view) => (view.worktreeOrder.length === 0 ? { worktreeOrder: keys, read: [] } : null));
      } finally {
        follow.importing = false;
      }
    },

    /** Marks the episode a viewed pane shows as read; a newer episode stays unread. */
    async markRead(workspaceId: string, leafId: string): Promise<void> {
      const follow = follows.get(workspaceId);
      const seen = follow?.view?.marks.find((mark) => mark.leafId === leafId && mark.readAt === undefined);
      if (!follow || !seen) return;
      await sendRead(follow, { leafId, episodeId: seen.episodeId });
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
