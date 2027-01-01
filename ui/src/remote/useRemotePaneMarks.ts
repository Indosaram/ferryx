// Marks the pane on this screen as read on the daemon that owns it, through a view store of its
// own: the shared one follows the workspaces this window shows. The owner announces the change, which makes this device's sidebar read it again.
import { useEffect, useRef, useState, useSyncExternalStore } from "react";

import { createWorkspaceViewStore, type WorkspaceViewTransport } from "../state/workspaceViewSync";
import type { RemoteSidebarSelection } from "./remoteSidebarLive";
import { readRemoteView, sessionLeafIds, writeRemoteViewReads, type SidebarFetch } from "./remoteSidebarSource";
import { assignSessionsToWorktrees } from "./RemoteSidebar";
import { isAbsoluteRemotePath, isPathWithinWorktree, type RemoteSessionInventoryEntry } from "./remoteSessionInventory";
import { frameOf, SIDEBAR_CHANGED_FRAME, type RemoteSidebarMachine, type RemoteSidebarSection } from "./useRemoteSidebarModel";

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

/** `selection` with the folder of its worktree, which names its shared layout, where one listed row has that slug. */
export function withWorktreePath(
  selection: RemoteSidebarSelection | null,
  section: RemoteSidebarSection | undefined,
): RemoteSidebarSelection | null {
  if (!selection || selection.worktreePath || selection.worktreeSlug === null) return selection;
  const rows = section?.model?.projects.flatMap((project) => project.worktrees)
    .filter((node) => node.workspaceId === selection.workspaceId && node.worktreeSlug === selection.worktreeSlug) ?? [];
  return rows.length === 1 ? { ...selection, worktreePath: rows[0].path } : selection;
}

/**
 * Where the session on screen lives. Its own row says so: a pane this device holds without a desktop
 * window moves no selection. A session no row lists is where `selection` points.
 */
export function paneSelection(
  entry: RemoteSessionInventoryEntry | undefined,
  selection: RemoteSidebarSelection | null,
  section: RemoteSidebarSection | undefined,
): RemoteSidebarSelection | null {
  if (!entry) return withWorktreePath(selection, section);
  const { workspaceId, worktreeSlug, cwd } = entry;
  if (worktreeSlug !== null) return withWorktreePath({ workspaceId, worktreeSlug }, section);
  // A pane started elsewhere can sit in any worktree; the row that holds its folder names it.
  const nodes = section?.model?.projects.flatMap((project) => project.worktrees)
    .filter((node) => node.workspaceId === workspaceId) ?? [];
  const owned = isAbsoluteRemotePath(cwd) ? assignSessionsToWorktrees([entry], nodes) : null;
  const node = nodes.find((row) => owned?.has(row.key) && isPathWithinWorktree(cwd, row.path));
  if (node && node.worktreeSlug !== null) return { workspaceId, worktreeSlug: node.worktreeSlug, worktreePath: node.path };
  const worktreePath = node?.path
    ?? (selection?.workspaceId === workspaceId && selection.worktreeSlug === null ? selection.worktreePath : null);
  return { workspaceId, worktreeSlug, ...(worktreePath ? { worktreePath } : {}) };
}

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
  const [store] = useState(createWorkspaceViewStore);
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
    const unread = () => (store.getSnapshot().views[workspaceId]?.marks ?? [])
      .filter((mark) => mark.readAt === undefined && !attempted.has(`${mark.leafId}\u0000${mark.episodeId}`));
    // The leaves last read; a failed read keeps them and is made again on the owner's next event.
    let leaves: ReadonlySet<string> = new Set();
    let failed = false;
    const readViewed = async () => {
      if (unread().length === 0) return;
      const read = await sessionLeafIds(fetchLike, { workspaceId, worktreeSlug, worktreePath }, sessionId);
      if (stopped) return;
      if (!read && !failed) console.warn("Could not read which pane shows the viewed session");
      failed = read === null;
      leaves = read ?? leaves;
      for (const mark of unread()) {
        if (!leaves.has(mark.leafId)) continue;
        attempted.add(`${mark.leafId}\u0000${mark.episodeId}`);
        store.markRead(workspaceId, mark.leafId).catch((error) =>
          console.warn("Could not mark a viewed pane as read:", error));
      }
    };
    const unsubscribeStore = store.subscribe(() => void readViewed());
    const unsubscribeFrames = current.subscribe((frame) => {
      const event = frameOf(frame);
      // Any owner event proves it answers again, whichever workspace it is about.
      if (failed && (event?.type === SIDEBAR_CHANGED_FRAME || event?.type === "inventoryInvalidated")) void readViewed();
      // Marks kept on an SSH target raise no event here; a connected desktop that shows them republishes.
      if (event?.type === SIDEBAR_CHANGED_FRAME && workspaceId.startsWith("ssh:")) transport.changed();
      if (event?.type !== "inventoryInvalidated") return;
      if (typeof event.workspaceId !== "string" || event.workspaceId === workspaceId) transport.changed();
    });
    store.follow([{ workspaceId, ownerKey: connection, connect: () => transport }]);
    return () => {
      stopped = true;
      unsubscribeStore();
      unsubscribeFrames();
      store.follow([]);
    };
  }, [active, connection, sessionId, store, workspaceId, worktreePath, worktreeSlug]);
}
