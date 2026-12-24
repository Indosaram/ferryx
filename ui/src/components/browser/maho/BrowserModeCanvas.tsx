// Browser mode canvas: the full main area for the Activity Bar's Browser mode.
//
// One Maho canvas draws the active tab of the active Space through the real
// `BrowserPane` in `maho-minimal` chrome mode: the Ferryx toolbar and bookmark bar
// stay out of the way because the Maho sidebar owns navigation, while the functional
// rows (find bar, downloads shelf, password vault bar, engine fallback notice,
// load-error retry) remain reachable. A Chromium (`engine === "chromium"`) tab keeps its own
// engine toolbar and still gets no Ferryx toolbar on top of it.
//
// The canvas also carries a 2-way in-browser split. Both panes are `BrowserPane`s
// with distinct `browserId`s, so each claims its own native surface from
// `browserViewportCoordinator`; the split ratio is clamped to 0.25-0.75 and
// persisted under `ferryx.browser.splitRatio`.
//
// Tab ownership stays in `browserStore`: this component never closes, opens or
// navigates a tab by itself. When the active tab goes away it asks the store for the
// next most-recently-used tab of the Space, and an empty Space renders the Maho
// empty state instead of a blank frame.

import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from "react";
import { ArrowLeftRight, CircleAlert, Columns2, RefreshCw, Search, X } from "lucide-react";

import {
  browserStore,
  isSpaceIdentityIcon,
  useBrowserStore,
  type BrowserStore,
  type BrowserStoreState,
  type BrowserStoreTab,
} from "../../../state/browserStore";
import { browserErrorText } from "../../../lib/browserErrorText";
import { isMacShortcutPlatform } from "../../../lib/shortcuts";
import { BROWSER_SPLIT_RATIO_STORAGE_KEY } from "../../../lib/storageKeys";
import type { BrowserReloadOptions } from "../../../lib/browserTauri";
import type { BrowserTab } from "../../../lib/types";
import { BrowserPane } from "../../BrowserPane";
import { MahoContentsHeader, MAHO_SEARCH_PLACEHOLDER } from "./MahoContentsHeader";
import { MahoSpaceIdentity } from "./MahoSpaceIdentity";
import { spacePaletteStyle, type MahoScheme } from "./mahoSpacePalette";
import { useMahoThemeBase } from "./mahoThemeBase";
import "./maho.css";
import "./surfaces/canvas.css";

/** Divider limits: neither pane may shrink below a quarter of the canvas. */
export const MIN_SPLIT_RATIO = 0.25;
export const MAX_SPLIT_RATIO = 0.75;
export const DEFAULT_SPLIT_RATIO = 0.5;
/** One arrow-key step on the divider. */
export const SPLIT_RATIO_STEP = 0.02;

/** Keeps a ratio inside the legal band; a non-finite value falls back to the even split. */
export function clampSplitRatio(value: number): number {
  if (!Number.isFinite(value)) return DEFAULT_SPLIT_RATIO;
  return Math.min(MAX_SPLIT_RATIO, Math.max(MIN_SPLIT_RATIO, value));
}

function defaultStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

/** Reads the persisted split ratio; an unreadable, absent or out-of-band value means the default. */
export function readStoredSplitRatio(storage: Storage | null = defaultStorage()): number {
  if (!storage) return DEFAULT_SPLIT_RATIO;
  try {
    const raw = storage.getItem(BROWSER_SPLIT_RATIO_STORAGE_KEY);
    if (raw === null) return DEFAULT_SPLIT_RATIO;
    const parsed = Number.parseFloat(raw);
    if (!Number.isFinite(parsed)) return DEFAULT_SPLIT_RATIO;
    return clampSplitRatio(parsed);
  } catch {
    return DEFAULT_SPLIT_RATIO;
  }
}

export function storeSplitRatio(ratio: number, storage: Storage | null = defaultStorage()): number {
  const clamped = clampSplitRatio(ratio);
  if (!storage) return clamped;
  try {
    storage.setItem(BROWSER_SPLIT_RATIO_STORAGE_KEY, String(clamped));
  } catch {
    // A disabled or full storage keeps the in-memory ratio; the split still works.
  }
  return clamped;
}

