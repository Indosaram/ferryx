// The Maho browser sidebar: composed from its sections and styled directly
// through Ferryx's live semantic theme tokens (`--worktree-sidebar`, `--panel`,
// `--border`, `--ring`, etc.) via `maho.css` and `surfaces/sidebar.css`.
//
// Sections that belong to other todos arrive as slots (`agentSection` for Todo 14,
// `nowPlayingSlot` for Todo 13, `libraryContent` for Todo 12), which means those
// todos mount their work here without editing this file. The one dnd-kit
// `DndContext` lives here because a tab must be draggable between Favorites,
// Pinned, a Folder and Today in a single drag session.

import { DndContext, PointerSensor, KeyboardSensor, closestCenter, useSensor, useSensors, type DragEndEvent } from "@dnd-kit/core";
import { sortableKeyboardCoordinates } from "@dnd-kit/sortable";
import { X } from "lucide-react";
import { useCallback, useState, type CSSProperties, type ReactNode } from "react";

import {
  browserStore,
  selectAgentTabs,
  selectFocusedBrowserId,
  selectSpaceList,
  shallowArrayEqual,
  useBrowserStore,
  type BrowserAgentTab,
  type BrowserStore,
} from "../../../state/browserStore";
import type { BrowserSyncStatus } from "../../../lib/browserSync";
import { useBrowserTabNavigation } from "../../../lib/browserTabNavigation";
import { isMacHost } from "../../../lib/platform";
import type {
  LiveViewOffer,
  LocalWorkspaceKeysLookup,
  RemoteLiveTabsLookup,
} from "../../../lib/syncedTabBehavior";
import { MAC_TRAFFIC_LIGHT_CLEARANCE, MAC_TRAFFIC_LIGHT_OVERHANG } from "../../activity/DesktopActivityBar";
import { MahoCreateSpace } from "./MahoCreateSpace";
import { MahoActionRow } from "./MahoActionRow";
import { MahoFavoritesGrid } from "./MahoFavoritesGrid";
import { MahoPinnedSection, MahoSpaceHeader } from "./MahoPinnedSection";
import { MahoSidebarFooter } from "./MahoSidebarFooter";
import { MahoSidebarTopBar } from "./MahoSidebarTopBar";
import { MahoSyncStatusBadge } from "./MahoSyncStatusBadge";
import { MahoTodayList } from "./MahoTodayList";
import { applyMahoDrop, displayHost, parseMahoDragId } from "./mahoBrowserTabActions";
import type { ThemeAppearance } from "../../../lib/themePalettes";
import type { SyncedTabActions } from "./mahoTabContextMenu";
import "./maho.css";
import "./surfaces/sidebar.css";

export type MahoBrowserSidebarProps = {
  store?: BrowserStore;
  /** Space to render; defaults to the store's active Space. */
  spaceId?: string;
  scheme?: ThemeAppearance;
  collapsed?: boolean;
  onToggleSidebar?: () => void;
  /** Active Space's tab, if the caller already knows it (and keeps it in sync). */
  activeBrowserId?: string | null;
  canGoBack?: boolean;
  canGoForward?: boolean;
  onBack?: () => void;
  onForward?: () => void;
  onReload?: () => void;
  onActivateTab?: (browserId: string) => void;
  /** Puts a tab in a pane beside the focused terminal. Absent where no pane system exists. */
  onOpenBesideTerminal?: (browserId: string) => void;
  /** A row's x ended this tab's session; the host drops any pane that still shows it. */
  onSessionClosed?: (browserId: string) => void;
  onOpenCommandBar?: () => void;
  onNewTab?: () => void;
  onTidy?: () => void;
  onCopyUrl?: (url: string) => void;
  /** Todo 14: agent tasks / control activity chip. */
  controlActivity?: ReactNode;
  agentSection?: ReactNode;
  /** Todo 13: Now Playing card. */
  nowPlayingSlot?: ReactNode;
  /** Todo 12: Library rail + list, shown instead of the tab body when open. */
  libraryContent?: ReactNode;
  libraryOpen?: boolean;
  onToggleLibrary?: () => void;
  /** Optional compact tools strip (Adblock, Sub-profiles, Lasso, Autocomplete, drawer switches). */
  sidebarToolsSlot?: ReactNode;
  /** Optional alternate sidebar panel ("tabs" shows the regular tab tree). */
  activeDrawerPanel?: "tabs" | "routines" | "channels";
  routinesContent?: ReactNode;
  channelsContent?: ReactNode;
  agentPanelOpen?: boolean;
  onToggleAgentPanel?: () => void;
  /** Optional sync status override (defaults to live daemon sync status in Tauri). */
  syncStatus?: BrowserSyncStatus | null;
  onOpenSyncSettings?: (section: "account" | "browser") => void;
  /** Local workspace keys on this machine (gates worktree tag visibility). */
  localWorkspaceKeys?: LocalWorkspaceKeysLookup;
  /** Live tabs currently open on other online paired machines, indexed by `tabId`. */
  remoteLiveTabsByTabId?: RemoteLiveTabsLookup;
  /** Opens a synced tab through `RemoteBrowserPane` on the remote machine. */
  onViewLiveOnMachine?: (browserId: string, offer: LiveViewOffer) => void;
  /** Extension hook for synced-tab context-menu actions (Todo 14 & Todo 15). */
  syncedTabActions?: SyncedTabActions;
  /** Opens/focuses an agent-opened tab without promoting it into shared tabs. */
  onSelectAgentTab?: (agentTab: BrowserAgentTab) => void;
  /** Promotes a device-local agent tab into a shared tab in the active Space. */
  onKeepAgentTab?: (agentTab: BrowserAgentTab) => void;
};

