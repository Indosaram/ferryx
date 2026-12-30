// Maho Today: the vertical, per-Space tab list.
//
// Today is the only section that is not shared across Spaces, so the list is
// keyed on the active Space and its rows carry the worktree tag (a browser tab
// opened from a worktree split) plus hover close and a pin action.

import { useDroppable } from "@dnd-kit/core";
import { SortableContext, verticalListSortingStrategy } from "@dnd-kit/sortable";
import { useCallback, useRef } from "react";

import {
  findRemoteLiveTabForTab,
  type LiveViewOffer,
  type LocalWorkspaceKeysLookup,
  type RemoteLiveTabsLookup,
} from "../../../lib/syncedTabBehavior";
import {
  browserStore,
  selectActiveBrowserId,
  selectTodayTabs,
  shallowArrayEqual,
  useBrowserStore,
  type BrowserStore,
  type BrowserStoreTab,
} from "../../../state/browserStore";
import { MahoBrowserTabRow } from "./MahoBrowserTabRow";
import { closeMahoTabFromRow, mahoDragId } from "./mahoBrowserTabActions";
import type { SyncedTabActions } from "./mahoTabContextMenu";

function useStableTabDragIds(tabs: readonly BrowserStoreTab[]): string[] {
  const cacheRef = useRef<{ browserIds: string[]; dragIds: string[] }>({ browserIds: [], dragIds: [] });
  const prev = cacheRef.current;
  if (
    prev.browserIds.length === tabs.length
    && prev.browserIds.every((id, index) => id === tabs[index].browserId)
  ) {
    return prev.dragIds;
  }
  const browserIds = tabs.map((tab) => tab.browserId);
  const dragIds = browserIds.map((tabId) => mahoDragId({ kind: "tab", tabId }));
  cacheRef.current = { browserIds, dragIds };
  return dragIds;
}

export type MahoTodayListProps = {
  store?: BrowserStore;
  spaceId?: string;
  activeBrowserId?: string | null;
  onActivateTab?: (browserId: string) => void;
  /** Absent on a host with no pane system (the mobile app); the row then omits the action. */
  onOpenBesideTerminal?: (browserId: string) => void;
  /** A row's x ended this tab's session; the host drops any pane that still shows it. */
  onSessionClosed?: (browserId: string) => void;
  localWorkspaceKeys?: LocalWorkspaceKeysLookup;
  remoteLiveTabsByTabId?: RemoteLiveTabsLookup;
  onViewLiveOnMachine?: (browserId: string, offer: LiveViewOffer) => void;
  syncedTabActions?: SyncedTabActions;
};

export function MahoTodayList({
  store = browserStore,
  spaceId,
  activeBrowserId,
  onActivateTab,
  onOpenBesideTerminal,
  onSessionClosed,
  localWorkspaceKeys,
  remoteLiveTabsByTabId,
  onViewLiveOnMachine,
  syncedTabActions,
}: MahoTodayListProps) {
  const localMachineId = useBrowserStore((state) => state.localMachineId, store);
  const tabs = useBrowserStore(
    (state) => selectTodayTabs(state, spaceId ?? state.activeSpaceId),
    store,
    shallowArrayEqual,
  );
  const storeActiveBrowserId = useBrowserStore(
    (state) => selectActiveBrowserId(state, spaceId ?? state.activeSpaceId),
    store,
  );
  const selectedBrowserId = activeBrowserId ?? storeActiveBrowserId;
  const { setNodeRef, isOver } = useDroppable({ id: mahoDragId({ kind: "section", section: "today" }) });
  const dragIds = useStableTabDragIds(tabs);

  const onActivateTabRef = useRef(onActivateTab);
  onActivateTabRef.current = onActivateTab;
  const onSessionClosedRef = useRef(onSessionClosed);
  onSessionClosedRef.current = onSessionClosed;

  const activate = useCallback((browserId: string) => {
    if (onActivateTabRef.current) {
      onActivateTabRef.current(browserId);
      return;
    }
    store.touch(browserId);
  }, [store]);

  const handleCloseTab = useCallback((browserId: string) => {
    closeMahoTabFromRow(store, browserId, onSessionClosedRef.current);
  }, [store]);

  return (
    <section
      ref={setNodeRef}
      className="maho-today"
      aria-label="Today"
      data-over={isOver ? "true" : undefined}
      data-empty={tabs.length === 0 ? "true" : undefined}
    >
      {tabs.length === 0 ? (
        null
      ) : (
        <SortableContext
          items={dragIds}
          strategy={verticalListSortingStrategy}
        >
          {tabs.map((tab) => (
            <MahoBrowserTabRow
              key={tab.browserId}
              store={store}
              tab={tab}
              sectionLabel="Today"
              active={tab.browserId === selectedBrowserId}
              onActivate={activate}
              onClose={handleCloseTab}
              onOpenBesideTerminal={onOpenBesideTerminal}
              localWorkspaceKeys={localWorkspaceKeys}
              remoteLiveTab={findRemoteLiveTabForTab(tab, remoteLiveTabsByTabId, localMachineId)}
              onViewLiveOnMachine={onViewLiveOnMachine}
              syncedTabActions={syncedTabActions}
            />
          ))}
        </SortableContext>
      )}
    </section>
  );
}
