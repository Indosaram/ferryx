// Count-dependent essentials layout from MahoSidebarFavoritesGridView::GetLayoutSpec.

import { useDroppable } from "@dnd-kit/core";
import { SortableContext, rectSortingStrategy, useSortable } from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { CircleAlert, EyeOff, Globe, GripVertical, PanelRight, StarOff, WandSparkles, X } from "lucide-react";
import { useEffect, useId, useRef, useState, type CSSProperties } from "react";
import { isPrivateBrowserProfileId } from "../../../lib/browserSettings";
import { useBrowserAgentAttachment } from "../../../lib/browserAgentAttach";
import { handleContextMenuKeyDown, type NativeMenuPoint } from "../../../lib/contextMenu";
import {
  buildLiveViewOffer,
  findRemoteLiveTabForTab,
  type LiveViewOffer,
  type RemoteLiveTabInfo,
  type RemoteLiveTabsLookup,
} from "../../../lib/syncedTabBehavior";

import {
  browserStore,
  selectFavoriteTabs,
  shallowArrayEqual,
  useBrowserStore,
  type BrowserStore,
  type BrowserStoreTab,
} from "../../../state/browserStore";
import { activateMahoTab, closeMahoTabFromRow, displayHost, displayUrl, mahoDragId, moveTabToToday, tabErrorText } from "./mahoBrowserTabActions";
import { toastError } from "../../../lib/toastError";
import { tr } from "../../../mail/app/i18n/language";
import { openMahoTabContextMenu, type SyncedTabActions } from "./mahoTabContextMenu";
import { MAHO_LAYOUT_TOKENS } from "./mahoTokens";

export type MahoFavoritesGridProps = {
  store?: BrowserStore;
  activeBrowserId?: string | null;
  onActivateTab?: (browserId: string) => void;
  /** Absent on a host with no pane system (the mobile app); tiles then omit the action. */
  onOpenBesideTerminal?: (browserId: string) => void;
  onSessionClosed?: (browserId: string) => void;
  remoteLiveTabsByTabId?: RemoteLiveTabsLookup;
  onViewLiveOnMachine?: (browserId: string, offer: LiveViewOffer) => void;
  syncedTabActions?: SyncedTabActions;
};

const FAVORITES = MAHO_LAYOUT_TOKENS.favorites;
const FAVORITE_COLUMNS = [1, 1, 2, 3, 2, 4, 3, 4, 4, 3, 4, 4, 4] as const;

export function favoriteColumns(count: number): number {
  return FAVORITE_COLUMNS[Math.min(count, FAVORITES.capacity)];
}

function favoriteTileStyle(): CSSProperties {
  return {
    height: `${FAVORITES.tileHeight}px`,
    borderRadius: `${FAVORITES.tileCornerRadius}px`,
  };
}

function firstAlphanumeric(value: string): string | null {
  const match = /[\p{L}\p{N}]/u.exec(value);
  return match ? match[0].toLocaleUpperCase() : null;
}

function favoriteMonogram(tab: Pick<BrowserStoreTab, "title" | "url">): string | null {
  const fromTitle = firstAlphanumeric(tab.title.trim());
  if (fromTitle) return fromTitle;
  const host = displayHost(tab.url);
  if (host === "New Tab") return null;
  return firstAlphanumeric(host);
}

