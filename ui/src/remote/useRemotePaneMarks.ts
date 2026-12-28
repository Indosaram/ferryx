// Marks the pane on this screen as read on the daemon that owns it, through the same view store the
// desktop uses. The owner announces the change, which makes this device's sidebar read it again.
import { useEffect, useRef, useSyncExternalStore } from "react";

import { workspaceViewStore, type WorkspaceViewTransport } from "../state/workspaceViewSync";
import type { RemoteSidebarSelection } from "./remoteSidebarLive";
import { readRemoteView, sessionLeafIds, writeRemoteViewReads, type SidebarFetch } from "./remoteSidebarSource";
import { frameOf, type RemoteSidebarMachine } from "./useRemoteSidebarModel";

export const WORKSPACE_VIEW_CAPABILITY = "workspaceViewV1";

export type RemotePaneMarksInput = {
  /** The machine that owns the session on screen; null while none is connected. */
  readonly machine: RemoteSidebarMachine | null;
  readonly selection: RemoteSidebarSelection | null;
  readonly sessionId: string | null;
  /** The machine advertises `workspaceViewV1` to this device. */
  readonly supported: boolean;
  /** The session's terminal or chat is what this device shows. */
  readonly viewing: boolean;
};

function subscribeVisibility(listener: () => void): () => void {
  document.addEventListener("visibilitychange", listener);
  return () => document.removeEventListener("visibilitychange", listener);
}
const pageVisible = () => document.visibilityState !== "hidden";

/** Reads again only after an owner event: nothing is parked or polled from this device. */
function eventViewTransport(fetchLike: SidebarFetch, workspaceId: string): WorkspaceViewTransport & { changed(): void } {
  let stale = true;
  let wake: (() => void) | undefined;
  return {
    changed() {
      stale = true;
      wake?.();
    },
    async read(afterRevision) {
      for (;;) {
        while (!stale) await new Promise<void>((resolve) => { wake = resolve; });
        stale = false;
        const view = await readRemoteView(fetchLike, workspaceId);
        // A failed read also waits for the next event.
        if (view && view.revision !== afterRevision) return view;
      }
    },
    write: (baseRevision, change) => writeRemoteViewReads(fetchLike, workspaceId, baseRevision, change.read),
  };
}

export function useRemotePaneMarks({ machine, selection, sessionId, supported, viewing }: RemotePaneMarksInput): void {
  const machineRef = useRef(machine);
  machineRef.current = machine;
  const foreground = useSyncExternalStore(subscribeVisibility, pageVisible);
  const active = supported && viewing && foreground;
  const connection = machine?.fetchLike ? `${machine.machineId}\u0000${machine.connectionId ?? ""}` : null;
  const workspaceId = selection?.workspaceId;
  const worktreeSlug = selection?.worktreeSlug ?? null;
  const worktreePath = selection?.worktreePath ?? null;

  useEffect(() => {
    const current = machineRef.current;
    if (!active || connection === null || !current?.fetchLike || !workspaceId || !sessionId) return;
    const { fetchLike } = current;
    const transport = eventViewTransport(fetchLike, workspaceId);
    let stopped = false;
    // One attempt per episode while the pane stays on screen, so a refused write is not repeated.
    const attempted = new Set<string>();
    const unread = () => (workspaceViewStore.getSnapshot().views[workspaceId]?.marks ?? [])
      .filter((mark) => mark.readAt === undefined && !attempted.has(`${mark.leafId}\u0000${mark.episodeId}`));
    const readViewed = async () => {
      if (unread().length === 0) return;
      const leaves = await sessionLeafIds(fetchLike, { workspaceId, worktreeSlug, worktreePath }, sessionId);
      if (stopped) return;
      for (const mark of unread()) {
        if (!leaves.has(mark.leafId)) continue;
        attempted.add(`${mark.leafId}\u0000${mark.episodeId}`);
        workspaceViewStore.markRead(workspaceId, mark.leafId).catch((error) =>
          console.warn("Could not mark a viewed pane as read:", error));
      }
    };
    const unsubscribeStore = workspaceViewStore.subscribe(() => void readViewed());
    const unsubscribeFrames = current.subscribe((frame) => {
      const event = frameOf(frame);
      if (event?.type !== "inventoryInvalidated") return;
      if (typeof event.workspaceId !== "string" || event.workspaceId === workspaceId) transport.changed();
    });
    workspaceViewStore.follow([{ workspaceId, ownerKey: connection, connect: () => transport }]);
    return () => {
      stopped = true;
      unsubscribeStore();
      unsubscribeFrames();
      workspaceViewStore.follow([]);
    };
  }, [active, connection, sessionId, workspaceId, worktreePath, worktreeSlug]);
}
