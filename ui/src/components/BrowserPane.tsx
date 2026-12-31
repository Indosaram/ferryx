import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { dragDropPositionToLogical } from "./NativeTerminalPane";
import { isMacHost, isWindowsHost } from "../lib/platform";
import { save } from "@tauri-apps/plugin-dialog";
import { ArrowLeft, ArrowRight, BookOpen, ChevronDown, ChevronUp, CircleAlert, Download, ExternalLink, RefreshCw, X } from "lucide-react";
import { lastFocusedPageId, trackPageFocus } from "../lib/browserPageFocus";
import { BrowserOffscreenInput } from "./browser/BrowserOffscreenInput";
import { BrowserReaderView } from "./browser/BrowserReaderView";
import { setBrowserReaderOpen, toggleBrowserReader, useBrowserReaderOpen } from "../lib/browserReader";
import { useEngineDrawsChrome, useOffscreenSession } from "./browser/useEngineDrawsChrome";

import {
  BROWSER_SHORTCUT_EVENT,
  browserDownloadErrorRegistered,
  captureBrowserStill,
  clearBrowserFind,
  downloadBrowserUrlToFolder,
  downloadBrowserUrlWithSession,
  ensureBrowser,
  extractBrowserErrorCode,
  findBrowser,
  focusBrowser,
  focusAppWebview,
  installBrowserEngineBundledFirst,
  listBrowsers,
  onBrowserDownloadRequested,
  onBrowserDownloadUpdated,
  onBrowserEngineCrashed,
  onBrowserShortcutRequested,
  openExternalUrl,
  type BrowserDisplayError,
  type BrowserFindResult,
  type BrowserShortcutAction,
  type BrowserShortcutDomEvent,
  type BrowserReloadOptions,
  type DesignFeedbackTarget,
} from "../lib/browserTauri";
import { BROWSER_ENGINE_CHANGED_EVENT } from "../lib/browserExtensions";
import {
  BROWSER_LIBRARY_OPEN_EVENT,
  addBookmark,
  deleteBookmark,
  findBookmarkByUrl,
  useBookmarks,
  type BrowserLibraryOpenDetail,
} from "../lib/browserLibrary";
import { isPrivateBrowserProfileId, useBrowserSettings } from "../lib/browserSettings";
import { goBackInBrowserTab, goForwardInBrowserTab, useBrowserTabNavigation } from "../lib/browserTabNavigation";
import {
  browserViewportCoordinator,
  type BrowserViewportHandle,
  type BrowserViewportOperation,
} from "../lib/browserViewportCoordinator";
import {
  useNativeSurfaceOwnerOccluded,
  useNativeSurfaceOwnerVisible,
  useNativeSurfaceUnobstructed,
  usePersistentToastPadding,
} from "../lib/nativeTerminalVisibility";
import { BrowserToolbar, type BrowserPaneDragHandleProps } from "./BrowserToolbar";
import { BrowserEngineChromeTools } from "./browser/BrowserEngineChromeTools";
import { BrowserBookmarkBar } from "./BrowserBookmarkBar";
import { BrowserLibraryPanel, type BrowserLibraryOpenRequest, type BrowserLibraryView } from "./BrowserLibraryPanel";
import { BrowserSignInHandoffBar } from "./BrowserSignInHandoffBar";
import { BrowserDownloadsShelf } from "./BrowserDownloadsShelf";
import { BrowserTranslateBar, BrowserTranslateToggle } from "./BrowserTranslateBar";
import { openSettingsSection } from "../lib/browserExtensions";
import { BrowserMediaCaptureIndicator, BrowserPermissionPrompts } from "./BrowserPermissionPrompt";
import { BrowserChallengeBar } from "./BrowserChallengeBar";
import { onBrowserFindResult } from "../lib/browserSystem";
import { browserErrorText, isRawBrowserErrorCode, logBrowserError, plainBrowserError } from "../lib/browserErrorText";
import type { PlainError } from "../lib/userFacingError";
import { tr } from "../mail/app/i18n/language";
import { ErrorNote } from "./ui/ErrorNote";
import { BrowserVaultBar } from "./BrowserVaultBar";
import { recoverBrowserSession, useBrowserSessionFailure } from "../state/browserSessionFailures";
import { browserSessionPendingOnShow, ensureBrowserSessionOnShow } from "../state/browserSessionHydration";
import { browserStore, useBrowserStore } from "../state/browserStore";
import type { BrowserLoadErrorCode, BrowserTab } from "../lib/types";

export const BROWSER_PANE_TOOL_EVENT = "ferryx:browser-pane-tool";
export type BrowserPaneToolDetail =
  | { browserId: string; action: "toggle-translate" };

export function dispatchBrowserPaneTool(detail: BrowserPaneToolDetail): void {
  window.dispatchEvent(new CustomEvent<BrowserPaneToolDetail>(BROWSER_PANE_TOOL_EVENT, { detail }));
}

interface BrowserPaneProps {
  tab: BrowserTab;
  /** The workspace whose layout shows this pane; reopening its session registers it there. */
  workspaceId?: string;
  visible?: boolean;
  onNavigate: (url: string) => void;
  onReload: (options?: BrowserReloadOptions) => void | Promise<void>;
  designFeedbackTargets?: DesignFeedbackTarget[];
  /** Who wins the native surface when several panes render the same browser: the last claim wins,
   * and a claim is made on mount (or when `tab.browserId` changes). A host that switches this
   * pane's priority remounts the pane instead of mutating the prop in place. */
  surfacePriority?: number;
  /** `maho-minimal` drops the Ferryx-branded chrome (toolbar, bookmark bar, vault bar) for a host
   * that draws its own; the functional rows (find, downloads, errors, shelf) stay. */
  chromeMode?: "default" | "maho-minimal";
  /** Where the host places this pane, for a host that can move it without resizing it: only a size
   * change is observed here, so the page is measured again whenever this value changes. */
  layoutKey?: string;
  /** Unified pane drag handle and compact pane controls when hosted inside `TerminalSplitView`. */
  paneDragHandle?: BrowserPaneDragHandleProps;
  /** Optional "Ask Agent" action for the unified Aside-style top bar. */
  onAskAgent?: () => void;
}

type BrowserStateChangedPayload = {
  browserId: string;
  generation: number;
  url: string;
  title?: string | null;
  loading: boolean;
  canGoBack: boolean;
  canGoForward: boolean;
  zoomFactor: number;
  loadError?: string | null;
  loadErrorCode?: BrowserLoadErrorCode | null;
  /** The address the load failure is for; a page-started load can fail before `url` changes. */
  failedUrl?: string | null;
  privateProfileDegraded?: boolean;
  engine?: BrowserTab["engine"];
};

/** What the load-error panel says for each host code; an unknown code falls back to plain copy with the host message under Details. */
const LOAD_ERROR_TEXT: Record<string, { title: { en: string; ko: string }; hint: { en: string; ko: string } }> = {
  dns: {
    title: { en: "This site can't be found", ko: "이 사이트를 찾을 수 없습니다" },
    hint: { en: "The server's address didn't resolve. Check the spelling or your DNS.", ko: "서버 주소를 찾지 못했습니다. 주소 철자나 DNS 설정을 확인해 주세요." },
  },
  "connection-refused": {
    title: { en: "The site refused to connect", ko: "사이트에서 연결을 거부했습니다" },
    hint: { en: "Nothing is listening at this address. Is the server running?", ko: "이 주소에서 응답하는 서버가 없습니다. 서버가 실행 중인지 확인해 주세요." },
  },
  timeout: {
    title: { en: "The site took too long to respond", ko: "사이트 응답 시간이 초과되었습니다" },
    hint: { en: "The server accepted the request but never answered.", ko: "서버가 요청을 받았지만 응답하지 않았습니다." },
  },
  offline: {
    title: { en: "You're offline", ko: "오프라인 상태입니다" },
    hint: { en: "Check your network connection and try again.", ko: "네트워크 연결을 확인한 뒤 다시 시도해 주세요." },
  },
  tls: {
    title: { en: "The secure connection failed", ko: "보안 연결에 실패했습니다" },
    hint: { en: "The site's certificate is invalid or the TLS handshake failed.", ko: "사이트 인증서가 올바르지 않거나 보안 연결 설정에 실패했습니다." },
  },
  ats: {
    title: { en: "Insecure connection blocked", ko: "안전하지 않은 연결이 차단되었습니다" },
    hint: { en: "macOS only allows this site over HTTPS.", ko: "macOS에서는 이 사이트에 HTTPS 연결만 허용합니다." },
  },
  "not-found": {
    title: { en: "The page doesn't exist", ko: "페이지가 존재하지 않습니다" },
    hint: { en: "The file or address could not be found.", ko: "파일이나 주소를 찾을 수 없습니다." },
  },
  network: {
    title: { en: "A network error stopped the page", ko: "네트워크 오류로 페이지를 불러오지 못했습니다" },
    hint: { en: "The connection dropped before the page loaded.", ko: "페이지를 불러오기 전에 연결이 끊겼습니다." },
  },
};

/** The pane's download row exists only while a download needs the user: an offer to answer, or a
 * save that failed before the registry took it (so the shelf has no row for it). Every started
 * download lives on the shelf. */
type DownloadPhase = "offer" | "failed";

function suggestedDownloadName(url: string): string {
  try {
    const parsed = new URL(url);
    const name = parsed.pathname.split("/").filter(Boolean).pop();
    return name || "download";
  } catch {
    return "download";
  }
}

function extractDroppedHttpUrl(dataTransfer: DataTransfer): string | null {
  const raw = dataTransfer.getData("text/uri-list") || dataTransfer.getData("text/plain");
  const candidate = raw
    .split(/\r?\n/)
    .map((line) => line.trim())
    .find((line) => line && !line.startsWith("#"));
  if (!candidate) return null;
  try {
    const parsed = new URL(candidate);
    return parsed.protocol === "http:" || parsed.protocol === "https:" ? parsed.href : null;
  } catch {
    return null;
  }
}

const MASK_CAPTURE_TIMEOUT_MS = 120;

const MODAL_OR_FULL_OCCLUDER_SELECTOR =
  '[role="dialog"], [role="alertdialog"], [role="search"], [data-native-terminal-force-yield="true"]';
const NON_MODAL_ANCHOR_SELECTOR =
  '[data-radix-popper-content-wrapper], [data-native-terminal-occlusion="rect"]';
