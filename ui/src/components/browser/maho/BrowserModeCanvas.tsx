// Browser mode canvas: the full main area for the Activity Bar's Browser mode.
//
// One Maho canvas draws the active tab of the active Space through the real
// `BrowserPane` in `maho-minimal` chrome mode: the Ferryx toolbar and bookmark bar
// stay out of the way because the Maho contents header owns navigation, while the functional
// rows (find bar, downloads shelf, password vault bar, load-error retry) remain reachable.
// All tabs run on Chromium (CEF) with `ChromeToolbarType::NONE`.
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
  Suspense,
  lazy,
  useCallback,
  useEffect,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from "react";
import { ArrowLeftRight, CircleAlert, Columns2, Download, Loader2, RefreshCw, Search, X } from "lucide-react";
import { isTauri } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

import {
  browserStore,
  selectFocusedBrowserId,
  selectSplitCandidate,
  selectSplitSecondaryId,
  useBrowserStore,
  type BrowserStore,
  type BrowserStoreState,
  type BrowserStoreTab,
} from "../../../state/browserStore";
import type { HostEndpoint } from "../../../state/remoteHostStore";
import { browserErrorText } from "../../../lib/browserErrorText";
import { plainError, type PlainError } from "../../../lib/userFacingError";
import { ErrorNote } from "../../ui/ErrorNote";
import { isPrivateBrowserProfileId, PRIVATE_BROWSER_PROFILE } from "../../../lib/browserSettings";
import { useShortcutOverrides, useShortcutPreset } from "../../../lib/shortcutOverrides";
import { isMacShortcutPlatform, shortcutLabel } from "../../../lib/shortcuts";
import { BROWSER_SPLIT_RATIO_STORAGE_KEY } from "../../../lib/storageKeys";
import {
  findRemoteLiveTabForTab,
  resolveSyncedTabOpenStrategy,
  type LiveViewOffer,
  type RemoteLiveTabsLookup,
} from "../../../lib/syncedTabBehavior";
import { BROWSER_ENGINE_CHANGED_EVENT, openSettingsSection } from "../../../lib/browserExtensions";
import {
  getPairedBrowserEngineStatus,
  installPairedBrowserEngine,
  isPairedEngineInstallable,
  openOrReusePairedBrowserTab,
  readPairedErrorCode,
} from "../../../lib/pairedBrowserTabs";
import { normalizeTabUrl } from "../../../remote/headlessBrowserApi";
import {
  installBrowserEngineBundledFirst,
  onBrowserPageFocused,
  type BrowserReloadOptions,
} from "../../../lib/browserTauri";
import { NativeTerminalVisibilityProvider } from "../../../lib/nativeTerminalVisibility";
import type { BrowserTab } from "../../../lib/types";
import type { ThemeAppearance } from "../../../lib/themePalettes";
import { BrowserPane } from "../../BrowserPane";
import { SyncedTabBannerStack, SyncedTabOfflineLocalhostView } from "../SyncedTabBanners";
import { MahoContentsHeader, MAHO_SEARCH_PLACEHOLDER } from "./MahoContentsHeader";
import { MahoSpaceIdentity } from "./MahoSpaceIdentity";
import "./maho.css";
import "./maho-split.css";
import "./surfaces/canvas.css";

const LazyRemoteBrowserPane = lazy(() =>
  import("../../RemoteBrowserPane").then((mod) => ({ default: mod.RemoteBrowserPane })),
);

const WAKE_ENGINE_POLL_INTERVAL_MS = 1_500;
const WAKE_ENGINE_INSTALL_TIMEOUT_MS = 10 * 60 * 1_000;
const WAKE_TERMINAL_POLL_CODES = new Set([
  "PAIRED_HOST_UNAVAILABLE",
  "DAEMON_UPDATE_REQUIRED",
  "UNAUTHORIZED",
  "STALE_HOST_GENERATION",
  "MACHINE_GRANT_REQUIRED",
  "UNSUPPORTED_CAPABILITY",
  "NATIVE_CONTEXT_REQUIRED",
]);

type ForeignLocalhostWakePhase =
  | { kind: "waking" }
  | { kind: "needsInstall"; message: string; installable: boolean }
  | { kind: "installing" }
  | { kind: "failed"; message: string };