function FavoriteTile({
  tab,
  store,
  active,
  onActivate,
  onUnpin,
  onOpenBesideTerminal,
  onClose,
  remoteLiveTab,
  onViewLiveOnMachine,
  syncedTabActions,
}: {
  tab: BrowserStoreTab;
  store: BrowserStore;
  active: boolean;
  onActivate: (browserId: string) => void;
  onUnpin: (browserId: string) => void;
  onOpenBesideTerminal?: (browserId: string) => void;
  onClose?: (browserId: string) => void;
  remoteLiveTab?: RemoteLiveTabInfo | null;
  onViewLiveOnMachine?: (browserId: string, offer: LiveViewOffer) => void;
  syncedTabActions?: SyncedTabActions;
}) {
  const { attributes, listeners, setNodeRef, setActivatorNodeRef, transform, transition, isDragging } = useSortable({
    id: mahoDragId({ kind: "tab", tabId: tab.browserId }),
  });
  const menuAbort = useRef<AbortController | null>(null);
  useEffect(() => () => menuAbort.current?.abort(), []);
  const attachment = useBrowserAgentAttachment(tab.browserId);
  const label = tab.title.trim() || displayUrl(tab.url);
  const isPrivate = Boolean(tab.private || isPrivateBrowserProfileId(tab.profileId));
  const monogram = tab.faviconUrl ? null : favoriteMonogram(tab);
  const errorText = tabErrorText(tab);
  const errorTextId = useId();
  const liveViewOffer = syncedTabActions?.liveViewOffer ?? buildLiveViewOffer(remoteLiveTab);
  const handleViewLive = syncedTabActions?.onViewLiveOnMachine ?? onViewLiveOnMachine;
  const openTileMenu = (position: NativeMenuPoint) => {
    menuAbort.current?.abort();
    const controller = new AbortController();
    menuAbort.current = controller;
    void openMahoTabContextMenu({
      tab,
      store,
      position,
      signal: controller.signal,
      attachment,
      onOpenBesideTerminal,
      onClose,
      syncedActions: syncedTabActions || liveViewOffer || handleViewLive
        ? {
            ...syncedTabActions,
            liveViewOffer,
            onViewLiveOnMachine: handleViewLive,
          }
        : undefined,
    }).catch((error: unknown) => toastError(error, tr("Couldn't open the tab menu.", "탭 메뉴를 열지 못했습니다.")));
  };
  return (
    <div
      ref={setNodeRef}
      className="maho-favorite-tile"
      data-selected={active ? "true" : undefined}
      data-error={tab.hydrationError ?? undefined}
      data-dragging={isDragging ? "true" : undefined}
      onKeyDown={(event) => {
        handleContextMenuKeyDown(event, openTileMenu);
      }}
      onContextMenu={(event) => {
        event.preventDefault();
        event.stopPropagation();
        openTileMenu({ x: event.clientX, y: event.clientY });
      }}
      style={{
        ...favoriteTileStyle(),
        transform: CSS.Transform.toString(transform),
        transition,
      }}
    >
      <button
        ref={setActivatorNodeRef}
        type="button"
        className="maho-favorite-tile__grip"
        aria-label={`Reorder ${label}`}
        {...attributes}
        {...listeners}
      >
        <GripVertical aria-hidden="true" />
      </button>
      <button
        type="button"
        className="maho-favorite-tile__action"
        aria-label={`Open ${label}`}
        aria-describedby={errorText ? errorTextId : undefined}
        title={errorText ? `${label}\n${errorText}` : label}
        data-browser-id={tab.browserId}
        onClick={() => onActivate(tab.browserId)}
      >
        <span className="maho-favorite-tile__glyph" data-monogram={monogram ? "true" : undefined}>
          {tab.faviconUrl ? (
            <img src={tab.faviconUrl} alt="" width={FAVORITES.glyphSize} height={FAVORITES.glyphSize} />
          ) : monogram ? (
            <span className="maho-favorite-tile__monogram" aria-hidden="true">{monogram}</span>
          ) : (
            <Globe aria-hidden="true" />
          )}
        </span>
        <span className="maho-favorite-tile__label">{label}</span>
        {isPrivate ? (
          <span
            className="maho-private-indicator maho-private-indicator--tile"
            title="Private tab"
            data-testid={`maho-private-${tab.browserId}`}
          >
            <EyeOff role="img" aria-label="Private tab" />
          </span>
        ) : null}
        {errorText ? (
          <span className="maho-favorite-tile__error" data-testid={`maho-tab-error-${tab.browserId}`} aria-hidden="true">
            <CircleAlert />
          </span>
        ) : null}
      </button>
      {errorText ? <span id={errorTextId} className="sr-only">{errorText}</span> : null}
      <button
        type="button"
        className="maho-favorite-tile__unpin"
        aria-label={`Unpin ${label} to Today`}
        title="Unpin to Today"
        onClick={() => onUnpin(tab.browserId)}
      >
        <StarOff aria-hidden="true" />
      </button>
      {onOpenBesideTerminal ? (
        <button
          type="button"
          className="maho-favorite-tile__beside"
          aria-label={`Open ${label} beside terminal`}
          title="Open beside terminal"
          data-testid={`maho-open-beside-${tab.browserId}`}
          onClick={() => onOpenBesideTerminal(tab.browserId)}
        >
          <PanelRight aria-hidden="true" />
        </button>
      ) : null}
    </div>
  );
}