const APP_INPUT_OR_TERMINAL_SELECTOR =
  'input, textarea, select, [contenteditable="true"], [role="textbox"], [data-native-terminal-pane], [data-terminal-surface], .xterm';
const MASK_OVERLAY_FOCUS_SELECTOR =
  '[role="dialog"], [role="alertdialog"], [role="search"], [role="menu"], [role="listbox"], [data-radix-popper-content-wrapper], [data-sonner-toast], [data-native-browser-occlusion="rect"]';

function hasImmediateModalOrViewportOccluder(): boolean {
  if (typeof document === "undefined") return false;
  for (const surface of document.querySelectorAll(MODAL_OR_FULL_OCCLUDER_SELECTOR)) {
    if (surface.closest('[data-native-terminal-yield="off"]')) continue;
    if (surface.matches('[data-native-terminal-keep-visible="true"]')) continue;
    const forced = Boolean(surface.closest('[data-native-terminal-force-yield="true"]'));
    if (!forced && surface.closest('[aria-hidden="true"], [hidden]')) continue;
    if (
      forced ||
      surface.matches('[role="alertdialog"], [role="dialog"][aria-modal="true"], [role="search"]') ||
      !surface.closest(NON_MODAL_ANCHOR_SELECTOR)
    ) {
      return true;
    }
  }
  return false;
}

function isAppInputOrTerminalFocused(): boolean {
  if (typeof document === "undefined") return false;
  const active = document.activeElement;
  if (!active || active === document.body || active === document.documentElement) return false;
  return Boolean(active.closest(APP_INPUT_OR_TERMINAL_SELECTOR));
}

function didPageHoldFocus(viewportEl: HTMLElement | null): boolean {
  if (typeof document === "undefined") return false;
  if (isAppInputOrTerminalFocused()) return false;
  const active = document.activeElement;
  if (!active || active === document.body || active === document.documentElement) {
    return true;
  }
  return Boolean(viewportEl && viewportEl.contains(active));
}

function parseErrorCode(err: unknown): string {
  return extractBrowserErrorCode(err);
}

// One identity per mount: a handoff to another pane of the same browser is a different surface,
// so it must be distinguishable from this one even when both are worktree splits.
let browserPaneSurfaceCounter = 0;
function nextSurfaceId(): string {
  browserPaneSurfaceCounter += 1;
  return `browser-pane-${browserPaneSurfaceCounter}`;
}

