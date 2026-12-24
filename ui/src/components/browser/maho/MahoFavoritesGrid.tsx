// Count-dependent essentials layout from MahoSidebarFavoritesGridView::GetLayoutSpec.

import { useDroppable } from "@dnd-kit/core";
import { SortableContext, rectSortingStrategy, useSortable } from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { CircleAlert, Globe, GripVertical, PanelRight, StarOff, WandSparkles, X } from "lucide-react";
import { useId, useState, type CSSProperties } from "react";

import {
  browserStore,
  selectFavoriteTabs,
  useBrowserStore,
  type BrowserStore,
  type BrowserStoreTab,
} from "../../../state/browserStore";
import { activateMahoTab, displayHost, displayUrl, mahoDragId, moveTabToToday, tabErrorText } from "./mahoBrowserTabActions";
import { toast } from "sonner";
import { MAHO_LAYOUT_TOKENS } from "./mahoTokens";

export type MahoFavoritesGridProps = {
  store?: BrowserStore;
  activeBrowserId?: string | null;
  onActivateTab?: (browserId: string) => void;
  /** Absent on a host with no pane system (the remote web client); tiles then omit the action. */
  onOpenBesideTerminal?: (browserId: string) => void;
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
  active,
  onActivate,
  onUnpin,
  onOpenBesideTerminal,
}: {
  tab: BrowserStoreTab;
  active: boolean;
  onActivate: (browserId: string) => void;
  onUnpin: (browserId: string) => void;
  onOpenBesideTerminal?: (browserId: string) => void;
}) {
  const { attributes, listeners, setNodeRef, setActivatorNodeRef, transform, transition, isDragging } = useSortable({
    id: mahoDragId({ kind: "tab", tabId: tab.browserId }),
  });
  const label = tab.title.trim() || displayUrl(tab.url);
  const monogram = tab.faviconUrl ? null : favoriteMonogram(tab);
  const errorText = tabErrorText(tab);
  const errorTextId = useId();
  return (
    <div
      ref={setNodeRef}
      className="maho-favorite-tile"
      data-selected={active ? "true" : undefined}
      data-error={tab.hydrationError ?? undefined}
      data-dragging={isDragging ? "true" : undefined}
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

export function MahoFavoritesGrid({ store = browserStore, activeBrowserId = null, onActivateTab, onOpenBesideTerminal }: MahoFavoritesGridProps) {
  const favorites = useBrowserStore(selectFavoriteTabs, store);
  const [hintDismissed, setHintDismissed] = useState(false);
  const columns = favoriteColumns(favorites.length);
  const { setNodeRef, isOver } = useDroppable({ id: mahoDragId({ kind: "section", section: "favorite" }) });

  const activate = (browserId: string) => {
    void activateMahoTab(store, browserId, onActivateTab).catch(() => toast.error("Could not restore tab"));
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
            active={tab.browserId === activeBrowserId}
            onActivate={activate}
            onUnpin={(browserId) => moveTabToToday(store, browserId)}
            onOpenBesideTerminal={onOpenBesideTerminal}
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