function ForeignLocalhostWakeView({
  browserId,
  originHost,
  machineId,
  machineName,
  url,
  onViewLiveOnMachine,
  onRefreshRemoteTabs,
}: {
  browserId: string;
  originHost?: HostEndpoint;
  machineId: string;
  machineName: string;
  url: string;
  onViewLiveOnMachine?: (browserId: string, offer: LiveViewOffer) => void;
  onRefreshRemoteTabs?: () => void;
}) {
  const [phase, setPhase] = useState<ForeignLocalhostWakePhase>(() =>
    originHost
      ? { kind: "waking" }
      : { kind: "failed", message: `${machineName} is not currently paired for remote browsing.` },
  );
  const attemptedKeyRef = useRef<string | null>(null);
  const mountedRef = useRef(true);
  const pollTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const clearPoll = useCallback(() => {
    if (pollTimerRef.current !== null) {
      clearTimeout(pollTimerRef.current);
      pollTimerRef.current = null;
    }
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      clearPoll();
    };
  }, [clearPoll]);

  const wakeNow = useCallback(async () => {
    if (!originHost) {
      setPhase({ kind: "failed", message: `${machineName} is not currently paired for remote browsing.` });
      return;
    }
    setPhase({ kind: "waking" });
    const targetUrl = normalizeTabUrl(url) || url;
    try {
      const opened = await openOrReusePairedBrowserTab(originHost, targetUrl);
      if (!mountedRef.current) return;
      onViewLiveOnMachine?.(browserId, {
        hostId: originHost.hostId,
        machineId,
        machineName,
        remoteBrowserId: opened.browserId,
        owner: "headless",
        label: `View live on ${machineName}`,
      });
      onRefreshRemoteTabs?.();
    } catch (cause) {
      if (!mountedRef.current) return;
      const code = readPairedErrorCode(cause);
      if (code === "BROWSER_ENGINE_NOT_INSTALLED") {
        const installable = isPairedEngineInstallable(cause);
        setPhase({
          kind: "needsInstall",
          installable,
          message: installable
            ? `${machineName} needs its background browser installed before opening ${url} live.`
            : `No background browser is published for ${machineName}'s platform.`,
        });
      } else {
        setPhase({ kind: "failed", message: plainError(cause, `Could not open ${url} on ${machineName}.`).text });
      }
    }
  }, [browserId, machineId, machineName, onRefreshRemoteTabs, onViewLiveOnMachine, originHost, url]);

  const wakeKey = `${browserId}::${originHost?.hostId ?? ""}::${url}`;
  useEffect(() => {
    if (!originHost) return;
    if (attemptedKeyRef.current === wakeKey) return;
    attemptedKeyRef.current = wakeKey;
    void wakeNow();
  }, [originHost, wakeKey, wakeNow]);

  const startInstallPoll = useCallback((startedAt: number) => {
    if (!originHost) return;
    clearPoll();
    const tick = async () => {
      if (!mountedRef.current) return;
      if (Date.now() - startedAt >= WAKE_ENGINE_INSTALL_TIMEOUT_MS) {
        setPhase({ kind: "failed", message: `Installing the background browser on ${machineName} timed out.` });
        return;
      }
      try {
        const status = await getPairedBrowserEngineStatus(originHost);
        if (!mountedRef.current) return;
        if (status.ready) {
          await wakeNow();
          return;
        }
        if (!status.installing && status.lastInstall && !status.lastInstall.ok) {
          setPhase({
            kind: "failed",
            message: status.lastInstall.message || `Background browser install failed on ${machineName}.`,
          });
          return;
        }
        pollTimerRef.current = setTimeout(() => void tick(), WAKE_ENGINE_POLL_INTERVAL_MS);
      } catch (cause) {
        if (!mountedRef.current) return;
        const code = readPairedErrorCode(cause);
        if (code && WAKE_TERMINAL_POLL_CODES.has(code)) {
          setPhase({
            kind: "failed",
            message: plainError(cause, "Could not check background browser install status.").text,
          });
          return;
        }
        pollTimerRef.current = setTimeout(() => void tick(), WAKE_ENGINE_POLL_INTERVAL_MS);
      }
    };
    pollTimerRef.current = setTimeout(() => void tick(), WAKE_ENGINE_POLL_INTERVAL_MS);
  }, [clearPoll, machineName, originHost, wakeNow]);

  const handleInstall = useCallback(async () => {
    if (!originHost) return;
    setPhase({ kind: "installing" });
    try {
      const answer = await installPairedBrowserEngine(originHost);
      if (!mountedRef.current) return;
      if (answer.installed) {
        await wakeNow();
        return;
      }
      startInstallPoll(Date.now());
    } catch (cause) {
      if (!mountedRef.current) return;
      const code = readPairedErrorCode(cause);
      if (code === "BROWSER_ENGINE_INSTALL_BUSY") {
        startInstallPoll(Date.now());
        return;
      }
      setPhase({
        kind: "failed",
        message: plainError(cause, `Could not install the background browser on ${machineName}.`).text,
      });
    }
  }, [machineName, originHost, startInstallPoll, wakeNow]);

  return (
    <div
      className="maho-canvas__empty"
      role="status"
      data-testid="synced-tab-wake-localhost"
      data-machine-name={machineName}
    >
      <div className="maho-canvas__session-error">
        <div className="maho-canvas__session-error-icon" aria-hidden="true">
          {phase.kind === "waking" || phase.kind === "installing" ? (
            <Loader2 className="animate-spin" aria-hidden="true" />
          ) : (
            <CircleAlert aria-hidden="true" />
          )}
        </div>
        <div className="maho-canvas__session-error-copy">
          <h2 className="maho-canvas__session-error-title">
            {phase.kind === "waking"
              ? `Opening live on ${machineName}…`
              : phase.kind === "installing"
                ? `Installing background browser on ${machineName}…`
                : `Open live on ${machineName}`}
          </h2>
          <p className="maho-canvas__session-error-description">
            {phase.kind === "waking" || phase.kind === "installing" ? url : phase.message}
          </p>
        </div>
        {phase.kind === "needsInstall" && phase.installable ? (
          <button
            type="button"
            data-testid="synced-tab-wake-install-engine"
            className="maho-search-pill maho-canvas__session-error-action"
            onClick={() => void handleInstall()}
          >
            <Download aria-hidden="true" />
            <span>{`Install background browser on ${machineName}`}</span>
          </button>
        ) : null}
        {phase.kind === "failed" || (phase.kind === "needsInstall" && !phase.installable) ? (
          <button
            type="button"
            data-testid="synced-tab-wake-retry"
            className="maho-search-pill maho-canvas__session-error-action"
            onClick={() => {
              onRefreshRemoteTabs?.();
              void wakeNow();
            }}
          >
            <RefreshCw aria-hidden="true" />
            <span>Retry</span>
          </button>
        ) : null}
      </div>
    </div>
  );
}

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
  const isPrivate = Boolean(tab.private || isPrivateBrowserProfileId(tab.profileId));
  const profileId = isPrivate ? PRIVATE_BROWSER_PROFILE.id : tab.profileId;
  const pane: BrowserTab = {
    kind: "browser",
    id: tab.browserId,
    label: tab.title.trim() || tab.url,
    browserId: tab.browserId,
    url: tab.url,
    title: tab.title || null,
    ...(typeof tab.loading === "boolean" ? { loading: tab.loading } : {}),
    ...(typeof tab.canGoBack === "boolean" ? { canGoBack: tab.canGoBack } : {}),
    ...(typeof tab.canGoForward === "boolean" ? { canGoForward: tab.canGoForward } : {}),
    ...(profileId ? { profileId } : {}),
    ...(tab.worktreeTag?.worktreePath ? { worktreePath: tab.worktreeTag.worktreePath } : {}),
    ...(tab.worktreeTag?.label ? { worktreeLabel: tab.worktreeTag.label } : {}),
    ...(tab.engine ? { engine: tab.engine } : {}),
  };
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
  onOpenVault?: (browserId: string | null) => void;
  onOpenExtensions?: (browserId: string | null) => void;
  agentPanelOpen?: boolean;
  onToggleAgentPanel?: () => void;
  /** Left padding in pixels for the left-most pane header when the sidebar is collapsed on macOS. */
  trafficLightClearancePx?: number;
  scheme?: ThemeAppearance;
  /** Live tabs running on other online paired machines, indexed by shared `tabId`. */
  remoteLiveTabsByTabId?: RemoteLiveTabsLookup;
  /** Known paired hosts (determines online status & display name for foreign localhost tabs). */
  pairedHosts?: readonly HostEndpoint[];
  /** Per-tab Live View selections when the user explicitly chose `"View live on <machine>"`. */
  liveViewByTabId?: Readonly<Record<string, LiveViewOffer>>;
  /** Switches a tab into Live View (`RemoteBrowserPane`). */
  onViewLiveOnMachine?: (browserId: string, offer: LiveViewOffer) => void;
  /** Leaves explicit Live View and returns to the local tab view. */
  onExitLiveView?: (browserId: string) => void;
  /** Retries paired-machine discovery from the `"Only on <machine>"` offline card. */
  onRefreshRemoteTabs?: () => void;
  /** Navigates a live tab to its pending remote URL when the user clicks "Go". */
  onGoToRemoteNavigation?: (browserId: string) => void;
  /** Dismisses a live tab's pending remote navigation until a newer URL arrives. */
  onDismissRemoteNavigation?: (browserId: string) => void;
  /** Keeps a protected remotely closed tab open under a brand-new `tabId`. */
  onKeepRemotelyClosed?: (browserId: string) => void;
  /** Closes a protected remotely closed tab immediately. */
  onCloseRemotelyClosed?: (browserId: string) => void;
  /** Optional renderer for `RemoteBrowserPane` (avoids Suspense delay in `MahoBrowserShell`). */
  renderRemoteBrowserPane?: (props: { hostId: string; browserId: string; visible: boolean }) => ReactNode;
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
  onOpenVault,
  onOpenExtensions,
  agentPanelOpen = false,
  onToggleAgentPanel,
  trafficLightClearancePx = 0,
  scheme = "dark",
  remoteLiveTabsByTabId,
  pairedHosts,
  liveViewByTabId,
  onViewLiveOnMachine,
  onExitLiveView,
  onRefreshRemoteTabs,
  onGoToRemoteNavigation,
  onDismissRemoteNavigation,
  onKeepRemotelyClosed,
  onCloseRemotelyClosed,
  renderRemoteBrowserPane,
}: BrowserModeCanvasProps) {
  const activeSpaceId = useBrowserStore((snapshot) => snapshot.activeSpaceId, store);
  const targetSpaceId = spaceId ?? activeSpaceId;
  const activeTab = useBrowserStore(
    (snapshot) => {
      const id = snapshot.activeBrowserIdBySpace[targetSpaceId] ?? null;
      return id ? snapshot.tabs[id] ?? null : null;
    },
    store,
  );
  const hasLiveSpaceTab = useBrowserStore(
    (snapshot) => {
      const id = snapshot.activeBrowserIdBySpace[targetSpaceId] ?? null;
      if (id && snapshot.tabs[id]) return true;
      for (const tabId in snapshot.tabs) {
        const tab = snapshot.tabs[tabId];
        if (tab.spaceId === targetSpaceId && tab.browserId !== snapshot.miniBrowserId && tab.state !== "asleep") {
          return true;
        }
      }
      return false;
    },
    store,
  );
  const nextAutoClaimBrowserId = useBrowserStore(
    (snapshot) => {
      if (!active) return null;
      const currentActiveId = snapshot.activeBrowserIdBySpace[targetSpaceId];
      if (currentActiveId && snapshot.tabs[currentActiveId]) return null;
      const next = tabsInMruOrder(snapshot, targetSpaceId).find(
        (tab) => tab.browserId !== snapshot.miniBrowserId && tab.state !== "asleep",
      );
      return next?.browserId ?? null;
    },
    store,
  );
  const activeSpace = useBrowserStore((snapshot) => snapshot.spaces[targetSpaceId], store);
  const localMachineId = useBrowserStore((snapshot) => snapshot.localMachineId, store);
  const deviceNames = useBrowserStore((snapshot) => snapshot.deviceNames, store);
  const isMac = isMacShortcutPlatform();
  const { overrides } = useShortcutOverrides();
  const { preset } = useShortcutPreset(isMac);
  const addressShortcutLabel = shortcutLabel("browser.focusAddress", isMac, overrides, preset);
  const emptyShortcutHints = [
    // Browser mode opens a page tab with the new-terminal binding.
    { keys: shortcutLabel("tab.newTerminal", isMac, overrides, preset), label: "New tab" },
    { keys: addressShortcutLabel, label: "Command bar" },
    { keys: isMac ? "⌃Tab" : "Ctrl+Tab", label: "Switch tabs" },
  ].filter((hint) => hint.keys !== "");

  const [ratio, setRatio] = useState<number>(() => readStoredSplitRatio());
  const ratioRef = useRef(ratio);
  ratioRef.current = ratio;
  const splitRowRef = useRef<HTMLDivElement | null>(null);
  const dragRectRef = useRef<{ left: number; width: number } | null>(null);
  const ratioRafRef = useRef<number | null>(null);
  const pendingRatioRef = useRef<number | null>(null);
  const draggingRef = useRef(false);
  // A divider drag masks both pages, as a pane divider drag in the split view does: a native
  // page surface (a Chromium engine window above all) would otherwise paint over the moving
  // split and could take the pointer from the drag.
  const [dividerDragging, setDividerDragging] = useState(false);

  useEffect(() => () => {
    if (ratioRafRef.current !== null) {
      cancelAnimationFrame(ratioRafRef.current);
      ratioRafRef.current = null;
    }
  }, []);

  const focusedBrowserId = useBrowserStore(
    (snapshot) => selectFocusedBrowserId(snapshot, targetSpaceId),
    store,
  );
  const secondaryTab = useBrowserStore(
    (snapshot) => {
      const id = selectSplitSecondaryId(snapshot, targetSpaceId);
      return id ? snapshot.tabs[id] ?? null : null;
    },
    store,
  );
  const secondaryPane = secondaryTab && secondaryTab.spaceId === targetSpaceId && secondaryTab.browserId !== activeTab?.browserId
    ? secondaryTab
    : null;

  const visibleSplitRef = useRef<{ primaryId: string; secondaryId: string } | null>(null);
  visibleSplitRef.current =
    active && activeTab && secondaryPane
      ? { primaryId: activeTab.browserId, secondaryId: secondaryPane.browserId }
      : null;

  // Native page clicks/focuses do not pass through the React pane wrapper, so mirror native
  // `browser_page_focused` into the visible 2-pane split without touching unrelated or mini tabs.
  useEffect(() => {
    if (!active) return;
    let cancelled = false;
    let unlisten: UnlistenFn | null = null;
    void onBrowserPageFocused((payload) => {
      if (cancelled) return;
      const split = visibleSplitRef.current;
      if (!split) return;
      if (payload.browserId !== split.primaryId && payload.browserId !== split.secondaryId) {
        return;
      }
      store.focusSplitPane(payload.browserId);
    }).then(
      (dispose) => {
        if (cancelled) {
          dispose();
        } else {
          unlisten = dispose;
        }
      },
      (error: unknown) => console.warn("[browser] split focus updates could not start", error),
    );
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [active, store]);

  // Closing the active tab leaves the Space without one; claim the next most-recently-used LIVE
  // tab instead of leaving the canvas blank. Asleep synced tabs are NEVER auto-claimed (receiving
  // synced tabs must never create sessions without explicit user selection).
  useEffect(() => {
    if (!active || activeTab || !nextAutoClaimBrowserId) return;
    store.touch(nextAutoClaimBrowserId);
  }, [active, activeTab, nextAutoClaimBrowserId, store]);

  const hasSplitCandidate = useBrowserStore(
    (snapshot) => Boolean(selectSplitCandidate(snapshot, targetSpaceId)),
    store,
  );

  const persistRatio = useCallback((next: number) => {
    const stored = storeSplitRatio(next);
    ratioRef.current = stored;
    setRatio(stored);
  }, []);

  const handleDividerPointerDown = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (event.button !== 0) return;
    draggingRef.current = true;
    const rect = splitRowRef.current?.getBoundingClientRect();
    dragRectRef.current = rect && rect.width > 0 ? { left: rect.left, width: rect.width } : null;
    setDividerDragging(true);
    event.currentTarget.setPointerCapture(event.pointerId);
  };

  const handleDividerPointerMove = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (!draggingRef.current) return;
    let rect = dragRectRef.current;
    if (!rect) {
      const measured = splitRowRef.current?.getBoundingClientRect();
      if (!measured || measured.width <= 0) return;
      rect = { left: measured.left, width: measured.width };
      dragRectRef.current = rect;
    }
    const clamped = clampSplitRatio((event.clientX - rect.left) / rect.width);
    ratioRef.current = clamped;
    pendingRatioRef.current = clamped;
    if (ratioRafRef.current === null) {
      ratioRafRef.current = requestAnimationFrame(() => {
        ratioRafRef.current = null;
        if (pendingRatioRef.current !== null) {
          setRatio(pendingRatioRef.current);
          pendingRatioRef.current = null;
        }
      });
    }
  };

  const endDividerDrag = (event: ReactPointerEvent<HTMLDivElement>) => {
    const wasDragging = draggingRef.current;
    draggingRef.current = false;
    dragRectRef.current = null;
    if (ratioRafRef.current !== null) {
      cancelAnimationFrame(ratioRafRef.current);
      ratioRafRef.current = null;
    }
    if (pendingRatioRef.current !== null) {
      ratioRef.current = pendingRatioRef.current;
      pendingRatioRef.current = null;
    }
    setDividerDragging(false);
    if (wasDragging) {
      persistRatio(ratioRef.current);
    }
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId);
    }
  };

  const handleDividerKeyDown = (event: ReactKeyboardEvent<HTMLDivElement>) => {
    if (event.key === "ArrowLeft" || event.key === "ArrowDown") {
      event.preventDefault();
      persistRatio(ratio - SPLIT_RATIO_STEP);
    } else if (event.key === "ArrowRight" || event.key === "ArrowUp") {
      event.preventDefault();
      persistRatio(ratio + SPLIT_RATIO_STEP);
    } else if (event.key === "Home") {
      event.preventDefault();
      persistRatio(MIN_SPLIT_RATIO);
    } else if (event.key === "End") {
      event.preventDefault();
      persistRatio(MAX_SPLIT_RATIO);
    }
  };

  const startSplit = () => {
    store.openSplit(targetSpaceId);
  };

  const swapPanes = () => {
    store.swapSplit(targetSpaceId);
  };

  const closeSplit = () => {
    store.closeSplit(targetSpaceId);
  };

  const [installingCefForTabId, setInstallingCefForTabId] = useState<string | null>(null);
  const [cefInstallError, setCefInstallError] = useState<PlainError | string | null>(null);
  const [cefInstallProgress, setCefInstallProgress] = useState<{
    receivedBytes: number;
    totalBytes: number | null;
  } | null>(null);
  const canvasMountedRef = useRef(true);
  useEffect(() => {
    canvasMountedRef.current = true;
    return () => {
      canvasMountedRef.current = false;
    };
  }, []);
  useEffect(() => {
    if (!installingCefForTabId) {
      setCefInstallProgress(null);
      return;
    }
    if (!isTauri()) return;
    let disposed = false;
    let unlisten: UnlistenFn | undefined;
    void listen<{ receivedBytes: number; totalBytes: number | null }>(
      "browser_engine_install_progress",
      (event) => {
        if (disposed || !event.payload) return;
        setCefInstallProgress({
          receivedBytes: event.payload.receivedBytes,
          totalBytes: event.payload.totalBytes ?? null,
        });
      },
    )
      .then((cleanup) => {
        if (disposed) cleanup();
        else unlisten = cleanup;
      })
      .catch(() => undefined);
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [installingCefForTabId]);

  const handleInstallCefAndRetry = useCallback(
    (browserId: string) => {
      if (installingCefForTabId) return;
      setInstallingCefForTabId(browserId);
      setCefInstallError(null);
      void installBrowserEngineBundledFirst()
        .then((status) => {
          if (status.state === "installed") {
            window.dispatchEvent(new CustomEvent(BROWSER_ENGINE_CHANGED_EVENT));
          }
          if (!canvasMountedRef.current) return;
          if (status.state !== "installed") {
            setCefInstallError("The Chromium (CEF) browser engine could not be installed.");
            return;
          }
          if (status.inactive) {
            setCefInstallError("Chromium (CEF) is installed but unavailable in this session. Check Settings > Browser.");
            return;
          }
          onRetrySession?.(browserId);
        })
        .catch((error: unknown) => {
          if (!canvasMountedRef.current) return;
          setCefInstallError(
            plainError(error, "Couldn't install the Chromium (CEF) browser engine."),
          );
        })
        .finally(() => {
          if (canvasMountedRef.current) setInstallingCefForTabId(null);
        });
    },
    [installingCefForTabId, onRetrySession],
  );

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

  // The mini page has its own card, and sleeping synced tabs wait for user selection,
  // so a Space with no active tab and only sleeping/mini tabs renders the empty state.
  if (!activeTab && !hasLiveSpaceTab) {
    return (
      <section
        data-testid="browser-mode-canvas"
        data-empty="true"
        data-active="true"
        aria-label="Browser"
        data-maho-space={targetSpaceId}
        data-maho-scheme={scheme}
        className="maho-canvas"
      >
        {banner}
        <div className="flex min-h-0 flex-1">
          <div className="flex min-h-0 min-w-0 flex-1 flex-col">
            <MahoContentsHeader
              tab={null}
              active
              onOpenAddress={() => onOpenAddress?.(null)}
              onOpenVault={onOpenVault ? () => onOpenVault(null) : undefined}
              onOpenExtensions={onOpenExtensions ? () => onOpenExtensions(null) : undefined}
              agentPanelOpen={agentPanelOpen}
              onToggleAgentPanel={onToggleAgentPanel}
              trafficLightClearancePx={trafficLightClearancePx}
            />
            <div className="maho-canvas__empty">
              <div className="maho-canvas__empty-stage">
                {activeSpace?.name ? (
                  <div className="maho-canvas__empty-space" aria-hidden="true">
                    <span className="maho-canvas__empty-space-mark">
                      <MahoSpaceIdentity icon={activeSpace.icon} fallback="Globe" />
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
                  {addressShortcutLabel ? (
                    <kbd className="maho-canvas__empty-pill-kbd" aria-hidden="true">{addressShortcutLabel}</kbd>
                  ) : null}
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
      : { flex: `0 0 calc((100% - var(--maho-rail-inset-right, 6px)) * ${ratio.toFixed(4)})` };

  const divider = panes.length === 2 ? (
    <div
      key="split-divider"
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
  ) : null;

  return (
    <section
      data-testid="browser-mode-canvas"
      data-active="true"
      data-split={secondaryPane ? "true" : "false"}
      aria-label="Browser"
      data-maho-space={targetSpaceId}
      data-maho-scheme={scheme}
      className="maho-canvas"
    >
      {banner}
      <div className="flex min-h-0 flex-1">
        <div
          ref={splitRowRef}
          className="maho-canvas__panes"
          data-testid="browser-canvas-panes"
        >
          {panes.flatMap((pane, index) => {
            const isFocused = pane.tab.browserId === focusedBrowserId;
            const hydrationError = pane.tab.hydrationError;
            const errorDetail = hydrationError ? browserErrorText(hydrationError) : null;
            const remoteLiveTab = findRemoteLiveTabForTab(pane.tab, remoteLiveTabsByTabId, localMachineId);
            const originHost = pane.tab.originMachineId
              ? pairedHosts?.find(
                  (host) =>
                    host.authStatus === "paired"
                    && host.grantScope === "machine"
                    && (host.machineId === pane.tab.originMachineId || host.hostId === pane.tab.originMachineId),
                )
              : undefined;
            const strategy = resolveSyncedTabOpenStrategy({
              tab: pane.tab,
              localMachineId,
              remoteLiveTab,
              originMachineOnline: originHost ? originHost.online : undefined,
              originMachineName:
                originHost?.displayName
                ?? originHost?.name
                ?? (pane.tab.originMachineId ? deviceNames?.[pane.tab.originMachineId] : undefined),
              originHostId: originHost?.hostId,
            });
            const explicitLiveView = liveViewByTabId?.[pane.tab.browserId] ?? null;
            const activeLiveView: LiveViewOffer | null = strategy.mode === "live-view"
              ? {
                  hostId: strategy.hostId,
                  machineId: strategy.machineId,
                  machineName: strategy.machineName,
                  remoteBrowserId: strategy.remoteBrowserId,
                  owner: remoteLiveTab?.owner ?? "desktop",
                  label: strategy.label,
                }
              : explicitLiveView;
            const canReturnToLocal = strategy.mode !== "live-view" && strategy.mode !== "wake-foreign-localhost";
            const handleGo = () => {
              if (onGoToRemoteNavigation) {
                onGoToRemoteNavigation(pane.tab.browserId);
                return;
              }
              const accepted = store.acceptRemoteNavigation(pane.tab.browserId);
              if (accepted.ok) onNavigate?.(pane.tab.browserId, accepted.value.url);
            };
            const handleDismissNav = () => {
              if (onDismissRemoteNavigation) {
                onDismissRemoteNavigation(pane.tab.browserId);
                return;
              }
              store.dismissRemoteNavigation(pane.tab.browserId);
            };
            const handleKeepClosed = () => {
              if (onKeepRemotelyClosed) {
                onKeepRemotelyClosed(pane.tab.browserId);
                return;
              }
              store.undoRemoteClose(pane.tab.browserId);
            };
            const handleCloseClosed = () => {
              if (onCloseRemotelyClosed) {
                onCloseRemotelyClosed(pane.tab.browserId);
                return;
              }
              store.dismissRemotelyClosedTab(pane.tab.browserId);
            };
            const renderRemotePane = (hostId: string, remoteBrowserId: string) => {
              if (renderRemoteBrowserPane) {
                return renderRemoteBrowserPane({ hostId, browserId: remoteBrowserId, visible: true });
              }
              return (
                <Suspense fallback={null}>
                  <LazyRemoteBrowserPane hostId={hostId} browserId={remoteBrowserId} visible />
                </Suspense>
              );
            };
            const paneElement = (
              <div
                // Keyed by the browser it draws, never by the pane slot: swapping the panes then
                // moves two mounted `BrowserPane`s instead of unmounting both, and an unmount
                // would release (hide) the surfaces the swap is supposed to keep on screen.
                key={pane.tab.browserId}
                data-testid="browser-canvas-pane"
                data-role={pane.role}
                data-browser-id={pane.tab.browserId}
                data-focused={isFocused ? "true" : "false"}
                data-engine={pane.tab.engine ?? "chromium"}
                data-visible="true"
                className="maho-canvas__pane"
                style={paneStyle(index)}
                onPointerDownCapture={() => store.focusSplitPane(pane.tab.browserId)}
                onFocusCapture={() => store.focusSplitPane(pane.tab.browserId)}
              >
                <MahoContentsHeader
                  tab={pane.tab}
                  active={isFocused}
                  onActivate={() => store.focusSplitPane(pane.tab.browserId)}
                  onBack={() => onBack?.(pane.tab.browserId)}
                  onForward={() => onForward?.(pane.tab.browserId)}
                  onReload={() => onReload?.(pane.tab.browserId)}
                  onOpenAddress={() => onOpenAddress?.(pane.tab.browserId)}
                  onCopyUrl={onCopyUrl}
                  onOpenVault={onOpenVault ? () => onOpenVault(pane.tab.browserId) : undefined}
                  onOpenExtensions={onOpenExtensions ? () => onOpenExtensions(pane.tab.browserId) : undefined}
                  agentPanelOpen={agentPanelOpen}
                  onToggleAgentPanel={index === panes.length - 1 ? onToggleAgentPanel : undefined}
                  trafficLightClearancePx={index === 0 ? trafficLightClearancePx : 0}
                  trailing={
                    pane.role === "primary"
                      ? (
                        <>
                          <button
                            type="button"
                            onClick={startSplit}
                            disabled={Boolean(secondaryPane) || !hasSplitCandidate}
                            aria-label="Split view"
                            title={secondaryPane || hasSplitCandidate ? "Split view" : "Open another tab to split"}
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
                                onClick={closeSplit}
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
                  {strategy.mode === "offline-only-on-machine" ? (
                    <SyncedTabOfflineLocalhostView
                      machineName={strategy.machineName}
                      url={pane.tab.url}
                      onRetry={onRefreshRemoteTabs}
                    />
                  ) : activeLiveView ? (
                    <div className="flex h-full min-h-0 w-full flex-col">
                      <SyncedTabBannerStack
                        remotelyClosed={pane.tab.remotelyClosed}
                        activeLiveView={activeLiveView}
                        canReturnToLocal={canReturnToLocal}
                        onKeepRemotelyClosed={handleKeepClosed}
                        onCloseRemotelyClosed={handleCloseClosed}
                        onOpenLiveView={(offer) => onViewLiveOnMachine?.(pane.tab.browserId, offer)}
                        onReturnToLocal={canReturnToLocal ? () => onExitLiveView?.(pane.tab.browserId) : undefined}
                      />
                      <div className="min-h-0 flex-1">
                        {renderRemotePane(activeLiveView.hostId, activeLiveView.remoteBrowserId)}
                      </div>
                    </div>
                  ) : strategy.mode === "wake-foreign-localhost" ? (
                    <ForeignLocalhostWakeView
                      key={`${pane.tab.browserId}::${originHost?.hostId ?? ""}::${strategy.url}`}
                      browserId={pane.tab.browserId}
                      originHost={originHost}
                      machineId={strategy.machineId}
                      machineName={strategy.machineName}
                      url={strategy.url}
                      onViewLiveOnMachine={onViewLiveOnMachine}
                      onRefreshRemoteTabs={onRefreshRemoteTabs}
                    />
                  ) : (
                    <div className="flex h-full min-h-0 w-full flex-col">
                      <SyncedTabBannerStack
                        remotelyClosed={pane.tab.remotelyClosed}
                        pendingRemoteNavigation={pane.tab.pendingRemoteNavigation}
                        liveViewOffer={strategy.mode === "open-local" ? strategy.liveViewOffer : null}
                        onGoToRemoteNavigation={handleGo}
                        onDismissRemoteNavigation={handleDismissNav}
                        onKeepRemotelyClosed={handleKeepClosed}
                        onCloseRemotelyClosed={handleCloseClosed}
                        onOpenLiveView={
                          onViewLiveOnMachine
                            ? (offer) => onViewLiveOnMachine(pane.tab.browserId, offer)
                            : undefined
                        }
                      />
                      <div className="relative min-h-0 flex-1">
                        {hydrationError && errorDetail !== null ? (
                          // No live session backs this tab, so a mounted BrowserPane would claim a surface
                          // nothing draws; offer CEF install (escaping auto-download cooldown) and reopen.
                          (() => {
                            const canInstallCef =
                              hydrationError === "BROWSER_HOST_UNAVAILABLE" ||
                              hydrationError === "BROWSER_UNAVAILABLE" ||
                              hydrationError === "BROWSER_ENGINE_INSTALL_FAILED" ||
                              hydrationError === "BROWSER_PROFILE_ENGINE_UNAVAILABLE";
                            const showEngineSettings =
                              canInstallCef || hydrationError === "UNSUPPORTED_CAPABILITY";
                            const isInstallingThisPane = installingCefForTabId === pane.tab.browserId;
                            const receivedBytes = cefInstallProgress?.receivedBytes ?? 0;
                            const totalBytes = cefInstallProgress?.totalBytes ?? null;
                            const hasTotal = Boolean(totalBytes && totalBytes > 0);
                            const unpacking = Boolean(hasTotal && totalBytes && receivedBytes >= totalBytes);
                            const pct =
                              !unpacking && hasTotal && totalBytes
                                ? Math.max(0, Math.min(100, Math.floor((receivedBytes / totalBytes) * 100)))
                                : null;
                            const progressText = unpacking
                              ? "Installing Chromium (CEF) browser engine…"
                              : pct !== null
                                ? `Downloading Chromium (CEF) browser engine… ${pct}%`
                                : "Preparing Chromium (CEF) browser engine…";
                            return (
                              <div
                                className="maho-canvas__empty maho-canvas__empty--error"
                                role={cefInstallError ? undefined : "alert"}
                                data-testid="browser-canvas-session-error"
                                data-error-code={hydrationError}
                              >
                                <div className="maho-canvas__session-error">
                                  <div className="maho-canvas__session-error-icon" aria-hidden="true">
                                    <CircleAlert aria-hidden="true" />
                                  </div>
                                  <div className="maho-canvas__session-error-copy">
                                    <h2 className="maho-canvas__session-error-title">
                                      {isInstallingThisPane ? progressText : "Tab session unavailable"}
                                    </h2>
                                    {cefInstallError ? (
                                      <ErrorNote error={cefInstallError} className="maho-canvas__session-error-description" />
                                    ) : (
                                      <p className="maho-canvas__session-error-description">
                                        {errorDetail}
                                      </p>
                                    )}
                                  </div>
                                  {isInstallingThisPane ? (
                                    <div
                                      role="progressbar"
                                      aria-valuemin={0}
                                      aria-valuemax={100}
                                      aria-valuenow={pct ?? undefined}
                                      aria-label={progressText}
                                      className="h-1.5 w-60 overflow-hidden rounded-full bg-muted"
                                    >
                                      <div
                                        className={
                                          pct !== null
                                            ? "h-full rounded-full bg-primary transition-[width] duration-150"
                                            : "h-full w-1/3 animate-pulse rounded-full bg-primary"
                                        }
                                        style={pct !== null ? { width: `${pct}%` } : undefined}
                                      />
                                    </div>
                                  ) : (
                                    <div className="flex flex-wrap items-center justify-center gap-2">
                                      {canInstallCef ? (
                                        <button
                                          type="button"
                                          data-testid="browser-canvas-install-cef"
                                          disabled={installingCefForTabId !== null}
                                          className="maho-search-pill maho-canvas__session-error-action"
                                          onClick={() => handleInstallCefAndRetry(pane.tab.browserId)}
                                        >
                                          <Download aria-hidden="true" />
                                          <span>Install Chromium (CEF)</span>
                                        </button>
                                      ) : null}
                                      {showEngineSettings ? (
                                        <button
                                          type="button"
                                          className="maho-search-pill"
                                          onClick={() => openSettingsSection("browser", "browser-engine")}
                                        >
                                          <span>Engine Settings</span>
                                        </button>
                                      ) : null}
                                      <button
                                        type="button"
                                        disabled={installingCefForTabId !== null}
                                        className={
                                          canInstallCef
                                            ? "maho-search-pill"
                                            : "maho-search-pill maho-canvas__session-error-action"
                                        }
                                        onClick={() => onRetrySession?.(pane.tab.browserId)}
                                      >
                                        <RefreshCw aria-hidden="true" />
                                        <span>Reopen tab</span>
                                      </button>
                                    </div>
                                  )}
                                </div>
                              </div>
                            );
                          })()
                        ) : (
                          <NativeTerminalVisibilityProvider visible occluded={dividerDragging}>
                            <BrowserPane
                              tab={toBrowserPaneTab(pane.tab)}
                              visible
                              chromeMode="maho-minimal"
                              surfacePriority={isFocused ? 1 : 0}
                              layoutKey={pane.role}
                              onNavigate={(url) => onNavigate?.(pane.tab.browserId, url)}
                              onReload={(options) => onReload?.(pane.tab.browserId, options)}
                            />
                          </NativeTerminalVisibilityProvider>
                        )}
                      </div>
                    </div>
                  )}
                </div>
              </div>
            );
            return index === 0 && divider ? [paneElement, divider] : [paneElement];
          })}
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