export function MahoBrowserSidebar({
  store = browserStore,
  spaceId,
  scheme = "dark",
  collapsed = false,
  onToggleSidebar,
  activeBrowserId,
  canGoBack,
  canGoForward,
  onBack,
  onForward,
  onReload,
  onActivateTab,
  onOpenBesideTerminal,
  onSessionClosed,
  onNewTab,
  onTidy,
  controlActivity,
  agentSection,
  nowPlayingSlot,
  libraryContent,
  libraryOpen = false,
  onToggleLibrary,
  sidebarToolsSlot,
  activeDrawerPanel = "tabs",
  routinesContent,
  channelsContent,
  agentPanelOpen = false,
  onToggleAgentPanel,
  syncStatus,
  onOpenSyncSettings,
  localWorkspaceKeys,
  remoteLiveTabsByTabId,
  onViewLiveOnMachine,
  syncedTabActions,
  onSelectAgentTab,
  onKeepAgentTab,
}: MahoBrowserSidebarProps) {
  const [creatingSpace, setCreatingSpace] = useState(false);
  const space = useBrowserStore(
    (snapshot) => snapshot.spaces[spaceId ?? snapshot.activeSpaceId] ?? selectSpaceList(snapshot)[0],
    store,
  );
  const agentTabs = useBrowserStore(selectAgentTabs, store, shallowArrayEqual);
  const lastRegistryError = useBrowserStore((snapshot) => snapshot.lastRegistryError, store);
  const selectedBrowserId = useBrowserStore(
    (snapshot) => activeBrowserId ?? selectFocusedBrowserId(snapshot, space?.id),
    store,
  );
  const selectedCanGoBack = useBrowserStore(
    (snapshot) => Boolean(selectedBrowserId ? snapshot.tabs[selectedBrowserId]?.canGoBack : false),
    store,
  );
  const selectedCanGoForward = useBrowserStore(
    (snapshot) => Boolean(selectedBrowserId ? snapshot.tabs[selectedBrowserId]?.canGoForward : false),
    store,
  );
  const navigation = useBrowserTabNavigation(
    selectedBrowserId ?? "",
    selectedCanGoBack,
    selectedCanGoForward,
  );
  const resolvedCanGoBack = canGoBack ?? navigation.canGoBack;
  const resolvedCanGoForward = canGoForward ?? navigation.canGoForward;

  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 4 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  );

  const handleDragEnd = useCallback(
    (event: DragEndEvent) => {
      const { active, over } = event;
      if (!over || active.id === over.id) return;
      const from = parseMahoDragId(String(active.id));
      const to = parseMahoDragId(String(over.id));
      if (!from || !to) return;
      applyMahoDrop(store, from, to);
    },
    [store],
  );

  if (!space) return null;

  return (
    <DndContext sensors={sensors} collisionDetection={closestCenter} onDragEnd={handleDragEnd}>
      <aside
        className="maho-sidebar"
        data-slot="sidebar-inner"
        aria-label={`Browser sidebar, ${space.name} Space`}
        data-collapsed={collapsed ? "true" : undefined}
        data-maho-space={space.id}
        data-maho-scheme={scheme}
        data-creating-space={creatingSpace ? "true" : undefined}
        style={{
          "--maho-traffic-light-clearance": `${isMacHost() ? MAC_TRAFFIC_LIGHT_OVERHANG : 0}px`,
          "--maho-traffic-light-top-clearance": `${isMacHost() ? MAC_TRAFFIC_LIGHT_CLEARANCE : 0}px`,
        } as CSSProperties}
      >
        <MahoSidebarTopBar
          showNavigation={false}
          collapsed={collapsed}
          onToggleSidebar={onToggleSidebar}
          canGoBack={resolvedCanGoBack}
          canGoForward={resolvedCanGoForward}
          onBack={onBack}
          onForward={onForward}
          onReload={onReload}
          controlActivity={controlActivity}
          agentPanelOpen={agentPanelOpen}
          onToggleAgentPanel={onToggleAgentPanel}
        />
        {sidebarToolsSlot ? (
          <div
            className="flex flex-wrap items-center gap-1 px-2 py-1"
            data-testid="maho-sidebar-tools-slot"
          >
            {sidebarToolsSlot}
          </div>
        ) : null}
        {libraryOpen && libraryContent ? (
          <div className="maho-sidebar__library">{libraryContent}</div>
        ) : activeDrawerPanel === "routines" && routinesContent ? (
          <div className="maho-sidebar__library" data-testid="maho-sidebar-routines-slot">
            {routinesContent}
          </div>
        ) : activeDrawerPanel === "channels" && channelsContent ? (
          <div className="maho-sidebar__library" data-testid="maho-sidebar-channels-slot">
            {channelsContent}
          </div>
        ) : (
          <>
            <MahoFavoritesGrid
              store={store}
              activeBrowserId={selectedBrowserId}
              onActivateTab={onActivateTab}
              onOpenBesideTerminal={onOpenBesideTerminal}
              onSessionClosed={onSessionClosed}
              remoteLiveTabsByTabId={remoteLiveTabsByTabId}
              onViewLiveOnMachine={onViewLiveOnMachine}
              syncedTabActions={syncedTabActions}
            />
            <MahoSpaceHeader store={store} space={space} />
            {agentSection ? <div className="maho-sidebar__agents">{agentSection}</div> : null}
            {agentTabs.length > 0 ? (
              <section
                className="maho-agent-tabs"
                aria-label="Agents"
                data-testid="maho-agent-tabs-group"
              >
                <div className="maho-agent-tabs__heading">Agents</div>
                <ul className="maho-agent-tabs__list">
                  {agentTabs.map((agentTab) => {
                    const label = agentTab.title?.trim() || (agentTab.url ? displayHost(agentTab.url) : agentTab.tabId);
                    return (
                      <li key={agentTab.tabId} className="flex items-center gap-1">
                        <button
                          type="button"
                          className="maho-agent-tabs__item min-w-0 flex-1"
                          title={agentTab.url ?? label}
                          onClick={() => {
                            if (onSelectAgentTab) {
                              onSelectAgentTab(agentTab);
                            } else if (store.getState().tabs[agentTab.browserId]) {
                              onActivateTab?.(agentTab.browserId);
                            }
                          }}
                        >
                          <span className="truncate">{label}</span>
                        </button>
                        <button
                          type="button"
                          data-testid="maho-agent-tab-keep"
                          aria-label={`Keep ${label}`}
                          className="shrink-0 rounded px-1.5 py-0.5 text-[11px] opacity-80 hover:opacity-100"
                          onClick={(event) => {
                            event.stopPropagation();
                            if (onKeepAgentTab) {
                              onKeepAgentTab(agentTab);
                            } else {
                              store.keepAgentTab(agentTab.tabId, space.id);
                            }
                          }}
                        >
                          Keep
                        </button>
                      </li>
                    );
                  })}
                </ul>
              </section>
            ) : null}
            <div className="maho-sidebar__body">
              <MahoPinnedSection
                store={store}
                spaceId={space.id}
                showSpaceHeader={false}
                activeBrowserId={selectedBrowserId}
                onActivateTab={onActivateTab}
                onOpenBesideTerminal={onOpenBesideTerminal}
                onSessionClosed={onSessionClosed}
                localWorkspaceKeys={localWorkspaceKeys}
                remoteLiveTabsByTabId={remoteLiveTabsByTabId}
                onViewLiveOnMachine={onViewLiveOnMachine}
                syncedTabActions={syncedTabActions}
              />
              <div className="maho-sidebar__separator" aria-hidden="true" />
              <MahoActionRow store={store} spaceId={space.id} onNewTab={onNewTab} onTidy={onTidy} />
              <MahoTodayList
                store={store}
                spaceId={space.id}
                activeBrowserId={selectedBrowserId}
                onActivateTab={onActivateTab}
                onOpenBesideTerminal={onOpenBesideTerminal}
                onSessionClosed={onSessionClosed}
                localWorkspaceKeys={localWorkspaceKeys}
                remoteLiveTabsByTabId={remoteLiveTabsByTabId}
                onViewLiveOnMachine={onViewLiveOnMachine}
                syncedTabActions={syncedTabActions}
              />
            </div>
          </>
        )}
        {nowPlayingSlot ? <div className="maho-sidebar__now-playing">{nowPlayingSlot}</div> : null}
        {lastRegistryError ? (
          <div className="maho-registry-error" role="alert" data-testid="maho-registry-error">
            <span className="maho-registry-error__text">{lastRegistryError.message}</span>
            <button
              type="button"
              className="maho-registry-error__dismiss"
              aria-label="Dismiss sync error"
              onClick={() => store.clearRegistryError()}
            >
              <X aria-hidden="true" />
            </button>
          </div>
        ) : null}
        <MahoSyncStatusBadge status={syncStatus} onOpenSettings={onOpenSyncSettings} />
        <MahoSidebarFooter store={store} libraryOpen={libraryOpen} onToggleLibrary={onToggleLibrary} creating={creatingSpace} onCreateSpace={() => setCreatingSpace((current) => !current)} />
        {creatingSpace ? <MahoCreateSpace store={store} onDone={() => setCreatingSpace(false)} /> : null}
      </aside>
    </DndContext>
  );
}