export function MahoFavoritesGrid({
  store = browserStore,
  activeBrowserId = null,
  onActivateTab,
  onOpenBesideTerminal,
  onSessionClosed,
  remoteLiveTabsByTabId,
  onViewLiveOnMachine,
  syncedTabActions,
}: MahoFavoritesGridProps) {
  const favorites = useBrowserStore(selectFavoriteTabs, store, shallowArrayEqual);
  const localMachineId = useBrowserStore((state) => state.localMachineId, store);
  const [hintDismissed, setHintDismissed] = useState(false);
  const columns = favoriteColumns(favorites.length);
  const { setNodeRef, isOver } = useDroppable({ id: mahoDragId({ kind: "section", section: "favorite" }) });

  const activate = (browserId: string) => {
    void activateMahoTab(store, browserId, onActivateTab).catch((error: unknown) => toastError(error, tr("Couldn't restore the tab.", "탭을 복원하지 못했습니다.")));
  };

  return (
    <section
      ref={setNodeRef}
      className="maho-favorites"
      aria-label="Favorites"
      data-over={isOver ? "true" : undefined}
      data-columns={columns}
      data-capacity={FAVORITES.capacity}
      data-empty={favorites.length === 0 ? "true" : undefined}
      data-hint-dismissed={hintDismissed && !isOver ? "true" : undefined}
      style={{ gridTemplateColumns: `repeat(${columns}, minmax(0, 1fr))` }}
    >
      <SortableContext
        items={favorites.map((tab) => mahoDragId({ kind: "tab", tabId: tab.browserId }))}
        strategy={rectSortingStrategy}
      >
        {favorites.map((tab) => (
          <FavoriteTile
            key={tab.browserId}
            tab={tab}
            store={store}
            active={tab.browserId === activeBrowserId}
            onActivate={activate}
            onUnpin={(browserId) => moveTabToToday(store, browserId)}
            onOpenBesideTerminal={onOpenBesideTerminal}
            onClose={(browserId) => closeMahoTabFromRow(store, browserId, onSessionClosed)}
            remoteLiveTab={findRemoteLiveTabForTab(tab, remoteLiveTabsByTabId, localMachineId)}
            onViewLiveOnMachine={onViewLiveOnMachine}
            syncedTabActions={syncedTabActions}
          />
        ))}
      </SortableContext>
      {favorites.length === 0 && (!hintDismissed || isOver) ? (
        <div className="maho-favorites__empty">
          <span className="maho-favorites__empty-badge" aria-hidden="true"><WandSparkles /></span>
          <button type="button" className="maho-favorites__dismiss" aria-label="Dismiss favorites hint" onClick={() => setHintDismissed(true)}><X aria-hidden="true" /></button>
          <strong>Drag to add Favorites</strong>
          <p>Favorites keep your most used sites<br />and apps close</p>
        </div>
      ) : null}
    </section>
  );
}
