import { useEffect, useRef, type Dispatch, type SetStateAction } from "react";

import { stripLegacyOrdinal } from "../lib/tabTitle";
import { rememberLayoutPlaces } from "./remoteSessionInventory";
import { readSharedTabPanes, type SharedTabPane } from "./remoteSidebarSource";
import type { RemoteSidebarSelection } from "./remoteSidebarLive";
import { frameOf, type RemoteSidebarMachine } from "./useRemoteSidebarModel";

/** Owner events after which the shared layout or the sessions it names may differ. */
const LAYOUT_EVENTS = new Set(["workspaceLayoutChanged", "inventoryInvalidated", "sessionStarted", "sessionExited"]);

/** The label a tab has until someone or its program names it. */
const UNNAMED_TAB = "Terminal";

/** The first wait after a failed read; it doubles up to the longest. */
const RETRY_FIRST_MS = 1_000;
const RETRY_LONGEST_MS = 30_000;

/** `tabs` in the order of the shared layout; a session it does not name goes last. */
export function orderBySharedLayout<Tab extends { sessionId?: string | null }>(
  tabs: readonly Tab[],
  panes: readonly SharedTabPane[],
): Tab[] {
  const places = new Map(panes.map((pane, index) => [pane.sessionId, index]));
  const indexOf = (tab: Tab) => places.get(tab.sessionId ?? "") ?? panes.length;
  return [...tabs].sort((a, b) => indexOf(a) - indexOf(b));
}

/**
 * `tabs` in the order of the shared layout and under the names given there, as a desktop names its
 * tabs. The name a person gave a tab goes to all its panes, the automatic one only to a pane without a
 * name of its own. A running session the layout does not name stays, last, so work is never out of reach.
 */
export function arrangeBySharedLayout<Tab extends {
  sessionId?: string | null;
  label: string;
  givenName?: string;
  tabLabel?: string;
  agentType?: string | null;
  unnamed?: true;
  pane?: { unnamed?: true } | null;
}>(
  tabs: readonly Tab[],
  panes: readonly SharedTabPane[],
): Tab[] {
  const places = new Map(panes.map((pane) => [pane.sessionId, pane]));
  const labelled = tabs.map((tab) => {
    const place = places.get(tab.sessionId ?? "");
    if (place?.givenName) return { ...tab, label: place.givenName, givenName: place.givenName };
    const named = !(tab.unnamed ?? tab.pane?.unnamed) && tab.label !== UNNAMED_TAB;
    if (!place || named) return tab;
    const label = stripLegacyOrdinal(place.label ?? "") || UNNAMED_TAB;
    // An agent's own name says more than "Terminal", on a desktop too.
    if (tab.agentType) return label === UNNAMED_TAB ? tab : { ...tab, label };
    return { ...tab, label, tabLabel: label };
  });
  return orderBySharedLayout(labelled, panes);
}

/** `options` with the names people gave the tabs of their sessions. */
export function nameBySharedLayout<Option extends { sessionId?: string | null; sessionLabel?: string; givenName?: string }>(
  options: Option[],
  panes: readonly SharedTabPane[],
): Option[] {
  const names = new Map(panes.flatMap(({ sessionId, givenName }) => (givenName ? [[sessionId, givenName] as const] : [])));
  if (names.size === 0) return options;
  return options.map((option) => {
    const givenName = names.get(option.sessionId ?? "");
    return givenName ? { ...option, sessionLabel: givenName, givenName } : option;
  });
}

/**
 * Tells `onPanes` the panes of the worktree on screen as every device orders them; none until they were read.
 * `onMisplaced` runs when the layout has a session that the machine's listing names no worktree for:
 * listings parsed from then on place it, so the list must be read again.
 */
export function useSharedTabPanes(
  machine: RemoteSidebarMachine | null,
  selection: RemoteSidebarSelection | null,
  onPanes: Dispatch<SetStateAction<readonly SharedTabPane[]>>,
  onMisplaced?: () => void,
): void {
  const onMisplacedRef = useRef(onMisplaced);
  onMisplacedRef.current = onMisplaced;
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
    let retryDelay = RETRY_FIRST_MS;
    let retry: ReturnType<typeof setTimeout> | undefined;
    const read = async () => {
      stale = true;
      if (reading) return;
      reading = true;
      clearTimeout(retry);
      let failed = false;
      while (stale && !stopped) {
        stale = false;
        // A failed read keeps the order shown.
        const next = await readSharedTabPanes(fetchLike, { workspaceId, worktreeSlug, worktreePath });
        failed = next === null;
        if (next === "noLayoutRoute") retryDelay = RETRY_FIRST_MS;
        if (Array.isArray(next) && !stopped) {
          retryDelay = RETRY_FIRST_MS;
          const ids = next.map((pane) => pane.sessionId);
          rememberLayoutPlaces(workspaceId, worktreeSlug, ids);
          if (worktreeSlug && machineRef.current?.inventory?.entries.some((entry) =>
            entry.worktreeSlug === null && entry.workspaceId === workspaceId && ids.includes(entry.sessionId))) onMisplacedRef.current?.();
          onPanes((shown) => (JSON.stringify(shown) === JSON.stringify(next) ? shown : next));
        }
      }
      reading = false;
      if (failed && !stopped) {
        retry = setTimeout(() => void read(), retryDelay);
        retryDelay = Math.min(retryDelay * 2, RETRY_LONGEST_MS);
      }
    };
    const onVisibility = () => {
      if (document.visibilityState !== "visible") return;
      retryDelay = RETRY_FIRST_MS;
      void read();
    };
    document.addEventListener("visibilitychange", onVisibility);
    const unsubscribe = current.subscribe((frame) => {
      const event = frameOf(frame);
      if (typeof event?.type !== "string" || !LAYOUT_EVENTS.has(event.type)) return;
      if (typeof event.workspaceId === "string" && event.workspaceId !== workspaceId) return;
      retryDelay = RETRY_FIRST_MS;
      void read();
    });
    void read();
    return () => {
      stopped = true;
      clearTimeout(retry);
      document.removeEventListener("visibilitychange", onVisibility);
      unsubscribe();
    };
  }, [connection, onPanes, workspaceId, worktreePath, worktreeSlug]);
}