/** The pane model `BrowserPane` expects, derived from the store's tab record. */
export function toBrowserPaneTab(tab: BrowserStoreTab): BrowserTab {
  const pane: BrowserTab = {
    kind: "browser",
    id: tab.browserId,
    label: tab.title.trim() || tab.url,
    browserId: tab.browserId,
    url: tab.url,
    title: tab.title || null,
  };
  if (tab.engine) pane.engine = tab.engine;
  return pane;
}

/** The Space's tabs, most recently used first, then any tab the MRU does not cover. */
function tabsInMruOrder(state: BrowserStoreState, spaceId: string): BrowserStoreTab[] {
  const ordered: BrowserStoreTab[] = [];
  const seen = new Set<string>();
  for (const browserId of state.mru) {
    const tab = state.tabs[browserId];
    if (!tab || tab.spaceId !== spaceId || seen.has(browserId)) continue;
    seen.add(browserId);
    ordered.push(tab);
  }
  for (const tab of Object.values(state.tabs)) {
    if (tab.spaceId !== spaceId || seen.has(tab.browserId)) continue;
    seen.add(tab.browserId);
    ordered.push(tab);
  }
  return ordered;
}

export type BrowserModeCanvasProps = {
  store?: BrowserStore;
  /** Space to draw; defaults to the store's active Space. */
  spaceId?: string;
  /** Whether Browser mode is on screen. Panes get `visible={active}` so a hidden mode
   * never reveals a native webview. */
  active: boolean;
  /** Todo 14: controlled banner / human-handoff help bar above the panes. */
  bannerSlot?: ReactNode;
  /** Todo 15: the Transient Mini Pane column beside the canvas. */
  rightOverlayPane?: ReactNode;
  onNavigate?: (browserId: string, url: string) => void;
  onReload?: (browserId: string, options?: BrowserReloadOptions) => void;
  /** Recreates the session of a tab whose restore failed or whose engine went away. */
  onRetrySession?: (browserId: string) => void;
  onNewTab?: () => void;
  onBack?: (browserId: string) => void;
  onForward?: (browserId: string) => void;
  onOpenAddress?: (browserId: string | null) => void;
  onCopyUrl?: (url: string) => void;
  scheme?: MahoScheme;
};

type CanvasPane = {
  role: "primary" | "secondary";
  tab: BrowserStoreTab;
};

