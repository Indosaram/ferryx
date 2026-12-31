import { useEffect, useRef, type Dispatch, type SetStateAction } from "react";

import { readSharedTabPanes, type SharedTabPane } from "./remoteSidebarSource";
import type { RemoteSidebarSelection } from "./remoteSidebarLive";
import { frameOf, type RemoteSidebarMachine } from "./useRemoteSidebarModel";

/** Owner events after which the shared layout or the sessions it names may differ. */
const LAYOUT_EVENTS = new Set(["workspaceLayoutChanged", "inventoryInvalidated", "sessionStarted", "sessionExited"]);

/** The label a tab has until someone or its program names it. */
const UNNAMED_TAB = "Terminal";

/**
 * `tabs` in the order of the shared layout and under the names given there. A running session the
 * layout does not name stays, last, so work is never out of reach.
 */
export function arrangeBySharedLayout<Tab extends { sessionId?: string | null; label: string }>(
  tabs: readonly Tab[],
  panes: readonly SharedTabPane[],
): Tab[] {
  const places = new Map(panes.map((pane, index) => [pane.sessionId, { index, label: pane.label }]));
  const placeOf = (tab: Tab) => places.get(tab.sessionId ?? "");
  return tabs
    .map((tab) => {
      const label = placeOf(tab)?.label;
      return label && label !== UNNAMED_TAB && label !== tab.label ? { ...tab, label } : tab;
    })
    .sort((a, b) => (placeOf(a)?.index ?? panes.length) - (placeOf(b)?.index ?? panes.length));
}

/** Tells `onPanes` the panes of the worktree on screen as every device orders them; none until they were read. */
export function useSharedTabPanes(
  machine: RemoteSidebarMachine | null,
  selection: RemoteSidebarSelection | null,
  onPanes: Dispatch<SetStateAction<readonly SharedTabPane[]>>,
): void {
  const machineRef = useRef(machine);
  machineRef.current = machine;
  const connection = machine?.fetchLike ? `${machine.machineId}\u0000${machine.connectionId ?? ""}` : null;
  const workspaceId = selection?.workspaceId;
  const worktreeSlug = selection?.worktreeSlug ?? null;
  const worktreePath = selection?.worktreePath ?? null;

  useEffect(() => {
    onPanes((current) => (current.length === 0 ? current : []));
    const current = machineRef.current;
    if (connection === null || !current?.fetchLike || !workspaceId) return;
    const { fetchLike } = current;
    let stopped = false;
    let reading = false;
    let stale = false;
    const read = async () => {
      stale = true;
      if (reading) return;
      reading = true;
      while (stale && !stopped) {
        stale = false;
        // A failed read keeps the order shown; the owner's next event reads again.
        const next = await readSharedTabPanes(fetchLike, { workspaceId, worktreeSlug, worktreePath });
        if (next && !stopped) {
          onPanes((shown) => (JSON.stringify(shown) === JSON.stringify(next) ? shown : next));
        }
      }
      reading = false;
    };
    const unsubscribe = current.subscribe((frame) => {
      const event = frameOf(frame);
      if (typeof event?.type !== "string" || !LAYOUT_EVENTS.has(event.type)) return;
      if (typeof event.workspaceId !== "string" || event.workspaceId === workspaceId) void read();
    });
    void read();
    return () => {
      stopped = true;
      unsubscribe();
    };
  }, [connection, onPanes, workspaceId, worktreePath, worktreeSlug]);
}
