// Browser mode's shell: everything the Activity Bar's Browser mode draws, in one place.
//
// `App.tsx` keeps the four-mode rail and the worktree surface; this module owns the Browser
// half of that split so the shell diff stays a handful of lines. Two exports matter:
//
//   - `useMahoBrowserShell`  one hook instance owns the drawer, the canvas, the Command Bar and
//                        the Ctrl+Tab switcher, and returns them as elements so the shell can
//                        place the drawer before the workspace and the canvas after it while
//                        sharing a single piece of state.
//   - `MahoBrowserMiniPane`  the Transient Mini Pane's right split slot for the modes the canvas
//                        does not draw (Supervisor / Worktrees), so Shift+click on a terminal
//                        link peeks beside the terminal too.
//   - `useMahoBrowserRuntime`  the app-lifetime half: global store hydration/live sync,
//                        auto-archive, and the mini link opener. It runs in every mode because
//                        the store and the archive policy are global.
//
// One `browserId` renders in exactly one place at a time: the canvas holds the mini while
// Browser mode is on screen, and `MahoBrowserMiniPane` holds it otherwise. Mounting both would
// make two `BrowserPane`s claim the same surface from `browserViewportCoordinator`, so the two
// slots are mutually exclusive by construction.
//
// IPC failures arrive as structured `{ code, message, details }`; nothing here matches on
// message text.

