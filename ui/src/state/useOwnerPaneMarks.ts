// Follows the projects' view documents and ties their pane marks to this window: shows the unread ones, clears local attention for
// those read elsewhere, and marks the viewed pane's episode as read.
import { useEffect, useRef, useState, useSyncExternalStore } from "react";

import { worktreeActivityKey } from "../components/sidebar/sidebarModel";
import { getNativeWindowFocused } from "../lib/nativeWindowFocus";
import { getAttentionSnapshot } from "../lib/attentionStore";
import { isAttentionItemActive } from "../lib/attentionTypes";
import { owningBackendSessionId } from "../lib/pairedSessionOwners";
import { dispatchAttentionAction, type RegisteredProject } from "../lib/tauri";
import { remoteHostStore } from "./remoteHostStore";
import { useWorkspaceViews, viewOwnersOf, workspaceViewStore } from "./workspaceViewSync";
import { useWorkspaceActivity, type WorkspaceActivitySource, type WorkspaceState } from "./workspaceStore";

export type OwnerPaneMarksInput = {
  /** False outside the desktop shell, where there is no daemon to ask. */
  readonly enabled: boolean;
  readonly projects: readonly RegisteredProject[];
  readonly workspaceId: string;
  readonly state: WorkspaceState;
  readonly parked: ReadonlyArray<readonly [string, WorkspaceState]>;
  /** Whether the terminal area is what this window shows. */
  readonly viewing: boolean;
  readonly markSessionSeen: (sessionId: string, workspaceId: string) => void;
};

type ParkedSnapshots = OwnerPaneMarksInput["parked"];

/**
 * The snapshot list also holds the mounted workspace, rewritten on every report; subscribing to it
 * would re-render the caller each time. Its state is passed in as `state` instead.
 */
export function useParkedSnapshots(activity: WorkspaceActivitySource, workspaceId: string): ParkedSnapshots {
  return useWorkspaceActivity(
    activity,
    (views) => views.parkedSnapshots.filter(([id]) => id !== workspaceId),
    sameSnapshots,
  );
}

function sameSnapshots(a: ParkedSnapshots, b: ParkedSnapshots): boolean {
  return a.length === b.length && a.every(([id, snapshot], index) => id === b[index][0] && snapshot === b[index][1]);
}

function sessionsByLeaf(state: WorkspaceState): Map<string, string> {
  const leaves = new Map<string, string>();
  for (const layout of [state.layout, ...Object.values(state.worktreeLayouts ?? {})]) {
    for (const tab of layout.tabs) {
      for (const [leafId, sessionId] of Object.entries(layout.layoutsByTabId?.[tab.id]?.sessionIdsByLeafId ?? {})) {
        if (sessionId && !leaves.has(leafId)) leaves.set(leafId, sessionId);
      }
    }
  }
  return leaves;
}

function viewedLeafId(state: WorkspaceState): string | null {
  const { layout } = state;
  const group = layout.focusedGroupId ? layout.tabGroups?.[layout.focusedGroupId] : undefined;
  const tabId = group?.activeTabId ?? layout.activeTabId;
  const panes = tabId ? layout.layoutsByTabId?.[tabId] : undefined;
  return panes?.activeLeafId ?? null;
}

export function useOwnerPaneMarks({ enabled, projects, workspaceId, state, parked, viewing, markSessionSeen }: OwnerPaneMarksInput): void {
  const { views } = useWorkspaceViews();
  const remoteState = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState);
  useEffect(() => {
    if (enabled) workspaceViewStore.follow(viewOwnersOf(projects, remoteState));
  }, [enabled, projects, remoteState]);
  useEffect(() => () => workspaceViewStore.follow([]), []);
  const handledReads = useRef(new Set<string>());
  const markSeenRef = useRef(markSessionSeen);
  markSeenRef.current = markSessionSeen;

  useEffect(() => {
    // Scoped by owner: the same path on another machine is a different row.
    const unread: Record<string, boolean> = {};
    const snapshots = [[workspaceId, state] as const, ...parked];
    for (const [ownerId, snapshot] of snapshots) {
      const marks = views[ownerId]?.marks;
      if (!marks?.length) continue;
      const leaves = sessionsByLeaf(snapshot);
      for (const mark of marks) {
        const sessionId = leaves.get(mark.leafId);
        const session = sessionId ? snapshot.sessions[sessionId] : undefined;
        if (!sessionId || !session) continue;
        if (mark.readAt === undefined) {
          const path = session.worktreePath ?? session.cwd;
          if (path) unread[worktreeActivityKey(ownerId, path)] = true;
          continue;
        }
        const key = `${ownerId}\0${mark.leafId}\0${mark.episodeId}`;
        if (handledReads.current.has(key)) continue;
        handledReads.current.add(key);
        const backend = session.backendSessionId ? owningBackendSessionId(sessionId, session.backendSessionId) : null;
        const active = getAttentionSnapshot().items.filter((candidate) =>
          candidate.key.type === "session" && candidate.key.backendSessionId === backend && isAttentionItemActive(candidate));
        const item = active.find((candidate) => candidate.episodeId === mark.episodeId);
        // A newer prompt this window already shows was not what the other machine read.
        if (!item && active.some((candidate) => candidate.episodeId)) continue;
        markSeenRef.current(sessionId, ownerId);
        if (item) {
          void dispatchAttentionAction({ type: "acknowledge", key: item.key }).catch((error) =>
            console.warn("Could not acknowledge a mark read elsewhere:", error));
        }
      }
    }
    workspaceViewStore.setUnreadKeys(unread);
  }, [parked, state, views, workspaceId]);

  // A pane is only "viewed" while its window has focus, so focus changes re-run the read.
  const [, setFocusChange] = useState(0);
  useEffect(() => {
    const update = () => setFocusChange((change) => change + 1);
    window.addEventListener("focus", update);
    window.addEventListener("blur", update);
    window.addEventListener("ferryx:window-focused", update);
    return () => {
      window.removeEventListener("focus", update);
      window.removeEventListener("blur", update);
      window.removeEventListener("ferryx:window-focused", update);
    };
  }, []);
  // Focusing a native terminal blurs the webview, so the window's own focus wins.
  const focused = getNativeWindowFocused() ?? document.hasFocus();
  const leafId = viewing && focused ? viewedLeafId(state) : null;
  const marks = views[workspaceId]?.marks;
  useEffect(() => {
    if (!leafId) return;
    void workspaceViewStore.markRead(workspaceId, leafId).catch((error) =>
      console.warn("Could not mark a viewed pane as read:", error));
  }, [leafId, marks, workspaceId]);
}
