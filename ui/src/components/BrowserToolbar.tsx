import { useCallback, useEffect, useId, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { isTauri } from "@tauri-apps/api/core";
import {
  ChevronLeft,
  ChevronRight,
  RotateCw,
  ExternalLink,
  ZoomIn,
  ZoomOut,
  History as HistoryIcon,
  Bug,
  Crosshair,
  MousePointer2,
  Star,
  Printer,
  FileDown,
  MoreHorizontal,
  BookOpen,
  KeyRound,
  Puzzle,
  X,
  type LucideIcon,
} from "lucide-react";
import {
  BROWSER_SHORTCUT_EVENT,
  cancelBrowserElementPick,
  finishBrowserDesignElementPick,
  focusAppWebview,
  getBrowserEngineStatus,
  onBrowserElementPicked,
  onBrowserShortcutRequested,
  openBrowserDevtools,
  openExternalUrl,
  startBrowserElementPick,
  type BrowserEngineStatus,
  type BrowserReloadOptions,
  type BrowserShortcutAction,
  type BrowserShortcutDomEvent,
  type DesignFeedbackTarget,
} from "../lib/browserTauri";
import {
  createDesignElementChip,
  dispatchDesignElementContext,
  formatElementChipLabel,
  formatElementDimensions,
  type DesignElementContextChip,
} from "../lib/designModeContext";
import { plainBrowserError } from "../lib/browserErrorText";
import type { PlainError } from "../lib/userFacingError";
import { ErrorNote } from "./ui/ErrorNote";
import { UrlSecurityIcon } from "./browser/UrlSecurityIcon";
import { BrowserHistoryMenu } from "./browser/BrowserHistoryMenu";
import { BrowserOmniboxList, omniboxSuggestionTarget, useOmniboxSuggestions } from "./browser/BrowserOmniboxSuggestions";
import { useBrowserElementPick } from "./browser/useBrowserElementPick";
import { useRecentBrowserHistory } from "./browser/useRecentBrowserHistory";
import {
  applyBrowserSiteZoom,
  printBrowser,
  saveBrowserPdf,
  stepBrowserZoom,
  type BrowserZoomDirection,
} from "../lib/browserSystem";
import {
  addBookmark,
  deleteBookmark,
  findBookmarkByUrl,
  useBookmarks,
  type OmniboxSuggestion,
} from "../lib/browserLibrary";
import { requestSwitchToBrowserTab } from "../lib/browserLibrarySync";
import { toggleBrowserReader, useBrowserReaderOpen } from "../lib/browserReader";
import { goBackInBrowserTab, goForwardInBrowserTab, useBrowserTabNavigation } from "../lib/browserTabNavigation";
import { isPrivateBrowserProfileId, normalizeBrowserAddress, useBrowserSettings } from "../lib/browserSettings";
import { CHROME_WEB_STORE_URL, openBrowserExtensionPage, openBrowserUrlInNewTab, openSettingsSection } from "../lib/browserExtensions";
import { BrowserExtensionsPopover, usePinnedBrowserExtensions } from "./browser/BrowserExtensionsPopover";
import { mahoHeaderHostText, mahoHeaderTitleText } from "./browser/maho/MahoContentsHeader";
import { isMacHost } from "../lib/platform";
import { isHardReloadSupportedPlatform } from "../lib/shortcuts";
import type { BrowserTab } from "../lib/types";

// Mirrors ZOOM_STEPS in src-tauri/src/browser/system.rs. Only the optimistic readout uses it;
// the host does the real stepping and its answer replaces this guess.
const HOST_ZOOM_STEPS = [0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 3.0, 5.0];

function guessZoomStep(current: number, direction: BrowserZoomDirection): number {
  if (direction === "reset") return 1.0;
  const from = Number.isFinite(current) ? current : 1.0;
  if (direction === "in") return HOST_ZOOM_STEPS.find((step) => step > from + 1e-6) ?? HOST_ZOOM_STEPS[HOST_ZOOM_STEPS.length - 1];
  return [...HOST_ZOOM_STEPS].reverse().find((step) => step < from - 1e-6) ?? HOST_ZOOM_STEPS[0];
}

/** Below this toolbar width the secondary actions move into the "More" row. */
export const BROWSER_TOOLBAR_COMPACT_WIDTH = 720;

const TOOLBAR_BUTTON_BASE =
  "inline-flex shrink-0 items-center rounded text-muted-foreground transition-colors hover:bg-muted hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-40 disabled:hover:bg-transparent disabled:hover:text-muted-foreground";
/** The one class set every icon-only toolbar button shares. */
export const TOOLBAR_ICON_BUTTON = `${TOOLBAR_BUTTON_BASE} size-7 justify-center`;
const TOOLBAR_ROW_BUTTON = `${TOOLBAR_BUTTON_BASE} h-7 gap-1.5 px-2 text-[11px]`;

type ToolbarButtonProps = {
  icon: LucideIcon;
  label: string;
  title: string;
  onClick: (event: React.MouseEvent<HTMLButtonElement>) => void;
  variant?: "icon" | "row";
  disabled?: boolean;
  pressed?: boolean;
  expanded?: boolean;
  hasPopup?: boolean;
  controls?: string;
  testId?: string;
  shortcut?: string;
  iconClassName?: string;
};

/** Icon button (toolbar) or icon + text button (inline rows): same label, tooltip and focus ring. */
function ToolbarButton({
  icon: Icon,
  label,
  title,
  onClick,
  variant = "icon",
  disabled,
  pressed,
  expanded,
  hasPopup,
  controls,
  testId,
  shortcut,
  iconClassName = "",
}: ToolbarButtonProps) {
  return (
    <button
      type="button"
      onClick={onClick}
      disabled={disabled}
      title={title}
      aria-label={label}
      aria-pressed={pressed}
      aria-expanded={expanded}
      aria-haspopup={hasPopup ? "true" : undefined}
      aria-controls={controls}
      data-testid={testId}
      data-shortcut={shortcut}
      className={`${variant === "row" ? TOOLBAR_ROW_BUTTON : TOOLBAR_ICON_BUTTON} ${pressed ? "bg-muted text-foreground" : ""}`}
    >
      <Icon className={`size-3.5 ${iconClassName}`} />
      {variant === "row" ? <span>{label}</span> : null}
    </button>
  );
}

type ExtensionsStatus = "loading" | "error" | BrowserEngineStatus;

/** Every toolbar failure names the action the user took plus plain-words error text so a
 * failed action can never read as a successful one. */
function actionFailureError(action: string, error: unknown, privateTab = false): PlainError {
  return plainBrowserError(error, {
    lead: `${action} failed:`,
    context: action,
    privateTab,
  });
}

export type BrowserPaneDragHandleProps = {
  setNodeRef: (node: HTMLElement | null) => void;
  attributes?: React.HTMLAttributes<HTMLElement>;
  listeners?: Record<string, unknown>;
  isDragging?: boolean;
  onPointerDown?: React.PointerEventHandler<HTMLElement>;
  onKeyDown?: React.KeyboardEventHandler<HTMLElement>;
  onClick?: React.MouseEventHandler<HTMLElement>;
  onContextMenu?: React.MouseEventHandler<HTMLElement>;
  onMouseEnter?: React.MouseEventHandler<HTMLElement>;
  onMouseLeave?: React.MouseEventHandler<HTMLElement>;
  onFocusCapture?: React.FocusEventHandler<HTMLElement>;
  onBlurCapture?: React.FocusEventHandler<HTMLElement>;
  /** Compact pane actions (maximize, detach/close) rendered at the far right of the unified bar. */
  trailingActions?: ReactNode;
  /** Secondary pane actions (e.g., split actions) placed inside the More row when embedded in a split pane. */
  moreActions?: ReactNode;
};

interface BrowserToolbarProps {
  tab: BrowserTab;
  onNavigate: (url: string) => void;
  // Reload carries an optional cache-bypass request forwarded to the Chromium (CEF) engine,
  // answering a structured error if unavailable so the flag is never silently dropped.
  onReload: (options?: BrowserReloadOptions) => void | Promise<void>;
  onGoBack?: () => void;
  onGoForward?: () => void;
  onToggleElementPick?: () => void;
  elementPicking?: boolean;
  designFeedbackTargets?: DesignFeedbackTarget[];
  /** Other open browser tabs, offered by the omnibox as "switch to tab". */
  openTabs?: Array<{ browserId: string; url: string; title: string | null }>;
  /** Whether this toolbar's pane answers the tab's chords now (it owns the tab's surface). */
  ownsChords?: () => boolean;
  /** When hosted inside `TerminalSplitView`, merges the pane drag handle and pane controls into this single bar. */
  paneDragHandle?: BrowserPaneDragHandleProps;
  /** Optional "Ask Agent" action rendered as the Aside-style right-hand pill button. */
  onAskAgent?: () => void;
  /** Optional callback invoked when "Inspect for Agent" captures a structured element chip. */
  onInspectElementPicked?: (chip: DesignElementContextChip) => void;
  /** Extra inline controls placed inside the expanded More row (e.g., Translate, Engine switcher). */
  extraMoreControls?: ReactNode;
}

const ALWAYS_OWNS_CHORDS = () => true;

export function BrowserToolbar({
  tab,
  onNavigate,
  onReload,
  onGoBack,
  onGoForward,
  onToggleElementPick,
  elementPicking: elementPickingProp,
  designFeedbackTargets = [],
  openTabs = [],
  ownsChords = ALWAYS_OWNS_CHORDS,
  paneDragHandle,
  onAskAgent,
  onInspectElementPicked,
  extraMoreControls,
}: BrowserToolbarProps) {
  const inputRef = useRef<HTMLInputElement>(null);
  const rootRef = useRef<HTMLDivElement>(null);
  const [addressFocused, setAddressFocused] = useState(false);
  const omniboxId = useId();
  const omniboxListId = `${omniboxId}-history`;
  const moreRowId = `${omniboxId}-more`;
  const extensionsRowId = `${omniboxId}-extensions`;
  // False until measured (first paint, jsdom): treated as wide so nothing is hidden blindly.
  const [compact, setCompact] = useState(false);
  const [moreOpen, setMoreOpen] = useState(false);
  const [extensionsOpen, setExtensionsOpen] = useState(false);
  const [extensionsStatus, setExtensionsStatus] = useState<ExtensionsStatus>("loading");
  const [extensionsError, setExtensionsError] = useState<PlainError | null>(null);
  const [inputUrl, setInputUrl] = useState(tab.url);
  // Set while the user has typed into the omnibox and not yet submitted, blurred or escaped, so
  // a live URL update from the page cannot overwrite half-typed text.
  const inputDirtyRef = useRef(false);
  const [historyQuery, setHistoryQuery] = useState("");
  const [zoomFactor, setZoomFactor] = useState(tab.zoomFactor ?? 1.0);
  // The shown zoom, readable at shortcut time: two quick presses step from the first guess,
  // not twice from the same render's value.
  const zoomFactorRef = useRef(zoomFactor);
  // Only the newest zoom request (step or site zoom) may set the readout; an older answer that
  // arrives late would show a zoom the page no longer has.
  const zoomRequestRef = useRef(0);
  const showZoom = useCallback((zoom: number) => {
    zoomFactorRef.current = zoom;
    setZoomFactor(zoom);
  }, []);
  const [historyOpen, setHistoryOpen] = useState(false);
  const [omniboxOpen, setOmniboxOpen] = useState(false);
  const [selectedHistoryIndex, setSelectedHistoryIndex] = useState(-1);
  const { tree: bookmarkTree } = useBookmarks();
  const isPrivateTab = isPrivateBrowserProfileId(tab.profileId);
  const isPrivateTabRef = useRef(isPrivateTab);
  isPrivateTabRef.current = isPrivateTab;
  const actionSeqRef = useRef(0);
  const actionLastSuccessSeqRef = useRef<Record<string, number>>({});
  // Actions up to this sequence were started for the tab this toolbar showed before.
  const actionFloorRef = useRef(0);
  const [actionErrorState, setActionErrorState] = useState<{ seq: number; action: string; error: PlainError } | null>(null);
  const actionError = actionErrorState?.error ?? null;
  const beginToolbarAction = useCallback(() => ++actionSeqRef.current, []);
  const failToolbarAction = useCallback((action: string, error: unknown, seq = ++actionSeqRef.current) => {
    if (seq <= actionFloorRef.current || seq < (actionLastSuccessSeqRef.current[action] ?? 0)) return;
    const plain = actionFailureError(action, error, isPrivateTabRef.current);
    setActionErrorState((current) => (current && seq < current.seq ? current : { seq, action, error: plain }));
  }, []);
  const succeedToolbarAction = useCallback((action: string, seq: number) => {
    actionLastSuccessSeqRef.current[action] = Math.max(actionLastSuccessSeqRef.current[action] ?? 0, seq);
    setActionErrorState((current) => (current && current.action === action && seq > current.seq ? null : current));
  }, []);
  const clearToolbarError = useCallback(() => setActionErrorState(null), []);
  const { settings } = useBrowserSettings();
  const recentHistory = useRecentBrowserHistory(settings.rememberBrowsingHistory);
  // The toolbar owns the picker's armed state so the element-pick -> design-feedback flow works
  // without a parent; a parent that passes `elementPicking` still drives it.
  const pick = useBrowserElementPick({
    browserId: tab.browserId,
    designFeedbackTargets,
    picking: elementPickingProp,
    privateTab: isPrivateTab,
    onToggle: onToggleElementPick,
    onFailure: (failure) => {
      if (failure) failToolbarAction(failure.action, failure.error);
      else setActionErrorState((current) => (current?.action.startsWith("Element pick") ? null : current));
    },
  });
  const [inspectingForAgent, setInspectingForAgent] = useState(false);
  const [pickedElementChip, setPickedElementChip] = useState<DesignElementContextChip | null>(null);
  const onInspectElementPickedRef = useRef(onInspectElementPicked);
  onInspectElementPickedRef.current = onInspectElementPicked;
  const inspectBrowserIdRef = useRef(tab.browserId);
  inspectBrowserIdRef.current = tab.browserId;
  const inspectMountedRef = useRef(true);
  useEffect(() => {
    inspectMountedRef.current = true;
    return () => {
      inspectMountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    setInspectingForAgent(false);
    setPickedElementChip(null);
  }, [tab.browserId]);

  const cancelInspectForAgent = useCallback(() => {
    setInspectingForAgent(false);
    const seq = beginToolbarAction();
    void cancelBrowserElementPick(tab.browserId)
      .then(() => succeedToolbarAction("Inspect for Agent", seq))
      .catch((error: unknown) => failToolbarAction("Inspect for Agent", error, seq));
  }, [beginToolbarAction, failToolbarAction, succeedToolbarAction, tab.browserId]);

  const toggleInspectForAgent = useCallback(() => {
    const next = !inspectingForAgent;
    const seq = beginToolbarAction();
    setInspectingForAgent(next);
    const request = next
      ? startBrowserElementPick(tab.browserId)
      : cancelBrowserElementPick(tab.browserId);
    void request
      .then(() => succeedToolbarAction("Inspect for Agent", seq))
      .catch((error: unknown) => {
        setInspectingForAgent(!next);
        failToolbarAction("Inspect for Agent", error, seq);
      });
  }, [beginToolbarAction, failToolbarAction, inspectingForAgent, succeedToolbarAction, tab.browserId]);

  useEffect(() => {
    if (!inspectingForAgent) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    const targetBrowserId = tab.browserId;

    const handleEscape = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented) return;
      event.preventDefault();
      cancelInspectForAgent();
    };
    document.addEventListener("keydown", handleEscape);

    void onBrowserElementPicked((payload) => {
      if (disposed || payload.browserId !== targetBrowserId) return;
      setInspectingForAgent(false);
      const seq = beginToolbarAction();
      void finishBrowserDesignElementPick(targetBrowserId)
        .then((picked) => {
          if (!inspectMountedRef.current || inspectBrowserIdRef.current !== targetBrowserId) return;
          const chip = createDesignElementChip(targetBrowserId, picked);
          setPickedElementChip(chip);
          dispatchDesignElementContext(chip);
          onInspectElementPickedRef.current?.(chip);
          succeedToolbarAction("Inspect for Agent", seq);
        })
        .catch((error: unknown) => {
          if (inspectMountedRef.current && inspectBrowserIdRef.current === targetBrowserId) {
            failToolbarAction("Inspect for Agent", error, seq);
          }
        });
    })
      .then((cleanup) => {
        if (disposed) cleanup();
        else unlisten = cleanup;
      })
      .catch((error: unknown) => {
        if (!disposed) failToolbarAction("Inspect for Agent listener", error);
      });

    return () => {
      disposed = true;
      document.removeEventListener("keydown", handleEscape);
      unlisten?.();
    };
  }, [beginToolbarAction, cancelInspectForAgent, failToolbarAction, inspectingForAgent, succeedToolbarAction, tab.browserId]);
  const navigation = useBrowserTabNavigation(tab.browserId, Boolean(tab.canGoBack), Boolean(tab.canGoForward));

  // The toolbar measures its own width (not the window's): panes can be split narrower than the
  // viewport, and the right cluster must yield to the address bar at the pane's width.
  useLayoutEffect(() => {
    const el = rootRef.current;
    if (!el) return;
    const applyWidth = (width: number) => {
      const nextCompact = width > 0 && width < BROWSER_TOOLBAR_COMPACT_WIDTH;
      setCompact((prev) => (prev === nextCompact ? prev : nextCompact));
    };
    applyWidth(el.getBoundingClientRect().width);
    const observer = new ResizeObserver((entries) => {
      const entryWidth = entries?.[0]?.contentRect?.width;
      const width = typeof entryWidth === "number" && Number.isFinite(entryWidth)
        ? entryWidth
        : el.getBoundingClientRect().width;
      applyWidth(width);
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, []);
  const embeddedInSplitPane = Boolean(paneDragHandle);
  const collapseSecondary = compact || embeddedInSplitPane;
  const hasMoreMenu = collapseSecondary || Boolean(extraMoreControls) || Boolean(paneDragHandle?.moreActions);
  const moreRowOpen = hasMoreMenu && moreOpen;
  const chromiumExtensionsReady = Boolean((!tab.engine || tab.engine === "chromium") && !isPrivateTab && isTauri());
  const pinnedExtensions = usePinnedBrowserExtensions(tab.profileId, embeddedInSplitPane && chromiumExtensionsReady);
  const [extensionsPopoverOpen, setExtensionsPopoverOpen] = useState(false);

  useEffect(() => {
    if (moreRowOpen) setExtensionsPopoverOpen(false);
  }, [moreRowOpen]);

  // Engine status is only needed once the user opens the row on a non-private tab.
  useEffect(() => {
    if (!extensionsOpen || isPrivateTab) return;
    let disposed = false;
    setExtensionsStatus("loading");
    setExtensionsError(null);
    void Promise.resolve()
      .then(() => getBrowserEngineStatus())
      .then((status) => {
        if (!disposed) setExtensionsStatus(status);
      })
      .catch((error: unknown) => {
        if (disposed) return;
        setExtensionsError(
          plainBrowserError(error, {
            lead: "Couldn't check the browser engine:",
            context: "Browser engine check",
            privateTab: isPrivateTabRef.current,
          }),
        );
        setExtensionsStatus("error");
      });
    return () => {
      disposed = true;
    };
  }, [extensionsOpen, isPrivateTab]);

  const omniboxEntries = useOmniboxSuggestions({ query: historyQuery, browserId: tab.browserId, recentHistory: recentHistory.entries, openTabs });
  const currentBookmark = useMemo(() => findBookmarkByUrl(bookmarkTree, tab.url), [bookmarkTree, tab.url]);

  useEffect(() => {
    if (inputDirtyRef.current) return;
    setInputUrl(tab.url);
    setHistoryQuery("");
    // A committed navigation ends the omnibox session: its suggestions describe the old page.
    setOmniboxOpen(false);
    setSelectedHistoryIndex(-1);
  }, [tab.url]);

  useEffect(() => {
    if (tab.loading && !inputDirtyRef.current) {
      setOmniboxOpen(false);
      setSelectedHistoryIndex(-1);
    }
  }, [tab.loading]);

  // Clicking into the page moves focus to the native page view, which the toolbar sees only as
  // the app window losing focus; the suggestion list must not stay drawn over the page then.
  // The address input is blurred as well: the DOM keeps it as the active element across the
  // window blur, so the next click anywhere in the app UI re-activates the window and Chromium
  // fires `focus` on it again, which reopened the list under that click. Windows run
  // 42597361242: the click on the permission prompt's Allow re-focused the omnibox, the list
  // pushed the prompt down, and the click chose the /upload.html history row instead
  // (probe-120: tab back on upload-idle, caret in the address bar, prompt unanswered).
  useEffect(() => {
    const closeOnWindowBlur = () => {
      setOmniboxOpen(false);
      setSelectedHistoryIndex(-1);
      if (document.activeElement === inputRef.current) inputRef.current?.blur();
    };
    window.addEventListener("blur", closeOnWindowBlur);
    return () => window.removeEventListener("blur", closeOnWindowBlur);
  }, []);

  useEffect(() => {
    showZoom(tab.zoomFactor ?? 1.0);
  }, [showZoom, tab.browserId, tab.zoomFactor]);

  useEffect(() => {
    setActionErrorState(null);
    setExtensionsPopoverOpen(false);
    setHistoryOpen(false);
    setMoreOpen(false);
    setExtensionsOpen(false);
    actionLastSuccessSeqRef.current = {};
    actionFloorRef.current = actionSeqRef.current;
  }, [tab.browserId]);

  useEffect(() => {
    if (!chromiumExtensionsReady) {
      setExtensionsPopoverOpen(false);
    }
  }, [chromiumExtensionsReady]);

  // The host applies the site's remembered zoom when a page loads, but that change does not
  // reach the tab's state event, so after a navigation the readout would keep the previous
  // site's zoom. Asking the host to apply the site zoom answers the zoom the page now has.
  const siteZoomTargetRef = useRef({ browserId: tab.browserId, url: tab.url });
  useEffect(() => {
    const previous = siteZoomTargetRef.current;
    siteZoomTargetRef.current = { browserId: tab.browserId, url: tab.url };
    // The first render and a toolbar reused for another tab take the zoom from tab state.
    if (previous.browserId !== tab.browserId || previous.url === tab.url) return;
    const request = ++zoomRequestRef.current;
    const seq = beginToolbarAction();
    const isPrivate = isPrivateBrowserProfileId(tab.profileId);
    void applyBrowserSiteZoom(tab.browserId)
      .then((applied) => {
        if (request !== zoomRequestRef.current) return;
        // No answer means the host left the zoom alone: a private tab keeps its zoom, any other
        // tab is at 100% (no remembered zoom and nothing to change).
        if (applied !== null) showZoom(applied);
        else if (!isPrivate) showZoom(1.0);
        succeedToolbarAction("Site zoom", seq);
      })
      .catch((error: unknown) => {
        if (request === zoomRequestRef.current) failToolbarAction("Site zoom", error, seq);
      });
  }, [beginToolbarAction, failToolbarAction, showZoom, succeedToolbarAction, tab.browserId, tab.url, tab.profileId]);

  const toggleBookmark = async () => {
    if (!/^(https?|file):/i.test(tab.url)) return;
    const seq = beginToolbarAction();
    try {
      if (currentBookmark) await deleteBookmark(currentBookmark.id);
      else await addBookmark(tab.title?.trim() || tab.url, tab.url);
      succeedToolbarAction("Bookmark", seq);
    } catch (error) {
      failToolbarAction("Bookmark", error, seq);
    }
  };

  const handleGoBack = async () => {
    const seq = beginToolbarAction();
    try {
      // After a restart the engine's own history is empty; the tab's saved stack takes over.
      await goBackInBrowserTab(tab.browserId);
      succeedToolbarAction("Back", seq);
      onGoBack?.();
    } catch (error) {
      // Native state remains authoritative, but the user's click must not vanish as a no-op.
      failToolbarAction("Back", error, seq);
    }
  };

  const handleGoForward = async () => {
    const seq = beginToolbarAction();
    try {
      await goForwardInBrowserTab(tab.browserId);
      succeedToolbarAction("Forward", seq);
      onGoForward?.();
    } catch (error) {
      failToolbarAction("Forward", error, seq);
    }
  };

  // The shortcut listener must not re-subscribe on every render (parents pass inline callbacks),
  // so it reads the latest handlers through a ref instead of depending on them.
  // The zoom handlers are function declarations hoisted from below, read at shortcut time.
  const pickElement = () => {
    if (pick.supported) pick.toggle();
  };
  const shortcutHandlers = { goBack: handleGoBack, goForward: handleGoForward, toggleBookmark, zoomIn: handleZoomIn, zoomOut: handleZoomOut, zoomReset: handleZoomReset, showHistory: toggleHistory, pickElement };
  const shortcutHandlersRef = useRef(shortcutHandlers);
  shortcutHandlersRef.current = shortcutHandlers;
  const ownsChordsRef = useRef(ownsChords);
  ownsChordsRef.current = ownsChords;

  useEffect(() => {
    /** Returns true when this toolbar handled the action itself. */
    const runShortcut = (action: BrowserShortcutAction): boolean => {
      const handlers = shortcutHandlersRef.current;
      // A Control release only commits the Maho tab switcher; it is not a shortcut.
      if (action === "control-released") return false;
      // Another pane showing the same tab answers it.
      if (!ownsChordsRef.current()) return false;
      // Every shortcut but focus-address acts on the page (find, reload, history), so the
      // suggestion list from an earlier omnibox session closes first.
      if (action !== "focus-address" && action !== "search-suggestions") {
        setOmniboxOpen(false);
        setSelectedHistoryIndex(-1);
      }
      switch (action) {
        case "focus-address":
        case "search-suggestions":
          setAddressFocused(true);
          setHistoryQuery("");
          setHistoryOpen(false);
          setSelectedHistoryIndex(-1);
          setOmniboxOpen(true);
          {
            // Ctrl+L from the page: the page view holds OS keyboard focus until the app webview
            // takes it back, so that is requested before the address bar is focused, and the
            // bar is focused again once the native focus moved.
            const nativeFocus = focusAppWebview();
            inputRef.current?.focus();
            inputRef.current?.select();
            void nativeFocus
              .catch(() => undefined)
              .then(() => {
                inputRef.current?.focus();
                inputRef.current?.select();
              });
          }
          break;
        case "bookmark-page":
          void handlers.toggleBookmark();
          break;
        case "show-history":
          handlers.showHistory();
          break;
        case "pick-element":
          handlers.pickElement();
          break;
        case "reload":
          runReloadRef.current();
          break;
        case "reload-hard":
          runReloadRef.current({ ignoreCache: true });
          break;
        case "back":
          void handlers.goBack();
          break;
        case "forward":
          void handlers.goForward();
          break;
        case "find":
          // BrowserPane owns the find overlay and receives the same event.
          break;
        case "zoom-in":
          void handlers.zoomIn();
          return true;
        case "zoom-out":
          void handlers.zoomOut();
          return true;
        case "zoom-reset":
          void handlers.zoomReset();
          return true;
        default:
          // Tab navigation actions are routed at the App level; ignore here.
          break;
      }
      return false;
    };

    const handleDomShortcut = (event: Event) => {
      const detail = (event as BrowserShortcutDomEvent).detail;
      // Claiming the event tells App this tab applied the zoom, so App does not step it again.
      if (detail?.browserId === tab.browserId && runShortcut(detail.action)) event.preventDefault();
    };
    window.addEventListener(BROWSER_SHORTCUT_EVENT, handleDomShortcut);

    let disposed = false;
    let unlisten: (() => void) | undefined;
    void onBrowserShortcutRequested((payload) => {
      if (payload.browserId === tab.browserId) runShortcut(payload.action);
    }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    }).catch((error: unknown) => {
      // Without this subscription the native shortcut bridge is inert for this tab, which the
      // user experiences as shortcuts that simply do nothing.
      if (!disposed) failToolbarAction("Shortcut listener", error);
    });

    return () => {
      disposed = true;
      unlisten?.();
      window.removeEventListener(BROWSER_SHORTCUT_EVENT, handleDomShortcut);
    };
  }, [failToolbarAction, settings.rememberBrowsingHistory, tab.browserId]);

  const navigateFromAddress = (raw: string) => {
    const url = normalizeBrowserAddress(raw, settings);
    inputDirtyRef.current = false;
    setInputUrl(url);
    setHistoryQuery("");
    setOmniboxOpen(false);
    setSelectedHistoryIndex(-1);
    setAddressFocused(false);
    inputRef.current?.blur();
    onNavigate(url);
  };

  const acceptSuggestion = (suggestion: OmniboxSuggestion) => {
    const target = omniboxSuggestionTarget(suggestion, settings.searchEngine);
    if (target.kind === "address") {
      navigateFromAddress(target.address);
      return;
    }
    inputDirtyRef.current = false;
    setInputUrl(tab.url);
    setHistoryQuery("");
    setOmniboxOpen(false);
    setSelectedHistoryIndex(-1);
    requestSwitchToBrowserTab(target.browserId);
  };

  const handleSubmit = (event: React.FormEvent) => {
    event.preventDefault();
    if (selectedHistoryIndex >= 0 && selectedHistoryIndex < omniboxEntries.length) {
      acceptSuggestion(omniboxEntries[selectedHistoryIndex]);
      return;
    }
    if (!inputUrl.trim()) return;
    navigateFromAddress(inputUrl);
  };

  const handleAddressKeyDown = (event: React.KeyboardEvent<HTMLInputElement>) => {
    if (event.key === "Escape") {
      event.preventDefault();
      // First Escape drops half-typed edits and restores the current URL; pressing Escape on an
      // already-clean address exits edit mode back to the unified `host | title` header.
      const wasDirty = inputDirtyRef.current;
      inputDirtyRef.current = false;
      setInputUrl(tab.url);
      setHistoryQuery("");
      setOmniboxOpen(false);
      setSelectedHistoryIndex(-1);
      if (wasDirty) {
        event.currentTarget.select();
      } else {
        setAddressFocused(false);
        event.currentTarget.blur();
      }
      return;
    }
    if (omniboxEntries.length === 0) return;
    if (event.key === "ArrowDown") {
      event.preventDefault();
      setOmniboxOpen(true);
      setSelectedHistoryIndex((current) => Math.min(current + 1, omniboxEntries.length - 1));
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      setOmniboxOpen(true);
      setSelectedHistoryIndex((current) => current <= 0 ? omniboxEntries.length - 1 : current - 1);
    }
  };

  const handleExternalOpen = () => {
    if (!tab.url || tab.url === "about:blank") return;
    const seq = beginToolbarAction();
    void openExternalUrl(tab.url)
      .then(() => succeedToolbarAction("Open in system browser", seq))
      .catch((error: unknown) => failToolbarAction("Open in system browser", error, seq));
  };

  const applyZoom = async (direction: BrowserZoomDirection) => {
    // The optimistic value must not outlive a rejected IPC: showing 110% while the page stays at
    // 100% is exactly the lie the zoom readout must never tell.
    const previousZoom = zoomFactorRef.current;
    const request = ++zoomRequestRef.current;
    const seq = beginToolbarAction();
    setOmniboxOpen(false);
    showZoom(guessZoomStep(previousZoom, direction));
    try {
      // The host steps from the zoom it holds for the tab, applies it on either engine and
      // remembers it for the page's site; its answer is the zoom the page really has.
      const applied = await stepBrowserZoom(tab.browserId, direction);
      if (request !== zoomRequestRef.current) return;
      if (typeof applied === "number" && Number.isFinite(applied)) showZoom(applied);
      succeedToolbarAction("Zoom", seq);
    } catch (error) {
      if (request !== zoomRequestRef.current) return;
      showZoom(previousZoom);
      failToolbarAction("Zoom", error, seq);
    }
  };

  async function handleZoomIn() {
    await applyZoom("in");
  }

  async function handleZoomOut() {
    await applyZoom("out");
  }

  async function handleZoomReset() {
    await applyZoom("reset");
  }

  // A declaration: the shortcut handlers above read it before this line runs.
  function toggleHistory() {
    recentHistory.refresh();
    setOmniboxOpen(false);
    setExtensionsPopoverOpen(false);
    setHistoryOpen((open) => !open);
  }

  const hardReloadSupported = isHardReloadSupportedPlatform();
  const modKey = isMacHost() ? "Cmd" : "Ctrl";
  const readerOpen = useBrowserReaderOpen(tab.browserId);
  const hasOpenableUrl = Boolean(tab.url) && tab.url !== "about:blank";
  const omniboxListOpen = omniboxOpen && omniboxEntries.length > 0;
  const omniboxOptionId = (index: number) => `${omniboxId}-option-${index}`;

  const runReload = (options?: BrowserReloadOptions) => {
    const seq = beginToolbarAction();
    try {
      const result = options ? onReload(options) : onReload();
      if (result) {
        void result.then(
          () => succeedToolbarAction("Reload", seq),
          (error: unknown) => failToolbarAction("Reload", error, seq),
        );
      }
    } catch (error) {
      failToolbarAction("Reload", error, seq);
    }
  };
  const runReloadRef = useRef(runReload);
  runReloadRef.current = runReload;

  const handleReload = (event: React.MouseEvent<HTMLButtonElement>) => {
    if (hardReloadSupported && event.shiftKey) {
      runReload({ ignoreCache: true });
      return;
    }
    runReload();
  };

  const handleDevtools = () => {
    const seq = beginToolbarAction();
    // A rejected devtools open is otherwise an unhandled rejection: the user clicks and
    // nothing happens, with no reason shown anywhere.
    void openBrowserDevtools(tab.browserId)
      .then(() => succeedToolbarAction("DevTools", seq))
      .catch((error: unknown) => failToolbarAction("DevTools", error, seq));
  };

  // The secondary actions render as icon buttons (wide) or icon + text buttons (More row).
  const secondaryActionButtons = (variant: "icon" | "row") => (
    <>
      {variant === "row" ? (
        <ToolbarButton
          icon={Star}
          label={currentBookmark ? "Remove bookmark" : "Bookmark this page"}
          title={currentBookmark ? "Remove bookmark" : "Bookmark this page"}
          variant="row"
          disabled={!/^(https?|file):/i.test(tab.url)}
          pressed={Boolean(currentBookmark)}
          shortcut="browser.bookmarkPage"
          iconClassName={currentBookmark ? "fill-current text-status-warning" : ""}
          onClick={() => void toggleBookmark()}
        />
      ) : null}
      <ToolbarButton
        icon={BookOpen}
        label="Reader view"
        title={`Reader view (${modKey}+${isMacHost() ? "Option" : "Alt"}+R)`}
        variant={variant}
        pressed={readerOpen}
        shortcut="browser.readerMode"
        testId="browser-toolbar-reader"
        onClick={() => toggleBrowserReader(tab.browserId)}
      />
      <ToolbarButton icon={Bug} label="DevTools" title="Open DevTools for this page" variant={variant} onClick={handleDevtools} />
      <ToolbarButton
        icon={MousePointer2}
        label="Select element"
        title={pick.supported ? "Select element on the page" : "Element picking is unavailable for this tab"}
        variant={variant}
        disabled={!pick.supported}
        pressed={pick.picking}
        shortcut="browser.pickElement"
        onClick={pick.toggle}
      />
      {/* Print and Save as PDF (the shortcut is Cmd/Ctrl+P). */}
      <ToolbarButton
        icon={Printer}
        label="Print page"
        title={`Print (${modKey}+P)`}
        variant={variant}
        onClick={() => {
          const seq = beginToolbarAction();
          void printBrowser(tab.browserId)
            .then(() => succeedToolbarAction("Print", seq))
            .catch((error: unknown) => failToolbarAction("Print", error, seq));
        }}
      />
      <ToolbarButton
        icon={FileDown}
        label="Save page as PDF"
        title="Save as PDF"
        variant={variant}
        onClick={() => {
          const seq = beginToolbarAction();
          void saveBrowserPdf(tab.browserId)
            .then(() => succeedToolbarAction("Save as PDF", seq))
            .catch((error: unknown) => failToolbarAction("Save as PDF", error, seq));
        }}
      />
    </>
  );

  const zoomControls = (variant: "icon" | "row") => (
    <>
      <ToolbarButton icon={ZoomOut} label="Zoom out" title="Zoom out" variant={variant} onClick={() => void handleZoomOut()} />
      <span className="w-9 text-center font-mono text-[10px] text-muted-foreground" data-testid="browser-zoom-readout">
        {Math.round(zoomFactor * 100)}%
      </span>
      <ToolbarButton icon={ZoomIn} label="Zoom in" title="Zoom in" variant={variant} onClick={() => void handleZoomIn()} />
    </>
  );

  const headerHost = mahoHeaderHostText(tab.url);
  const hasRealPage = Boolean(tab.url && tab.url !== "about:blank");
  const headerTitle = hasRealPage ? mahoHeaderTitleText(tab.title, tab.url, headerHost) : null;

  const extensionsTriggerRef = useRef<HTMLDivElement>(null);

  const handleExtensionsClick = () => {
    if (chromiumExtensionsReady) {
      if (embeddedInSplitPane) {
        setExtensionsPopoverOpen((open) => {
          const next = !open;
          if (next) {
            setMoreOpen(false);
            setHistoryOpen(false);
            setOmniboxOpen(false);
          }
          return next;
        });
        return;
      }
      void openBrowserExtensionPage({ kind: "manage" }, tab.profileId ?? undefined).catch(() => {
        setExtensionsOpen((open) => !open);
      });
      return;
    }
    setExtensionsOpen((open) => !open);
  };

  const stopDragPropagation = (event: React.PointerEvent) => {
    event.stopPropagation();
  };

  return (
    <div ref={rootRef} data-testid="browser-toolbar-root" data-compact={compact ? "true" : "false"} className="relative z-30 shrink-0 border-b border-border bg-card text-xs text-foreground select-none">
      <div
        ref={paneDragHandle?.setNodeRef}
        {...(paneDragHandle?.attributes ?? {})}
        {...(paneDragHandle?.listeners ?? {})}
        data-testid={paneDragHandle ? "pane-toolbar" : undefined}
        data-dnd-type={paneDragHandle ? "pane" : undefined}
        onPointerDown={paneDragHandle?.onPointerDown}
        onKeyDown={paneDragHandle?.onKeyDown}
        onClick={paneDragHandle?.onClick}
        onContextMenu={paneDragHandle?.onContextMenu}
        onMouseEnter={paneDragHandle?.onMouseEnter}
        onMouseLeave={paneDragHandle?.onMouseLeave}
        onFocusCapture={paneDragHandle?.onFocusCapture}
        onBlurCapture={paneDragHandle?.onBlurCapture}
        className={`relative flex h-9 items-center gap-1.5 px-2.5 ${
          paneDragHandle ? "cursor-grab touch-none active:cursor-grabbing" : ""} ${paneDragHandle?.isDragging ? "opacity-30" : ""}`}
      >
        <div className="flex shrink-0 items-center gap-0.5" onPointerDown={stopDragPropagation}>
          <ToolbarButton
            icon={ChevronLeft}
            label="Back"
            title={navigation.canGoBack ? `Back (${modKey}+[)` : "No previous page"}
            disabled={!navigation.canGoBack}
            onClick={() => void handleGoBack()}
            shortcut="browser.back"
          />
          <ToolbarButton
            icon={ChevronRight}
            label="Forward"
            title={navigation.canGoForward ? `Forward (${modKey}+])` : "No next page"}
            disabled={!navigation.canGoForward}
            onClick={() => void handleGoForward()}
            shortcut="browser.forward"
          />
          <ToolbarButton
            icon={RotateCw}
            label="Reload"
            title={`Reload (${modKey}+R${hardReloadSupported ? ", Shift+Click bypasses the cache" : ""})`}
            onClick={handleReload}
            shortcut="browser.reload"
            iconClassName={tab.loading ? "animate-spin" : ""}
          />
        </div>

        <form
          onSubmit={handleSubmit}
          onPointerDown={stopDragPropagation}
          className={`flex min-w-0 items-center gap-1.5 ${
            addressFocused ? "flex-1" : "max-w-[66%] shrink"}`}
        >
          <UrlSecurityIcon url={tab.url} browserId={tab.browserId} className="size-3.5 shrink-0 text-muted-foreground" />
          <div className="group/addr relative flex min-w-0 flex-1 items-center">
            {!addressFocused ? (
              <div
                aria-hidden="true"
                className="pointer-events-none flex h-7 min-w-0 items-center gap-1.5 rounded-md px-1.5 text-[12.5px] leading-none transition-colors group-hover/addr:bg-muted/50"
              >
                <span
                  className={`shrink-0 max-w-[220px] truncate ${hasRealPage ? "font-medium text-foreground" : "text-muted-foreground"}`}
                >
                  {headerHost}
                </span>
                {headerTitle ? (
                  <>
                    <span className="mx-0.5 h-3.5 w-px shrink-0 bg-border/80" />
                    <span className="min-w-0 truncate font-normal text-muted-foreground">{headerTitle}</span>
                  </>
                ) : null}
              </div>
            ) : null}
            <input
              ref={inputRef}
              type="text"
              data-maho-tab-chords=""
              value={inputUrl}
              onFocus={(event) => {
                setAddressFocused(true);
                setHistoryQuery("");
                setHistoryOpen(false);
                setSelectedHistoryIndex(-1);
                setOmniboxOpen(true);
                event.currentTarget.select();
              }}
              onChange={(event) => {
                inputDirtyRef.current = true;
                setInputUrl(event.target.value);
                setHistoryQuery(event.target.value);
                setSelectedHistoryIndex(-1);
                setOmniboxOpen(true);
              }}
              onBlur={() => {
                inputDirtyRef.current = false;
                setAddressFocused(false);
                // Suggestion rows keep focus on mousedown, so a real blur means focus left the
                // omnibox (the page, the find bar, another control).
                setOmniboxOpen(false);
                setSelectedHistoryIndex(-1);
              }}
              onKeyDown={handleAddressKeyDown}
              placeholder="Search or enter URL"
              aria-label="URL address bar"
              title={`Address bar (${modKey}+L)`}
              data-shortcut="browser.focusAddress"
              role="combobox"
              aria-autocomplete="list"
              aria-expanded={omniboxListOpen}
              aria-controls={omniboxListOpen ? omniboxListId : undefined}
              aria-activedescendant={
                omniboxListOpen && selectedHistoryIndex >= 0 && selectedHistoryIndex < omniboxEntries.length
                  ? omniboxOptionId(selectedHistoryIndex)
                  : undefined
              }
              className={
                addressFocused
                  ? "h-7 w-full min-w-0 rounded-md border border-border bg-background px-2.5 font-mono text-xs text-foreground focus:border-primary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                  : "absolute inset-0 h-7 w-full cursor-text rounded-md bg-transparent px-1.5 text-transparent caret-transparent opacity-0 focus:opacity-100"
              }
            />
          </div>
          {addressFocused ? (
            <button
              type="button"
              onClick={() => void toggleBookmark()}
              disabled={!/^(https?|file):/i.test(tab.url)}
              title={currentBookmark ? "Remove bookmark" : "Bookmark this page"}
              aria-label={currentBookmark ? "Remove bookmark" : "Bookmark this page"}
              aria-pressed={Boolean(currentBookmark)}
              data-shortcut="browser.bookmarkPage"
              className="shrink-0 rounded p-1 text-muted-foreground transition-colors hover:bg-muted hover:text-foreground disabled:opacity-30"
            >
              <Star className={`w-3.5 h-3.5 ${currentBookmark ? "fill-current text-status-warning" : ""}`} />
            </button>
          ) : null}
        </form>

        {!addressFocused ? <div className="h-full min-w-3 flex-1" aria-hidden="true" /> : null}

        {collapseSecondary ? null : (
          <div className="flex shrink-0 items-center gap-0.5" data-testid="browser-toolbar-zoom" onPointerDown={stopDragPropagation}>
            {zoomControls("icon")}
          </div>
        )}

        <div className="flex shrink-0 items-center gap-0.5" onPointerDown={stopDragPropagation}>
          {!addressFocused && !collapseSecondary ? (
            <button
              type="button"
              onClick={() => void toggleBookmark()}
              disabled={!/^(https?|file):/i.test(tab.url)}
              title={currentBookmark ? "Remove bookmark" : "Bookmark this page"}
              aria-label={currentBookmark ? "Remove bookmark" : "Bookmark this page"}
              aria-pressed={Boolean(currentBookmark)}
              data-shortcut="browser.bookmarkPage"
              className={`${TOOLBAR_ICON_BUTTON}`}
            >
              <Star className={`size-3.5 ${currentBookmark ? "fill-current text-status-warning" : ""}`} />
            </button>
          ) : null}
          {embeddedInSplitPane ? null : (
            <ToolbarButton
              icon={HistoryIcon}
              label="History"
              title="Browsing history"
              expanded={historyOpen}
              shortcut="browser.showHistory"
              onClick={toggleHistory}
            />
          )}
          {collapseSecondary ? null : secondaryActionButtons("icon")}
          {embeddedInSplitPane && pinnedExtensions.length > 0 ? (
            <div className="flex shrink-0 items-center gap-0.5" data-testid="browser-toolbar-pinned-extensions">
              {pinnedExtensions.map((ext) => (
                <button
                  key={ext.id}
                  type="button"
                  title={ext.name}
                  aria-label={ext.name}
                  data-testid={`browser-toolbar-pinned-ext-${ext.id}`}
                  onClick={() => {
                    void openBrowserExtensionPage({ kind: "popup", id: ext.id }, tab.profileId ?? undefined).catch(
                      (error: unknown) => failToolbarAction(ext.name, error),
                    );
                  }}
                  className={TOOLBAR_ICON_BUTTON}
                >
                  {ext.iconDataUrl ? (
                    <img src={ext.iconDataUrl} alt="" className="size-3.5 rounded-[2px] object-contain" />
                  ) : (
                    <Puzzle className="size-3.5" />
                  )}
                </button>
              ))}
            </div>
          ) : null}
          <ToolbarButton
            icon={KeyRound}
            label="Passwords"
            title="Passwords & Vault"
            testId="browser-toolbar-vault"
            onClick={() => openSettingsSection("browser", "browser-passwords")}
          />
          <button
            type="button"
            disabled={!pick.supported}
            aria-label="Inspect for Agent"
            aria-pressed={inspectingForAgent}
            data-testid="browser-toolbar-inspect-agent"
            title={
              pick.supported
                ? inspectingForAgent
                  ? "Inspecting element for agent — click an element or press Esc to cancel"
                  : "Inspect element for agent (Esc to cancel)"
                : "Element inspection is unavailable for this tab"
            }
            onClick={toggleInspectForAgent}
            className={`${TOOLBAR_ICON_BUTTON} ${
              inspectingForAgent ? "bg-primary/15 text-primary ring-1 ring-primary/40 hover:bg-primary/20 hover:text-primary" : ""
            }`}
          >
            <Crosshair className="size-3.5" />
          </button>
          <div ref={extensionsTriggerRef} className="inline-flex shrink-0 items-center">
            <ToolbarButton
              icon={Puzzle}
              label="Extensions"
              title="Extensions"
              expanded={embeddedInSplitPane && chromiumExtensionsReady ? extensionsPopoverOpen : extensionsOpen}
              controls={embeddedInSplitPane && chromiumExtensionsReady ? undefined : (extensionsOpen ? extensionsRowId : undefined)}
              testId="browser-toolbar-extensions"
              onClick={handleExtensionsClick}
            />
          </div>
          {embeddedInSplitPane ? null : (
            <ToolbarButton
              icon={ExternalLink}
              label="Open in external browser"
              title={hasOpenableUrl ? "Open in default browser" : "Nothing to open yet: this tab has no page"}
              disabled={!hasOpenableUrl}
              onClick={handleExternalOpen}
            />
          )}
          {hasMoreMenu ? (
            <ToolbarButton
              icon={MoreHorizontal}
              label="More"
              title="More actions: translate, reader view, zoom, DevTools, select element, print, save as PDF"
              hasPopup
              expanded={moreRowOpen}
              controls={moreRowOpen ? moreRowId : undefined}
              testId="browser-toolbar-more"
              onClick={() => setMoreOpen((open) => !open)}
            />
          ) : null}
          {onAskAgent ? (
            <button
              type="button"
              onClick={onAskAgent}
              data-testid="browser-toolbar-ask-agent"
              title="Ask Agent"
              className="ml-1 inline-flex h-[26px] shrink-0 items-center justify-center rounded-[7px] border border-border/80 bg-muted/50 px-2.5 text-[12px] font-medium text-foreground transition-colors hover:bg-muted focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              Ask Agent
            </button>
          ) : null}
          {paneDragHandle?.trailingActions ? (
            <div className="ml-1 flex shrink-0 items-center gap-0.5 border-l border-border/60 pl-1.5">
              {paneDragHandle.trailingActions}
            </div>
          ) : null}
        </div>
        {embeddedInSplitPane && chromiumExtensionsReady && extensionsPopoverOpen ? (
          <BrowserExtensionsPopover
            open={extensionsPopoverOpen}
            onClose={() => setExtensionsPopoverOpen(false)}
            profileId={tab.profileId}
            anchorRef={extensionsTriggerRef}
            className="right-2 top-full mt-1 max-w-[calc(100%-1rem)]"
            onOpenManage={() => {
              setExtensionsPopoverOpen(false);
              void openBrowserExtensionPage({ kind: "manage" }, tab.profileId ?? undefined).catch(() => undefined);
            }}
            onOpenWebStore={() => {
              setExtensionsPopoverOpen(false);
              openBrowserUrlInNewTab(CHROME_WEB_STORE_URL, tab.profileId ?? undefined);
            }}
            onOpenSettings={() => {
              setExtensionsPopoverOpen(false);
              openSettingsSection("browser", "browser-engine");
            }}
          />
        ) : null}
      </div>

      {moreRowOpen ? (
        <div id={moreRowId} data-testid="browser-toolbar-more-row" className="flex max-h-32 flex-wrap items-center gap-1 overflow-y-auto border-t border-border/70 px-3 py-1.5">
          {collapseSecondary ? (
            <>
              {zoomControls("row")}
              <span aria-hidden="true" className="mx-1 h-4 w-px bg-border/70" />
              {embeddedInSplitPane ? (
                <ToolbarButton
                  icon={HistoryIcon}
                  label="History"
                  title="Browsing history"
                  variant="row"
                  expanded={historyOpen}
                  shortcut="browser.showHistory"
                  onClick={toggleHistory}
                />
              ) : null}
              {secondaryActionButtons("row")}
              {embeddedInSplitPane ? (
                <ToolbarButton
                  icon={ExternalLink}
                  label="Open in external browser"
                  title={hasOpenableUrl ? "Open in default browser" : "Nothing to open yet: this tab has no page"}
                  variant="row"
                  disabled={!hasOpenableUrl}
                  onClick={handleExternalOpen}
                />
              ) : null}
            </>
          ) : null}
          {extraMoreControls ? (
            <>
              {collapseSecondary ? <span aria-hidden="true" className="mx-1 h-4 w-px bg-border/70" /> : null}
              {extraMoreControls}
            </>
          ) : null}
          {paneDragHandle?.moreActions ? (
            <>
              {collapseSecondary || extraMoreControls ? <span aria-hidden="true" className="mx-1 h-4 w-px bg-border/70" /> : null}
              <div className="flex shrink-0 items-center gap-0.5" onPointerDown={stopDragPropagation}>
                {paneDragHandle.moreActions}
              </div>
            </>
          ) : null}
        </div>
      ) : null}

      {extensionsOpen ? (
        <div id={extensionsRowId} data-testid="browser-extensions-row" className="flex max-h-24 flex-wrap items-center gap-2 overflow-y-auto border-t border-border/70 px-3 py-1.5 text-[11px] text-muted-foreground">
          <Puzzle className="size-3.5 shrink-0" />
          {isPrivateTab ? (
            <span>Extensions are disabled in Private tabs.</span>
          ) : extensionsStatus === "loading" ? (
            <span role="status">Checking the browser engine…</span>
          ) : extensionsStatus === "error" ? (
            <div className="inline-flex min-w-0 flex-1 items-start gap-1.5">
              <ErrorNote error={extensionsError} className="min-w-0 flex-1 text-[11px]" />
              <button
                type="button"
                aria-label="Dismiss"
                onClick={() => setExtensionsOpen(false)}
                className="shrink-0 rounded p-0.5 text-destructive/80 hover:bg-destructive/10 hover:text-destructive focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
              >
                <X className="size-3" aria-hidden="true" />
              </button>
            </div>
          ) : extensionsStatus.state === "installed" ? (
            <>
              <span>Manage Chromium (CEF) extensions in Settings &gt; Browser.</span>
              <button type="button" onClick={() => openSettingsSection("browser", "browser-extensions")} className={TOOLBAR_ROW_BUTTON}>Open Extensions</button>
            </>
          ) : extensionsStatus.state === "unsupported" ? (
            <span>Extensions need the Chromium (CEF) engine, which is not available on this platform yet.</span>
          ) : (
            <>
              <span>Extensions need the Chromium (CEF) engine.</span>
              <button type="button" onClick={() => openSettingsSection("browser", "browser-engine")} className={TOOLBAR_ROW_BUTTON}>Install engine</button>
            </>
          )}
        </div>
      ) : null}

      {inspectingForAgent ? (
        <div
          role="status"
          data-testid="browser-inspect-agent-banner"
          className="flex items-center justify-between gap-2 border-t border-primary/30 bg-primary/10 px-3 py-1 text-[11px] text-foreground"
        >
          <span className="inline-flex min-w-0 items-center gap-1.5">
            <Crosshair className="size-3.5 shrink-0 text-primary" aria-hidden="true" />
            <span className="truncate">Inspect for Agent: click an element on the page, or press Esc to cancel.</span>
          </span>
          <button
            type="button"
            onClick={cancelInspectForAgent}
            className="shrink-0 rounded border border-border bg-background px-2 py-0.5 text-[11px] font-medium hover:bg-muted"
          >
            Cancel
          </button>
        </div>
      ) : null}

      {pickedElementChip ? (
        <div
          data-testid="browser-picked-element-chip"
          className="flex items-center gap-2 border-t border-border/70 bg-muted/40 px-3 py-1 text-[11px]"
        >
          {pickedElementChip.payload.screenshotPngBase64 ? (
            <img
              alt="Picked element preview"
              src={`data:image/png;base64,${pickedElementChip.payload.screenshotPngBase64}`}
              className="h-6 w-8 shrink-0 rounded border border-border object-cover"
            />
          ) : null}
          <span className="inline-flex min-w-0 flex-1 items-center gap-1.5">
            <span className="shrink-0 rounded bg-primary/15 px-1.5 py-0.5 font-mono text-[10px] font-medium text-primary">
              &lt;{pickedElementChip.payload.tagName}&gt;
            </span>
            <span className="truncate font-mono text-[11px] text-foreground" title={pickedElementChip.payload.selector}>
              {formatElementChipLabel(pickedElementChip.payload)}
            </span>
            <span className="shrink-0 text-[10px] text-muted-foreground">
              {formatElementDimensions(pickedElementChip.payload)}
            </span>
          </span>
          <button
            type="button"
            onClick={() => dispatchDesignElementContext(pickedElementChip)}
            className="shrink-0 rounded border border-border bg-background px-2 py-0.5 text-[10px] font-medium hover:bg-muted"
          >
            Send to Agent
          </button>
          <button
            type="button"
            aria-label="Dismiss picked element"
            onClick={() => setPickedElementChip(null)}
            className="shrink-0 rounded p-0.5 text-muted-foreground hover:bg-muted hover:text-foreground"
          >
            <X className="size-3" aria-hidden="true" />
          </button>
        </div>
      ) : null}

      {actionError ? (
        <div data-testid="browser-toolbar-error" className="flex items-start justify-between gap-2 border-t border-border/70 px-3 py-1 text-[10px]">
          <ErrorNote error={actionError} className="min-w-0 flex-1 text-[10px]" />
          <button
            type="button"
            aria-label="Dismiss"
            onClick={clearToolbarError}
            className="shrink-0 rounded p-0.5 text-destructive/80 hover:bg-destructive/10 hover:text-destructive focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          >
            <X className="size-3" aria-hidden="true" />
          </button>
        </div>
      ) : null}
      {pick.popover}

      {omniboxListOpen ? (
        <BrowserOmniboxList
          id={omniboxListId}
          entries={omniboxEntries}
          selectedIndex={selectedHistoryIndex}
          optionId={omniboxOptionId}
          onAccept={acceptSuggestion}
        />
      ) : null}

      {historyOpen ? (
        <BrowserHistoryMenu
          browserId={tab.browserId}
          entries={recentHistory.entries}
          onNavigate={navigateFromAddress}
          onClose={() => setHistoryOpen(false)}
          onError={(action, error) => failToolbarAction(action, error)}
        />
      ) : null}
    </div>
  );
}