import {
  lazy,
  Suspense,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
  type CSSProperties,
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from "react";
import { Clock, Crosshair, Radio, Wand2 } from "lucide-react";
import { listen } from "@tauri-apps/api/event";

import { createMahoThumbnailStore, useMahoThumbnails, type MahoThumbnailStore } from "./mahoThumbnailStore";
import { copyTextToClipboard } from "../../../lib/clipboard";
import { isMacHost } from "../../../lib/platform";
import { isMacShortcutPlatform } from "../../../lib/shortcuts";
import { openBrowserExtensionPage, openSettingsSection } from "../../../lib/browserExtensions";
import { getBrowserScroll, recordBrowserScroll } from "../../../lib/browserHistory";
import {
  formatLoginHandoffHeadline,
  listSendLoginTargets,
  sendBrowserLoginToMachine,
  type LoginHandoffNoticeState,
} from "../../../lib/browserLoginHandoff";
import { isPrivateBrowserProfileId, PRIVATE_BROWSER_PROFILE } from "../../../lib/browserSettings";
import { fillVaultItem, vaultMatchesForBrowser } from "../../../lib/browserVault";
import { indexRemoteLiveTabs, listLiveTabsAcrossPairedHosts } from "../../../lib/pairedBrowserTabs";
import {
  buildLiveViewOffer,
  findRemoteLiveTabForTab,
  isForeignLocalhostTab,
  PageStateThrottle,
  type LiveViewOffer,
  type LocalWorkspaceKeysLookup,
  type RemoteLiveTabInfo,
} from "../../../lib/syncedTabBehavior";
import { printBrowser, stepBrowserZoom } from "../../../lib/browserSystem";
import {
  BROWSER_SHORTCUT_EVENT,
  captureBrowserThumbnail,
  onBrowserStateChanged,
  type BrowserShortcutAction,
  closeBrowser,
  createBrowser,
  focusAppWebview,
  focusBrowser,
  getBrowserPageScroll,
  getBrowserSnapshotCapability,
  navigateBrowser,
  openBrowserDevtools,
  openExternalUrl,
  reloadBrowser,
  requestBrowserShortcut,
  setBrowserPageScroll,
  type BrowserReloadOptions,
  type BrowserSnapshotCapability,
} from "../../../lib/browserTauri";
import { browserTabNavigation, goBackInBrowserTab, goForwardInBrowserTab, useBrowserTabNavigation } from "../../../lib/browserTabNavigation";
import { registerMiniBrowserLinkOpener } from "../../../lib/linkRouting";
import {
  clampSidebarWidth,
  loadSidebarWidthForMode,
  saveSidebarWidthForMode,
  SIDEBAR_RANGE_BY_MODE,
} from "../../../lib/sidebarPersistence";
import type { BrowserState } from "../../../lib/types";
import { getNativeWindowFocused } from "../../../lib/nativeWindowFocus";
import { safeRandomUUID } from "../../../lib/uuid";
import {
  browserStore,
  selectFavoriteTabs,
  selectFocusedBrowserId,
  selectFolders,
  selectMruTabs,
  selectPinnedTabs,
  selectSplitCandidate,
  selectSplitSecondaryId,
  selectTabsInSection,
  selectTodayTabs,
  shallowArrayEqual,
  useBrowserStore,
  type BrowserAgentTab,
  type BrowserStore,
  type BrowserStoreTab,
} from "../../../state/browserStore";
import {
  registerPendingBrowserScrollRestore,
  takePendingBrowserScrollRestore,
  useGlobalBrowserStoreSync,
} from "../../../state/browserSessionHydration";
import { remoteHostStore, selectHostList } from "../../../state/remoteHostStore";
import { dispatchBrowserPaneTool } from "../../BrowserPane";
const RemoteBrowserPane = lazy(() =>
  import("../../RemoteBrowserPane").then((m) => ({ default: m.RemoteBrowserPane })),
);
import { MAC_TRAFFIC_LIGHT_OVERHANG } from "../../activity/DesktopActivityBar";
import { toast } from "../../ui/sonner";
import { toastError } from "../../../lib/toastError";
import { BrowserModeCanvas } from "./BrowserModeCanvas";
import {
  MahoAgentControlledBanner,
  MahoAgentTasksSection,
  MahoControlActivityChip,
  type BrowserAgentActivity,
} from "./MahoAgentControl";
import { MahoBrowserSidebar } from "./MahoBrowserSidebar";
import type { SendLoginToMachineTarget, SyncedTabActions } from "./mahoTabContextMenu";
import { LoginHandoffResultNotice } from "../LoginHandoffResultNotice";
import { MahoCommandBar, type MahoCommandBarMode, type MahoCommandBarTarget } from "./MahoCommandBar";
import { MahoLibraryMode } from "./MahoLibraryMode";
import { MahoMiniPane } from "./MahoMiniPane";
import { MahoNowPlayingCard } from "./MahoNowPlayingCard";
import { MahoBrowserChatPanel } from "./MahoBrowserChatPanel";
import { MahoRoutinesPanel } from "./MahoRoutinesPanel";
import { MahoChannelsPanel } from "./MahoChannelsPanel";
import { MahoAdblockPopover } from "./MahoAdblockPopover";
import { MahoSubProfilesPopover } from "./MahoSubProfilesPopover";
import { MahoLassoOverlay, type LassoActionRequest } from "./MahoLassoOverlay";
import { MahoInlineAutocomplete } from "./MahoInlineAutocomplete";
import {
  evaluateAutocompleteField,
  readFocusedDomFieldContext,
  type InlineAutocompleteFieldContext,
  type InlineAutocompleteMode,
} from "../../../lib/browserInlineAutocomplete";
import {
  openBrowserSubProfileTab,
  type BrowserRoutine,
  type BrowserSubProfile,
} from "../../../lib/browserParityIpc";
import {
  browserAgentAttachments,
  detachAgentFromBrowserTab,
  onBrowserAgentAction,
  readTabSelection,
  selectionPrefill,
} from "../../../lib/browserAgentAttach";
import { MahoTabSwitcher, type MahoTabSwitcherDirection } from "./MahoTabSwitcher";
import { activateMahoTab, closeMahoTab, landOnMahoTab, tabNeedsSession } from "./mahoBrowserTabActions";
import { sharedClosedTabStack } from "../../../lib/closedTabStack";
import { useBrowserAutoArchive } from "./mahoAutoArchive";
import { useResolvedTheme } from "../../../lib/appearanceSettings";
import { tidyTodayTabs } from "./mahoTabTidy";

import { BROWSER_MODE_SHORTCUT_EVENT, reportMahoActionFailure, type BrowserModeShortcutDetail } from "./browserModeShortcutEvent";

export { BROWSER_MODE_SHORTCUT_EVENT, type BrowserModeShortcutDetail };

/** The drawer's resize step, matching the other drawers' keyboard affordance. */
const KEYBOARD_STEP = 16;

const RANGE = SIDEBAR_RANGE_BY_MODE.browser;
/** Single source of truth for the right-hand Browser Worktree Chat panel width (px). */
export const MAHO_AGENT_PANEL_WIDTH = 420;

/**
 * Watches, from now on, for the person moving the keyboard themselves: the window losing focus
 * (Cmd/Alt+Tab, a click into another app) or a click or key press anywhere in the app. Returns a
 * check that reports whether that happened, and stops watching once called.
 *
 * While a native page view holds the keyboard the app document has no focus to lose, so a switch
 * to another app shows only in the Tauri window's focus state; it is unknown (null) outside Tauri.
 * Only a change to unfocused counts: a page can hold the keyboard in a window that is not
 * Ferryx's (the Chromium engine is its own app on macOS), so the window is often unfocused from
 * the start.
 */
function watchKeyboardMove(): () => boolean {
  const hadFocus = document.hasFocus();
  const windowHadFocus = getNativeWindowFocused() !== false;
  let moved = false;
  // A captured blur also fires for any element losing focus (Chromium blurs a focused input the
  // command bar removes), so only the window's own blur counts as the person moving away.
  const onMove = (event: Event) => { if (event.type !== "blur" || !(event.target instanceof Node)) moved = true; };
  const events = ["blur", "pointerdown", "keydown"] as const;
  for (const event of events) window.addEventListener(event, onMove, true);
  return () => {
    for (const event of events) window.removeEventListener(event, onMove, true);
    return moved || (hadFocus && !document.hasFocus()) || (windowHadFocus && getNativeWindowFocused() === false);
  };
}

/**
 * Registers a freshly created backend session as a store tab in the active Space. The tab keeps
 * the profile it was asked for, else the one the host opened it in (the default profile at the
 * time): a restore must reopen it in that same cookie jar after the default profile changes.
 */
function registerNewTab(
  store: BrowserStore,
  browserId: string,
  url: string,
  created: BrowserState | undefined,
  profile?: string,
): boolean {
  const profileId = profile || created?.profileId;
  const upserted = store.upsertTab({
    browserId,
    url: created?.url?.trim() || url,
    title: created?.title ?? "",
    spaceId: store.getState().activeSpaceId,
    ...(profileId ? { profileId } : {}),
  });
  if (!upserted.ok) {
    void closeBrowser(browserId).catch(() => undefined);
    return false;
  }
  return true;
}

/**
 * Opens `url` in the Transient Mini Pane: a fresh transient session in the store's single mini
 * slot. Replacing a previous mini is the pane's own job (it destroys the session it was holding
 * when the slot changes), so this only ever creates and assigns. `profile` keeps a private page
 * in the private profile.
 */
export async function openMiniBrowserTab(
  url: string,
  store: BrowserStore = browserStore,
  profile?: string,
): Promise<string | null> {
  const browserId = `mini:${safeRandomUUID()}`;
  let created: BrowserState | undefined;
  try {
    created = await createBrowser({ browserId, url, visible: false, ...(profile ? { profile } : {}) });
  } catch (error) {
    reportMahoActionFailure("Mini browser")(error);
    throw error;
  }
  if (!registerNewTab(store, browserId, url, created, profile)) return null;
  store.setMini(browserId);
  return browserId;
}

/** Ends a transient mini session: the store slot is already clear, only the page remains. */
export function destroyMiniBrowserSession(browserId: string): void {
  browserTabNavigation.forget(browserId);
  void closeBrowser(browserId).catch(() => undefined);
}

/**
 * Creates a Maho tab that belongs to the store only: Browser mode's `Cmd+T` and the Command
 * Bar's "new tab" never create a worktree layout tab. A host refusal rejects with the typed
 * error so the caller can tell the user; `null` means the store would not take the tab.
 */
export async function createMahoBrowserTab(
  url: string,
  store: BrowserStore = browserStore,
  profile?: string,
): Promise<string | null> {
  const browserId = safeRandomUUID();
  const created = await createBrowser({ browserId, url, visible: false, ...(profile ? { profile } : {}) });
  if (!registerNewTab(store, browserId, url, created, profile)) return null;
  store.touch(browserId);
  return browserId;
}

/**
 * Opens `url` inside an isolated ephemeral sub-profile tab via the dedicated backend command
 * (`cmd_browser_open_sub_profile_tab`), preserving the validated parent profile in the store.
 */
export async function openMahoSubProfileTab(
  subProfile: BrowserSubProfile,
  url: string,
  store: BrowserStore = browserStore,
): Promise<string | null> {
  const browserId = safeRandomUUID();
  const created = await openBrowserSubProfileTab(
    subProfile.profileId,
    subProfile.id || subProfile.name,
    url,
    { browserId, visible: false },
  );
  const effectiveBrowserId = created?.browserId || browserId;
  if (!registerNewTab(store, effectiveBrowserId, url, created, subProfile.profileId)) return null;
  store.touch(effectiveBrowserId);
  return effectiveBrowserId;
}

/**
 * Browser mode's "reopen closed tab": the most recently closed browser tab or pane (from either
 * surface) comes back as a Maho tab in the active Space. A file preview on top of the stack has
 * no Browser-mode surface, so it stays on the stack for the worktree layout and `false` tells the
 * caller nothing was reopened here; so does a tab whose close has not settled (it still exists). A failed reopen puts the entry back and rejects, so the tab
 * is not lost and the caller can report why.
 */
export async function reopenClosedTabInBrowserMode(store: BrowserStore = browserStore): Promise<boolean> {
  const stack = sharedClosedTabStack();
  const entry = stack.pop();
  if (!entry) return false;
  if (entry.kind !== "browser") {
    stack.push(entry);
    return false;
  }
  let reopened: string | null;
  try {
    reopened = await createMahoBrowserTab(entry.url, store, entry.profileId);
  } catch (error) {
    stack.push(entry);
    throw error;
  }
  if (reopened === null) stack.push(entry);
  return reopened !== null;
}

/**
 * App-lifetime Browser plumbing: the global store's startup migration + live sync, the
 * auto-archive policy, and the mini link opener. Runs in every Activity mode, because the
 * store and the policy are not scoped to the mode on screen.
 */
export function useMahoBrowserRuntime(enabled: boolean, store: BrowserStore = browserStore): void {
  useGlobalBrowserStoreSync(store, enabled);
  useBrowserAutoArchive(store);

  useEffect(() => {
    if (!enabled) return;
    const pageStateThrottle = new PageStateThrottle({
      autoSchedule: true,
      onEmit: (op) => {
        store.updateTabPageState(op.tabId, op.pageState ?? null);
      },
    });
    const emitPageState = (
      tabId: string,
      scrollX: number,
      scrollY: number,
      zoom: number,
      forUrl: string,
    ) => {
      pageStateThrottle.record(tabId, { scrollX, scrollY, zoom, forUrl });
    };

    const captureLiveScroll = (tabId: string, liveBrowserId: string, expectedUrl: string, fallbackZoom: number) => {
      void getBrowserPageScroll(liveBrowserId).then((measured) => {
        if (!measured) return;
        const current = store.getState();
        const latestTab = current.tabs[tabId];
        if (
          !latestTab
          || current.registryMode !== "registry"
          || latestTab.private
          || isPrivateBrowserProfileId(latestTab.profileId)
        ) {
          return;
        }
        const effectiveUrl = measured.url || expectedUrl;
        if (!effectiveUrl || (latestTab.url && latestTab.url !== effectiveUrl)) return;
        recordBrowserScroll(liveBrowserId, effectiveUrl, { x: measured.x, y: measured.y });
        const zoom = latestTab.pageState?.forUrl === effectiveUrl
          ? latestTab.pageState.zoom
          : fallbackZoom;
        emitPageState(latestTab.browserId, measured.x, measured.y, zoom, effectiveUrl);
      });
    };

    const stopNavListener = onBrowserStateChanged((event) => {
      if (event.loading !== false) return;
      const current = store.getState();
      if (current.miniBrowserId === event.browserId) return;
      const tab = current.tabs[event.browserId]
        ?? Object.values(current.tabs).find((candidate) => candidate.liveBrowserId === event.browserId);
      if (!tab) return;
      const profileId = tab.private || isPrivateBrowserProfileId(tab.profileId)
        ? PRIVATE_BROWSER_PROFILE.id
        : tab.profileId;
      browserTabNavigation.record(event.browserId, event.url, event.title, profileId);
      if (
        current.registryMode === "registry"
        && !tab.private
        && !isPrivateBrowserProfileId(tab.profileId)
        && event.url
      ) {
        const rawZoom = (event as { zoomFactor?: unknown }).zoomFactor;
        const zoom = typeof rawZoom === "number" && Number.isFinite(rawZoom)
          ? rawZoom
          : (tab.pageState?.forUrl === event.url ? tab.pageState.zoom : 1);
        const pendingRestore = takePendingBrowserScrollRestore(event.browserId, event.url)
          ?? takePendingBrowserScrollRestore(tab.browserId, event.url);
        if (pendingRestore) {
          recordBrowserScroll(event.browserId, event.url, {
            x: pendingRestore.scrollX,
            y: pendingRestore.scrollY,
          });
          void setBrowserPageScroll(
            event.browserId,
            pendingRestore.scrollX,
            pendingRestore.scrollY,
            event.url,
          ).catch(() => undefined);
          emitPageState(tab.browserId, pendingRestore.scrollX, pendingRestore.scrollY, zoom, event.url);
          return;
        }
        const cachedScroll = getBrowserScroll(event.browserId, event.url);
        if (cachedScroll) {
          emitPageState(tab.browserId, cachedScroll.x, cachedScroll.y, zoom, event.url);
        }
        captureLiveScroll(tab.browserId, event.browserId, event.url, zoom);
      }
    });

    // Capture live user scroll changes on the active non-private tab at most once every 5 s
    // (throttled & deduplicated by `PageStateThrottle`) and whenever switching away from a tab.
    let lastObservedActiveId = selectFocusedBrowserId(store.getState());
    const stopStoreSub = store.subscribe(() => {
      const current = store.getState();
      const nextActiveId = selectFocusedBrowserId(current);
      if (nextActiveId !== lastObservedActiveId) {
        const prevId = lastObservedActiveId;
        lastObservedActiveId = nextActiveId;
        if (prevId && current.registryMode === "registry") {
          const prevTab = current.tabs[prevId];
          if (
            prevTab
            && !prevTab.suspended
            && !prevTab.private
            && !isPrivateBrowserProfileId(prevTab.profileId)
            && prevTab.url
          ) {
            const zoom = prevTab.pageState?.forUrl === prevTab.url ? prevTab.pageState.zoom : 1;
            captureLiveScroll(prevTab.browserId, prevTab.liveBrowserId ?? prevTab.browserId, prevTab.url, zoom);
          }
        }
      }
    });
    const scrollPollInterval = typeof window !== "undefined"
      ? window.setInterval(() => {
          const current = store.getState();
          if (current.registryMode !== "registry") return;
          const activeId = selectFocusedBrowserId(current);
          if (!activeId) return;
          const tab = current.tabs[activeId];
          if (
            !tab
            || tab.suspended
            || tab.private
            || isPrivateBrowserProfileId(tab.profileId)
            || !tab.url
          ) {
            return;
          }
          const zoom = tab.pageState?.forUrl === tab.url ? tab.pageState.zoom : 1;
          captureLiveScroll(tab.browserId, tab.liveBrowserId ?? tab.browserId, tab.url, zoom);
        }, 5_000)
      : null;

    const stopOpener = registerMiniBrowserLinkOpener(async (url) => {
      await openMiniBrowserTab(url, store).catch(() => undefined);
    });
    return () => {
      if (scrollPollInterval !== null && typeof window !== "undefined") {
        window.clearInterval(scrollPollInterval);
      }
      stopStoreSub();
      pageStateThrottle.dispose();
      stopOpener();
      void stopNavListener.then((stop) => stop(), () => undefined);
    };
  }, [enabled, store]);
}

export type MahoBrowserShellOptions = {
  /** Browser mode is the mode on screen. */
  active: boolean;
  /** The shared drawer is open; `Cmd+B` collapses it without touching the rail. */
  drawerOpen: boolean;
  /** Agent tasks, handoffs and the badge, from `useBrowserAgentActivity` in the shell. */
  activity: BrowserAgentActivity;
  /** Hands a tab to the fullscreen Browser mode from anywhere (Now Playing, promoted mini). */
  onRevealBrowser?: (browserId: string) => void;
  /** Opens the rail so the chip's Details can reveal the Agent Tasks section. */
  onOpenDrawer?: () => void;
  /** Collapses or expands the shared drawer from the sidebar's collapse button. */
  onToggleSidebar?: () => void;
  /** Puts a browser tab in a pane beside the focused terminal; omitted on hosts without panes. */
  onOpenBesideTerminal?: (browserId: string) => void;
  /** A tab closed here ended its session; the host drops any pane that still shows it. */
  onSessionClosed?: (browserId: string) => void;
  /** Local workspace keys on this machine (gates worktree tag visibility on synced tabs). */
  localWorkspaceKeys?: LocalWorkspaceKeysLookup;
  /** Extension hook for synced-tab context-menu actions (Todo 15 send-login drop-in). */
  syncedTabActions?: SyncedTabActions;
  store?: BrowserStore;
};

export type MahoBrowserShellElements = {
  /** The resizable Maho rail, placed where a drawer belongs (between rail and workspace). */
  drawer: ReactNode;
  /** The Maho canvas, placed where the Browser mode's main area belongs. */
  canvas: ReactNode;
  /** The Command Bar and Ctrl+Tab switcher: overlay surfaces, placed once near the root. */
  overlays: ReactNode;
};

const EMPTY_SHELL_TABS: BrowserStoreTab[] = [];

/**
 * One instance owns every Browser-mode surface's state and returns the pieces as elements, so
 * the shell can keep its existing row order (rail, drawer, workspace, canvas) without either
 * duplicating this state or moving the always-mounted worktree surface.
 */
export function useMahoBrowserShell({
  active,
  drawerOpen,
  activity,
  onRevealBrowser,
  onOpenDrawer,
  onToggleSidebar,
  onOpenBesideTerminal,
  onSessionClosed,
  localWorkspaceKeys,
  syncedTabActions,
  store = browserStore,
}: MahoBrowserShellOptions): MahoBrowserShellElements {
  const onSessionClosedRef = useRef(onSessionClosed);
  onSessionClosedRef.current = onSessionClosed;
  const activeSpaceId = useBrowserStore((snapshot) => snapshot.activeSpaceId, store);
  const miniBrowserId = useBrowserStore((snapshot) => snapshot.miniBrowserId, store);
  const focusedBrowserId = useBrowserStore((snapshot) => selectFocusedBrowserId(snapshot), store);
  const focusedTab = useBrowserStore(
    (snapshot) => {
      const id = selectFocusedBrowserId(snapshot);
      return id ? snapshot.tabs[id] ?? null : null;
    },
    store,
  );
  const splitSecondaryId = useBrowserStore((snapshot) => selectSplitSecondaryId(snapshot), store);
  const splitCandidate = useBrowserStore((snapshot) => selectSplitCandidate(snapshot), store);
  const remoteHostState = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState);
  const pairedHosts = useMemo(() => selectHostList(remoteHostState), [remoteHostState]);
  const onlineMachineHostsKey = useMemo(
    () => pairedHosts
      .filter((host) => host.online && host.authStatus === "paired" && host.grantScope === "machine")
      .map((host) => `${host.hostId}:${host.generation ?? ""}`)
      .join("|"),
    [pairedHosts],
  );
  const [remoteLiveTabsByTabId, setRemoteLiveTabsByTabId] = useState<
    ReadonlyMap<string, readonly RemoteLiveTabInfo[]>
  >(() => new Map());
  const [liveViewByTabId, setLiveViewByTabId] = useState<Readonly<Record<string, LiveViewOffer>>>({});
  const [sendLoginTargets, setSendLoginTargets] = useState<readonly SendLoginToMachineTarget[]>([]);
  const [loginHandoffNotice, setLoginHandoffNotice] = useState<LoginHandoffNoticeState | null>(null);

  const refreshRemoteLiveTabs = useCallback(() => {
    const hosts = selectHostList(remoteHostStore.getState());
    if (hosts.every((host) => !host.online || host.authStatus !== "paired" || host.grantScope !== "machine")) {
      setRemoteLiveTabsByTabId((prev) => (prev.size === 0 ? prev : new Map()));
      setSendLoginTargets((prev) => (prev.length === 0 ? prev : []));
      return;
    }
    void listLiveTabsAcrossPairedHosts(hosts)
      .then((entries) => {
        setRemoteLiveTabsByTabId(indexRemoteLiveTabs(entries));
      })
      .catch(() => undefined);
    void listSendLoginTargets(hosts)
      .then((targets) => {
        setSendLoginTargets(targets);
      })
      .catch(() => undefined);
  }, []);

  useEffect(() => {
    if (!active) return;
    refreshRemoteLiveTabs();
  }, [active, onlineMachineHostsKey, refreshRemoteLiveTabs]);

  // Drop explicit live-view overrides whose tab closed or whose remote host went offline.
  useEffect(() => {
    const prune = (tabs: Readonly<Record<string, BrowserStoreTab>>) => {
      setLiveViewByTabId((prev) => {
        const entries = Object.entries(prev);
        if (entries.length === 0) return prev;
        let changed = false;
        const next: Record<string, LiveViewOffer> = {};
        for (const [browserId, offer] of entries) {
          const host = remoteHostState.hosts[offer.hostId];
          if (!tabs[browserId] || (host && !host.online)) {
            changed = true;
            continue;
          }
          next[browserId] = offer;
        }
        return changed ? next : prev;
      });
    };
    prune(store.getState().tabs);
    return store.subscribe((next) => prune(next.tabs));
  }, [remoteHostState.hosts, store]);
  const navigation = useBrowserTabNavigation(
    focusedBrowserId ?? "",
    Boolean(focusedTab?.canGoBack),
    Boolean(focusedTab?.canGoForward),
  );
  const [commandBar, setCommandBar] = useState<{
    open: boolean;
    mode: MahoCommandBarMode;
    initialQuery: string;
    targetBrowserId: string | null;
  }>({ open: false, mode: "navigate", initialQuery: "", targetBrowserId: null });
  // The page the Command Bar names and its commands act on: the pane or mini it was opened from.
  const commandTargetId = commandBar.open ? commandBar.targetBrowserId ?? focusedBrowserId : focusedBrowserId;
  const commandTargetTab = useBrowserStore(
    (snapshot) => (commandTargetId ? snapshot.tabs[commandTargetId] ?? null : null),
    store,
  );
  const commandTargetIsMini = commandTargetId !== null && commandTargetId === miniBrowserId;
  const commandNavigation = useBrowserTabNavigation(
    commandTargetId ?? "",
    Boolean(commandTargetTab?.canGoBack),
    Boolean(commandTargetTab?.canGoForward),
  );
  const scheme = useResolvedTheme();

  const [width, setWidth] = useState(() => loadSidebarWidthForMode("browser"));
  const widthRef = useRef(width);
  const dragRef = useRef<{ startX: number; startWidth: number } | null>(null);
  widthRef.current = width;

  const [libraryOpen, setLibraryOpen] = useState(false);
  const [sidebarPanel, setSidebarPanel] = useState<"tabs" | "routines" | "channels">("tabs");
  const [lassoOpen, setLassoOpen] = useState(false);
  const [lassoInitialSelection, setLassoInitialSelection] = useState("");
  const [autocompleteOpen, setAutocompleteOpen] = useState(false);
  const [autocompleteField, setAutocompleteField] = useState<InlineAutocompleteFieldContext | null>(null);
  const autocompleteTargetRef = useRef<HTMLElement | null>(null);
  const [agentPanelOpen, setAgentPanelOpen] = useState(false);
  const [agentPanelEverOpened, setAgentPanelEverOpened] = useState(false);
  const [agentPanelEl, setAgentPanelEl] = useState<HTMLDivElement | null>(null);
  const [agentPanelWidth, setAgentPanelWidth] = useState(0);
  useEffect(() => {
    if (agentPanelOpen) setAgentPanelEverOpened(true);
  }, [agentPanelOpen]);
  const [snapshotCapability, setSnapshotCapability] = useState<BrowserSnapshotCapability | null>(null);
  const [domBlocksPageActions, setDomBlocksPageActions] = useState(false);
  const [pendingAgentPrompt, setPendingAgentPrompt] = useState<{
    id: number;
    text: string;
    mentions?: string[];
    source?: "command-bar" | "lasso" | "routine";
    includePageContext?: boolean;
  } | null>(null);
  const [agentPrefill, setAgentPrefill] = useState<{
    id: number;
    text: string;
    source?: "selection" | "lasso" | "routine";
  } | null>(null);
  const handlePendingPromptHandled = useCallback(() => setPendingAgentPrompt(null), []);
  const handlePrefillHandled = useCallback(() => setAgentPrefill(null), []);
  const handleCloseAgentPanel = useCallback(() => {
    setAgentPanelOpen(false);
    setPendingAgentPrompt(null);
    setAgentPrefill(null);
  }, []);
  const agentPromptSeqRef = useRef(0);
  const handleAskPage = useCallback((
    prompt: string,
    mentions?: string[],
    options?: { source?: "command-bar" | "lasso" | "routine"; includePageContext?: boolean },
  ) => {
    const trimmed = prompt.trim();
    if (!trimmed) return;
    agentPromptSeqRef.current += 1;
    setAgentPanelOpen(true);
    setPendingAgentPrompt({
      id: agentPromptSeqRef.current,
      text: trimmed,
      ...(mentions?.length ? { mentions } : {}),
      ...(options?.source ? { source: options.source } : {}),
      ...(options?.includePageContext !== undefined ? { includePageContext: options.includePageContext } : {}),
    });
  }, []);
  const handleRunRoutine = useCallback((routine: BrowserRoutine) => {
    const body = `[Browser routine: ${routine.name}]\n${routine.prompt.trim()}`;
    handleAskPage(body, undefined, { source: "routine", includePageContext: false });
  }, [handleAskPage]);
  const lassoReqIdRef = useRef(0);
  const activeRef = useRef(active);
  activeRef.current = active;
  useEffect(() => {
    if (!active) {
      lassoReqIdRef.current += 1;
      setLassoOpen(false);
      setAutocompleteOpen(false);
      autocompleteTargetRef.current = null;
    }
  }, [active]);
  const openLasso = useCallback(async () => {
    const reqId = ++lassoReqIdRef.current;
    const currentId = selectFocusedBrowserId(store.getState());
    if (currentId) {
      const selected = await readTabSelection(currentId).catch(() => null);
      if (reqId !== lassoReqIdRef.current || !activeRef.current) return;
      if (selectFocusedBrowserId(store.getState()) !== currentId) return;
      setLassoInitialSelection(selected ?? "");
    } else {
      setLassoInitialSelection("");
    }
    setLassoOpen(true);
  }, [store]);
  const handleLassoAction = useCallback((request: LassoActionRequest) => {
    setLassoOpen(false);
    if (request.action === "copy") {
      toast.success("Copied selection to clipboard");
      return;
    }
    if (request.action === "ask") {
      agentPromptSeqRef.current += 1;
      setAgentPanelOpen(true);
      setAgentPrefill({ id: agentPromptSeqRef.current, text: request.prompt, source: "lasso" });
      return;
    }
    handleAskPage(request.prompt, undefined, { source: "lasso", includePageContext: false });
  }, [handleAskPage]);
  const openInlineAutocomplete = useCallback(() => {
    const current = store.getState();
    const id = selectFocusedBrowserId(current);
    const tab = id ? current.tabs[id] ?? null : null;
    const activeEl = typeof document !== "undefined" && document.activeElement instanceof HTMLElement
      ? document.activeElement
      : null;
    autocompleteTargetRef.current = activeEl;
    setAutocompleteField(
      readFocusedDomFieldContext({
        profileId: tab?.profileId ?? null,
        isPrivateTab: Boolean(tab && (tab.private || isPrivateBrowserProfileId(tab.profileId))),
        pageUrl: tab?.url ?? null,
        pageTitle: tab?.title ?? null,
      }),
    );
    setAutocompleteOpen(true);
  }, [store]);
  const closeInlineAutocomplete = useCallback(() => {
    setAutocompleteOpen(false);
    autocompleteTargetRef.current = null;
  }, []);
  const handleAcceptAutocomplete = useCallback((text: string, _mode: InlineAutocompleteMode) => {
    const target = autocompleteTargetRef.current;
    const current = store.getState();
    const focusedId = selectFocusedBrowserId(current);
    const focusedTabNow = focusedId ? current.tabs[focusedId] ?? null : null;
    const isPrivateNow = Boolean(
      focusedTabNow && (focusedTabNow.private || isPrivateBrowserProfileId(focusedTabNow.profileId)),
    );
    if (target && target.isConnected) {
      if (target instanceof HTMLInputElement || target instanceof HTMLTextAreaElement) {
        const liveEligibility = evaluateAutocompleteField({
          tagName: target instanceof HTMLTextAreaElement ? "textarea" : "input",
          inputType: target instanceof HTMLInputElement ? target.type : null,
          autocomplete: target.getAttribute("autocomplete"),
          readOnly: target.readOnly,
          disabled: target.disabled,
          profileId: autocompleteField?.profileId ?? focusedTabNow?.profileId ?? null,
          isPrivateTab: Boolean(autocompleteField?.isPrivateTab || isPrivateNow),
        });
        if (!liveEligibility.allowed) {
          throw new Error(liveEligibility.message);
        }
        const start = target.selectionStart ?? target.value.length;
        const end = target.selectionEnd ?? target.value.length;
        const nextValue = `${target.value.slice(0, start)}${text}${target.value.slice(end)}`;
        const proto =
          target instanceof HTMLTextAreaElement
            ? HTMLTextAreaElement.prototype
            : HTMLInputElement.prototype;
        const nativeValueSetter = Object.getOwnPropertyDescriptor(proto, "value")?.set;
        if (nativeValueSetter) {
          nativeValueSetter.call(target, nextValue);
        } else {
          target.value = nextValue;
        }
        target.dispatchEvent(new Event("input", { bubbles: true }));
        target.focus();
        autocompleteTargetRef.current = null;
        return;
      }
      if (target.isContentEditable) {
        const liveEligibility = evaluateAutocompleteField({
          tagName: target.tagName.toLowerCase(),
          autocomplete: target.getAttribute("autocomplete"),
          isContentEditable: true,
          profileId: autocompleteField?.profileId ?? focusedTabNow?.profileId ?? null,
          isPrivateTab: Boolean(autocompleteField?.isPrivateTab || isPrivateNow),
        });
        if (!liveEligibility.allowed) {
          throw new Error(liveEligibility.message);
        }
        target.focus();
        const selection = typeof window !== "undefined" ? window.getSelection() : null;
        if (selection && selection.rangeCount > 0 && target.contains(selection.anchorNode)) {
          const range = selection.getRangeAt(0);
          range.deleteContents();
          const textNode = document.createTextNode(text);
          range.insertNode(textNode);
          range.setStartAfter(textNode);
          range.collapse(true);
          selection.removeAllRanges();
          selection.addRange(range);
        } else {
          target.appendChild(document.createTextNode(text));
        }
        target.dispatchEvent(new Event("input", { bubbles: true }));
        autocompleteTargetRef.current = null;
        return;
      }
    }
    autocompleteTargetRef.current = null;
    void copyTextToClipboard(text)
      .then(() => toast.success("Suggestion copied to clipboard"))
      .catch(reportMahoActionFailure("Inline autocomplete"));
  }, [autocompleteField, store]);
  const handleOpenInSubProfile = useCallback((subProfile: BrowserSubProfile, url: string) => {
    void openMahoSubProfileTab(subProfile, url, store).catch(reportMahoActionFailure("Open in sub-profile"));
  }, [store]);
  // "Ask agent about selection": the selection is read host-side on this explicit ask and put
  // in the composer, so the user adds the question before anything is sent.
  const askAboutSelection = useCallback(async (browserId: string | null) => {
    if (!browserId) return;
    const selection = await readTabSelection(browserId);
    if (!selection) {
      toast.info("Select some text on the page first");
      return;
    }
    agentPromptSeqRef.current += 1;
    setAgentPanelOpen(true);
    setAgentPrefill({ id: agentPromptSeqRef.current, text: selectionPrefill(selection) });
  }, []);
  const thumbnailStore = useMemo(() => createMahoThumbnailStore(12), []);

  useEffect(() => {
    let disposed = false;
    let unsupported = false;
    let previousId = selectFocusedBrowserId(store.getState());
    let previousTabs = store.getState().tabs;
    const inFlight = new Set<string>();
    const recapture = new Set<string>();
    const isPrivateTab = (tab: { private?: boolean; profileId?: string } | undefined) =>
      Boolean(tab && (tab.private || isPrivateBrowserProfileId(tab.profileId)));
    const refresh = async (browserId: string) => {
      const currentTab = store.getState().tabs[browserId];
      if (disposed || unsupported || !currentTab || isPrivateTab(currentTab)) return;
      if (inFlight.has(browserId)) { recapture.add(browserId); return; }
      inFlight.add(browserId);
      try {
        const data = await captureBrowserThumbnail(browserId);
        const latestTab = store.getState().tabs[browserId];
        if (!disposed && latestTab && !isPrivateTab(latestTab)) {
          thumbnailStore.set(browserId, data);
        }
      } catch (error) {
        const code = error && typeof error === "object" && "code" in error ? error.code : null;
        if (code === "UNSUPPORTED") unsupported = true;
        console.warn("Browser thumbnail capture failed", browserId, error);
      } finally {
        inFlight.delete(browserId);
        if (recapture.delete(browserId)) void refresh(browserId);
      }
    };
    if (previousId) void refresh(previousId);
    const unsubscribe = store.subscribe((next) => {
      const nextId = selectFocusedBrowserId(next);
      if (previousId && previousId !== nextId) void refresh(previousId);
      previousId = nextId;
      if (next.tabs === previousTabs) return;
      previousTabs = next.tabs;
      thumbnailStore.prune((id) => Boolean(next.tabs[id]) && !isPrivateTab(next.tabs[id]));
    });
    const unlisten = onBrowserStateChanged((event) => {
      if (event.loading === false) void refresh(event.browserId);
    });
    void unlisten.catch((error) => console.warn("Browser thumbnail subscription failed", error));
    return () => {
      disposed = true;
      unsubscribe();
      void unlisten.then((stop) => stop(), () => undefined);
    };
  }, [store, thumbnailStore]);
  const [switcher, setSwitcher] = useState<{ open: boolean; direction: MahoTabSwitcherDirection; index: number }>({
    open: false,
    direction: "forward",
    index: 0,
  });
  const mruTabs = useBrowserStore(
    (snapshot) => (switcher.open ? selectMruTabs(snapshot) : EMPTY_SHELL_TABS),
    store,
    shallowArrayEqual,
  );
  // The `@` picker's tabs: every open tab but the transient mini.
  const openTabs = useBrowserStore(
    (snapshot) =>
      agentPanelEverOpened
        ? Object.values(snapshot.tabs).filter((tab) => tab.browserId !== snapshot.miniBrowserId)
        : EMPTY_SHELL_TABS,
    store,
    shallowArrayEqual,
  );

  useLayoutEffect(() => {
    if (!active || !agentPanelOpen) {
      setAgentPanelWidth(0);
      return;
    }
    const measure = () => {
      const rectWidth = agentPanelEl?.getBoundingClientRect().width ?? 0;
      const next = rectWidth > 0 ? Math.round(rectWidth) : MAHO_AGENT_PANEL_WIDTH;
      setAgentPanelWidth((current) => (current === next ? current : next));
    };
    measure();
    if (!agentPanelEl || typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(measure);
    observer.observe(agentPanelEl);
    return () => observer.disconnect();
  }, [active, agentPanelEl, agentPanelOpen]);

  const tabUnavailable = !active
    || !commandTargetId
    || !commandTargetTab
    || Boolean(commandTargetTab.hydrationError)
    || Boolean(commandTargetTab.suspended);

  const computeDomBlocksPageActions = useCallback(() => {
    if (tabUnavailable || !commandTargetId) return true;
    if (typeof document === "undefined") return false;
    if (document.querySelector('[data-maho-library-overlay="true"]')) return true;
    const canvas = document.querySelector('[data-testid="browser-mode-canvas"]');
    if (!canvas) return false;
    const pane = commandTargetIsMini
      ? document.querySelector('[data-testid="maho-mini-page"]')
      : Array.from(canvas.querySelectorAll<HTMLElement>('[data-testid="browser-canvas-pane"]'))
        .find((node) => node.dataset.browserId === commandTargetId);
    if (!pane) return true;
    return Boolean(
      pane.querySelector('[data-testid="browser-library"], [data-testid="browser-session-error"], [data-testid="browser-canvas-session-error"]'),
    );
  }, [commandTargetId, commandTargetIsMini, tabUnavailable]);

  useEffect(() => {
    const sync = () => {
      const next = computeDomBlocksPageActions();
      setDomBlocksPageActions((prev) => (prev === next ? prev : next));
    };
    sync();
    if (!commandBar.open || typeof document === "undefined" || typeof MutationObserver === "undefined") return;
    let rafId: number | null = null;
    const observer = new MutationObserver((records) => {
      const hasRelevantMutation = records.some((record) => {
        const target = record.target;
        if (target instanceof Element && target.closest('[data-testid="maho-command-bar"]')) {
          return false;
        }
        return true;
      });
      if (!hasRelevantMutation) return;
      if (rafId !== null) return;
      rafId = requestAnimationFrame(() => {
        rafId = null;
        sync();
      });
    });
    observer.observe(document.body, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ["data-browser-id", "data-maho-library-overlay", "data-testid"],
    });
    return () => {
      if (rafId !== null) cancelAnimationFrame(rafId);
      observer.disconnect();
    };
  }, [commandBar.open, computeDomBlocksPageActions]);

  const commandPageReady = !tabUnavailable && !domBlocksPageActions;

  useEffect(() => {
    if (!commandBar.open || !commandPageReady || !commandTargetId) {
      setSnapshotCapability(null);
      return;
    }
    let disposed = false;
    let unlisten: (() => void) | undefined;
    let lastTrustedBridge: unknown;
    setSnapshotCapability(null);
    const refreshCapability = () => {
      void Promise.resolve()
        .then(() => getBrowserSnapshotCapability(commandTargetId))
        .then((capability) => {
          if (!disposed) setSnapshotCapability(capability ?? null);
        })
        .catch(() => undefined);
    };
    refreshCapability();
    void Promise.resolve()
      .then(() =>
        listen<{ browserId?: string; trustedBridge?: unknown }>("browser_state_changed", (event) => {
          const { browserId: changedId, trustedBridge } = event.payload ?? {};
          if (changedId !== commandTargetId || trustedBridge === undefined) return;
          if (trustedBridge === lastTrustedBridge) return;
          lastTrustedBridge = trustedBridge;
          refreshCapability();
        }),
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
  }, [commandBar.open, commandTargetId, commandPageReady]);

  const resizeRafRef = useRef<number | null>(null);
  const pendingWidthRef = useRef<number | null>(null);

  const endResize = useCallback(() => {
    if (!dragRef.current) return;
    dragRef.current = null;
    if (resizeRafRef.current !== null) {
      cancelAnimationFrame(resizeRafRef.current);
      resizeRafRef.current = null;
    }
    if (pendingWidthRef.current !== null) {
      widthRef.current = pendingWidthRef.current;
      setWidth(pendingWidthRef.current);
      pendingWidthRef.current = null;
    }
    saveSidebarWidthForMode("browser", widthRef.current);
    document.body.style.cursor = "";
  }, []);

  useEffect(() => {
    const handlePointerMove = (event: PointerEvent) => {
      const drag = dragRef.current;
      if (!drag) return;
      const nextWidth = clampSidebarWidth(drag.startWidth + event.clientX - drag.startX, RANGE);
      widthRef.current = nextWidth;
      pendingWidthRef.current = nextWidth;
      if (resizeRafRef.current === null) {
        resizeRafRef.current = requestAnimationFrame(() => {
          resizeRafRef.current = null;
          if (pendingWidthRef.current !== null) {
            setWidth(pendingWidthRef.current);
            pendingWidthRef.current = null;
          }
        });
      }
    };
    window.addEventListener("pointermove", handlePointerMove);
    window.addEventListener("pointerup", endResize);
    window.addEventListener("pointercancel", endResize);
    return () => {
      if (resizeRafRef.current !== null) {
        cancelAnimationFrame(resizeRafRef.current);
        resizeRafRef.current = null;
      }
      window.removeEventListener("pointermove", handlePointerMove);
      window.removeEventListener("pointerup", endResize);
      window.removeEventListener("pointercancel", endResize);
      document.body.style.cursor = "";
    };
  }, [endResize]);

  const startResize = (event: ReactPointerEvent<HTMLDivElement>) => {
    event.preventDefault();
    dragRef.current = { startX: event.clientX, startWidth: widthRef.current };
    document.body.style.cursor = "col-resize";
    try {
      event.currentTarget.setPointerCapture?.(event.pointerId);
    } catch {
      // The pointer may already be gone; the window listeners still end the drag.
    }
  };

  const resizeWithKeyboard = (event: ReactKeyboardEvent<HTMLDivElement>) => {
    if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
    event.preventDefault();
    const delta = event.key === "ArrowLeft" ? -KEYBOARD_STEP : KEYBOARD_STEP;
    const nextWidth = clampSidebarWidth(widthRef.current + delta, RANGE);
    widthRef.current = nextWidth;
    setWidth(nextWidth);
    saveSidebarWidthForMode("browser", nextWidth);
  };

  /**
   * Landing on a tab is a use: it becomes the Space's active tab and the head of the MRU.
   * A suspended tab is recreated (invisible) on its own browserId before it is activated,
   * because the native session behind an unloaded row no longer exists. An errored tab is
   * selected as it is: the canvas shows its error with "Reopen tab", so a session that cannot
   * come back never traps keyboard stepping on it.
   */
  const activateTab = useCallback(
    (browserId: string) => {
      const current = store.getState();
      const tab = current.tabs[browserId];
      if (!tab) return;
      if (isForeignLocalhostTab(tab, current.localMachineId)) {
        landOnMahoTab(store, browserId);
        return;
      }
      if (tab.suspended) {
        void activateMahoTab(store, browserId).catch((error: unknown) => toastError(error, "Couldn't restore the tab."));
        return;
      }
      landOnMahoTab(store, browserId);
    },
    [store],
  );

  const handleSelectAgentTab = useCallback(
    (agentTab: BrowserAgentTab) => {
      const current = store.getState();
      if (current.tabs[agentTab.browserId]) {
        activateTab(agentTab.browserId);
        return;
      }
      if (agentTab.url && /^https?:\/\//i.test(agentTab.url)) {
        // Inspect the agent tab in the transient mini browser without silently promoting it into
        // a shared tab — only clicking "Keep" promotes an agent tab into the shared registry.
        void openMiniBrowserTab(agentTab.url, store).catch(reportMahoActionFailure("Open agent tab"));
        return;
      }
      void focusBrowser(agentTab.browserId).catch(() => undefined);
    },
    [activateTab, store],
  );

  const handleKeepAgentTab = useCallback(
    (agentTab: BrowserAgentTab) => {
      const kept = store.keepAgentTab(agentTab.tabId);
      if (!kept.ok) {
        toast.error("Couldn't keep the agent tab.");
        return;
      }
      if (kept.value.pageState) {
        registerPendingBrowserScrollRestore(
          kept.value.browserId,
          kept.value.pageState.scrollX,
          kept.value.pageState.scrollY,
          kept.value.pageState.forUrl,
        );
      }
      activateTab(kept.value.browserId);
    },
    [activateTab, store],
  );

  const handleViewLiveOnMachine = useCallback(
    (browserId: string, offer: LiveViewOffer) => {
      setLiveViewByTabId((prev) => ({ ...prev, [browserId]: offer }));
      landOnMahoTab(store, browserId);
    },
    [store],
  );

  const handleSendLoginToMachine = useCallback(
    (browserId: string, target: SendLoginToMachineTarget) => {
      const tab = store.getState().tabs[browserId];
      if (!tab) return;
      if (tab.private || isPrivateBrowserProfileId(tab.profileId)) {
        toast.error("Private browsing profiles cannot send logins to another machine");
        return;
      }
      const liveBrowserId = tab.liveBrowserId ?? browserId;
      const targetHost = target.hostId ?? target.machineId;
      void sendBrowserLoginToMachine(liveBrowserId, targetHost).then(
        (result) => {
          setLoginHandoffNotice({ browserId, target, result });
          const headline = formatLoginHandoffHeadline(target.machineName, result.outcome);
          if (result.outcome === "works") {
            toast.success(headline);
          } else if (result.outcome === "refused") {
            toast.error(headline);
          } else {
            toast.info(headline);
          }
          if (result.outcome !== "refused") {
            refreshRemoteLiveTabs();
          }
        },
        (error: unknown) => {
          reportMahoActionFailure(`Send login to ${target.machineName}`)(error);
        },
      );
    },
    [refreshRemoteLiveTabs, store],
  );

  const handleLoginHandoffViewLive = useCallback(() => {
    if (!loginHandoffNotice) return;
    const { browserId, target, result } = loginHandoffNotice;
    const tab = store.getState().tabs[browserId];
    const matchedRemote = tab
      ? findRemoteLiveTabForTab(tab, remoteLiveTabsByTabId, store.getState().localMachineId)
      : null;
    const offer: LiveViewOffer = matchedRemote && matchedRemote.machineId === target.machineId
      ? buildLiveViewOffer(matchedRemote)!
      : {
          hostId: target.hostId ?? target.machineId,
          machineId: target.machineId,
          machineName: target.machineName,
          remoteBrowserId: result.browserId ?? result.tabId ?? browserId,
          owner: "desktop",
          label: `View live on ${target.machineName}`,
        };
    setLoginHandoffNotice(null);
    handleViewLiveOnMachine(browserId, offer);
  }, [handleViewLiveOnMachine, loginHandoffNotice, remoteLiveTabsByTabId, store]);

  const handleLoginHandoffSignInWithVault = useCallback(() => {
    if (!loginHandoffNotice) return;
    const { browserId } = loginHandoffNotice;
    const tab = store.getState().tabs[browserId];
    const liveBrowserId = tab?.liveBrowserId ?? browserId;
    void vaultMatchesForBrowser(liveBrowserId)
      .then((matches) => {
        if (matches.length > 0) {
          return fillVaultItem(liveBrowserId, matches[0].id).then(() => {
            setLoginHandoffNotice(null);
            toast.success("Filled saved login from Vault");
          });
        }
        openSettingsSection("browser", "browser-passwords");
        toast.info("No saved Vault login matched this page");
        return undefined;
      })
      .catch(reportMahoActionFailure("Sign in with Vault"));
  }, [loginHandoffNotice, store]);

  const effectiveSyncedTabActions = useMemo<SyncedTabActions>(
    () => ({
      ...syncedTabActions,
      sendLoginTargets: syncedTabActions?.sendLoginTargets ?? sendLoginTargets,
      onSendLoginToMachine: syncedTabActions?.onSendLoginToMachine ?? handleSendLoginToMachine,
    }),
    [handleSendLoginToMachine, sendLoginTargets, syncedTabActions],
  );

  const handleExitLiveView = useCallback(
    (browserId: string) => {
      setLiveViewByTabId((prev) => {
        if (!(browserId in prev)) return prev;
        const { [browserId]: _removed, ...rest } = prev;
        return rest;
      });
      activateTab(browserId);
    },
    [activateTab],
  );

  const handleGoToRemoteNavigation = useCallback(
    (browserId: string) => {
      const accepted = store.acceptRemoteNavigation(browserId);
      if (!accepted.ok) return;
      const targetId = accepted.value.tab.liveBrowserId ?? browserId;
      void navigateBrowser(targetId, accepted.value.url).catch(reportMahoActionFailure("Navigate"));
    },
    [store],
  );

  const handleDismissRemoteNavigation = useCallback(
    (browserId: string) => {
      store.dismissRemoteNavigation(browserId);
    },
    [store],
  );

  const handleKeepRemotelyClosed = useCallback(
    (browserId: string) => {
      store.undoRemoteClose(browserId);
    },
    [store],
  );

  const handleCloseRemotelyClosed = useCallback(
    (browserId: string) => {
      const liveId = store.getState().tabs[browserId]?.liveBrowserId ?? browserId;
      const closed = store.dismissRemotelyClosedTab(browserId);
      if (!closed.ok) return;
      onSessionClosedRef.current?.(browserId);
      void closeBrowser(liveId).catch(() => undefined);
    },
    [store],
  );

  const renderRemoteBrowserPane = useCallback(
    (props: { hostId: string; browserId: string; visible: boolean }) => (
      <Suspense fallback={null}>
        <RemoteBrowserPane {...props} />
      </Suspense>
    ),
    [],
  );

  const retrySession = useCallback(
    (browserId: string) => {
      void activateMahoTab(store, browserId).catch((error: unknown) => toastError(error, "Couldn't restore the tab."));
    },
    [store],
  );

  const revealTab = useCallback(
    (browserId: string) => {
      // A promoted/revealed tab must have a live session before the canvas is asked for it.
      const tab = store.getState().tabs[browserId];
      if (tab && tabNeedsSession(tab)) {
        void activateMahoTab(store, browserId)
          .then(() => onRevealBrowser?.(browserId))
          .catch((error: unknown) => toastError(error, "Couldn't restore the tab."));
        return;
      }
      activateTab(browserId);
      onRevealBrowser?.(browserId);
    },
    [activateTab, onRevealBrowser, store],
  );

  // Tab rows and menus ask for an agent action on one tab.
  useEffect(() => onBrowserAgentAction(({ browserId, action }) => {
    if (action === "detach") {
      void detachAgentFromBrowserTab(browserId).then((result) => {
        if (!result.ok) toastError(result, "Couldn't detach the agent from this tab.");
      });
      return;
    }
    activateTab(browserId);
    if (action === "attach") setAgentPanelOpen(true);
    else void askAboutSelection(browserId);
  }), [activateTab, askAboutSelection]);

  // An attachment whose controller was revoked elsewhere (Settings) no longer drives its tab.
  useEffect(() => {
    const revoked = new Set(activity.controllers.filter((controller) => controller.revoked).map((controller) => controller.id));
    if (revoked.size > 0) browserAgentAttachments.dropControllers(revoked);
  }, [activity.controllers]);

  // A closed tab ends its attachment: the controller paired for it is revoked, the agent keeps running.
  useEffect(() => {
    const pruneAttachments = (tabs: Readonly<Record<string, BrowserStoreTab>>) => {
      for (const browserId of Object.keys(browserAgentAttachments.get())) {
        if (tabs[browserId]) continue;
        void detachAgentFromBrowserTab(browserId).then((result) => {
          if (!result.ok) toastError(result, "Couldn't detach the agent from this tab.");
        });
      }
    };
    pruneAttachments(store.getState().tabs);
    return store.subscribe((next) => pruneAttachments(next.tabs));
  }, [store]);

  const openCommandBar = useCallback((mode: MahoCommandBarMode, targetBrowserIdOverride?: string | null) => {
    const current = store.getState();
    const targetId = targetBrowserIdOverride !== undefined
      ? targetBrowserIdOverride
      : selectFocusedBrowserId(current);
    const url = targetId ? current.tabs[targetId]?.url ?? "" : "";
    setCommandBar({
      open: true,
      mode,
      // `Cmd+L` seeds the live address; `Cmd+T` starts empty so a new tab is a fresh search.
      initialQuery: mode === "navigate" && url && url !== "about:blank" ? url : "",
      targetBrowserId: targetId,
    });
  }, [store]);

  const closeCommandBar = useCallback(() => {
    setCommandBar((current) => ({ ...current, open: false }));
  }, []);

  const handleNewTab = useCallback(() => {
    openCommandBar("new-tab");
  }, [openCommandBar]);

  const handleTidy = useCallback(() => {
    const result = tidyTodayTabs(store);
    if (result.movedCount === 0) {
      toast.info("Nothing to tidy", { description: "Today has no site with two or more tabs." });
      return;
    }
    const label = result.movedCount === 1 ? "1 tab" : `${result.movedCount} tabs`;
    toast.success(`Tidied ${label} into folders`, {
      description: "Grouped by site, kept in this Space.",
      action: { label: "Undo", onClick: () => result.undo() },
    });
  }, [store]);

  const handleCommandBarNavigate = useCallback(
    (url: string, target: MahoCommandBarTarget, profileId?: string) => {
      const current = store.getState();
      const targetId = commandBar.targetBrowserId ?? selectFocusedBrowserId(current);
      // A private tab's row names its profile: its address opens there, never in the default one.
      if (target === "mini") {
        void openMiniBrowserTab(url, store, profileId).catch(() => undefined);
        return;
      }
      if (target === "new-tab") {
        void createMahoBrowserTab(url, store, profileId).catch(reportMahoActionFailure("New tab"));
        return;
      }
      // "current" with no tab in the Space has nothing to replace: open one instead of
      // navigating a session that does not exist.
      if (!targetId || !current.tabs[targetId]) {
        void createMahoBrowserTab(url, store, profileId).catch(reportMahoActionFailure("New tab"));
        return;
      }
      store.upsertTab({ browserId: targetId, url, title: null });
      void navigateBrowser(targetId, url).catch(reportMahoActionFailure("Navigate"));
    },
    [commandBar.targetBrowserId, store],
  );

  const handleCanvasNavigate = useCallback(
    (browserId: string, url: string) => {
      store.upsertTab({ browserId, url, title: null });
      void navigateBrowser(browserId, url).catch(reportMahoActionFailure("Navigate"));
    },
    [store],
  );

  const handleCanvasReload = useCallback((browserId: string, options?: BrowserReloadOptions) => {
    void reloadBrowser(browserId, options).catch(reportMahoActionFailure("Reload"));
  }, []);

  /** Gives the keyboard to the page now in front, or to the app webview when no page can take it. */
  const focusPageInFront = useCallback(() => {
    const current = store.getState();
    const nextId = selectFocusedBrowserId(current);
    const next = nextId ? current.tabs[nextId] : undefined;
    // What removed the old page did work: a focus step that fails is not its failure.
    void (next && !tabNeedsSession(next) ? focusBrowser(next.browserId) : focusAppWebview())
      .catch((error: unknown) => console.warn("Giving the keyboard to the page in front failed", error));
  }, [store]);

  const closeActiveTab = useCallback((targetBrowserId?: string) => {
    const currentId = targetBrowserId ?? selectFocusedBrowserId(store.getState());
    if (!currentId) return;
    // The closed page view held the keyboard. Once it is gone macOS leaves focus on the bare
    // window, where no webview sees keys. As in Chrome, the page that takes the closed tab's
    // place gets the keyboard; with no page to take it (no tab left, or the next tab is
    // unloaded or errored) the app webview does, so the next chord (Mod+Shift+T) still works.
    // A close can be slow: when the person moved on meanwhile, focus stays where they put it.
    const keyboardMoved = watchKeyboardMove();
    const closing = closeMahoTab(store, currentId, (id) => onSessionClosedRef.current?.(id));
    if (!closing) {
      keyboardMoved();
      return;
    }
    void closing.then(() => {
      if (!keyboardMoved()) focusPageInFront();
    }, (error: unknown) => {
      keyboardMoved();
      reportMahoActionFailure("Close tab")(error);
    });
  }, [focusPageInFront, store]);

  /** The active Space's tabs in drawer order: favorites, pinned, top-level folders, today. */
  const drawerTabOrder = useCallback(() => {
    const current = store.getState();
    const spaceId = current.activeSpaceId;
    return [
      ...selectFavoriteTabs(current),
      ...selectPinnedTabs(current, spaceId),
      ...selectFolders(current, spaceId)
        .filter((folder) => folder.parentId === undefined)
        .flatMap((folder) => selectTabsInSection(current, spaceId, "pinned", folder.id)),
      ...selectTodayTabs(current, spaceId),
    ];
  }, [store]);

  /** tab.select1..9: activate the Nth tab in drawer order; no tab N does nothing. */
  const selectTabAt = useCallback(
    (index: number) => {
      const target = drawerTabOrder()[index];
      if (target && target.browserId !== selectFocusedBrowserId(store.getState())) activateTab(target.browserId);
    },
    [activateTab, drawerTabOrder, store],
  );

  /** Mod+Shift+] / [: activate the adjacent tab in drawer order (wrapping), with no switcher. */
  const stepToAdjacentTab = useCallback(
    (step: 1 | -1) => {
      const current = store.getState();
      const order = drawerTabOrder();
      if (order.length === 0) return;
      const currentId = selectFocusedBrowserId(current);
      const index = order.findIndex((tab) => tab.browserId === currentId);
      const next = index < 0
        ? order[step === 1 ? 0 : order.length - 1]
        : order[(index + step + order.length) % order.length];
      if (next.browserId !== currentId) activateTab(next.browserId);
    },
    [activateTab, drawerTabOrder, store],
  );

  const cycleSwitcher = useCallback(
    (direction: MahoTabSwitcherDirection) => {
      const state = store.getState();
      const tabs = selectMruTabs(state);
      if (tabs.length === 0) return;
      const focusedId = selectFocusedBrowserId(state);
      setSwitcher((current) => {
        if (!current.open) {
          // Opening on `next` starts at the previously used tab, the way browsers do. The focused
          // page is not always first: focusing the second split pane leaves the MRU order alone.
          const last = tabs.length - 1;
          const index = direction === "forward"
            ? Math.max(0, tabs.findIndex((tab) => tab.browserId !== focusedId))
            : last > 0 && tabs[last].browserId === focusedId ? last - 1 : last;
          return { open: true, direction, index };
        }
        const step = direction === "forward" ? 1 : -1;
        return { open: true, direction, index: (current.index + step + tabs.length) % tabs.length };
      });
    },
    [store],
  );

  // The chord router in `App.tsx` owns the mode; the surfaces live here. One listener keeps
  // every Browser-mode chord in a single place instead of two half-handlers.
  useEffect(() => {
    const handle = (event: Event) => {
      const detail = (event as CustomEvent<BrowserModeShortcutDetail>).detail;
      const action = detail?.action;
      if (!action) return;
      if (detail.browserId && store.getState().tabs[detail.browserId]) {
        store.focusSplitPane(detail.browserId);
      }
      switch (action) {
        case "command-bar": {
          const targetId = detail.browserId ?? selectFocusedBrowserId(store.getState());
          openCommandBar(targetId ? "navigate" : "new-tab", targetId);
          return;
        }
        case "new-tab":
          openCommandBar("new-tab");
          return;
        case "close-tab":
          closeActiveTab(detail.browserId);
          return;
        case "switcher-next":
          cycleSwitcher("forward");
          return;
        case "switcher-prev":
          cycleSwitcher("backward");
          return;
        case "cycle-next":
          stepToAdjacentTab(1);
          return;
        case "cycle-prev":
          stepToAdjacentTab(-1);
          return;
        default:
          selectTabAt(Number(action.slice("select-".length)) - 1);
          return;
      }
    };
    window.addEventListener(BROWSER_MODE_SHORTCUT_EVENT, handle);
    return () => window.removeEventListener(BROWSER_MODE_SHORTCUT_EVENT, handle);
  }, [closeActiveTab, cycleSwitcher, openCommandBar, selectTabAt, stepToAdjacentTab, store]);

  // Browser-mode shortcuts for Lasso selection (Cmd/Ctrl+Shift+Y) and Inline Autocomplete (Cmd/Ctrl+J).
  useEffect(() => {
    if (!active) return;
    const hasOtherOpenDialog = (excludeTestId: string): boolean => {
      if (typeof document === "undefined") return false;
      return Array.from(document.querySelectorAll('[role="dialog"]')).some(
        (node) => node.getAttribute("data-testid") !== excludeTestId,
      );
    };
    const onKeyDown = (event: KeyboardEvent) => {
      const isMac = isMacShortcutPlatform();
      const primaryModifier = isMac
        ? event.metaKey && !event.ctrlKey
        : event.ctrlKey && !event.metaKey;
      if (event.defaultPrevented || !primaryModifier || event.altKey) return;
      const key = event.key.toLowerCase();
      if (event.shiftKey && key === "y") {
        if (!lassoOpen && hasOtherOpenDialog("maho-lasso-overlay")) return;
        event.preventDefault();
        if (lassoOpen) setLassoOpen(false);
        else void openLasso();
        return;
      }
      if (!event.shiftKey && key === "j") {
        if (!autocompleteOpen && hasOtherOpenDialog("maho-inline-autocomplete")) return;
        event.preventDefault();
        if (autocompleteOpen) closeInlineAutocomplete();
        else openInlineAutocomplete();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [active, autocompleteOpen, closeInlineAutocomplete, lassoOpen, openInlineAutocomplete, openLasso]);

  const copyUrl = useCallback((url: string) => {
    void copyTextToClipboard(url).catch(reportMahoActionFailure("Copy link"));
  }, []);

  const dispatchBrowserAction = (action: BrowserShortcutAction) => {
    requestBrowserShortcut({ action, browserId: focusedBrowserId ?? "" });
  };

  const dispatchPaneShortcut = (browserId: string, action: BrowserShortcutAction) => {
    window.dispatchEvent(new CustomEvent(BROWSER_SHORTCUT_EVENT, { detail: { browserId, action } }));
  };

  const drawer = active && drawerOpen ? (
    <aside
      data-testid="activity-drawer-browser"
      data-slot="sidebar"
      data-maho-space={activeSpaceId}
      data-maho-scheme={scheme}
      className="maho-drawer relative flex h-full shrink-0 flex-col overflow-hidden bg-worktree-sidebar text-worktree-sidebar-foreground"
      style={{
        width: `${width}px`,
        minWidth: `${RANGE.min}px`,
        maxWidth: `${RANGE.max}px`,
      }}
    >
      <div className="flex min-h-0 flex-1 flex-col">
        <MahoBrowserSidebar
          store={store}
          scheme={scheme}
          activeBrowserId={focusedBrowserId}
          canGoBack={navigation.canGoBack}
          canGoForward={navigation.canGoForward}
          onBack={() => {
            if (focusedBrowserId) void goBackInBrowserTab(focusedBrowserId).catch(reportMahoActionFailure("Back"));
          }}
          onForward={() => {
            if (focusedBrowserId) void goForwardInBrowserTab(focusedBrowserId).catch(reportMahoActionFailure("Forward"));
          }}
          onReload={() => {
            if (focusedBrowserId) void reloadBrowser(focusedBrowserId).catch(reportMahoActionFailure("Reload"));
          }}
          onToggleSidebar={onToggleSidebar}
          onActivateTab={activateTab}
          onOpenBesideTerminal={onOpenBesideTerminal}
          onSessionClosed={(id) => onSessionClosedRef.current?.(id)}
          onOpenCommandBar={() => openCommandBar("navigate")}
          onNewTab={handleNewTab}
          onTidy={handleTidy}
          onCopyUrl={copyUrl}
          localWorkspaceKeys={localWorkspaceKeys}
          remoteLiveTabsByTabId={remoteLiveTabsByTabId}
          onViewLiveOnMachine={handleViewLiveOnMachine}
          syncedTabActions={effectiveSyncedTabActions}
          onSelectAgentTab={handleSelectAgentTab}
          onKeepAgentTab={handleKeepAgentTab}
          controlActivity={(
            <MahoControlActivityChip
              activity={activity}
              // Details reveals the Agent Tasks section, which lives in the drawer: with the drawer
              // up that section is already on screen, so the chip drops the button instead of
              // expanding a second copy of the same rows.
              onDetails={onOpenDrawer}
              onSelectTab={revealTab}
              showDetails={!drawerOpen}
            />
          )}
          agentSection={<MahoAgentTasksSection activity={activity} onSelectTab={activateTab} />}
          nowPlayingSlot={<MahoNowPlayingCard store={store} onSelectTab={revealTab} />}
          libraryOpen={libraryOpen}
          onToggleLibrary={() => {
            setSidebarPanel("tabs");
            setLibraryOpen((open) => !open);
          }}
          activeDrawerPanel={sidebarPanel}
          routinesContent={
            <MahoRoutinesPanel
              profileId={focusedTab?.profileId ?? "default"}
              onRunRoutine={handleRunRoutine}
              onClose={() => setSidebarPanel("tabs")}
            />
          }
          channelsContent={
            <MahoChannelsPanel
              onOpenSettings={() => openSettingsSection("remote")}
              onClose={() => setSidebarPanel("tabs")}
            />
          }
          sidebarToolsSlot={
            <>
              <button
                type="button"
                aria-label="Routines"
                aria-pressed={!libraryOpen && sidebarPanel === "routines"}
                title="Browser routines"
                data-testid="maho-sidebar-routines-toggle"
                onClick={() => {
                  setLibraryOpen(false);
                  setSidebarPanel((current) => (current === "routines" ? "tabs" : "routines"));
                }}
                className={`inline-flex h-6 items-center gap-1 rounded-md px-1.5 text-[11px] transition-colors ${
                  !libraryOpen && sidebarPanel === "routines"
                    ? "bg-[var(--surface-hover)] text-foreground"
                    : "text-muted-foreground hover:bg-[var(--surface-hover)] hover:text-foreground"
                }`}
              >
                <Clock className="size-3.5" aria-hidden="true" />
                <span>Routines</span>
              </button>
              <button
                type="button"
                aria-label="Channels"
                aria-pressed={!libraryOpen && sidebarPanel === "channels"}
                title="Connected channels"
                data-testid="maho-sidebar-channels-toggle"
                onClick={() => {
                  setLibraryOpen(false);
                  setSidebarPanel((current) => (current === "channels" ? "tabs" : "channels"));
                }}
                className={`inline-flex h-6 items-center gap-1 rounded-md px-1.5 text-[11px] transition-colors ${
                  !libraryOpen && sidebarPanel === "channels"
                    ? "bg-[var(--surface-hover)] text-foreground"
                    : "text-muted-foreground hover:bg-[var(--surface-hover)] hover:text-foreground"
                }`}
              >
                <Radio className="size-3.5" aria-hidden="true" />
                <span>Channels</span>
              </button>
              <MahoAdblockPopover browserId={focusedBrowserId} url={focusedTab?.url ?? null} />
              <MahoSubProfilesPopover
                profileId={focusedTab?.profileId ?? "default"}
                currentUrl={focusedTab?.url ?? null}
                onOpenInSubProfile={handleOpenInSubProfile}
              />
              <button
                type="button"
                aria-label="Lasso selection"
                title="Lasso selection (Cmd/Ctrl+Shift+Y)"
                data-testid="maho-sidebar-lasso-trigger"
                onClick={() => void openLasso()}
                className="inline-flex size-6 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-[var(--surface-hover)] hover:text-foreground"
              >
                <Crosshair className="size-3.5" aria-hidden="true" />
              </button>
              <button
                type="button"
                aria-label="Inline autocomplete"
                title="Inline autocomplete (Cmd/Ctrl+J)"
                data-testid="maho-sidebar-autocomplete-trigger"
                onMouseDown={(event) => event.preventDefault()}
                onClick={openInlineAutocomplete}
                className="inline-flex size-6 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-[var(--surface-hover)] hover:text-foreground"
              >
                <Wand2 className="size-3.5" aria-hidden="true" />
              </button>
            </>
          }
          libraryContent={
            <MahoLibraryModeWithThumbnails
              store={store}
              thumbnailStore={thumbnailStore}
              onOpenTab={activateTab}
              onOpenUrl={(url) => void createMahoBrowserTab(url, store).catch(reportMahoActionFailure("Open"))}
              onClose={() => setLibraryOpen(false)}
            />
          }
        />
      </div>
      <div
        role="separator"
        aria-label="Resize browser sidebar"
        aria-orientation="vertical"
        aria-valuemin={RANGE.min}
        aria-valuemax={RANGE.max}
        aria-valuenow={width}
        tabIndex={0}
        onPointerDown={startResize}
        onLostPointerCapture={endResize}
        onKeyDown={resizeWithKeyboard}
        data-testid="browser-drawer-resize"
        className="no-drag group absolute inset-y-0 right-0 z-30 w-1.5 cursor-col-resize touch-none outline-none focus-visible:bg-ring/55"
      >
        <span className="pointer-events-none mx-auto block h-full w-px bg-worktree-sidebar-border transition-colors group-hover:bg-ring/45 group-focus-visible:bg-ring" aria-hidden="true" />
      </div>
    </aside>
  ) : null;

  const canvas = active ? (
    <section
      data-testid="activity-canvas-browser"
      className="flex h-full min-w-0 flex-1 flex-col overflow-hidden bg-background"
    >
      <BrowserModeCanvas
        store={store}
        active
        bannerSlot={
          focusedBrowserId || loginHandoffNotice ? (
            <>
              {focusedBrowserId ? <MahoAgentControlledBanner activity={activity} browserId={focusedBrowserId} /> : null}
              {loginHandoffNotice && (!focusedBrowserId || loginHandoffNotice.browserId === focusedBrowserId) ? (
                <LoginHandoffResultNotice
                  machineName={loginHandoffNotice.target.machineName}
                  result={loginHandoffNotice.result}
                  onViewLiveOnMachine={handleLoginHandoffViewLive}
                  onSignInWithVault={handleLoginHandoffSignInWithVault}
                  onDismiss={() => setLoginHandoffNotice(null)}
                />
              ) : null}
            </>
          ) : null
        }
        rightOverlayPane={
          agentPanelOpen || agentPanelEverOpened || miniBrowserId ? (
            <>
              {agentPanelOpen || agentPanelEverOpened ? (
                <div
                  ref={setAgentPanelEl}
                  data-testid="maho-agent-panel-slot"
                  className={agentPanelOpen ? "maho-agent-panel-slot" : "hidden"}
                  aria-hidden={!agentPanelOpen || undefined}
                  style={agentPanelOpen ? ({ "--maho-agent-panel-width": `${MAHO_AGENT_PANEL_WIDTH}px` } as CSSProperties) : undefined}
                >
                  <MahoBrowserChatPanel
                    tab={focusedTab}
                    activity={activity}
                    tabs={openTabs}
                    visible={agentPanelOpen}
                    pendingPrompt={pendingAgentPrompt}
                    onPendingPromptHandled={handlePendingPromptHandled}
                    prefill={agentPrefill}
                    onPrefillHandled={handlePrefillHandled}
                    onClose={handleCloseAgentPanel}
                  />
                </div>
              ) : null}
              {miniBrowserId ? (
                <MahoMiniPane
                  store={store}
                  scheme={scheme}
                  visible
                  rightOffset={agentPanelOpen ? agentPanelWidth : 0}
                  onDestroyMiniSession={destroyMiniBrowserSession}
                  onPromoted={(browserId) => revealTab(browserId)}
                />
              ) : null}
            </>
          ) : null
        }
        onNavigate={handleCanvasNavigate}
        onReload={handleCanvasReload}
        onRetrySession={retrySession}
        onNewTab={handleNewTab}
        onBack={(browserId) => void goBackInBrowserTab(browserId).catch(reportMahoActionFailure("Back"))}
        onForward={(browserId) => void goForwardInBrowserTab(browserId).catch(reportMahoActionFailure("Forward"))}
        onOpenAddress={(browserId) => {
          if (browserId) store.focusSplitPane(browserId);
          openCommandBar(browserId ? "navigate" : "new-tab", browserId ?? undefined);
        }}
        onCopyUrl={copyUrl}
        onOpenVault={() => openSettingsSection("browser", "browser-passwords")}
        agentPanelOpen={agentPanelOpen}
        onToggleAgentPanel={() => setAgentPanelOpen((open) => !open)}
        trafficLightClearancePx={!drawerOpen && isMacHost() ? MAC_TRAFFIC_LIGHT_OVERHANG : 0}
        scheme={scheme}
        remoteLiveTabsByTabId={remoteLiveTabsByTabId}
        pairedHosts={pairedHosts}
        liveViewByTabId={liveViewByTabId}
        onViewLiveOnMachine={handleViewLiveOnMachine}
        onExitLiveView={handleExitLiveView}
        onRefreshRemoteTabs={refreshRemoteLiveTabs}
        onGoToRemoteNavigation={handleGoToRemoteNavigation}
        onDismissRemoteNavigation={handleDismissRemoteNavigation}
        onKeepRemotelyClosed={handleKeepRemotelyClosed}
        onCloseRemotelyClosed={handleCloseRemotelyClosed}
        renderRemoteBrowserPane={renderRemoteBrowserPane}
      />
    </section>
  ) : null;

  const commandNavigable = Boolean(commandTargetTab && /^(https?|file):/i.test(commandTargetTab.url));
  const canPickElement = commandPageReady && (snapshotCapability === null || snapshotCapability.pick === true);

  const overlays = (
    <>
      <MahoCommandBar
        open={commandBar.open}
        initialQuery={commandBar.initialQuery}
        mode={commandBar.mode}
        store={store}
        // The agent panel works on the focused tab, so its commands are off for the mini page.
        commands={[
          { id: "new-tab", title: "New tab", run: handleNewTab },
          { id: "ask-agent", title: "Ask agent on this page", run: () => setAgentPanelOpen(true), disabled: commandTargetIsMini, movesFocus: !agentPanelOpen },
          { id: "attach-agent", title: "Attach agent to this tab", run: () => setAgentPanelOpen(true), disabled: !commandTargetId || commandTargetIsMini, movesFocus: !agentPanelOpen },
          { id: "ask-selection", title: "Ask agent about selection", run: () => void askAboutSelection(commandTargetId), disabled: !commandTargetId || commandTargetIsMini, movesFocus: true },
          { id: "close-tab", title: "Close tab", run: () => closeActiveTab(commandTargetId ?? undefined), disabled: !commandTargetId, movesFocus: true },
          {
            id: "reopen-closed-tab",
            title: "Reopen closed tab",
            run: () => {
              void reopenClosedTabInBrowserMode(store).then(
                (reopened) => { if (!reopened) toast.info("No closed tab to reopen"); },
                reportMahoActionFailure("Reopen closed tab"),
              );
            },
          },
          { id: "reload", title: "Reload tab", run: () => { if (commandTargetId) handleCanvasReload(commandTargetId); }, disabled: !commandTargetId },
          { id: "copy-url", title: "Copy URL", run: () => { if (commandTargetTab) copyUrl(commandTargetTab.url); }, disabled: !commandTargetTab },
          { id: "library", title: "Open library", run: () => { setLibraryOpen(true); if (!drawerOpen) dispatchBrowserAction("sidebar-toggle"); }, movesFocus: !(libraryOpen && drawerOpen) },
          { id: "tidy", title: "Tidy tabs", run: handleTidy },
          { id: "sidebar", title: "Toggle sidebar", run: () => dispatchBrowserAction("sidebar-toggle") },
          { id: "split-right", title: "Split right", run: () => { store.openSplit(activeSpaceId); }, disabled: Boolean(splitSecondaryId) || !splitCandidate },
          ...(splitSecondaryId
            ? [
                { id: "close-split", title: "Close split", run: () => { store.closeSplit(activeSpaceId); focusPageInFront(); }, movesFocus: true },
                { id: "swap-split", title: "Swap split panes", run: () => { store.swapSplit(activeSpaceId); } },
              ]
            : []),
          { id: "back", title: "Go back", run: () => { if (commandTargetId) void goBackInBrowserTab(commandTargetId).catch(reportMahoActionFailure("Back")); }, disabled: !commandNavigation.canGoBack },
          { id: "forward", title: "Go forward", run: () => { if (commandTargetId) void goForwardInBrowserTab(commandTargetId).catch(reportMahoActionFailure("Forward")); }, disabled: !commandNavigation.canGoForward },
          { id: "find", title: "Find in page", run: () => { if (commandTargetId) dispatchPaneShortcut(commandTargetId, "find"); }, disabled: !commandPageReady, movesFocus: true },
          { id: "zoom-in", title: "Zoom in", run: () => { if (commandTargetId) void stepBrowserZoom(commandTargetId, "in").catch(reportMahoActionFailure("Zoom in")); }, disabled: !commandPageReady },
          { id: "zoom-out", title: "Zoom out", run: () => { if (commandTargetId) void stepBrowserZoom(commandTargetId, "out").catch(reportMahoActionFailure("Zoom out")); }, disabled: !commandPageReady },
          { id: "zoom-reset", title: "Reset zoom", run: () => { if (commandTargetId) void stepBrowserZoom(commandTargetId, "reset").catch(reportMahoActionFailure("Reset zoom")); }, disabled: !commandPageReady },
          { id: "print", title: "Print page", run: () => { if (commandTargetId) void printBrowser(commandTargetId).catch(reportMahoActionFailure("Print")); }, disabled: !commandPageReady },
          { id: "bookmark-page", title: "Bookmark page", run: () => { if (commandTargetId) dispatchPaneShortcut(commandTargetId, "bookmark-page"); }, disabled: !commandPageReady || !commandNavigable },
          { id: "translate-page", title: "Translate page", run: () => { if (commandTargetTab) dispatchBrowserPaneTool({ browserId: commandTargetTab.browserId, action: "toggle-translate" }); }, disabled: !commandPageReady || !commandNavigable },
          { id: "pick-element", title: "Pick element", run: () => { if (commandTargetId) dispatchPaneShortcut(commandTargetId, "pick-element"); }, disabled: !canPickElement, movesFocus: true },
          { id: "lasso-select", title: "Lasso selection", run: () => void openLasso(), disabled: !commandPageReady, movesFocus: true },
          { id: "inline-autocomplete", title: "Inline autocomplete", run: openInlineAutocomplete, disabled: !commandTargetId || commandTargetIsMini, movesFocus: true },
          { id: "open-routines", title: "Browser routines", run: () => { setLibraryOpen(false); setSidebarPanel("routines"); if (!drawerOpen) dispatchBrowserAction("sidebar-toggle"); }, movesFocus: true },
          { id: "open-channels", title: "Browser channels", run: () => { setLibraryOpen(false); setSidebarPanel("channels"); if (!drawerOpen) dispatchBrowserAction("sidebar-toggle"); }, movesFocus: true },
          { id: "devtools", title: "Developer Tools", run: () => { if (commandTargetId) void openBrowserDevtools(commandTargetId).catch(reportMahoActionFailure("DevTools")); }, disabled: !commandPageReady },
          {
            id: "extensions",
            title: "Manage extensions",
            disabled: Boolean(commandTargetTab && (commandTargetTab.private || isPrivateBrowserProfileId(commandTargetTab.profileId))),
            run: () => {
              if (commandTargetTab && (!commandTargetTab.engine || commandTargetTab.engine === "chromium") && !commandTargetTab.private && !isPrivateBrowserProfileId(commandTargetTab.profileId)) {
                void openBrowserExtensionPage({ kind: "manage" }, commandTargetTab.profileId ?? undefined).catch(reportMahoActionFailure("Extensions"));
                return;
              }
              openSettingsSection("browser", "browser-extensions");
            },
          },
          { id: "open-external", title: "Open in system browser", run: () => { if (commandTargetTab) void openExternalUrl(commandTargetTab.url).catch(reportMahoActionFailure("Open in system browser")); }, disabled: !commandNavigable },
        ]}
        onClose={closeCommandBar}
        onSelectOpenTab={activateTab}
        onNavigate={handleCommandBarNavigate}
        onAskPage={commandTargetIsMini ? undefined : handleAskPage}
        activePageTitle={commandTargetTab?.title ?? null}
        activePageUrl={commandTargetTab?.url ?? null}
        activeBrowserId={commandTargetId}
      />
      <MahoTabSwitcherWithThumbnails
        open={switcher.open}
        direction={switcher.direction}
        tabs={mruTabs}
        selectedIndex={switcher.index}
        thumbnailStore={thumbnailStore}
        onShowAllTabs={() => openCommandBar("all-tabs")}
        onSelect={activateTab}
        onClose={() => setSwitcher({ open: false, direction: "forward", index: 0 })}
        store={store}
      />
      <MahoLassoOverlay
        open={lassoOpen}
        browserId={focusedBrowserId}
        pageUrl={focusedTab?.url ?? null}
        pageTitle={focusedTab?.title ?? null}
        initialSelectedText={lassoInitialSelection}
        onClose={() => setLassoOpen(false)}
        onAction={handleLassoAction}
        onPickElement={
          focusedBrowserId
            ? () => dispatchPaneShortcut(focusedBrowserId, "pick-element")
            : undefined
        }
      />
      <MahoInlineAutocomplete
        open={autocompleteOpen}
        field={autocompleteField}
        onClose={closeInlineAutocomplete}
        onAccept={handleAcceptAutocomplete}
      />
    </>
  );

  return { drawer, canvas, overlays };
}

function MahoLibraryModeWithThumbnails({
  thumbnailStore,
  ...props
}: Omit<Parameters<typeof MahoLibraryMode>[0], "thumbnails"> & { thumbnailStore: MahoThumbnailStore }) {
  const thumbnails = useMahoThumbnails(thumbnailStore);
  return <MahoLibraryMode {...props} thumbnails={thumbnails} />;
}

function MahoTabSwitcherWithThumbnails({
  thumbnailStore,
  ...props
}: Omit<Parameters<typeof MahoTabSwitcher>[0], "thumbnails"> & { thumbnailStore: MahoThumbnailStore }) {
  const thumbnails = useMahoThumbnails(thumbnailStore);
  return <MahoTabSwitcher {...props} thumbnails={thumbnails} />;
}

export type MahoBrowserMiniPaneProps = {
  /** Whether this slot is the one on screen. A hidden slot must not claim the native page. */
  visible: boolean;
  /** Switches the shell into Browser mode after the mini tab is promoted into a Space. */
  onOpenInSpace?: (browserId: string) => void;
  store?: BrowserStore;
};

/**
 * The Transient Mini Pane's slot for the modes the canvas does not draw. It is the only mini
 * host outside Browser mode, which is what keeps one `browserId` on one surface: Browser mode
 * renders the mini inside its canvas overlay instead.
 *
 * The pane is Peek's floating card (`position: fixed`, see `MahoMiniPane`), so this slot is a
 * zero-footprint host: it must not reserve a column of its own beside the terminal.
 */
export function MahoBrowserMiniPane({ visible, onOpenInSpace, store = browserStore }: MahoBrowserMiniPaneProps) {
  const miniBrowserId = useBrowserStore((snapshot) => snapshot.miniBrowserId, store);
  const scheme = useResolvedTheme();
  if (!visible || !miniBrowserId) return null;
  return (
    <div data-testid="maho-mini-slot" className="contents">
      <MahoMiniPane
        store={store}
        scheme={scheme}
        visible
        onDestroyMiniSession={destroyMiniBrowserSession}
        onPromoted={(browserId) => {
          const promoted = store.getState().tabs[browserId];
          if (promoted && store.getState().activeSpaceId !== promoted.spaceId) {
            store.setActiveSpace(promoted.spaceId);
          }
          store.touch(browserId);
          onOpenInSpace?.(browserId);
        }}
        answersAddressShortcut
      />
    </div>
  );
}