export function BrowserModeCanvas({
  store = browserStore,
  spaceId,
  active,
  bannerSlot,
  rightOverlayPane,
  onNavigate,
  onReload,
  onRetrySession,
  onNewTab,
  onBack,
  onForward,
  onOpenAddress,
  onCopyUrl,
  scheme = "dark",
}: BrowserModeCanvasProps) {
  const state = useBrowserStore((snapshot) => snapshot, store);
  const targetSpaceId = spaceId ?? state.activeSpaceId;
  const activeBrowserId = state.activeBrowserIdBySpace[targetSpaceId] ?? null;
  const activeTab = activeBrowserId ? state.tabs[activeBrowserId] ?? null : null;
  const spaceTabs = useMemo(
    () => Object.values(state.tabs).filter((tab) => tab.spaceId === targetSpaceId),
    [state.tabs, targetSpaceId],
  );
  const mruTabs = useMemo(() => tabsInMruOrder(state, targetSpaceId), [state, targetSpaceId]);
  const themeBase = useMahoThemeBase(scheme);
  const activeSpace = state.spaces[targetSpaceId];
  const spaceColor = activeSpace?.color;
  const paletteStyle = useMemo(
    () => (spaceColor ? (spacePaletteStyle(spaceColor, scheme, themeBase) as CSSProperties) : undefined),
    [scheme, spaceColor, themeBase],
  );
  const isMac = isMacShortcutPlatform();
  const addressShortcutLabel = isMac ? "⌘L" : "Ctrl+L";
  const emptyShortcutHints = isMac
    ? [
        { keys: "⌘T", label: "New tab" },
        { keys: "⌘L", label: "Command bar" },
        { keys: "⌃Tab", label: "Switch tabs" },
      ]
    : [
        { keys: "Ctrl+T", label: "New tab" },
        { keys: "Ctrl+L", label: "Command bar" },
        { keys: "Ctrl+Tab", label: "Switch tabs" },
      ];

  const [secondaryBrowserId, setSecondaryBrowserId] = useState<string | null>(null);
  const [ratio, setRatio] = useState<number>(() => readStoredSplitRatio());
  const splitRowRef = useRef<HTMLDivElement | null>(null);
  const draggingRef = useRef(false);

  const secondaryTab = secondaryBrowserId ? state.tabs[secondaryBrowserId] ?? null : null;
  const secondaryPane = secondaryTab && secondaryTab.spaceId === targetSpaceId && secondaryTab.browserId !== activeTab?.browserId
    ? secondaryTab
    : null;

  // A closed or moved secondary tab (or the active tab taking its place) collapses the split:
  // a pane pointing at a tab that is gone would claim a surface nothing renders.
  useEffect(() => {
    if (secondaryBrowserId === null) return;
    if (!secondaryPane) setSecondaryBrowserId(null);
  }, [secondaryBrowserId, secondaryPane]);

  // Closing the active tab leaves the Space without one; claim the next most-recently-used tab
  // instead of leaving the canvas blank. An empty Space is handled by the empty state below.
  useEffect(() => {
    if (!active || activeTab) return;
    const next = mruTabs[0];
    if (!next) return;
    store.touch(next.browserId);
  }, [active, activeTab, mruTabs, store]);

  const splitCandidate = useMemo(
    () => mruTabs.find((tab) => tab.browserId !== activeTab?.browserId && tab.browserId !== secondaryBrowserId) ?? null,
    [mruTabs, activeTab, secondaryBrowserId],
  );

  const applyRatio = useCallback((next: number) => {
    setRatio(storeSplitRatio(next));
  }, []);

  const handleDividerPointerDown = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (event.button !== 0) return;
    draggingRef.current = true;
    event.currentTarget.setPointerCapture(event.pointerId);
  };

  const handleDividerPointerMove = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (!draggingRef.current) return;
    const rect = splitRowRef.current?.getBoundingClientRect();
    if (!rect || rect.width <= 0) return;
    applyRatio((event.clientX - rect.left) / rect.width);
  };

  const endDividerDrag = (event: ReactPointerEvent<HTMLDivElement>) => {
    draggingRef.current = false;
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId);
    }
  };

  const handleDividerKeyDown = (event: ReactKeyboardEvent<HTMLDivElement>) => {
    if (event.key === "ArrowLeft" || event.key === "ArrowDown") {
      event.preventDefault();
      applyRatio(ratio - SPLIT_RATIO_STEP);
    } else if (event.key === "ArrowRight" || event.key === "ArrowUp") {
      event.preventDefault();
      applyRatio(ratio + SPLIT_RATIO_STEP);
    } else if (event.key === "Home") {
      event.preventDefault();
      applyRatio(MIN_SPLIT_RATIO);
    } else if (event.key === "End") {
      event.preventDefault();
      applyRatio(MAX_SPLIT_RATIO);
    }
  };

  const startSplit = () => {
    if (!splitCandidate) return;
    setSecondaryBrowserId(splitCandidate.browserId);
  };

  const swapPanes = () => {
    if (!secondaryPane || !activeTab) return;
    setSecondaryBrowserId(activeTab.browserId);
    store.touch(secondaryPane.browserId);
  };

  const banner = bannerSlot ? (
    <div className="shrink-0" data-testid="browser-canvas-banner">
      {bannerSlot}
    </div>
  ) : null;

  // While the mode is off screen nothing here may touch a native surface. A mounted
  // `BrowserPane` claims its browser from `browserViewportCoordinator` on mount, so a hidden
  // canvas would take the surface away from a live worktree split (or the mini pane) showing the
  // same `browserId` and hide it. The shell stays in the tree so the mode's slot does not jump;
  // the panes come back - and re-claim - the moment the mode is shown again.
  if (!active) {
    return (
      <section
        data-testid="browser-mode-canvas"
        data-active="false"
        aria-hidden="true"
        className="hidden h-full min-h-0 w-full"
      />
    );
  }

  if (!activeTab && spaceTabs.length === 0) {
    return (
      <section
        data-testid="browser-mode-canvas"
        data-empty="true"
        data-active="true"
        aria-label="Browser"
        data-maho-space={targetSpaceId}
        data-maho-scheme={scheme}
        style={paletteStyle}
        className="maho-canvas"
      >
        {banner}
        <div className="flex min-h-0 flex-1">
          <div className="flex min-h-0 min-w-0 flex-1 flex-col">
            <MahoContentsHeader tab={null} active onOpenAddress={() => onOpenAddress?.(null)} />
            <div className="maho-canvas__empty">
              <div className="maho-canvas__empty-stage">
                {activeSpace?.name ? (
                  <div className="maho-canvas__empty-space" aria-hidden="true">
                    <span className="maho-canvas__empty-space-mark">
                      {isSpaceIdentityIcon(activeSpace.icon) ? (
                        <MahoSpaceIdentity icon={activeSpace.icon} />
                      ) : (
                        <span className="maho-canvas__empty-space-dot" />
                      )}
                    </span>
                    <span className="maho-canvas__empty-space-name">{activeSpace.name}</span>
                  </div>
                ) : null}
                <button
                  type="button"
                  className="maho-search-pill maho-canvas__empty-pill"
                  aria-label="New Tab"
                  onClick={onNewTab}
                >
                  <Search className="maho-canvas__empty-pill-icon" aria-hidden="true" />
                  <span className="maho-canvas__empty-pill-label">{MAHO_SEARCH_PLACEHOLDER}</span>
                  <kbd className="maho-canvas__empty-pill-kbd" aria-hidden="true">{addressShortcutLabel}</kbd>
                </button>
                <div className="maho-canvas__empty-hints" aria-hidden="true">
                  {emptyShortcutHints.map((hint, index) => (
                    <span key={hint.label} className="maho-canvas__empty-hint">
                      {index > 0 ? <span className="maho-canvas__empty-hint-sep">·</span> : null}
                      <kbd className="maho-canvas__empty-hint-kbd">{hint.keys}</kbd>
                      <span>{hint.label}</span>
                    </span>
                  ))}
                </div>
              </div>
            </div>
          </div>
          {rightOverlayPane ? (
            <div className="maho-canvas__overlay" data-testid="browser-canvas-right-overlay">
              {rightOverlayPane}
            </div>
          ) : null}
        </div>
      </section>
    );
  }

  const panes: CanvasPane[] = [];
  if (activeTab) panes.push({ role: "primary", tab: activeTab });
  if (secondaryPane) panes.push({ role: "secondary", tab: secondaryPane });

  const paneStyle = (index: number): CSSProperties =>
    panes.length === 1 || index > 0
      ? { flex: "1 1 0%" }
      : { flex: `0 0 ${(ratio * 100).toFixed(4)}%` };

  return (
    <section
      data-testid="browser-mode-canvas"
      data-active="true"
      data-split={secondaryPane ? "true" : "false"}
      aria-label="Browser"
      data-maho-space={targetSpaceId}
      data-maho-scheme={scheme}
      style={paletteStyle}
      className="maho-canvas"
    >
      {banner}
      <div className="flex min-h-0 flex-1">
        <div ref={splitRowRef} className="flex min-h-0 min-w-0 flex-1" data-testid="browser-canvas-panes">
          {panes.map((pane, index) => {
            const hydrationError = pane.tab.hydrationError;
            const errorDetail = hydrationError ? browserErrorText(hydrationError) : null;
            const isRawErrorCode = errorDetail !== null && /^[A-Z][A-Z0-9_]+$/.test(errorDetail);
            return (
            <div
              // Keyed by the browser it draws, never by the pane slot: swapping the panes then
              // moves two mounted `BrowserPane`s instead of unmounting both, and an unmount
              // would release (hide) the surfaces the swap is supposed to keep on screen.
              key={pane.tab.browserId}
              data-testid="browser-canvas-pane"
              data-role={pane.role}
              data-browser-id={pane.tab.browserId}
              data-engine={pane.tab.engine ?? "system"}
              data-visible="true"
              className="flex h-full min-h-0 min-w-0 flex-col"
              style={paneStyle(index)}
            >
              <MahoContentsHeader
                tab={pane.tab}
                active={pane.role === "primary"}
                onBack={() => onBack?.(pane.tab.browserId)}
                onForward={() => onForward?.(pane.tab.browserId)}
                onReload={() => onReload?.(pane.tab.browserId)}
                onOpenAddress={() => onOpenAddress?.(pane.tab.browserId)}
                onCopyUrl={onCopyUrl}
                trailing={
                  pane.role === "primary"
                    ? (
                      <>
                        <button
                          type="button"
                          onClick={startSplit}
                          disabled={!splitCandidate}
                          aria-label="Split view"
                          title={splitCandidate ? "Split view" : "Open another tab to split"}
                          aria-pressed={secondaryPane ? "true" : "false"}
                          className="maho-contents-header__button"
                        >
                          <Columns2 aria-hidden="true" />
                        </button>
                        {secondaryPane ? (
                          <>
                            <button
                              type="button"
                              onClick={swapPanes}
                              aria-label="Swap split panes"
                              title="Swap panes"
                              className="maho-contents-header__button"
                            >
                              <ArrowLeftRight aria-hidden="true" />
                            </button>
                            <button
                              type="button"
                              onClick={() => setSecondaryBrowserId(null)}
                              aria-label="Close split pane"
                              title="Close split pane"
                              className="maho-contents-header__button"
                            >
                              <X aria-hidden="true" />
                            </button>
                          </>
                        ) : null}
                      </>
                    )
                    : null
                }
              />
              <div className="maho-canvas__page">
                {hydrationError && errorDetail !== null ? (
                  // No live session backs this tab, so a mounted BrowserPane would claim a surface
                  // nothing draws; offer the same recreate a click on its row performs instead.
                  <div
                    className="maho-canvas__empty maho-canvas__empty--error"
                    role="alert"
                    data-testid="browser-canvas-session-error"
                    data-error-code={hydrationError}
                  >
                    <div className="maho-canvas__session-error">
                      <div className="maho-canvas__session-error-icon" aria-hidden="true">
                        <CircleAlert aria-hidden="true" />
                      </div>
                      <div className="maho-canvas__session-error-copy">
                        <h2 className="maho-canvas__session-error-title">Tab session unavailable</h2>
                        <p className="maho-canvas__session-error-description">
                          {isRawErrorCode
                            ? "This tab's page process stopped unexpectedly. Reopen it to restore the session."
                            : errorDetail}
                        </p>
                        {isRawErrorCode ? (
                          <code className="maho-canvas__session-error-code">{errorDetail}</code>
                        ) : null}
                      </div>
                      <button
                        type="button"
                        className="maho-search-pill maho-canvas__session-error-action"
                        onClick={() => onRetrySession?.(pane.tab.browserId)}
                      >
                        <RefreshCw aria-hidden="true" />
                        <span>Reopen tab</span>
                      </button>
                    </div>
                  </div>
                ) : (
                  <BrowserPane
                    tab={toBrowserPaneTab(pane.tab)}
                    visible
                    chromeMode="maho-minimal"
                    surfacePriority={pane.role === "primary" ? 1 : 0}
                    onNavigate={(url) => onNavigate?.(pane.tab.browserId, url)}
                    onReload={(options) => onReload?.(pane.tab.browserId, options)}
                  />
                )}
              </div>
            </div>
            );
          })}
          {panes.length === 2 ? (
            <div
              role="separator"
              aria-orientation="vertical"
              aria-label="Resize split"
              aria-valuemin={Math.round(MIN_SPLIT_RATIO * 100)}
              aria-valuemax={Math.round(MAX_SPLIT_RATIO * 100)}
              aria-valuenow={Math.round(ratio * 100)}
              tabIndex={0}
              data-testid="browser-canvas-divider"
              className="maho-canvas__divider group"
              onPointerDown={handleDividerPointerDown}
              onPointerMove={handleDividerPointerMove}
              onPointerUp={endDividerDrag}
              onPointerCancel={endDividerDrag}
              onKeyDown={handleDividerKeyDown}
            >
              <span className="maho-canvas__divider-grip" aria-hidden="true" />
            </div>
          ) : null}
        </div>
        {rightOverlayPane ? (
          <div className="maho-canvas__overlay" data-testid="browser-canvas-right-overlay">
            {rightOverlayPane}
          </div>
        ) : null}
      </div>
    </section>
  );
}