export function BrowserPane({
  tab,
  workspaceId,
  visible = true,
  onNavigate,
  onReload,
  designFeedbackTargets = [],
  surfacePriority = 0,
  chromeMode = "default",
  layoutKey,
  paneDragHandle,
  onAskAgent,
}: BrowserPaneProps) {
  const paneRef = useRef<HTMLDivElement>(null);
  const containerRef = useRef<HTMLDivElement>(null);
  const toolbarRef = useRef<HTMLDivElement>(null);
  // The native browser surface outlives every React node here, so this pane's claim on it is
  // mount-scoped and resolved against the other surfaces of the same browser by the coordinator.
  const surfaceIdRef = useRef<string | null>(null);
  if (surfaceIdRef.current === null) surfaceIdRef.current = nextSurfaceId();
  const viewportRef = useRef<BrowserViewportHandle | null>(null);
  // Whether this pane owns the tab's surface. Another pane showing the same tab can take it, and
  // hand it back when it leaves; the geometry effect places and shows the surface again then.
  const [ownsSurface, setOwnsSurface] = useState(true);
  // A pane whose whole mode is off screen is hidden, whatever its own layout says: it must not take
  // the page from the pane that shows it, and its page goes at once, without a still frame.
  const ownerVisible = useNativeSurfaceOwnerVisible();
  const shown = visible && ownerVisible;
  const shownRef = useRef(shown);
  shownRef.current = shown;
  // Several panes can render one tab (the hidden Worktrees layout behind Browser mode); only the
  // visible owner of its surface answers the tab's chords, here and in the chrome it renders.
  const ownsChords = useCallback(() => shownRef.current && viewportRef.current?.isOwner() !== false, []);
  // Read only when this pane claims (mount, or a different `tab.browserId`).
  const surfacePriorityRef = useRef(surfacePriority);
  surfacePriorityRef.current = surfacePriority;
  const findInputRef = useRef<HTMLInputElement>(null);
  const [liveTab, setLiveTab] = useState<BrowserTab>(tab);
  // Host-only state the tab model does not carry: the typed load failure and the private-store
  // fallback arrive on `browser_state_changed`, the crash on `browser_engine_crashed`.
  const [loadErrorCode, setLoadErrorCode] = useState<BrowserLoadErrorCode | null>(null);
  // The address Retry loads again; the panel names it instead of the page still on screen.
  const [failedUrl, setFailedUrl] = useState<string | null>(null);
  const [installingEngine, setInstallingEngine] = useState(false);
  const [engineInstallProgress, setEngineInstallProgress] = useState<{
    receivedBytes: number;
    totalBytes: number | null;
  } | null>(null);
  const [engineCrash, setEngineCrash] = useState<{ willRetry: boolean } | null>(null);
  // The host ended this session because it never came up or lost its engine; the pane keeps its
  // place in the layout and offers to recreate the session instead of driving a dead surface.
  const sessionFailure = useBrowserSessionFailure(tab.browserId);
  const pageFailed = Boolean(liveTab.loadError || loadErrorCode || sessionFailure);
  // Only legacy Chromium engine binaries draw Chromium's own top toolbar; modern engines render
  // with ChromeToolbarType::NONE so Ferryx owns the unified header. Off-screen input forwarding
  // depends strictly on whether the Chromium session is running windowless (Wayland OSR).
  const isChromiumTab = liveTab.engine !== "system";
  const chromiumDrawsChrome = useEngineDrawsChrome(liveTab.engine, tab.browserId);
  const offscreen = useOffscreenSession(isChromiumTab);
  // Mod+L reaches Ferryx while Ferryx has keyboard focus; a Chromium tab draws its own address
  // bar, so the engine focuses that one.
  const isChromiumRef = useRef(chromiumDrawsChrome);
  isChromiumRef.current = chromiumDrawsChrome;
  // Parents rebuild `tab` from store state that never sees `browser_state_changed`, so a new
  // object with unchanged values must not roll the live url/title/navigation state back.
  const previousTabRef = useRef<BrowserTab>(tab);
  const [findOpen, setFindOpen] = useState(false);
  const [translateOpen, setTranslateOpen] = useState(false);
  const [findQuery, setFindQuery] = useState("");
  const [findResult, setFindResult] = useState<BrowserFindResult>({ matchCount: 0, found: false });
  const [findError, setFindError] = useState<{ code: string; error: PlainError } | null>(null);
  // Registration and find-clear failures are not find-bar content (the bar can be closed), so they
  // surface in a pane-level alert row instead of being discarded. Each action carries a sequence so
  // an older resolution never clears or overwrites a newer alert.
  const [paneAlert, setPaneAlert] = useState<{ seq: number; action: string; error: PlainError } | null>(null);
  const paneActionSeqRef = useRef(0);
  const paneLastSuccessSeqRef = useRef<Record<string, number>>({});
  // Actions up to this sequence were started for the tab this pane showed before.
  const paneActionFloorRef = useRef(0);
  const isPrivatePane = isPrivateBrowserProfileId(tab.profileId);
  const isPrivatePaneRef = useRef(isPrivatePane);
  isPrivatePaneRef.current = isPrivatePane;
  const beginPaneAction = useCallback(() => ++paneActionSeqRef.current, []);
  const succeedPaneAction = useCallback((action: string, seq: number) => {
    paneLastSuccessSeqRef.current[action] = Math.max(paneLastSuccessSeqRef.current[action] ?? 0, seq);
    setPaneAlert((current) => (current && current.action === action && seq > current.seq ? null : current));
  }, []);
  const failPaneAction = useCallback((action: string, error: unknown, seq?: number) => {
    const effectiveSeq = seq ?? ++paneActionSeqRef.current;
    if (effectiveSeq <= paneActionFloorRef.current || effectiveSeq < (paneLastSuccessSeqRef.current[action] ?? 0)) return;
    const plain = plainBrowserError(error, {
      lead: tr(`${action} failed:`, `${action}에 실패했습니다.`),
      context: action,
      privateTab: isPrivatePaneRef.current,
    });
    setPaneAlert((current) => (current && current.seq > effectiveSeq ? current : { seq: effectiveSeq, action, error: plain }));
  }, []);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  useEffect(() => {
    setPaneAlert(null);
    setInstallingEngine(false);
    setEngineInstallProgress(null);
    paneLastSuccessSeqRef.current = {};
    paneActionFloorRef.current = paneActionSeqRef.current;
  }, [tab.browserId]);
  const [downloadUrl, setDownloadUrl] = useState<string | null>(null);
  const [downloadStatus, setDownloadStatus] = useState<PlainError | string | null>(null);
  const [downloadPhase, setDownloadPhase] = useState<DownloadPhase>("offer");
  // A request the host could not attribute to the user (no trusted bridge): nothing is fetched
  // until the user confirms with Save.
  const [downloadNeedsConfirmation, setDownloadNeedsConfirmation] = useState(false);
  const [displayError, setDisplayError] = useState<(BrowserDisplayError & { seq: number; error: PlainError }) | null>(null);
  const displaySeqRef = useRef(0);
  const displayLastSuccessSeqRef = useRef(0);
  const [downloadsShelfOpen, setDownloadsShelfOpen] = useState(true);
  // The download registry emits no lifecycle event of its own, so every shelf refresh is driven
  // by an explicit signal: the page's `browser_download_requested` event, or a finished save.
  const [downloadsRefreshToken, setDownloadsRefreshToken] = useState(0);
  // Downloads of this tab already seen on `browser_download_updated`; a new one re-reveals the
  // shelf (engine downloads emit no `browser_download_requested`). Older records do not.
  const seenDownloadIdsRef = useRef<Set<string>>(new Set());
  const mountedAtMsRef = useRef(Date.now());
  // The Library (bookmarks manager / history page) replaces the page view while open; the
  // native page view is hidden then, because DOM cannot be drawn over it.
  const [libraryView, setLibraryView] = useState<BrowserLibraryView | null>(null);
  const [openTabs, setOpenTabs] = useState<Array<{ browserId: string; url: string; title: string | null }>>([]);
  const { settings: browserSettings } = useBrowserSettings();
  // The download listener subscribes once per browser; it reads the latest settings from here.
  const askWhereToSaveRef = useRef(browserSettings.askWhereToSave);
  askWhereToSaveRef.current = browserSettings.askWhereToSave;
  const { tree: bookmarkTree } = useBookmarks();
  const updateBoundsRef = useRef<() => void>(() => undefined);
  // Set only while the page is on screen; unlike `updateBoundsRef` it never hides a masked page.
  const scheduleBoundsRef = useRef<() => void>(() => undefined);
  // Latest find request wins: async find/clear responses can resolve out of order, so a stale
  // response for a superseded or cleared query must not overwrite the current result.
  const findRequestSeqRef = useRef(0);
  // Native child webviews live above the WKWebView on macOS, so DOM z-index cannot cover them.
  // The browser surface must yield (hide) whenever a modal/search surface or a popover over this
  // pane is mounted, then be restored only if this owner is itself visible. A popover elsewhere
  // on screen leaves it alone.
  const surfaceVisible = useNativeSurfaceUnobstructed(containerRef);
  const toastPadding = usePersistentToastPadding(paneRef);
  // A tab restored at launch has no webview until it is first shown; the surface waits for it.
  const [sessionPending, setSessionPending] = useState(() => browserSessionPendingOnShow(tab.browserId));
  // The store can unload this tab (or record a failed restore) after the pane mounted, so the
  // show effect follows both instead of reading them once.
  const storeSuspended = useBrowserStore((state) => state.tabs[tab.browserId]?.suspended === true);
  const storeHydrationError = useBrowserStore((state) => state.tabs[tab.browserId]?.hydrationError ?? null);
  // Bumped by "Reopen tab": a failed restore is not retried on its own. Its failure is recorded
  // for `useBrowserSessionFailure`; this pane also keeps which attempt failed.
  const [restoreAttempt] = useState(0);
  const retryRequestedRef = useRef(false);
  const failedRestoreAttemptRef = useRef<{ browserId: string; attempt: number } | null>(null);
  // The reader view, like the Library, replaces the page view while open (per tab).
  const readerOpen = useBrowserReaderOpen(tab.browserId);
  const ownerOccluded = useNativeSurfaceOwnerOccluded();
  const maskedByOverlay =
    shown &&
    !surfaceVisible &&
    !pageFailed &&
    !sessionFailure &&
    !readerOpen &&
    libraryView === null &&
    !sessionPending &&
    !installingEngine &&
    !storeSuspended;
  const maskAwareVisible =
    visible &&
    surfaceVisible &&
    libraryView === null &&
    !readerOpen &&
    !sessionPending &&
    !installingEngine;
  // Local-only still frame captured right before an overlay hides the native surface; never
  // written to shared stores or disk so private tabs stay in this pane's memory alone.
  const [maskFrame, setMaskFrame] = useState<{ browserId: string; url: string; dataUrl: string } | null>(null);
  const hadShownNativeSurfaceRef = useRef(false);
  const liveUrlRef = useRef(liveTab.url);
  liveUrlRef.current = liveTab.url;
  const liveBrowserIdRef = useRef(tab.browserId);
  liveBrowserIdRef.current = tab.browserId;
  const maskedByOverlayRef = useRef(maskedByOverlay);
  maskedByOverlayRef.current = maskedByOverlay;
  const pageFocusUnobstructedRef = useRef(false);
  const pageHeldFocusWhenMaskedRef = useRef(false);
  const appTookFocusSinceMaskRef = useRef(false);
  const wasMaskedByOverlayRef = useRef(false);
  const activeMaskFrame =
    maskFrame && maskFrame.browserId === tab.browserId && maskFrame.url === liveTab.url ? maskFrame.dataUrl : null;

  useEffect(() => {
    hadShownNativeSurfaceRef.current = false;
    pageFocusUnobstructedRef.current = false;
    pageHeldFocusWhenMaskedRef.current = false;
    appTookFocusSinceMaskRef.current = false;
    wasMaskedByOverlayRef.current = false;
  }, [tab.browserId]);

  useEffect(() => {
    setMaskFrame(null);
  }, [tab.browserId, liveTab.url]);

  useEffect(() => {
    if (!shown || pageFailed || sessionFailure || readerOpen || libraryView !== null || sessionPending || installingEngine || storeSuspended) {
      setMaskFrame(null);
    }
  }, [shown, pageFailed, sessionFailure, readerOpen, libraryView, sessionPending, installingEngine, storeSuspended]);

  useEffect(() => {
    if (liveTab.loadError && isRawBrowserErrorCode(liveTab.loadError)) {
      logBrowserError("page-load", liveTab.loadError, { privateTab: isPrivatePane });
    }
  }, [isPrivatePane, liveTab.loadError]);

  useEffect(() => {
    const previouslyMasked = wasMaskedByOverlayRef.current;
    wasMaskedByOverlayRef.current = maskedByOverlay;
    if (!previouslyMasked && maskedByOverlay) {
      pageHeldFocusWhenMaskedRef.current =
        hadShownNativeSurfaceRef.current &&
        ownsSurface &&
        pageFocusUnobstructedRef.current &&
        lastFocusedPageId() === tab.browserId;
      appTookFocusSinceMaskRef.current = false;
    } else if (!shown || !ownsSurface || pageFailed || readerOpen || libraryView !== null) {
      pageHeldFocusWhenMaskedRef.current = false;
      appTookFocusSinceMaskRef.current = false;
    }
  }, [libraryView, maskedByOverlay, ownsSurface, pageFailed, readerOpen, shown, tab.browserId]);

  useEffect(() => trackPageFocus(), []);

  useEffect(() => {
    if (!shown || !ownsSurface || pageFailed || readerOpen || libraryView !== null) return;
    if (!maskedByOverlay) {
      pageFocusUnobstructedRef.current = didPageHoldFocus(containerRef.current);
      const onFocusChange = (event: FocusEvent) => {
        const target = event.target instanceof Element ? event.target : null;
        if (target && target.closest(MASK_OVERLAY_FOCUS_SELECTOR)) return;
        pageFocusUnobstructedRef.current = didPageHoldFocus(containerRef.current);
      };
      document.addEventListener("focusin", onFocusChange, true);
      document.addEventListener("focusout", onFocusChange, true);
      return () => {
        document.removeEventListener("focusin", onFocusChange, true);
        document.removeEventListener("focusout", onFocusChange, true);
      };
    }
    const onMaskedFocusIn = (event: Event) => {
      const target = event.target instanceof Element ? event.target : null;
      if (!target || target.closest(MASK_OVERLAY_FOCUS_SELECTOR)) return;
      if (containerRef.current?.contains(target)) return;
      appTookFocusSinceMaskRef.current = true;
    };
    // A press on app UI that takes no DOM focus (a row, a WebKit button) moves the user there too.
    document.addEventListener("focusin", onMaskedFocusIn, true);
    document.addEventListener("pointerdown", onMaskedFocusIn, true);
    return () => {
      document.removeEventListener("focusin", onMaskedFocusIn, true);
      document.removeEventListener("pointerdown", onMaskedFocusIn, true);
    };
  }, [libraryView, maskedByOverlay, ownsSurface, pageFailed, readerOpen, shown]);
  const showBrandedChrome = chromeMode !== "maho-minimal";
  const showBrandedChromeRef = useRef(showBrandedChrome);
  showBrandedChromeRef.current = showBrandedChrome;
  const hasFerryxToolbar = !chromiumDrawsChrome && showBrandedChrome;
  const hasFerryxToolbarRef = useRef(hasFerryxToolbar);
  hasFerryxToolbarRef.current = hasFerryxToolbar;
  const onReloadRef = useRef(onReload);
  onReloadRef.current = onReload;
  const toggleBookmarkRef = useRef(async () => undefined as void);
  toggleBookmarkRef.current = async () => {
    if (!/^(https?|file):/i.test(liveTab.url)) return;
    const seq = beginPaneAction();
    const existing = findBookmarkByUrl(bookmarkTree, liveTab.url);
    try {
      if (existing) await deleteBookmark(existing.id);
      else await addBookmark(liveTab.title?.trim() || liveTab.url, liveTab.url);
      succeedPaneAction("Bookmark", seq);
    } catch (error) {
      failPaneAction("Bookmark", error, seq);
    }
  };
  // A Chromium tab draws its own toolbar, whose back/forward only knows the engine's history.
  // After a restart that history is empty, so the tab's saved stack is offered here and the
  // back/forward shortcuts (which the hidden Ferryx toolbar would handle) are served by the pane.
  const chromiumEngine = chromiumDrawsChrome;
  const navigation = useBrowserTabNavigation(tab.browserId, Boolean(liveTab.canGoBack), Boolean(liveTab.canGoForward));
  // The reader shows the page it was opened on: navigating the tab closes it.
  const readerPageRef = useRef({ browserId: tab.browserId, url: liveTab.url });
  useEffect(() => {
    const previous = readerPageRef.current;
    readerPageRef.current = { browserId: tab.browserId, url: liveTab.url };
    if (previous.browserId === tab.browserId && previous.url !== liveTab.url) setBrowserReaderOpen(tab.browserId, false);
  }, [tab.browserId, liveTab.url]);
  const runReload = (options?: BrowserReloadOptions) => {
    const seq = beginPaneAction();
    try {
      const result = options ? onReloadRef.current(options) : onReloadRef.current();
      if (result) {
        void result
          .then(() => {
            succeedPaneAction("Reload", seq);
          })
          .catch((error: unknown) => {
            failPaneAction("Reload", error, seq);
          });
      } else {
        succeedPaneAction("Reload", seq);
      }
    } catch (error) {
      failPaneAction("Reload", error, seq);
    }
  };
  const runReloadRef = useRef(runReload);
  runReloadRef.current = runReload;
  const runHistoryStep = (forward: boolean) => {
    const action = forward ? "Forward" : "Back";
    const seq = beginPaneAction();
    void (forward ? goForwardInBrowserTab(tab.browserId) : goBackInBrowserTab(tab.browserId))
      .then(() => {
        succeedPaneAction(action, seq);
      })
      .catch((error: unknown) => {
        failPaneAction(action, error, seq);
      });
  };
  const runHistoryStepRef = useRef(runHistoryStep);
  runHistoryStepRef.current = runHistoryStep;

  useEffect(() => {
    const previous = previousTabRef.current;
    previousTabRef.current = tab;
    if (previous === tab) return;
    if (previous.browserId !== tab.browserId) {
      setLiveTab(tab);
      setLoadErrorCode(null);
      setFailedUrl(null);
      setEngineCrash(null);
      return;
    }
    const changed: Partial<BrowserTab> = {};
    for (const key of Object.keys({ ...previous, ...tab }) as (keyof BrowserTab)[]) {
      if (!Object.is(previous[key], tab[key])) {
        (changed as Record<string, unknown>)[key] = tab[key];
      }
    }
    if (Object.keys(changed).length === 0) return;
    setLiveTab((current) => ({ ...current, ...changed }));
  }, [tab]);

  useEffect(() => {
    if (!findOpen) return;
    // The Chromium (CEF) page view keeps OS keyboard focus after Ctrl+F, so focusing the DOM
    // input alone sends typed keys to the page. The app webview is asked to take the keyboard back
    // first, then the input is focused, and focused again once the native focus moved (also when
    // that call fails).
    let cancelled = false;
    const nativeFocus = focusAppWebview();
    findInputRef.current?.focus();
    void nativeFocus
      .catch(() => undefined)
      .then(() => {
        if (!cancelled) findInputRef.current?.focus();
      });
    return () => {
      cancelled = true;
    };
  }, [findOpen]);

  useEffect(() => {
    // Invalidate any in-flight find when the target browser changes or the pane unmounts, so a
    // late response cannot apply to a different browser reusing this component instance.
    setDisplayError(null);
    return () => {
      findRequestSeqRef.current += 1;
    };
  }, [tab.browserId]);

  useEffect(() => {
    // A Chromium tab finds natively and reports the count afterwards, as events.
    let disposed = false;
    let cleanup: (() => void) | undefined;
    void onBrowserFindResult((payload) => {
      if (payload.browserId !== tab.browserId) return;
      setFindResult({ matchCount: payload.matchCount, found: payload.matchCount > 0 });
    })
      .then((unlisten) => {
        if (disposed) unlisten();
        else cleanup = unlisten;
      })
      .catch((error: unknown) => {
        if (!disposed) failPaneAction("Find listener", error);
      });
    return () => {
      disposed = true;
      cleanup?.();
    };
  }, [failPaneAction, tab.browserId]);

  useEffect(() => {
    let unlisten: UnlistenFn | undefined;
    let disposed = false;

    const applyState = (payload: BrowserStateChangedPayload) => {
      if (payload.browserId !== tab.browserId) return;
      setLiveTab((current) => ({
        ...current,
        url: payload.url || current.url,
        title: payload.title ?? current.title,
        loading: payload.loading,
        canGoBack: payload.canGoBack,
        canGoForward: payload.canGoForward,
        zoomFactor: payload.zoomFactor,
        engine: payload.engine ?? current.engine,
        loadError: payload.loadError ?? null,
      }));
      setLoadErrorCode(payload.loadErrorCode ?? null);
      setFailedUrl(payload.failedUrl || null);
      // A restarted engine reports its reopened tab, which ends the crash notice.
      setEngineCrash(null);
      // History is recorded host-side from the same state change (both engines), and never for
      // private-profile tabs; see crates/ferryx-browser/src/browser/library/recorder.rs.
    };

    void listen<BrowserStateChangedPayload>("browser_state_changed", (event) => {
      applyState(event.payload);
    }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    }).catch((error: unknown) => {
      // Without this subscription the pane stops tracking the native tab (url, title, loading,
      // navigation state) and silently freezes at whatever it last saw.
      if (!disposed) failPaneAction("Live state updates", error);
    });

    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [failPaneAction, tab.browserId]);

  useEffect(() => {
    let disposed = false;
    let unlisten: UnlistenFn | undefined;
    void onBrowserEngineCrashed((payload) => {
      if (!payload.tabs.some((crashed) => crashed.browserId === tab.browserId)) return;
      setEngineCrash({ willRetry: payload.willRetry });
    }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    }).catch((error: unknown) => {
      if (!disposed) failPaneAction("Chromium crash updates", error);
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [failPaneAction, tab.browserId]);

  useEffect(() => {
    const openFind = (action: BrowserShortcutAction) => {
      if (!ownsChords()) return;
      // When the Ferryx toolbar is not mounted (maho-minimal chrome, Chromium engine chrome, or
      // mini pane), the pane answers reload and history-step chords once for its own browserId.
      if (!hasFerryxToolbarRef.current) {
        if (action === "reload" || action === "reload-hard") {
          runReloadRef.current(action === "reload-hard" ? { ignoreCache: true } : undefined);
          return;
        }
        if (action === "back" || action === "forward") {
          runHistoryStepRef.current(action === "forward");
          return;
        }
      }
      if (action === "reader-toggle") {
        toggleBrowserReader(tab.browserId);
        return;
      }
      if (action !== "find") return;
      setFindOpen(true);
      setFindError(null);
    };
    // Without the Ferryx toolbar (Maho's minimal chrome, or a Chromium tab) nothing else answers
    // the address and bookmark chords, so the pane routes them itself.
    const focusChromiumAddress = (action: BrowserShortcutAction) => {
      if (!ownsChords()) return;
      if (action === "bookmark-page" && (!showBrandedChromeRef.current || isChromiumRef.current)) {
        void toggleBookmarkRef.current();
        return;
      }
      if (action !== "focus-address") return;
      // Maho's minimal chrome: App routes Mod+L to the Command Bar in Browser mode, and the Mini
      // card focuses its own Address field outside it.
      if (!showBrandedChromeRef.current) return;
      if (!isChromiumRef.current) return;
      const seq = beginPaneAction();
      void focusBrowser(tab.browserId, { address: true })
        .then(() => {
          succeedPaneAction("Focus address bar", seq);
        })
        .catch((error: unknown) => {
          failPaneAction("Focus address bar", error, seq);
        });
    };
    const handleDomShortcut = (event: Event) => {
      const detail = (event as BrowserShortcutDomEvent).detail;
      if (detail?.browserId === tab.browserId) {
        openFind(detail.action);
        focusChromiumAddress(detail.action);
      }
    };
    window.addEventListener(BROWSER_SHORTCUT_EVENT, handleDomShortcut);

    let disposed = false;
    let shortcutCleanup: (() => void) | undefined;
    let downloadCleanup: (() => void) | undefined;
    let downloadUpdateCleanup: (() => void) | undefined;
    void onBrowserShortcutRequested((payload) => {
      if (payload.browserId === tab.browserId) {
        openFind(payload.action);
        focusChromiumAddress(payload.action);
      }
    }).then((cleanup) => {
      if (disposed) cleanup();
      else shortcutCleanup = cleanup;
    }).catch((error: unknown) => {
      if (!disposed) failPaneAction("Shortcut listener", error);
    });
    void onBrowserDownloadRequested((payload) => {
      if (payload.browserId !== tab.browserId) return;
      const needsConfirmation = payload.requiresConfirmation === true;
      // A new download re-reveals the shelf the user dismissed earlier, and refreshes it.
      setDownloadsShelfOpen(true);
      setDownloadsRefreshToken((current) => current + 1);
      // A download the user clicked is saved to the download folder right away, as any browser
      // does, and shows only on the shelf; an unattributed one waits for Save, and "ask where to
      // save" waits for Save as, in the pane's download row.
      if (!needsConfirmation && !askWhereToSaveRef.current) {
        void runDownloadRef.current(payload.targetUrl, null);
        return;
      }
      setDownloadUrl(payload.targetUrl);
      setDownloadStatus(null);
      setDownloadPhase("offer");
      setDownloadNeedsConfirmation(needsConfirmation);
    }).then((cleanup) => {
      if (disposed) cleanup();
      else downloadCleanup = cleanup;
    }).catch((error: unknown) => {
      if (!disposed) failPaneAction("Download listener", error);
    });
    void onBrowserDownloadUpdated((record) => {
      if (record.browserId !== tab.browserId || record.createdAtMs < mountedAtMsRef.current) return;
      if (seenDownloadIdsRef.current.has(record.id)) return;
      seenDownloadIdsRef.current.add(record.id);
      setDownloadsShelfOpen(true);
    }).then((cleanup) => {
      if (disposed) cleanup();
      else downloadUpdateCleanup = cleanup;
    }).catch((error: unknown) => {
      if (!disposed) failPaneAction("Download listener", error);
    });

    return () => {
      disposed = true;
      shortcutCleanup?.();
      downloadCleanup?.();
      downloadUpdateCleanup?.();
      window.removeEventListener(BROWSER_SHORTCUT_EVENT, handleDomShortcut);
    };
  }, [beginPaneAction, failPaneAction, ownsChords, succeedPaneAction, tab.browserId]);

  useEffect(() => {
    const openLibrary = (event: Event) => {
      // The toolbar also opens the Downloads view, which the shared detail type predates.
      const detail = (event as CustomEvent<BrowserLibraryOpenDetail | BrowserLibraryOpenRequest>).detail;
      if (detail?.browserId === tab.browserId) setLibraryView(detail.view);
    };
    window.addEventListener(BROWSER_LIBRARY_OPEN_EVENT, openLibrary);
    return () => window.removeEventListener(BROWSER_LIBRARY_OPEN_EVENT, openLibrary);
  }, [tab.browserId]);

  // Open tabs for the omnibox "switch to tab" rows; private tabs are never offered elsewhere.
  // Skipped in `maho-minimal` mode where BrowserToolbar is unmounted and MahoCommandBar reads browserStore directly.
  useEffect(() => {
    if (!visible || !showBrandedChrome) return;
    let disposed = false;
    void Promise.resolve()
      .then(() => listBrowsers())
      .then((sessions) => {
        if (disposed || !Array.isArray(sessions)) return;
        setOpenTabs(sessions
          .filter((session) => isPrivatePane || !isPrivateBrowserProfileId(session.profileId))
          .map((session) => ({ browserId: session.browserId, url: session.url, title: session.title ?? null })));
      })
      .catch((error: unknown) => console.warn("Listing open browser tabs failed", error));
    return () => {
      disposed = true;
    };
  }, [isPrivatePane, liveTab.url, showBrandedChrome, visible]);

  // A file dropped from the OS lands on the window, not on this page: Windows and Linux
  // consume the drop at app level, so the browser tab never hears about it and the files are
  // discarded. Take the app-level drop when it is inside this pane and let the backend hand it
  // to the Chromium (CEF) tab through DevTools.
  useEffect(() => {
    // macOS hands the drop to the child webview natively (lib.rs unregisters the window as a
    // dragged type so the WKWebView is the destination), so replaying it there would deliver the
    // same files twice. Only Windows and Linux discard it at app level.
    if (!isTauri() || !visible || isMacHost()) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void listen<{ paths?: string[]; position: { x: number; y: number } }>(
      "tauri://drag-drop",
      (event) => {
        if (disposed) return;
        const el = containerRef.current;
        if (!el) return;
        const rect = el.getBoundingClientRect();
        // Windows reports a physical position; the pane rect and the tab bounds are logical.
        const scale =
          typeof window !== "undefined" && typeof window.devicePixelRatio === "number"
            ? window.devicePixelRatio
            : 1;
        const logical = dragDropPositionToLogical(
          event.payload.position,
          scale,
          isWindowsHost(),
        );
        const x = logical.x;
        const y = logical.y;
        const inside = x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom;
        if (!inside) return;
        const paths = event.payload.paths ?? [];
        if (paths.length === 0) return;
        void invoke("cmd_browser_drop_paths", { paths, x, y }).catch((error: unknown) => {
          if (!disposed) failPaneAction("Drop files", error);
        });
      },
    )
      .then((off) => {
        if (disposed) off();
        else unlisten = off;
      })
      .catch(() => undefined);
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [failPaneAction, visible]);


  useEffect(() => {
    if (!visible) return;
    if (!browserSessionPendingOnShow(tab.browserId)) {
      failedRestoreAttemptRef.current = null;
      setSessionPending(false);
      return;
    }
    setSessionPending(true);
    const retryRequested = retryRequestedRef.current;
    retryRequestedRef.current = false;
    if (storeHydrationError && !retryRequested) return;
    const failed = failedRestoreAttemptRef.current;
    if (failed && failed.browserId === tab.browserId && failed.attempt === restoreAttempt) return;
    let disposed = false;
    void ensureBrowserSessionOnShow(tab.browserId).then(
      () => {
        failedRestoreAttemptRef.current = null;
        if (disposed) return;
        setSessionPending(false);
      },
      // `ensureBrowserSessionOnShow` records the failure, which the session overlay shows.
      () => {
        failedRestoreAttemptRef.current = { browserId: tab.browserId, attempt: restoreAttempt };
      },
    );
    return () => {
      disposed = true;
    };
  }, [tab.browserId, visible, storeSuspended, storeHydrationError, restoreAttempt]);

  useEffect(() => {
    const handle = browserViewportCoordinator.claim(
      tab.browserId,
      surfaceIdRef.current ?? "",
      surfacePriorityRef.current,
      setOwnsSurface,
      { visible: shownRef.current },
    );
    viewportRef.current = handle;
    setOwnsSurface(handle.isOwner());
    return () => {
      if (viewportRef.current === handle) viewportRef.current = null;
      handle.release();
    };
  }, [tab.browserId]);

  useEffect(() => {
    viewportRef.current?.setClaimState({ visible: shown, priority: surfacePriority });
  }, [shown, surfacePriority]);

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;

    let disposed = false;

    const reportFailure = (error: unknown, operation: BrowserViewportOperation, seq?: number) => {
      if (disposed) return;
      const effectiveSeq = seq ?? ++displaySeqRef.current;
      if (effectiveSeq < displayLastSuccessSeqRef.current) return;
      const plain = plainBrowserError(error, {
        lead: tr("Couldn't show the page:", "페이지를 표시하지 못했습니다."),
        context: `display:${operation}`,
        privateTab: isPrivatePaneRef.current,
      });
      setDisplayError((current) =>
        current && current.seq > effectiveSeq
          ? current
          : { operation, code: parseErrorCode(error), seq: effectiveSeq, error: plain },
      );
    };

    if (!maskAwareVisible || pageFailed || !ownsSurface) {
      // A drag moves the pane or draws its drop targets over it now, so the page cannot stay for a capture.
      const captureFirst = maskedByOverlay && !ownerOccluded && !hasImmediateModalOrViewportOccluder();
      if (captureFirst && ownsSurface && hadShownNativeSurfaceRef.current) {
        let hidden = false;
        let timer: ReturnType<typeof setTimeout> | null = null;
        let modalObserver: MutationObserver | null = null;
        const hideOnce = () => {
          if (hidden || disposed) return;
          hidden = true;
          if (timer !== null) {
            clearTimeout(timer);
            timer = null;
          }
          if (modalObserver) {
            modalObserver.disconnect();
            modalObserver = null;
          }
          hadShownNativeSurfaceRef.current = false;
          const handle = viewportRef.current;
          if (handle) {
            const seq = ++displaySeqRef.current;
            void handle.hide((err, op) => reportFailure(err, op, seq));
          }
        };
        updateBoundsRef.current = hideOnce;
        if (typeof MutationObserver !== "undefined" && document.body) {
          modalObserver = new MutationObserver(() => {
            if (hasImmediateModalOrViewportOccluder()) hideOnce();
          });
          modalObserver.observe(document.body, {
            childList: true,
            subtree: true,
            attributes: true,
            attributeFilter: ["role", "aria-modal", "aria-hidden", "hidden", "data-native-terminal-force-yield", "data-native-terminal-yield"],
          });
        }
        const captureId = tab.browserId;
        const captureUrl = liveUrlRef.current;
        // Read before the promise: the box can change once the overlay settles.
        const { width, height } = el.getBoundingClientRect();
        const scale = window.devicePixelRatio || 1;
        timer = setTimeout(hideOnce, MASK_CAPTURE_TIMEOUT_MS);
        void Promise.resolve()
          .then(() => captureBrowserStill(captureId, Math.max(1, Math.round(width * scale)), Math.max(1, Math.round(height * scale))))
          .then((dataUrl) => {
            if (
              disposed ||
              !maskedByOverlayRef.current ||
              liveBrowserIdRef.current !== captureId ||
              liveUrlRef.current !== captureUrl
            ) {
              return;
            }
            if (typeof dataUrl === "string" && dataUrl.startsWith("data:image/")) {
              setMaskFrame({ browserId: captureId, url: captureUrl, dataUrl });
            }
          })
          .catch(() => undefined)
          .finally(() => {
            hideOnce();
          });
        return () => {
          disposed = true;
          if (timer !== null) {
            clearTimeout(timer);
            timer = null;
          }
          if (modalObserver) {
            modalObserver.disconnect();
            modalObserver = null;
          }
          updateBoundsRef.current = () => undefined;
        };
      }
      const hideCurrent = () => {
        hadShownNativeSurfaceRef.current = false;
        const handle = viewportRef.current;
        if (handle) {
          const seq = ++displaySeqRef.current;
          void handle.hide((err, op) => reportFailure(err, op, seq));
        }
      };
      updateBoundsRef.current = hideCurrent;
      hideCurrent();
      return () => {
        disposed = true;
        updateBoundsRef.current = () => undefined;
      };
    }

    let lastSentBounds: { x: number; y: number; width: number; height: number } | null = null;
    let pendingRaf: number | null = null;

    const updateBounds = (force = false) => {
      // Read the handle at call time: a re-claim (browser or priority change) replaces it while
      // this effect stays mounted, and geometry must always drive the pane's current claim.
      const handle = viewportRef.current;
      if (!handle) return;
      const rect = el.getBoundingClientRect();
      const toolbarRect = toolbarRef.current?.getBoundingClientRect();
      const minTop = toolbarRect ? toolbarRect.bottom : rect.y;
      const clampedY = Math.max(rect.y, minTop);
      const heightReduction = clampedY - rect.y;
      const clampedHeight = Math.max(0, rect.height - heightReduction);
      const nextBounds = {
        x: rect.x,
        y: clampedY,
        width: rect.width,
        height: clampedHeight,
      };
      if (
        !force &&
        lastSentBounds !== null &&
        lastSentBounds.x === nextBounds.x &&
        lastSentBounds.y === nextBounds.y &&
        lastSentBounds.width === nextBounds.width &&
        lastSentBounds.height === nextBounds.height
      ) {
        return;
      }
      lastSentBounds = nextBounds;
      const seq = ++displaySeqRef.current;

      // On macOS the child webview is a sibling NSView stacked above the app WKWebView, and
      // the native terminal surface sits below that webview. An opaque child shown before its
      // frame matches this pane therefore paints over app chrome and blanks whatever terminal
      // occupies the stale rect, which no DOM z-index can undo. The coordinator reveals it only
      // after the backend acknowledged this frame, and only if this pane still owns the surface.
      void handle
        .syncBoundsAndShow(nextBounds, (err, op) => reportFailure(err, op, seq))
        .then((shown) => {
          if (disposed) return;
          if (!shown) {
            if (lastSentBounds === nextBounds) lastSentBounds = null;
            return;
          }
          hadShownNativeSurfaceRef.current = true;
          setMaskFrame(null);
          displayLastSuccessSeqRef.current = Math.max(displayLastSuccessSeqRef.current, seq);
          setDisplayError((current) => (current && current.seq <= seq ? null : current));
          if (
            pageHeldFocusWhenMaskedRef.current &&
            !appTookFocusSinceMaskRef.current &&
            // An app surface that opened over the page may hold focus by now; another page must not lose it.
            (lastFocusedPageId() ?? tab.browserId) === tab.browserId &&
            didPageHoldFocus(containerRef.current)
          ) {
            pageHeldFocusWhenMaskedRef.current = false;
            appTookFocusSinceMaskRef.current = false;
            void focusBrowser(tab.browserId).catch(() => undefined);
          } else {
            pageHeldFocusWhenMaskedRef.current = false;
            appTookFocusSinceMaskRef.current = false;
          }
        });
    };

    const scheduleUpdateBounds = () => {
      if (disposed || pendingRaf !== null) return;
      pendingRaf = requestAnimationFrame(() => {
        pendingRaf = null;
        if (!disposed) updateBounds(false);
      });
    };

    updateBoundsRef.current = () => updateBounds(true);
    scheduleBoundsRef.current = scheduleUpdateBounds;
    updateBounds(true);

    const resizeObserver = new ResizeObserver(scheduleUpdateBounds);
    resizeObserver.observe(el);
    window.addEventListener("resize", scheduleUpdateBounds);

    return () => {
      disposed = true;
      if (pendingRaf !== null) {
        cancelAnimationFrame(pendingRaf);
        pendingRaf = null;
      }
      updateBoundsRef.current = () => undefined;
      scheduleBoundsRef.current = () => undefined;
      resizeObserver.disconnect();
      window.removeEventListener("resize", scheduleUpdateBounds);
      // Hiding is the owner's release, not this effect's cleanup: an effect re-run must never
      // hide a surface another pane already claimed.
    };
  }, [pageFailed, tab.browserId, maskAwareVisible, maskedByOverlay, ownerOccluded, ownsSurface]);

  useLayoutEffect(() => {
    scheduleBoundsRef.current();
  }, [layoutKey]);

  // `ensureBrowser`, not a plain create: the host refuses to create an id it still has, and a
  // failure can outlive the session it described.
  const reopenSession = (): Promise<void> => {
    const targetBrowserId = tab.browserId;
    // A tab still waiting for its first-show restore retries directly on `ensureBrowserSessionOnShow`
    // (which deduplicates in-flight tasks) so callers such as `handleInstallChromiumEngine` can await
    // session settlement without flashing `browser-session-error` prematurely.
    if (browserSessionPendingOnShow(targetBrowserId)) {
      retryRequestedRef.current = false;
      setSessionPending(true);
      return ensureBrowserSessionOnShow(targetBrowserId).then(
        () => {
          failedRestoreAttemptRef.current = null;
          if (mountedRef.current && liveBrowserIdRef.current === targetBrowserId) {
            setSessionPending(false);
          }
        },
        () => {
          failedRestoreAttemptRef.current = { browserId: targetBrowserId, attempt: restoreAttempt };
        },
      );
    }
    const seq = beginPaneAction();
    return recoverBrowserSession(browserStore, targetBrowserId, () => ensureBrowser({
      browserId: targetBrowserId,
      url: liveTab.url || tab.url,
      profile: tab.profileId,
      ...(workspaceId ? { workspaceId } : {}),
      worktreePath: tab.worktreePath,
      visible: false,
    }))
      .then(() => succeedPaneAction("Reopen tab", seq))
      .catch((error: unknown) => failPaneAction("Reopen tab", error, seq));
  };

  useEffect(() => {
    const handleToolEvent = (event: Event) => {
      if (!ownsChords()) return;
      const detail = (event as CustomEvent<BrowserPaneToolDetail>).detail;
      if (!detail || detail.browserId !== tab.browserId) return;
      if (detail.action === "toggle-translate") {
        setTranslateOpen((open) => !open);
      }
    };
    window.addEventListener(BROWSER_PANE_TOOL_EVENT, handleToolEvent);
    return () => window.removeEventListener(BROWSER_PANE_TOOL_EVENT, handleToolEvent);
  }, [ownsChords, tab.browserId]);

  const handleInstallChromiumEngine = () => {
    if (installingEngine) return;
    const targetBrowserId = tab.browserId;
    setInstallingEngine(true);
    void installBrowserEngineBundledFirst()
      .then((status) => {
        if (status.state === "installed") {
          window.dispatchEvent(new CustomEvent(BROWSER_ENGINE_CHANGED_EVENT));
        }
        if (!mountedRef.current || liveBrowserIdRef.current !== targetBrowserId) return;
        if (status.state !== "installed") {
          failPaneAction("Install Chromium engine", { code: "BROWSER_ENGINE_INSTALL_FAILED" });
          return;
        }
        if (status.inactive) {
          failPaneAction("Install Chromium engine", { code: "BROWSER_HOST_UNAVAILABLE" });
          return;
        }
        return reopenSession();
      })
      .catch((error: unknown) => {
        if (!mountedRef.current || liveBrowserIdRef.current !== targetBrowserId) return;
        failPaneAction("Install Chromium engine", error);
      })
      .finally(() => {
        if (mountedRef.current && liveBrowserIdRef.current === targetBrowserId) {
          setInstallingEngine(false);
        }
      });
  };

  const trackInstallProgress = (sessionPending && !sessionFailure) || installingEngine;
  useEffect(() => {
    if (!trackInstallProgress) {
      setEngineInstallProgress(null);
      return;
    }
    if (!isTauri()) return;
    let disposed = false;
    let unlisten: UnlistenFn | undefined;
    void listen<{ receivedBytes: number; totalBytes: number | null }>(
      "browser_engine_install_progress",
      (event) => {
        if (disposed || !event.payload) return;
        setEngineInstallProgress({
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
  }, [trackInstallProgress]);

  const retryBoundsAndVisibility = () => {
    setDisplayError(null);
    updateBoundsRef.current();
  };

  const runFind = async (query: string, backwards = false) => {
    const seq = ++findRequestSeqRef.current;
    setFindQuery(query);
    setFindError(null);
    if (!query.trim()) {
      setFindResult({ matchCount: 0, found: false });
      try {
        await clearBrowserFind(tab.browserId);
      } catch (error) {
        if (seq === findRequestSeqRef.current) {
          setFindError({
            code: parseErrorCode(error),
            error: plainBrowserError(error, { context: "find-clear", privateTab: isPrivatePaneRef.current }),
          });
        }
      }
      return;
    }
    try {
      const result = await findBrowser(tab.browserId, query, backwards);
      if (seq === findRequestSeqRef.current) setFindResult(result);
    } catch (error) {
      if (seq === findRequestSeqRef.current) {
        // The find bar is the context, so it maps the backend's structured code to plain text and
        // keeps the original error under Details.
        setFindError({
          code: parseErrorCode(error),
          error: plainBrowserError(error, { context: "find", privateTab: isPrivatePaneRef.current }),
        });
      }
    }
  };

  const closeFind = () => {
    // Supersede any in-flight find so its late response cannot repopulate a closed bar.
    findRequestSeqRef.current += 1;
    setFindOpen(false);
    setFindQuery("");
    setFindResult({ matchCount: 0, found: false });
    setFindError(null);
    // Closing find is a no-op when there is nothing to clear; a stale highlight is not worth an
    // alert after the user dismissed the bar.
    void clearBrowserFind(tab.browserId).catch(() => undefined);
  };

  /** Puts a save that never reached the registry back in the row. A cancel the user asked for
   * is not a failure: it reads Cancelled and offers Save again instead of Retry. */
  const showUnrecordedDownloadError = (url: string, error: unknown) => {
    const code = extractBrowserErrorCode(error);
    setDownloadUrl(url);
    if (code === "BROWSER_DOWNLOAD_CANCELLED") {
      setDownloadPhase("offer");
      setDownloadStatus(tr("Cancelled", "취소되었습니다"));
    } else {
      setDownloadPhase("failed");
      setDownloadStatus(plainBrowserError(error, { context: "download", privateTab: isPrivatePaneRef.current }));
    }
  };

  /** Saves `url` to `filePath`, or to a free name in the download folder when it is null. The
   * started save lives on the shelf, so the row goes away. */
  const runDownload = async (url: string, filePath: string | null) => {
    setDownloadUrl(null);
    setDownloadStatus(null);
    setDownloadPhase("offer");
    setDownloadNeedsConfirmation(false);
    setDownloadsShelfOpen(true);
    try {
      if (filePath) await downloadBrowserUrlWithSession(tab.browserId, url, filePath);
      else await downloadBrowserUrlToFolder(tab.browserId, url);
    } catch (error) {
      // The host says whether the registry took the download: if so the failure shows on its
      // shelf row; if not (a refused URL, destination or cookie read) the row keeps it with Retry.
      if (!browserDownloadErrorRegistered(error)) {
        showUnrecordedDownloadError(url, error);
      }
    } finally {
      // The registry only gains a record (completed or failed) once this call settles.
      setDownloadsRefreshToken((current) => current + 1);
    }
  };
  const runDownloadRef = useRef(runDownload);
  runDownloadRef.current = runDownload;

  const saveDownloadAs = async () => {
    if (!downloadUrl) return;
    try {
      const filePath = await save({ defaultPath: suggestedDownloadName(downloadUrl) });
      if (!filePath) return;
      await runDownload(downloadUrl, filePath);
    } catch (error) {
      showUnrecordedDownloadError(downloadUrl, error);
    }
  };

  const dismissDownload = () => {
    setDownloadUrl(null);
    setDownloadStatus(null);
    setDownloadNeedsConfirmation(false);
    setDownloadPhase("offer");
  };

  // An offer belongs to the page that made it: navigating away drops an unanswered one, while a
  // failed save stays until dismissed or retried.
  const downloadOfferPageRef = useRef<string | null>(null);
  useEffect(() => {
    if (downloadUrl && downloadPhase === "offer") {
      if (downloadOfferPageRef.current === null) downloadOfferPageRef.current = liveTab.url;
      else if (downloadOfferPageRef.current !== liveTab.url) {
        downloadOfferPageRef.current = null;
        setDownloadUrl(null);
        setDownloadStatus(null);
        setDownloadNeedsConfirmation(false);
      }
    } else {
      downloadOfferPageRef.current = null;
    }
  }, [downloadPhase, downloadUrl, liveTab.url]);

  const openDownloadExternally = (url: string) => {
    const seq = beginPaneAction();
    void Promise.resolve(openExternalUrl(url))
      .then(() => succeedPaneAction("Open in system browser", seq))
      .catch((error: unknown) => failPaneAction("Open in system browser", error, seq));
  };

  return (
    <div
      ref={paneRef}
      className="box-border flex flex-col w-full h-full bg-background overflow-hidden"
      style={{ padding: toastPadding }}
    >
      <div ref={toolbarRef} className="relative">
        {liveTab.loading && !chromiumDrawsChrome ? (
          <div
            role="progressbar"
            aria-label="Loading page"
            aria-busy="true"
            data-testid="browser-loading-bar"
            className="pointer-events-none absolute inset-x-0 top-0 z-20 h-0.5 overflow-hidden bg-primary/15"
          >
            <div className="h-full w-1/3 animate-pulse rounded-full bg-primary" />
          </div>
        ) : null}
        {/* Unified Aside-style top bar (merges address bar, navigation, actions and pane drag handle).
            Falls back to a slim pane drag strip only if a legacy engine binary still draws Chrome's toolbar. */}
        {hasFerryxToolbar ? (
          <BrowserToolbar
            tab={liveTab}
            onNavigate={onNavigate}
            onReload={onReload}
            designFeedbackTargets={designFeedbackTargets}
            openTabs={openTabs}
            ownsChords={ownsChords}
            paneDragHandle={paneDragHandle}
            onAskAgent={onAskAgent}
            extraMoreControls={(
              <BrowserTranslateToggle open={translateOpen} onToggle={() => setTranslateOpen((open) => !open)} />
            )}
          />
        ) : paneDragHandle ? (
          <div
            ref={paneDragHandle.setNodeRef}
            {...(paneDragHandle.attributes ?? {})}
            {...(paneDragHandle.listeners ?? {})}
            data-testid="pane-toolbar"
            data-dnd-type="pane"
            onPointerDown={paneDragHandle.onPointerDown}
            onKeyDown={paneDragHandle.onKeyDown}
            onClick={paneDragHandle.onClick}
            onContextMenu={paneDragHandle.onContextMenu}
            onMouseEnter={paneDragHandle.onMouseEnter}
            onMouseLeave={paneDragHandle.onMouseLeave}
            onFocusCapture={paneDragHandle.onFocusCapture}
            onBlurCapture={paneDragHandle.onBlurCapture}
            className={`flex h-6 items-center justify-end gap-1 border-b border-border/50 bg-card px-2 text-[11px] text-muted-foreground select-none cursor-grab touch-none active:cursor-grabbing ${paneDragHandle.isDragging ? "opacity-30" : ""}`}
          >
            {paneDragHandle.trailingActions}
          </div>
        ) : null}
        {chromiumDrawsChrome || !showBrandedChrome || !browserSettings.showBookmarkBar ? null : (
          <BrowserBookmarkBar tree={bookmarkTree} onOpen={onNavigate} />
        )}
        {chromiumEngine && (navigation.restoredBack || navigation.restoredForward) ? (
          <div className="flex items-center gap-1 border-b border-border bg-card px-3 py-1 text-xs" data-testid="browser-restored-history">
            <span className="text-muted-foreground">Earlier pages in this tab</span>
            {navigation.restoredBack ? (
              <button
                type="button"
                className="inline-flex items-center gap-1 rounded px-1.5 py-0.5 hover:bg-muted"
                aria-label="Back"
                onClick={() => runHistoryStep(false)}
              >
                <ArrowLeft className="h-3.5 w-3.5" aria-hidden="true" />
                Back
              </button>
            ) : null}
            {navigation.restoredForward ? (
              <button
                type="button"
                className="inline-flex items-center gap-1 rounded px-1.5 py-0.5 hover:bg-muted"
                aria-label="Forward"
                onClick={() => runHistoryStep(true)}
              >
                Forward
                <ArrowRight className="h-3.5 w-3.5" aria-hidden="true" />
              </button>
            ) : null}
          </div>
        ) : null}
        {/* Keep active media indicators visible without inserting an extra permanent sub-bar under the unified header. */}
        <div className="flex items-center justify-end gap-1 px-3 empty:hidden">
          {chromiumDrawsChrome ? (
            <BrowserTranslateToggle open={translateOpen} onToggle={() => setTranslateOpen((open) => !open)} />
          ) : null}
          <BrowserMediaCaptureIndicator browserId={tab.browserId} privateTab={isPrivatePane} />
        </div>
        {/* The Chromium tab's own toolbar has no entry for Ferryx's history, element pick and
            suggestions; the pane offers them (and further pane actions) from its overflow. Maho's
            minimal chrome has no Ferryx toolbar on either engine, so the pane answers those
            chords itself there, without an overflow row. */}
        {chromiumDrawsChrome || !showBrandedChrome ? (
          <BrowserEngineChromeTools
            tab={liveTab}
            ownsChords={ownsChords}
            onNavigate={onNavigate}
            designFeedbackTargets={designFeedbackTargets}
            openTabs={openTabs}
            showOverflow={showBrandedChrome}
            extraItems={[{
              id: "reader-view",
              label: "Reader view",
              icon: BookOpen,
              shortcut: "browser.readerMode",
              pressed: readerOpen,
              onSelect: () => toggleBrowserReader(tab.browserId),
            }]}
            onFailure={(failure) => {
              if (failure) failPaneAction(failure.action, failure.error);
              else setPaneAlert((current) => (current?.action.startsWith("Element pick") ? null : current));
            }}
          />
        ) : null}
        <BrowserPermissionPrompts browserId={tab.browserId} privateTab={isPrivatePane} />
        <BrowserChallengeBar browserId={tab.browserId} />
        <BrowserSignInHandoffBar tab={liveTab} />
        {translateOpen ? (
          <BrowserTranslateBar
            browserId={tab.browserId}
            url={liveTab.url}
            loading={Boolean(liveTab.loading)}
            sessionReady={!sessionPending}
            privateTab={isPrivatePane}
            onClose={() => setTranslateOpen(false)}
          />
        ) : null}
        {findOpen ? (
          <div className="flex items-center gap-1.5 border-b border-border bg-popover px-3 py-1.5" data-testid="browser-find-bar">
            <input
              ref={findInputRef}
              value={findQuery}
              onChange={(event) => void runFind(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Escape") {
                  event.preventDefault();
                  closeFind();
                } else if (event.key === "Enter") {
                  event.preventDefault();
                  void runFind(findQuery, event.shiftKey);
                }
              }}
              aria-label="Find in page"
              placeholder="Find in page"
              className="h-7 min-w-0 flex-1 rounded border border-border bg-background px-2 text-xs outline-none focus:border-ring"
            />
            <span aria-live="polite" className="min-w-14 text-center text-[10px] text-muted-foreground">
              {findQuery ? `${findResult.matchCount} matches` : "0 matches"}
            </span>
            <button type="button" aria-label="Previous match" onClick={() => void runFind(findQuery, true)} className="rounded p-1 hover:bg-accent"><ChevronUp className="size-3.5" /></button>
            <button type="button" aria-label="Next match" onClick={() => void runFind(findQuery, false)} className="rounded p-1 hover:bg-accent"><ChevronDown className="size-3.5" /></button>
            <button type="button" aria-label="Close find" onClick={closeFind} className="rounded p-1 hover:bg-accent"><X className="size-3.5" /></button>
            {findError ? (
              <span
                className="inline-flex items-start gap-1 text-[10px]"
                data-error-code={findError.code}
              >
                <ErrorNote error={findError.error} className="text-[10px]" />
                <button
                  type="button"
                  aria-label="Dismiss find error"
                  onClick={() => setFindError(null)}
                  className="rounded p-0.5 text-destructive/80 hover:bg-destructive/15 hover:text-destructive"
                >
                  <X className="size-3" aria-hidden="true" />
                </button>
              </span>
            ) : null}
          </div>
        ) : null}
        {downloadUrl ? (
          <div
            className="flex items-center gap-2 border-b border-border bg-popover px-3 py-1.5 text-[11px]"
            data-testid="browser-download-prompt"
            data-requires-confirmation={downloadNeedsConfirmation ? "true" : undefined}
          >
            <Download className="size-3.5 shrink-0" />
            <span className="min-w-0 flex-1 truncate">Download {suggestedDownloadName(downloadUrl)}</span>
            {downloadNeedsConfirmation ? (
              <span className="text-status-warning" data-testid="browser-download-needs-confirmation">
                Needs confirmation: the page started this without a click
              </span>
            ) : null}
            {downloadStatus ? (
              downloadPhase === "failed" ? (
                <div data-testid="browser-download-status" data-phase={downloadPhase}>
                  <ErrorNote error={downloadStatus} className="text-[11px]" />
                </div>
              ) : (
                <span
                  data-testid="browser-download-status"
                  data-phase={downloadPhase}
                  className="text-muted-foreground"
                >
                  {typeof downloadStatus === "string" ? downloadStatus : downloadStatus.text}
                </span>
              )
            ) : null}
            <button type="button" onClick={() => void runDownload(downloadUrl, null)} className="rounded bg-primary px-2 py-1 font-medium text-primary-foreground hover:bg-primary/90">{downloadPhase === "failed" ? "Retry" : "Save"}</button>
            <button type="button" onClick={() => void saveDownloadAs()} className="rounded border border-border px-2 py-1 hover:bg-accent">Save as…</button>
            {/* Inline, not a portaled menu: the native page view paints over any popover below this row. */}
            <button
              type="button"
              aria-label="Open in system browser"
              title="Open in system browser"
              onClick={() => openDownloadExternally(downloadUrl)}
              className="rounded p-1 hover:bg-accent"
            >
              <ExternalLink className="size-3.5" />
            </button>
            <button type="button" aria-label="Dismiss download" onClick={dismissDownload} className="rounded p-1 hover:bg-accent"><X className="size-3.5" /></button>
          </div>
        ) : null}
        {engineCrash ? (
          <div
            role="alert"
            data-testid="browser-engine-crashed"
            className="flex items-center gap-2 border-b border-destructive/20 bg-destructive/10 px-3 py-1.5 text-xs text-destructive"
          >
            <CircleAlert className="size-3.5 shrink-0" />
            <span className="min-w-0 flex-1 truncate">
              {engineCrash.willRetry
                ? tr("Chromium crashed. Restoring this tab…", "Chromium이 중단되었습니다. 이 탭을 복구하는 중입니다…")
                : tr("Chromium crashed and this tab could not be restored.", "Chromium이 중단되어 이 탭을 복구하지 못했습니다.")}
            </span>
            {engineCrash.willRetry ? null : (
              <button
                type="button"
                onClick={() => {
                  setEngineCrash(null);
                  runReload();
                }}
                className="flex items-center gap-1 rounded border border-destructive/30 px-2 py-0.5 text-xs hover:bg-destructive/20"
                data-testid="browser-engine-crashed-reload"
              >
                <RefreshCw className="size-3" /> Reload
              </button>
            )}
          </div>
        ) : null}
        <BrowserVaultBar browserId={liveTab.browserId} url={liveTab.url} loading={Boolean(liveTab.loading)} />
        {paneAlert ? (
          <div
            data-testid="browser-pane-alert"
            className="flex items-start gap-2 border-b border-destructive/20 bg-destructive/10 px-3 py-1.5 text-xs text-destructive"
          >
            <CircleAlert className="mt-0.5 size-3.5 shrink-0" />
            <ErrorNote error={paneAlert.error} className="min-w-0 flex-1 text-xs" />
            <button
              type="button"
              aria-label="Dismiss"
              onClick={() => setPaneAlert(null)}
              className="shrink-0 rounded p-0.5 text-destructive/80 hover:bg-destructive/15 hover:text-destructive focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <X className="size-3" aria-hidden="true" />
            </button>
          </div>
        ) : null}
        {displayError ? (
          <div
            className="flex items-start gap-2 border-b border-destructive/20 bg-destructive/10 px-3 py-1.5 text-xs text-destructive"
            data-testid="browser-pane-error"
            data-error-code={displayError.code}
          >
            <CircleAlert className="mt-0.5 size-3.5 shrink-0" />
            <ErrorNote error={displayError.error} className="min-w-0 flex-1 text-xs" />
            <button
              type="button"
              onClick={retryBoundsAndVisibility}
              className="flex items-center gap-1 rounded border border-destructive/30 px-2 py-0.5 text-xs hover:bg-destructive/20"
              data-testid="browser-retry-bounds"
            >
              <RefreshCw className="size-3" /> Retry
            </button>
            <button
              type="button"
              aria-label="Dismiss"
              onClick={() => setDisplayError(null)}
              className="shrink-0 rounded p-0.5 text-destructive/80 hover:bg-destructive/15 hover:text-destructive focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <X className="size-3" aria-hidden="true" />
            </button>
          </div>
        ) : null}
        {downloadsShelfOpen ? (
          <BrowserDownloadsShelf
            browserId={tab.browserId}
            onClose={() => setDownloadsShelfOpen(false)}
            refreshToken={downloadsRefreshToken}
          />
        ) : null}
      </div>
      <div
        ref={containerRef}
        data-testid="browser-viewport"
        className="flex-1 w-full bg-card relative"
        onDragOver={(event) => {
          if (event.dataTransfer.types.includes("text/uri-list") || event.dataTransfer.types.includes("text/plain")) {
            event.preventDefault();
          }
        }}
        onDrop={(event) => {
          const url = extractDroppedHttpUrl(event.dataTransfer);
          if (!url) return;
          event.preventDefault();
          onNavigate(url);
        }}
      >
        {offscreen && shown && ownsSurface ? <BrowserOffscreenInput browserId={tab.browserId} /> : null}
        {maskedByOverlay ? (
          activeMaskFrame ? (
            <img
              src={activeMaskFrame}
              alt={liveTab.title?.trim() || liveTab.url || "Browser page"}
              data-testid="browser-mask-frame"
              className="pointer-events-none absolute inset-0 h-full w-full bg-card object-contain"
            />
          ) : (
            <div
              data-testid="browser-mask-placeholder"
              className="pointer-events-none absolute inset-0 flex items-center justify-center bg-card px-6 text-center"
            >
              <span className="max-w-md truncate text-xs text-muted-foreground">
                {liveTab.title?.trim() || liveTab.url || "Browser tab"}
              </span>
            </div>
          )
        ) : null}
        {readerOpen && ownsSurface && !libraryView ? (
          <BrowserReaderView
            browserId={tab.browserId}
            pageUrl={liveTab.url}
            privateTab={isPrivatePane}
            onClose={() => setBrowserReaderOpen(tab.browserId, false)}
            onOpenLink={(url) => {
              setBrowserReaderOpen(tab.browserId, false);
              onNavigate(url);
            }}
          />
        ) : null}
        {libraryView ? (
          <BrowserLibraryPanel
            view={libraryView}
            onViewChange={setLibraryView}
            onOpen={(url) => {
              setLibraryView(null);
              onNavigate(url);
            }}
            onClose={() => setLibraryView(null)}
          />
        ) : null}
        {installingEngine || (sessionPending && !sessionFailure && engineInstallProgress) ? (
          (() => {
            const receivedBytes = engineInstallProgress?.receivedBytes ?? 0;
            const totalBytes = engineInstallProgress?.totalBytes ?? null;
            const hasTotal = Boolean(totalBytes && totalBytes > 0);
            const unpacking = Boolean(hasTotal && totalBytes && receivedBytes >= totalBytes);
            // While unpacking after download finishes, switch back to an indeterminate bar
            // instead of freezing at 100% during archive verification and extraction.
            const pct =
              !unpacking && hasTotal && totalBytes
                ? Math.max(0, Math.min(100, Math.floor((receivedBytes / totalBytes) * 100)))
                : null;
            const statusText = unpacking
              ? "Installing Chromium (CEF) browser engine…"
              : pct !== null
                ? `Downloading Chromium (CEF) browser engine… ${pct}%`
                : "Preparing Chromium (CEF) browser engine…";
            return (
              <div
                role="status"
                aria-live="polite"
                className="absolute inset-0 z-20 flex items-center justify-center bg-background p-8"
                data-testid="browser-engine-bootstrapping"
              >
                <div className="flex max-w-sm flex-col items-center gap-3 text-center text-xs text-muted-foreground">
                  <span>{statusText}</span>
                  <div
                    role="progressbar"
                    aria-valuemin={0}
                    aria-valuemax={100}
                    aria-valuenow={pct ?? undefined}
                    aria-label={statusText}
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
                </div>
              </div>
            );
          })()
        ) : sessionFailure ? (
          <div
            className="absolute inset-0 z-20 flex items-center justify-center bg-background p-8"
            data-testid="browser-session-error"
            data-error-code={sessionFailure}
          >
            <div className="flex max-w-lg flex-col items-center gap-3 text-center text-xs text-muted-foreground">
              <div className="flex items-start gap-2">
                <CircleAlert className="mt-0.5 size-4 shrink-0 text-destructive" />
                <ErrorNote
                  error={{ text: browserErrorText(sessionFailure), detail: sessionFailure }}
                  className="text-left text-xs"
                />
              </div>
              <div className="flex flex-wrap items-center justify-center gap-2">
                {(() => {
                  const canInstallCef =
                    sessionFailure === "BROWSER_HOST_UNAVAILABLE" ||
                    sessionFailure === "BROWSER_UNAVAILABLE" ||
                    sessionFailure === "BROWSER_ENGINE_INSTALL_FAILED" ||
                    sessionFailure === "BROWSER_PROFILE_ENGINE_UNAVAILABLE";
                  const showEngineSettings =
                    canInstallCef || sessionFailure === "UNSUPPORTED_CAPABILITY";
                  return (
                    <>
                      {canInstallCef ? (
                        <button
                          type="button"
                          disabled={installingEngine}
                          onClick={handleInstallChromiumEngine}
                          data-testid="browser-session-install-cef"
                          className="flex items-center gap-1.5 rounded bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground hover:bg-primary/90 disabled:opacity-50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                        >
                          <Download className="size-3.5" />
                          {installingEngine ? "Installing Chromium (CEF)…" : "Install Chromium (CEF)"}
                        </button>
                      ) : null}
                      {showEngineSettings ? (
                        <button
                          type="button"
                          onClick={() => openSettingsSection("browser", "browser-engine")}
                          className="flex items-center gap-1.5 rounded border border-border px-3 py-1.5 text-xs font-medium text-foreground hover:bg-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                        >
                          Engine Settings
                        </button>
                      ) : null}
                      <button
                        type="button"
                        disabled={installingEngine}
                        onClick={() => void reopenSession()}
                        className={
                          canInstallCef
                            ? "flex items-center gap-1.5 rounded border border-border px-3 py-1.5 text-xs font-medium text-foreground hover:bg-accent disabled:opacity-50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                            : "flex items-center gap-1.5 rounded bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground hover:bg-primary/90 disabled:opacity-50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                        }
                      >
                        <RefreshCw className="size-3.5" /> Reopen tab
                      </button>
                    </>
                  );
                })()}
              </div>
            </div>
          </div>
        ) : pageFailed ? (
          <div
            className="absolute inset-0 z-20 flex items-center justify-center bg-background p-8"
            data-testid="browser-load-error"
            data-load-error-code={loadErrorCode ?? undefined}
          >
            <div className="w-full max-w-lg rounded-lg border border-border bg-card p-5 text-card-foreground shadow-lg">
              <div className="flex items-center gap-2 text-sm font-semibold">
                <CircleAlert className="size-4 shrink-0 text-destructive" />
                {(loadErrorCode && LOAD_ERROR_TEXT[loadErrorCode]
                  ? tr(LOAD_ERROR_TEXT[loadErrorCode].title.en, LOAD_ERROR_TEXT[loadErrorCode].title.ko)
                  : null)
                  || tr("This page could not be loaded", "이 페이지를 불러올 수 없습니다")}
              </div>
              <div className="mt-2 truncate font-mono text-[11px] text-muted-foreground" title={failedUrl ?? liveTab.url}>{failedUrl ?? liveTab.url}</div>
              {loadErrorCode && LOAD_ERROR_TEXT[loadErrorCode] ? (
                <div className="mt-2 break-words text-xs text-muted-foreground">
                  {tr(LOAD_ERROR_TEXT[loadErrorCode].hint.en, LOAD_ERROR_TEXT[loadErrorCode].hint.ko)}
                </div>
              ) : null}
              {liveTab.loadError ? (
                <ErrorNote
                  error={{
                    text: isRawBrowserErrorCode(liveTab.loadError)
                      ? browserErrorText(liveTab.loadError)
                      : tr("The page couldn't finish loading.", "페이지를 불러오지 못했습니다."),
                    detail: liveTab.loadError,
                  }}
                  className="mt-2 text-xs"
                />
              ) : null}
              <div className="mt-4 flex flex-wrap items-center gap-2">
                <button type="button" onClick={() => runReload()} className="flex items-center gap-1.5 rounded bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring">
                  <RefreshCw className="size-3.5" /> Retry
                </button>
                <button
                  type="button"
                  onClick={() => openDownloadExternally(failedUrl ?? liveTab.url)}
                  data-testid="browser-load-error-open-external"
                  className="flex items-center gap-1.5 rounded border border-border px-3 py-1.5 text-xs text-foreground hover:bg-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                >
                  <ExternalLink className="size-3.5" /> Open in system browser
                </button>
              </div>
            </div>
          </div>
        ) : null}
      </div>
    </div>
  );
}
