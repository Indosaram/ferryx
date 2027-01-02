import { invoke, isTauri } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { notePageFocused } from "./browserPageFocus";
import { loadBrowserSettings, resolveSupportedBrowserProfileId, setChromiumEngineAvailable, type BrowserSettingsState } from "./browserSettings";
import { openClearingLayoutFailure } from "../state/browserSessionFailures";
import type {
  BrowserActOutcome,
  BrowserAutomationRequest,
  BrowserAutomationSnapshot,
  BrowserSessionSummary,
  BrowserState,
  CreateBrowserRequest,
  LogicalRect,
} from "./types";

export const BROWSER_SESSION_CREATED_EVENT = "browser_session_created";
export const BROWSER_OPEN_REQUESTED_EVENT = "browser_open_requested";
export const BROWSER_DOWNLOAD_REQUESTED_EVENT = "browser_download_requested";
export const BROWSER_DOWNLOAD_UPDATED_EVENT = "browser_download_updated";
export const BROWSER_SHORTCUT_REQUESTED_EVENT = "browser_shortcut_requested";
export const BROWSER_ELEMENT_PICKED_EVENT = "browser_element_picked";
export const BROWSER_LINK_CLICKED_EVENT = "browser_link_clicked";
export const BROWSER_SHORTCUT_EVENT = "ferryx:browser-shortcut";

export type BrowserSessionCreatedPayload = {
  browser: {
    browserId: string;
    webviewLabel: string;
    workspaceId?: string | null;
    worktreePath?: string | null;
    profileId: string;
    generation: number;
    url: string;
    title?: string | null;
    loading: boolean;
    canGoBack: boolean;
    canGoForward: boolean;
    zoomFactor: number;
    loadError?: string | null;
    loadErrorCode?: import("./types").BrowserLoadErrorCode | null;
    privateProfileDegraded?: boolean;
    visible: boolean;
    engine?: import("./types").BrowserEngine;
    sessionSequence?: number;
  };
  workspaceId?: string | null;
  /** The page asked for a background tab (middle-click on CEF): add it without taking focus. */
  background?: boolean;
};

export type BrowserOpenRequestedPayload = {
  browserId: string;
  targetUrl: string;
  profileId: string;
  worktreePath?: string | null;
  /** The id to create the tab with, when the host already bound it (a native new-window tab). */
  newBrowserId?: string | null;
};

export type BrowserDownloadRequestedPayload = {
  browserId: string;
  targetUrl: string;
  /** The host could not attribute the request to the user: nothing is fetched until the user
   * confirms with Save. Absent means a user-initiated download. */
  requiresConfirmation?: boolean;
};

export type DownloadStatus = "pending" | "inProgress" | "paused" | "completed" | "failed" | "cancelled";
export type DownloadFailureKind = "diskFull" | "accessDenied" | "network" | "server" | "other";

export interface DownloadRecord {
  id: string;
  url: string;
  filePath: string;
  status: DownloadStatus;
  totalBytes?: number | null;
  receivedBytes: number;
  error?: string | null;
  createdAtMs: number;
  updatedAtMs: number;
  /** False until the engine hands over a way to stop the download (a system-webview download
   * on an OS without the hook, or before its hook attached); absent means cancellable. */
  canCancel?: boolean;
  /** The engine can pause and resume it (Chromium, WebView2, WKWebView; never WebKitGTK). */
  canPause?: boolean;
  failure?: DownloadFailureKind | null;
  /** The tab that started the download; absent or null when no tab owns it. */
  browserId?: string | null;
}

export type BrowserShortcutAction =
  | "focus-address"
  | "bookmark-page"
  | "show-history"
  | "pick-element"
  | "search-suggestions"
  | "reload"
  | "reload-hard"
  | "back"
  | "forward"
  | "find"
  | "reader-toggle"
  | "zoom-in"
  | "zoom-out"
  | "zoom-reset"
  | "tab-next"
  | "tab-previous"
  | "tab-cycle-next"
  | "tab-cycle-previous"
  | "tab-select-1"
  | "tab-select-2"
  | "tab-select-3"
  | "tab-select-4"
  | "tab-select-5"
  | "tab-select-6"
  | "tab-select-7"
  | "tab-select-8"
  | "tab-select-9"
  | "tab-new-terminal"
  | "tab-close"
  | "command-palette"
  | "sidebar-toggle"
  | "settings-toggle"
  | "split-right"
  | "split-down"
  | `workspace-select-${1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9}`
  | `activity-mode-${1 | 2 | 3 | 4 | 5}`
  // Native only: Control released while a guest owns focus (commits the Maho tab switcher).
  | "control-released";

export const BROWSER_TAB_SHORTCUT_EVENT = "ferryx:browser-tab-shortcut";

export type BrowserTabShortcutDetail =
  | { action: "tab-next" }
  | { action: "tab-previous" }
  | { action: `tab-select-${1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9}` };

export function isBrowserTabShortcutAction(action: string): action is BrowserTabShortcutDetail["action"] {
  return (
    action === "tab-next" ||
    action === "tab-previous" ||
    (action.startsWith("tab-select-") &&
      (() => {
        const digit = Number(action.slice("tab-select-".length));
        return Number.isInteger(digit) && digit >= 1 && digit <= 9;
      })())
  );
}

export function browserTabSelectIndex(action: string): number | null {
  if (!action.startsWith("tab-select-")) return null;
  const digit = Number(action.slice("tab-select-".length));
  return Number.isInteger(digit) && digit >= 1 && digit <= 9 ? digit - 1 : null;
}

export function browserWorkspaceSelectIndex(action: string): number | null {
  if (!action.startsWith("workspace-select-")) return null;
  const digit = Number(action.slice("workspace-select-".length));
  return Number.isInteger(digit) && digit >= 1 && digit <= 9 ? digit - 1 : null;
}

export function browserActivityModeIndex(action: string): number | null {
  if (!action.startsWith("activity-mode-")) return null;
  const digit = Number(action.slice("activity-mode-".length));
  return Number.isInteger(digit) && digit >= 1 && digit <= 5 ? digit - 1 : null;
}

export type BrowserShortcutRequestedPayload = {
  browserId: string;
  action: BrowserShortcutAction;
};

export type BrowserElementPickedPayload = {
  browserId: string;
};

export type BrowserLinkClickedPayload = {
  browserId: string;
  targetUrl: string;
  modifier: boolean;
  /** The anchor asked for a new browsing context (`target="_blank"`). */
  blank?: boolean;
  /** Open the new tab without taking focus. */
  background?: boolean;
  profileId?: string;
  worktreePath?: string;
};

/** App-webview shortcuts always address one native browser, never broadcast an action. */
export type BrowserShortcutDomEvent = CustomEvent<BrowserShortcutRequestedPayload>;

export type BrowserFindResult = {
  matchCount: number;
  found: boolean;
};

export type BrowserSnapshotCapability = {
  supported: boolean;
  formats: string[];
  /** Element picking: native snapshots AND this tab's isolated-world bridge. */
  pick: boolean;
};
export type BrowserDesignDomElement = { id: string; tag: string; bounds: [number, number, number, number]; text?: string | null };
export type BrowserDesignSnapshot = {
  session_id: string;
  timestamp_ms: number;
  screenshot_png_base64: string;
  outer_html?: string;
  css?: string;
  dom_elements: BrowserDesignDomElement[];
  /** The picked element's ref in a Chromium tab's observe store (what `browser observe` calls it). */
  element_ref?: string;
};
export type DesignFeedbackDelivery = { pngPath: string; prompt: string; bytesWritten: number };
export type DesignFeedbackTarget = { sessionId: string; label: string; workspaceId: string };
export async function deliverDesignFeedback(request: { sessionId: string; memo: string; snapshot: BrowserDesignSnapshot; workspaceId?: string }): Promise<DesignFeedbackDelivery> {
  return invoke<DesignFeedbackDelivery>("cmd_design_feedback_deliver", request);
}

export async function captureBrowserThumbnail(browserId: string): Promise<string> {
  return invoke<string>("cmd_browser_capture_thumbnail", { browserId });
}

/** A page-sized still, in device pixels, for the pane to show while an overlay hides the page. */
export async function captureBrowserStill(browserId: string, width: number, height: number): Promise<string> {
  return invoke<string>("cmd_browser_capture_still", { browserId, width, height });
}

const browserLifecycleQueues = new Map<string, Promise<void>>();

function enqueueBrowserLifecycle(browserId: string, operation: () => Promise<void>): Promise<void> {
  const previous = browserLifecycleQueues.get(browserId) ?? Promise.resolve();
  // `previous` is awaited only for ordering, never to inspect its outcome: its rejection was
  // already delivered to the caller that enqueued that step (setBrowserVisible's only caller is
  // BrowserPane's updateVisibility, which reports it as a display error, and every closeBrowser
  // caller awaits the returned promise or collects it with Promise.allSettled). Dropping it here
  // therefore cannot hide a failure from anyone, while a failed step must not stall the queue.
  const next = previous.catch(() => undefined).then(operation);
  browserLifecycleQueues.set(browserId, next);

  const clearIfCurrent = () => {
    if (browserLifecycleQueues.get(browserId) === next) {
      browserLifecycleQueues.delete(browserId);
    }
  };
  void next.then(clearIfCurrent, clearIfCurrent);

  return next;
}

function isBrowserNotFoundError(err: unknown): boolean {
  // The backend serializes IpcErrorCode as SCREAMING_SNAKE_CASE
  // (crates/ferryx-foundation/src/ipc_error.rs), so the structured code is authoritative.
  // Matching on message prose would silently stop working the moment the
  // wording changes, which this project's IPC contract forbids.
  if (!err) return false;
  if (typeof err === "object") {
    return (err as Record<string, unknown>).code === "BROWSER_NOT_FOUND";
  }
  return false;
}

/** The newest host session sequence seen per browser id, and the creates still on their way. */
const liveSessionSequences = new Map<string, number>();
const pendingCreates = new Map<string, Promise<unknown>>();

/** Records the session a host call or event reported, keeping the newest one per id. */
export function noteBrowserSession(state: Pick<BrowserState, "browserId" | "sessionSequence">): void {
  if (typeof state.sessionSequence !== "number") return;
  const known = liveSessionSequences.get(state.browserId);
  if (known === undefined || state.sessionSequence > known) liveSessionSequences.set(state.browserId, state.sessionSequence);
}

/**
 * Runs a create, recording its session and, for a known id, its in-flight answer; a create that
 * succeeds clears the id's layout failure (see `openClearingLayoutFailure`).
 */
function trackCreate(browserId: string | null | undefined, create: () => Promise<BrowserState>): Promise<BrowserState> {
  const recorded = (browserId ? openClearingLayoutFailure(browserId, create) : create()).then((state) => {
    noteBrowserSession(state);
    return state;
  });
  if (!browserId) return recorded;
  const settled = recorded.then(() => undefined, () => undefined);
  pendingCreates.set(browserId, settled);
  void settled.then(() => {
    if (pendingCreates.get(browserId) === settled) pendingCreates.delete(browserId);
  });
  return recorded;
}

/** Settles once a create for `browserId` in flight now has answered, or undefined if none is. */
export function pendingBrowserCreate(browserId: string): Promise<unknown> | undefined {
  return pendingCreates.get(browserId);
}

/**
 * A close the host sent for a session that has since been replaced under the same id (a
 * suspended row reactivated, a split or restore re-created it). Ending the id now would end the
 * new session. A payload without a sequence (an older host) is never treated as superseded.
 */
export function isSupersededBrowserClose(payload: BrowserCloseRequestedPayload): boolean {
  if (typeof payload.sessionSequence !== "number") return false;
  const known = liveSessionSequences.get(payload.browserId);
  return known !== undefined && known > payload.sessionSequence;
}

/**
 * The profile a new tab opens with. Named profiles are supported unconditionally across all
 * desktop platforms under Chromium (CEF).
 */
async function resolveCreateProfileId(requested: string | null | undefined, settings: BrowserSettingsState): Promise<string> {
  return resolveSupportedBrowserProfileId(requested, settings);
}

/**
 * A create request with the profile and zoom a new session gets: the request's own, else the
 * store tab's, its Space's, then the settings default. Callers looping over many tabs can pass
 * preloaded `settings` and `state` via `context` to avoid repeating `localStorage` reads.
 */
export async function resolveCreateRequest<T extends CreateBrowserRequest>(
  request: T,
  context?: { settings?: BrowserSettingsState; state?: { tabs: Record<string, { profileId?: string; spaceId: string }>; spaces: Record<string, { profileId?: string }>; activeSpaceId: string } },
): Promise<T & { profile: string; zoomFactor: number }> {
  const settings = context?.settings ?? loadBrowserSettings();
  const state = context?.state ?? (await import("../state/browserStore")).browserStore.getState();
  const tab = request.browserId ? state.tabs[request.browserId] : undefined;
  const profile = await resolveCreateProfileId(request.profile ?? tab?.profileId ?? state.spaces[tab?.spaceId ?? state.activeSpaceId]?.profileId ?? settings.defaultProfileId, settings);
  const zoomFactor = request.zoomFactor ?? settings.defaultZoom / 100;
  return { ...request, profile, zoomFactor };
}

export async function createBrowser(request: CreateBrowserRequest): Promise<BrowserState> {
  // Tracked from the first await, so a close arriving while the profile resolves waits for it.
  const created = await trackCreate(request.browserId, async () => {
    return invoke<BrowserState>("cmd_browser_create", {
      request: await resolveCreateRequest(request),
    });
  });
  // The host focuses a page it creates shown and does not report that as a user focus.
  if (request.browserId && request.visible !== false) notePageFocused(request.browserId);
  return created;
}

export async function ensureBrowser(request: CreateBrowserRequest & { browserId: string }): Promise<BrowserState> {
  let existing: BrowserState;
  try {
    // An adopted live session clears a stale layout failure just as a create does.
    existing = await openClearingLayoutFailure(request.browserId, () => getBrowserState(request.browserId));
  } catch (error) {
    if (!isBrowserNotFoundError(error)) throw error;
    return createBrowser(request);
  }
  noteBrowserSession(existing);
  return existing;
}

export async function navigateBrowser(browserId: string, url: string): Promise<void> {
  return invoke<void>("cmd_browser_navigate", { browserId, url });
}

export async function goBackBrowser(browserId: string): Promise<void> {
  return invoke<void>("cmd_browser_go_back", { browserId });
}

export async function goForwardBrowser(browserId: string): Promise<void> {
  return invoke<void>("cmd_browser_go_forward", { browserId });
}

/** `ignoreCache` asks the platform engine to revalidate instead of serving the HTTP cache
 * (macOS `reloadFromOrigin`, Linux `reload_bypass_cache`; the backend refuses it elsewhere). */
export type BrowserReloadOptions = {
  ignoreCache?: boolean;
};

export async function reloadBrowser(browserId: string, options?: BrowserReloadOptions): Promise<void> {
  return invoke<void>("cmd_browser_reload", { browserId, ignoreCache: options?.ignoreCache ?? false });
}

function isWebviewNotFoundError(err: unknown): boolean {
  // Structured code only, for the same reason as isBrowserNotFoundError.
  if (!err) return false;
  if (typeof err === "object") {
    return (err as Record<string, unknown>).code === "WEBVIEW_NOT_FOUND";
  }
  return false;
}

export type BrowserDisplayOperation = "bounds" | "visibility";

export type BrowserDisplayError = {
  operation: BrowserDisplayOperation;
  code: string;
};

export type BrowserCookieImportFailureReason =
  | "no-profile"
  | "no-tab"
  | "keychain-denied"
  | "no-cookies"
  | "unsupported-platform"
  | "app-bound-key-refused"
  | "cookie-import-failed";

export type BrowserCookieImportErrorPayload = {
  code?: string;
  message?: string;
  details?: {
    reason?: BrowserCookieImportFailureReason | string;
    [key: string]: unknown;
  } | null;
};

export function extractBrowserCookieImportReason(err: unknown): BrowserCookieImportFailureReason | string | null {
  if (!err || typeof err !== "object") return null;
  const details = (err as Record<string, unknown>).details;
  if (details && typeof details === "object" && details !== null) {
    const reason = (details as Record<string, unknown>).reason;
    if (typeof reason === "string" && reason.trim()) {
      return reason.trim();
    }
  }
  return null;
}

export function getBrowserCookieImportActionableMessage(
  reason: BrowserCookieImportFailureReason | string,
): string | null {
  switch (reason) {
    case "no-tab":
      return "Open a browser tab using this profile before importing cookies.";
    case "keychain-denied":
      return "Allow Keychain access in the macOS prompt to import cookies.";
    case "no-profile":
      return "Browser profile directory or cookie database was not found.";
    case "no-cookies":
      return "No importable cookies found in the selected profile.";
    case "app-bound-key-refused":
      // The browser's elevation service refuses its app-bound key to any caller but Chrome
      // itself, so its app-bound cookies cannot be read on this machine. The rest still import.
      return "Chrome refused to release its app-bound cookies to Ferryx, so those were skipped; sign in again on the sites that need them.";
    case "unsupported-platform":
      return "Installed browser cookie import is not supported on this platform.";
    case "cookie-import-failed":
      return "Failed to import cookies from browser profile.";
    default:
      return null;
  }
}

/** One class of rows an import left unapplied even though the import succeeded: today the
 * browser refusing its app-bound (`v20`) key while the profile's `v10` cookies still imported. */
export type InstalledBrowserCookiesImportBlock = {
  reason: BrowserCookieImportFailureReason | string;
  /** How many rows the block left unapplied. */
  skippedCount?: number;
  /** The measured COM status behind the block, `0x`-prefixed. */
  hresult?: string | null;
};

export type InstalledBrowserCookiesImportResult = {
  importedCount: number;
  skippedCount: number;
  /** Absent when nothing was blocked; the reason the rest of the rows were skipped when present. */
  blocked?: InstalledBrowserCookiesImportBlock | null;
};

/** The user-facing reason a successful import still skipped rows, or `null` when none were.
 * The refusal reaches the shell as typed data on the success path, so it must never be dropped. */
export function describeInstalledCookieImportBlock(
  blocked: InstalledBrowserCookiesImportBlock | null | undefined,
): string | null {
  if (!blocked || typeof blocked !== "object") return null;
  const reason = typeof blocked.reason === "string" ? blocked.reason.trim() : "";
  if (!reason) return null;
  return (
    getBrowserCookieImportActionableMessage(reason) ??
    "Some cookies could not be imported."
  );
}

export function formatBrowserCookieImportError(err: unknown): string {
  const reason = extractBrowserCookieImportReason(err);
  if (reason) {
    const actionable = getBrowserCookieImportActionableMessage(reason);
    if (actionable) return actionable;
  }
  return "Couldn't import cookies.";
}

export function extractBrowserErrorCode(err: unknown): string {
  if (!err) return "UNKNOWN_ERROR";
  if (typeof err === "object") {
    const code = (err as Record<string, unknown>).code;
    if (typeof code === "string" && code.trim()) return code.trim();
    if (err instanceof Error && err.message) return err.message.trim();
    const message = (err as Record<string, unknown>).message;
    if (typeof message === "string" && message.trim()) return message.trim();
  }
  if (typeof err === "string" && err.trim()) {
    return err.trim();
  }
  return "UNKNOWN_ERROR";
}

/** Whether a failed download IPC call left a registry record, i.e. its failure is on the
 * downloads shelf. The host sets `details.downloadRegistered` from the registry itself. */
export function browserDownloadErrorRegistered(err: unknown): boolean {
  if (!err || typeof err !== "object") return false;
  const details = (err as Record<string, unknown>).details;
  return !!details && typeof details === "object" && (details as Record<string, unknown>).downloadRegistered === true;
}

export async function setBrowserBounds(
  browserId: string,
  bounds: LogicalRect,
  retries = 5,
  delayMs = 50,
): Promise<void> {
  for (let attempt = 0; attempt <= retries; attempt++) {
    try {
      return await invoke<void>("cmd_browser_set_bounds", { browserId, bounds });
    } catch (error) {
      if (attempt < retries && isWebviewNotFoundError(error)) {
        await new Promise((resolve) => setTimeout(resolve, delayMs));
        continue;
      }
      throw error;
    }
  }
}

export function setBrowserVisible(browserId: string, visible: boolean): Promise<void> {
  return enqueueBrowserLifecycle(browserId, () => invoke<void>("cmd_browser_set_visible", { browserId, visible }));
}

export type BrowserPageScrollState = {
  x: number;
  y: number;
  url: string;
};

export async function getBrowserPageScroll(browserId: string): Promise<BrowserPageScrollState | null> {
  try {
    return await invoke<BrowserPageScrollState>("cmd_browser_get_scroll", { browserId });
  } catch {
    return null;
  }
}

export async function setBrowserPageScroll(
  browserId: string,
  x: number,
  y: number,
  expectedUrl?: string,
): Promise<boolean> {
  try {
    return await invoke<boolean>("cmd_browser_set_scroll", {
      browserId,
      x,
      y,
      ...(expectedUrl ? { expectedUrl } : {}),
    });
  } catch {
    return false;
  }
}

export async function setBrowserZoom(browserId: string, zoomFactor: number): Promise<number> {
  return invoke<number>("cmd_browser_set_zoom", { browserId, zoomFactor });
}

/** The app theme web content follows. */
export type BrowserAppearance = {
  dark: boolean;
  /** The app theme is "system": engines follow the OS scheme; `dark` is its value right now. */
  system?: boolean;
  /** `#rrggbb` painted behind a page before it draws. */
  background?: string | null;
};

export async function setBrowserAppearance(appearance: BrowserAppearance): Promise<void> {
  return invoke<void>("cmd_browser_set_appearance", { appearance });
}

export const BROWSER_CHALLENGE_EVENT = "browser_challenge";
export const BROWSER_NEW_WINDOW_OFFER_EVENT = "browser_new_window_offer";
export const BROWSER_ENGINE_CRASHED_EVENT = "browser_engine_crashed";

export type BrowserChallengeKind = "certificate" | "credentials";

/** A page needs the user's answer (untrusted certificate, HTTP auth) before its load goes on. */
export type BrowserChallenge = {
  browserId: string;
  challengeId: string;
  kind: BrowserChallengeKind;
  host: string;
  realm?: string | null;
  detail?: string | null;
};

export type BrowserChallengeAnswer =
  | { action: "proceed" }
  | { action: "cancel" }
  | { action: "credentials"; username: string; password: string };

export async function answerBrowserChallenge(
  browserId: string,
  challengeId: string,
  answer: BrowserChallengeAnswer,
): Promise<void> {
  return invoke<void>("cmd_browser_answer_challenge", { browserId, challengeId, answer });
}

export function onBrowserChallenge(listener: (challenge: BrowserChallenge) => void): Promise<UnlistenFn> {
  return listen<BrowserChallenge>(BROWSER_CHALLENGE_EVENT, (event) => listener(event.payload));
}

export type BrowserSchemeKind = "web" | "external";

/** A new window or external link the page asked for without a proven user gesture. */
export type BrowserNewWindowOffer = {
  browserId: string;
  url: string;
  schemeKind: BrowserSchemeKind;
};

/** Hands a confirmed external-scheme URL (mailto:, tel:, ...) to the OS handler. */
export async function openExternalScheme(browserId: string, url: string): Promise<void> {
  return invoke<void>("cmd_browser_open_external_scheme", { browserId, url });
}

/** The offer prompt for `url` was dismissed or expired, so the tab may offer another link. */
export async function dismissNewWindowOffer(browserId: string, url: string): Promise<void> {
  return invoke<void>("cmd_browser_dismiss_new_window_offer", { browserId, url });
}

/** The UI will not create native new-window tab `newBrowserId` for opener `browserId`, so the
 * host drops the popup link and claim it made for that tab. */
export async function declineNativePopup(browserId: string, newBrowserId: string): Promise<void> {
  return invoke<void>("cmd_browser_decline_native_popup", { browserId, newBrowserId });
}

export function onBrowserNewWindowOffer(listener: (offer: BrowserNewWindowOffer) => void): Promise<UnlistenFn> {
  return listen<BrowserNewWindowOffer>(BROWSER_NEW_WINDOW_OFFER_EVENT, (event) => listener(event.payload));
}

export type BrowserEngineCrashedPayload = {
  profile: string;
  tabs: Array<{ browserId: string; url: string }>;
  /** False once the host stopped restarting the engine. */
  willRetry: boolean;
};

export function onBrowserEngineCrashed(
  listener: (payload: BrowserEngineCrashedPayload) => void,
): Promise<UnlistenFn> {
  return listen<BrowserEngineCrashedPayload>(BROWSER_ENGINE_CRASHED_EVENT, (event) => listener(event.payload));
}

export async function focusBrowser(browserId: string, options: { address?: boolean } = {}): Promise<void> {
  await invoke<void>("cmd_browser_focus", { browserId, address: options.address ?? false });
  notePageFocused(browserId);
}

/**
 * Moves OS keyboard focus from a native page view back to the app webview. Call it before
 * focusing an app input that must take typed keys while a page is shown.
 */
export async function focusAppWebview(): Promise<void> {
  return invoke<void>("cmd_browser_focus_app");
}

export async function openBrowserDevtools(browserId: string): Promise<void> {
  return invoke<void>("cmd_browser_open_devtools", { browserId });
}

export async function injectBrowserElementPicker(browserId: string): Promise<void> {
  return invoke<void>("cmd_browser_inject_element_picker", { browserId });
}

export async function removeBrowserElementPicker(browserId: string): Promise<void> {
  return invoke<void>("cmd_browser_remove_element_picker", { browserId });
}

export async function finishBrowserElementPick(browserId: string): Promise<BrowserDesignSnapshot> {
  return invoke<BrowserDesignSnapshot>("cmd_browser_finish_element_pick", { browserId });
}

export type PickedBoundingRect = {
  x: number;
  y: number;
  width: number;
  height: number;
};

export type PickedElementPayload = {
  selector: string;
  tagName: string;
  outerHtml: string;
  outerHtmlTruncated?: boolean;
  computedStyles: Record<string, string>;
  boundingRect: PickedBoundingRect;
  pageUrl: string;
  pageTitle: string;
  devicePixelRatio?: number;
  elementRef?: string;
  screenshotPngBase64?: string;
};

export async function startBrowserElementPick(browserId: string): Promise<void> {
  return invoke<void>("cmd_browser_pick_element_start", { browserId });
}

export async function cancelBrowserElementPick(browserId: string): Promise<void> {
  return invoke<void>("cmd_browser_pick_element_cancel", { browserId });
}

export async function finishBrowserDesignElementPick(browserId: string): Promise<PickedElementPayload> {
  return invoke<PickedElementPayload>("cmd_browser_pick_element_finish", { browserId });
}

export async function pickBrowserElementAtPoint(
  browserId: string,
  x: number,
  y: number,
): Promise<PickedElementPayload> {
  return invoke<PickedElementPayload>("cmd_browser_pick_element_at_point", { browserId, x, y });
}

export type ExternalChromeTarget = {
  id: string;
  title: string;
  url: string;
  targetType: string;
  webSocketDebuggerUrl: string;
  description?: string | null;
  faviconUrl?: string | null;
};

export type ExternalChromeAuthWallSignal = {
  targetId: string;
  initialUrl: string;
  currentUrl: string;
  pageTitle: string;
  registrableDomain?: string | null;
  hasPasswordField: boolean;
  statusCode?: number | null;
  handoffOutcome: "works" | "refused" | "unknown";
  signInBlock: SignInBlock;
  reason: string;
};

export async function listExternalChromeTargets(
  options?: { enabled?: boolean; port?: number },
): Promise<ExternalChromeTarget[]> {
  const settings = loadBrowserSettings();
  const enabled = options?.enabled ?? settings.externalChromeEnabled;
  const port = options?.port ?? settings.externalChromePort;
  return invoke<ExternalChromeTarget[]>("cmd_browser_external_chrome_list_targets", {
    enabled,
    port,
  });
}

export async function inspectExternalChromeAuthWall(
  targetId: string,
  initialUrl: string,
  options?: { enabled?: boolean; port?: number },
): Promise<ExternalChromeAuthWallSignal | null> {
  const settings = loadBrowserSettings();
  const enabled = options?.enabled ?? settings.externalChromeEnabled;
  const port = options?.port ?? settings.externalChromePort;
  return invoke<ExternalChromeAuthWallSignal | null>("cmd_browser_external_chrome_check_auth_wall", {
    enabled,
    port,
    targetId,
    initialUrl,
  });
}

/** Reports whether this build can capture native webview snapshots (macOS today) and which
 * encodings it supports, so platform-limited affordances can be gated instead of offered dead. */
export async function getBrowserSnapshotCapability(browserId?: string): Promise<BrowserSnapshotCapability> {
  return invoke<BrowserSnapshotCapability>("cmd_browser_snapshot_capability", { browserId: browserId ?? null });
}

/** Event the host emits for each tab whose Now Playing state changed. */
export const BROWSER_MEDIA_STATE_EVENT = "browser_media_state";

/** One page report of what a tab is playing. Every string is page text and display-only. */
export type BrowserMediaStatePayload = {
  browserId: string;
  title: string;
  artist: string;
  album: string;
  artworkUrl: string;
  playing: boolean;
  muted: boolean;
  hasMedia: boolean;
  /** Identity of the page's media session; a new track in the same tab is a new id. */
  sessionId?: string;
  positionMs?: number;
  durationMs?: number;
  canSeek?: boolean;
  canPrevious?: boolean;
  canNext?: boolean;
};

/** The media controls the host accepts. A closed set, matching the Rust command. */
export type BrowserMediaControlAction =
  | "play"
  | "pause"
  | "toggle"
  | "mute"
  | "unmute"
  | "seek"
  | "previous"
  | "next";

/** What the page reported back for one control. */
export type BrowserMediaControlOutcome = {
  action: string;
  applied: boolean;
  playing?: boolean;
  muted?: boolean;
  hasMedia?: boolean;
  reason?: string | null;
};

/**
 * Drives the tab's dominant media element. `positionMs` is required for `seek` (the host refuses a
 * seek without one) and ignored for every other action. A refusal is reported in-band through
 * `applied`/`reason`; a transport failure rejects with the host's structured IPC error.
 */
export async function controlBrowserMediaSession(
  browserId: string,
  action: BrowserMediaControlAction,
  positionMs?: number,
): Promise<BrowserMediaControlOutcome> {
  return invoke<BrowserMediaControlOutcome>("cmd_browser_media_control", {
    browserId,
    action,
    positionMs: action === "seek" ? Math.max(0, Math.round(positionMs ?? 0)) : null,
  });
}

/** Subscribes to `browser_media_state`; resolves to the unlisten function. */
export function listenBrowserMediaState(
  listener: (state: BrowserMediaStatePayload) => void,
): Promise<UnlistenFn> {
  return listen<BrowserMediaStatePayload>(BROWSER_MEDIA_STATE_EVENT, (event) => listener(event.payload));
}

export async function getBrowserState(browserId: string): Promise<BrowserState> {
  return invoke<BrowserState>("cmd_browser_get_state", { browserId });
}

/**
 * Ends `browserId`'s session. With `sessionSequence` (the session a host close event named),
 * the host leaves a session created again under the id since then running.
 */
export function closeBrowser(browserId: string, sessionSequence?: number): Promise<void> {
  const args = typeof sessionSequence === "number" ? { browserId, sessionSequence } : { browserId };
  return enqueueBrowserLifecycle(browserId, () => invoke<void>("cmd_browser_close", args));
}

export async function listBrowsers(): Promise<BrowserSessionSummary[]> {
  return invoke<BrowserSessionSummary[]>("cmd_browser_list");
}

/** A tab the UI holds without a session, as the host lists it and a lease recreates it. */
export type SuspendedBrowser = CreateBrowserRequest & {
  browserId: string;
  title?: string;
};

/** Replaces the host's list of tabs without a session (`ferryx browser list` shows them). */
export async function setSuspendedBrowsers(tabs: SuspendedBrowser[]): Promise<void> {
  return invoke<void>("cmd_browser_set_suspended", { tabs });
}

export const BROWSER_SESSION_RESUMED_EVENT = "browser_session_resumed";

/** The host created the session of a suspended tab (a controller leased it). */
export function onBrowserSessionResumed(listener: (payload: { browserId: string }) => void): Promise<UnlistenFn> {
  return listen<{ browserId: string }>(BROWSER_SESSION_RESUMED_EVENT, (event) => listener(event.payload));
}

/**
 * The on-demand Chromium engine: "unsupported" on platforms without a build. `inactive` names
 * why an installed engine cannot run in this session ("wayland-session": a native Wayland
 * compositor cannot show its off-screen tabs), in which case tabs stay on the system webview;
 * `inactiveDetail` is the typed cause (`no-wp-viewporter`, `no-wl-shm`, `no-wl-subcompositor`,
 * `no-wayland-surface`, `osr-disabled`).
 */
export type BrowserEngineStatus =
  | { state: "unsupported" }
  | { state: "notInstalled" }
  | { state: "installed"; version: string; previous?: string | null; inactive?: string; inactiveDetail?: string };

export async function getBrowserEngineStatus(): Promise<BrowserEngineStatus> {
  return invoke<BrowserEngineStatus>("cmd_browser_engine_status");
}

/** Triggers startup bundled-engine warmup via `cmd_browser_engine_status`; errors are ignored. */
export async function syncChromiumEngineAvailability(): Promise<void> {
  try {
    const status = await getBrowserEngineStatus();
    setChromiumEngineAvailable(status?.state === "installed");
  } catch {
    // Status unavailable; tab creation still auto-provisions CEF on demand.
  }
}

export async function installBrowserEngine(): Promise<BrowserEngineStatus> {
  return invoke<BrowserEngineStatus>("cmd_browser_engine_install");
}

/**
 * Installs the engine staged inside the app's resources (release bundles), without a download.
 * A bundle without the payload, or one whose payload fails verification, reports `notInstalled`;
 * the caller then offers the on-demand `installBrowserEngine`, which stays the upgrade channel.
 */
export async function installBundledBrowserEngine(): Promise<BrowserEngineStatus> {
  return invoke<BrowserEngineStatus>("cmd_browser_engine_install_bundled");
}

/**
 * The install path every UI install surface uses: try the engine staged inside the app's
 * resources first, so a clean machine's first run needs no download, and only when that reports
 * `notInstalled` (no payload in this build, or its payload failed verification) fall back to the
 * on-demand download, which stays the upgrade channel. An engine already active is reported
 * `installed` by the bundled command without a reinstall, so this never installs twice.
 */
export async function installBrowserEngineBundledFirst(): Promise<BrowserEngineStatus> {
  const bundled = await installBundledBrowserEngine().catch(() => ({ state: "notInstalled" }) as BrowserEngineStatus);
  if (bundled.state !== "notInstalled") return bundled;
  return installBrowserEngine();
}

export async function removeBrowserEngine(): Promise<BrowserEngineStatus> {
  return invoke<BrowserEngineStatus>("cmd_browser_engine_remove");
}

/** Makes the previously installed engine active again. */
export async function rollbackBrowserEngine(): Promise<BrowserEngineStatus> {
  return invoke<BrowserEngineStatus>("cmd_browser_engine_rollback");
}

/** What the on-demand manifest offers: `latest` is its engine version, `available` whether it differs from the active one. */
export type BrowserEngineUpdateCheck = { latest: string; available: boolean };

/** Reads the signed on-demand manifest (the upgrade channel beside the bundled engine). The only engine call that reaches the network without installing. */
export async function checkBrowserEngineUpdate(): Promise<BrowserEngineUpdateCheck> {
  return invoke<BrowserEngineUpdateCheck>("cmd_browser_engine_check_update");
}

/**
 * Why an engine install failed, from the structured IPC error: `details.reason` of a
 * BROWSER_ENGINE_INSTALL_FAILED error (badSignature, unsigned, checksumMismatch, partial,
 * oversized, diskFull, versionMismatch, network, ...), else the error code.
 */
export type BrowserEngineFailure = { code: string; reason: string | null; message: string | null };

export function parseBrowserEngineFailure(err: unknown): BrowserEngineFailure {
  const code = extractBrowserErrorCode(err);
  if (!err || typeof err !== "object") return { code, reason: null, message: null };
  const record = err as Record<string, unknown>;
  const details = record.details;
  const reason =
    details && typeof details === "object" && typeof (details as Record<string, unknown>).reason === "string"
      ? ((details as Record<string, unknown>).reason as string)
      : null;
  const message = typeof record.message === "string" && record.message.trim() ? record.message.trim() : null;
  return { code, reason, message };
}

export async function importBrowserCookies(profileId: string, filePath: string): Promise<number> {
  const result = await invoke<{ importedCount: number }>("cmd_browser_import_cookies", {
    request: { profileId, filePath },
  });
  return result.importedCount;
}

export async function importInstalledBrowserCookies(
  profileId: string,
  source: "chrome" | "edge",
  sourceProfile?: string,
): Promise<InstalledBrowserCookiesImportResult> {
  return invoke<InstalledBrowserCookiesImportResult>(
    "cmd_browser_import_installed_cookies",
    {
      request: {
        profileId,
        source,
        sourceProfile,
      },
    },
  );
}

export async function openExternalUrl(url: string): Promise<void> {
  return invoke<void>("cmd_browser_open_external", { url });
}

export async function openContactUri(url: string): Promise<void> {
  return invoke<void>("cmd_browser_open_contact_uri", { url });
}

export async function findBrowser(
  browserId: string,
  query: string,
  backwards = false,
): Promise<BrowserFindResult> {
  return invoke<BrowserFindResult>("cmd_browser_find", { browserId, query, backwards });
}

export async function clearBrowserFind(browserId: string): Promise<void> {
  return invoke<void>("cmd_browser_clear_find", { browserId });
}

export async function downloadBrowserUrl(url: string, filePath: string): Promise<void> {
  return invoke<void>("cmd_browser_download", { url, filePath });
}

export async function downloadBrowserUrlWithSession(
  browserId: string,
  url: string,
  filePath: string,
): Promise<DownloadRecord> {
  return invoke<DownloadRecord>("cmd_browser_download_with_cookies", {
    request: { url, filePath, browserId },
  });
}

/** Saves `url` with the tab's session into the download folder (Settings, else the OS one). */
export async function downloadBrowserUrlToFolder(browserId: string, url: string): Promise<DownloadRecord> {
  return invoke<DownloadRecord>("cmd_browser_download_to_folder", { browserId, url });
}

/** Shows a saved download in the OS file manager (Finder, Explorer, the Linux file manager). */
export async function revealDownloadedFile(path: string): Promise<void> {
  return invoke<void>("cmd_path_reveal", { path });
}

/** Every record in the download registry. */
export async function listBrowserDownloads(): Promise<DownloadRecord[]> {
  return invoke<DownloadRecord[]>("cmd_browser_download_list");
}

export function onBrowserDownloadUpdated(
  listener: (payload: DownloadRecord) => void,
): Promise<UnlistenFn> {
  return listen<DownloadRecord>(BROWSER_DOWNLOAD_UPDATED_EVENT, (event) => listener(event.payload));
}

export function onBrowserOpenRequested(
  listener: (payload: BrowserOpenRequestedPayload) => void,
): Promise<UnlistenFn> {
  return listen<BrowserOpenRequestedPayload>(BROWSER_OPEN_REQUESTED_EVENT, (event) => listener(event.payload));
}

export function onBrowserSessionCreated(
  listener: (payload: BrowserSessionCreatedPayload) => void,
): Promise<UnlistenFn> {
  return listen<BrowserSessionCreatedPayload>(BROWSER_SESSION_CREATED_EVENT, (event) => {
    noteBrowserSession(event.payload.browser);
    listener(event.payload);
  });
}

export function onBrowserDownloadRequested(
  listener: (payload: BrowserDownloadRequestedPayload) => void,
): Promise<UnlistenFn> {
  return listen<BrowserDownloadRequestedPayload>(BROWSER_DOWNLOAD_REQUESTED_EVENT, (event) => listener(event.payload));
}

/**
 * Window-local twin of `browser_shortcut_requested` for actions raised by this webview's own UI
 * (the Maho command bar). A Tauri `emit` reaches every app window, so a sidebar toggle there
 * would also toggle the other windows' sidebars.
 */
const LOCAL_BROWSER_SHORTCUT_REQUESTED_EVENT = "ferryx:browser-shortcut-requested";

/** Delivers `payload` to this window's `onBrowserShortcutRequested` listeners only. */
export function requestBrowserShortcut(payload: BrowserShortcutRequestedPayload): void {
  window.dispatchEvent(new CustomEvent<BrowserShortcutRequestedPayload>(LOCAL_BROWSER_SHORTCUT_REQUESTED_EVENT, { detail: payload }));
}

/** Native guest shortcuts (Tauri event) plus this window's `requestBrowserShortcut` calls. */
export function onBrowserShortcutRequested(
  listener: (payload: BrowserShortcutRequestedPayload) => void,
): Promise<UnlistenFn> {
  const local = (event: Event) => listener((event as CustomEvent<BrowserShortcutRequestedPayload>).detail);
  window.addEventListener(LOCAL_BROWSER_SHORTCUT_REQUESTED_EVENT, local);
  return listen<BrowserShortcutRequestedPayload>(BROWSER_SHORTCUT_REQUESTED_EVENT, (event) => listener(event.payload)).then(
    (unlisten) => () => {
      window.removeEventListener(LOCAL_BROWSER_SHORTCUT_REQUESTED_EVENT, local);
      unlisten();
    },
    (error: unknown) => {
      window.removeEventListener(LOCAL_BROWSER_SHORTCUT_REQUESTED_EVENT, local);
      throw error;
    },
  );
}

export { onBrowserPageFocused, type BrowserPageFocusedPayload } from "./browserPageFocus";

export function onBrowserElementPicked(
  listener: (payload: BrowserElementPickedPayload) => void,
): Promise<UnlistenFn> {
  return listen<BrowserElementPickedPayload>(BROWSER_ELEMENT_PICKED_EVENT, (event) => listener(event.payload));
}

export function onBrowserLinkClicked(
  listener: (payload: BrowserLinkClickedPayload) => void,
): Promise<UnlistenFn> {
  return listen<BrowserLinkClickedPayload>(BROWSER_LINK_CLICKED_EVENT, (event) => listener(event.payload));
}

export async function browserAutomationSnapshot(
  browserId: string,
): Promise<BrowserAutomationSnapshot> {
  return invoke<BrowserAutomationSnapshot>("cmd_browser_automation_snapshot", { browserId });
}

export async function browserAutomationAct(
  request: BrowserAutomationRequest,
): Promise<BrowserActOutcome> {
  return invoke<BrowserActOutcome>("cmd_browser_automation_act", { request });
}

export type BrowserOpenerLink = { browserId: string; handle: string };

/** The opener fields a popup-open event carries; absent for a plain open. */
export type BrowserPopupOpenRequestedPayload = BrowserOpenRequestedPayload & {
  openerBrowserId?: string | null;
  popupHandle?: string | null;
};

export const BROWSER_CLOSE_REQUESTED_EVENT = "browser_close_requested";

/**
 * Why the host reports a session gone. `createFailed` and `engineExited` mean the tab never
 * came up or lost its engine; the tab stays with its error, like a failed restore.
 */
export type BrowserCloseReason = "closed" | "createFailed" | "engineExited";

export type BrowserCloseRequestedPayload = {
  browserId: string;
  /** Absent from an older host: a plain close. */
  reason?: BrowserCloseReason;
  /** The closed session's host sequence; see `isSupersededBrowserClose`. */
  sessionSequence?: number;
};

/**
 * The popup link a popup-open event carries, or undefined when the open was not a popup.
 * Without both fields the tab is created as a normal tab, which is what keeps
 * `window.opener` null in a tab a page did not open. */
export function popupOpenerLink(payload: BrowserOpenRequestedPayload): BrowserOpenerLink | undefined {
  const popup = payload as BrowserPopupOpenRequestedPayload;
  const browserId = popup.openerBrowserId ?? null;
  const handle = popup.popupHandle ?? null;
  if (!browserId || !handle) return undefined;
  return { browserId, handle };
}

/**
 * Creates the tab for a page's `window.open`, linked back to the tab that called it, so the
 * OAuth callback can be routed through the host. */
export async function createPopupBrowser(
  request: CreateBrowserRequest,
  opener: BrowserOpenerLink,
): Promise<BrowserState> {
  // Tracked from the first await, so a close arriving while the profile resolves waits for it.
  return trackCreate(request.browserId, async () => {
    const settings = loadBrowserSettings();
    const profile = await resolveCreateProfileId(request.profile ?? settings.defaultProfileId, settings);
    const zoomFactor = request.zoomFactor ?? settings.defaultZoom / 100;
    return invoke<BrowserState>("cmd_browser_create", {
      request: { ...request, profile, zoomFactor },
      opener,
    });
  });
}

/** The id of the browser tab showing `browserId`, so a host close request can close it. */
export function browserTabIdForBrowserId(
  tabs: ReadonlyArray<{ id: string; kind?: string; browserId?: string }>,
  browserId: string,
): string | null {
  for (const tab of tabs) {
    if (tab.kind === "browser" && tab.browserId === browserId) return tab.id;
  }
  return null;
}

/** A popup's own page called `window.close()`; the host closes that tab. */
export function onBrowserPopupCloseRequested(
  listener: (payload: BrowserCloseRequestedPayload) => void,
): Promise<UnlistenFn> {
  return listen<BrowserCloseRequestedPayload>(BROWSER_CLOSE_REQUESTED_EVENT, (event) => listener(event.payload));
}

export type BrowserStateChangedPayload = {
  browserId: string;
  url: string;
  title?: string | null;
  loading?: boolean;
  loadError?: string | null;
  loadErrorCode?: import("./types").BrowserLoadErrorCode | null;
  privateProfileDegraded?: boolean;
  engine?: import("./types").BrowserEngine;
  /** The engine loads this page past an untrusted certificate the user accepted. */
  certificateOverridden?: boolean;
};

/** The host's view of a browser tab changed: url, title, loading or navigation state. */
export function onBrowserStateChanged(
  listener: (payload: BrowserStateChangedPayload) => void,
): Promise<UnlistenFn> {
  return listen<BrowserStateChangedPayload>("browser_state_changed", (event) => listener(event.payload));
}

export const BROWSER_TAB_SWITCH_EVENT = "browser_tab_switch";

export type BrowserTabSwitchPayload = {
  browserId: string;
};

/**
 * Tells the backend whether this window actually put a CLI-opened browser session into a tab.
 * `adopted: false` is what makes `ferryx browser open` report the tab was not shown.
 */
export async function reportBrowserAdoption(
  browserId: string,
  adopted: boolean,
  reason?: string,
): Promise<boolean> {
  return invoke<boolean>("cmd_browser_session_adoption", { browserId, adopted, reason });
}

/**
 * `tab switch` addresses a browser session, but only this window knows which layout tab owns it.
 */
export function onBrowserTabSwitch(
  listener: (payload: BrowserTabSwitchPayload) => void,
): Promise<UnlistenFn> {
  return listen<BrowserTabSwitchPayload>(BROWSER_TAB_SWITCH_EVENT, (event) => listener(event.payload));
}

/** Whether Ferryx is the system default browser (Settings > Browser > Default Browser). */
export type DefaultBrowserStatus =
  | { state: "default" }
  | { state: "notDefault"; current: string | null }
  | { state: "unsupported" };

export type MakeDefaultBrowserOutcome = { outcome: "requested" } | { outcome: "openedSystemSettings" };

export async function getDefaultBrowserStatus(): Promise<DefaultBrowserStatus> {
  return invoke<DefaultBrowserStatus>("cmd_default_browser_status");
}

export async function makeDefaultBrowser(): Promise<MakeDefaultBrowserOutcome> {
  return invoke<MakeDefaultBrowserOutcome>("cmd_default_browser_make_default");
}

export async function getDefaultMailStatus(): Promise<DefaultBrowserStatus> {
  return invoke<DefaultBrowserStatus>("cmd_default_mail_status");
}

export async function makeDefaultMail(): Promise<MakeDefaultBrowserOutcome> {
  return invoke<MakeDefaultBrowserOutcome>("cmd_default_mail_make_default");
}

/** Emitted (empty payload) when the OS handed Ferryx http(s) or mailto: URLs; drain them with takeInboundUrls. */
export const INBOUND_URL_EVENT = "ferryx:inbound-url";

/** With `mailtoOnly`, web URLs stay in the backend queue for a window that can open them. */
export async function takeInboundUrls(mailtoOnly: boolean): Promise<string[]> {
  const urls: unknown = await invoke("cmd_default_browser_take_inbound_urls", { mailtoOnly });
  return Array.isArray(urls) ? urls.filter((url): url is string => typeof url === "string") : [];
}

export function onInboundUrls(listener: () => void): Promise<UnlistenFn> {
  return listen(INBOUND_URL_EVENT, () => listener());
}

export type SignInProvider = "google" | "apple" | "microsoft" | "okta";

export type SignInBlock =
  | { kind: "blocked"; provider: SignInProvider; retryUrl: string }
  | { kind: "notBlocked" };

/** Classifies a page as an identity provider refusing sign-in in this browser engine. */
export async function detectSignInBlock(url: string, title?: string | null): Promise<SignInBlock> {
  return invoke<SignInBlock>("cmd_browser_detect_sign_in_block", { url, title: title ?? null });
}

/** Callback the OS auth session waits for: a custom-scheme or an https redirect. */
export type AuthCallback = { kind: "scheme"; scheme: string } | { kind: "https"; host: string; path: string };

export type HandoffAction =
  | { kind: "chromiumTab"; url: string }
  | { kind: "installEngine"; url: string }
  | { kind: "systemAuthSession"; authorizeUrl: string; callback: AuthCallback }
  | { kind: "externalBrowser"; url: string };

export type HandoffPlan = {
  provider: SignInProvider;
  engine: "ready" | "notInstalled" | "unusable" | "unsupported";
  /** The offered action. */
  primary: HandoffAction;
  /** Other in-app actions, tried in order when the primary fails. */
  alternatives: HandoffAction[];
  /** Shown only after the user declines the in-app actions. */
  onDecline: HandoffAction[];
};

/** The sign-in handoff plan for a tab's page, or null when the page is not a blocked sign-in. */
export async function getSignInHandoffPlan(
  browserId: string,
  url: string,
  title?: string | null,
): Promise<HandoffPlan | null> {
  return invoke<HandoffPlan | null>("cmd_browser_sign_in_handoff_plan", { browserId, url, title: title ?? null });
}

export type AuthSessionResult =
  | { outcome: "completed"; callbackUrl: string }
  | { outcome: "cancelled" }
  | { outcome: "unavailable"; reason: string };

/** Runs the OS web-authentication session; on completion the callback loads in the original tab. */
export async function runSignInAuthSession(
  browserId: string,
  authorizeUrl: string,
  callback: AuthCallback,
): Promise<AuthSessionResult> {
  return invoke<AuthSessionResult>("cmd_browser_sign_in_auth_session", { browserId, authorizeUrl, callback });
}

/**
 * Watches a Chromium handoff tab; once it leaves the identity provider host, its cookies are
 * copied into the profile's system-webview tabs.
 */
export async function trackSignInHandoff(
  chromiumBrowserId: string,
  profileId: string,
  targetUrl: string,
  idpHost: string,
): Promise<void> {
  return invoke<void>("cmd_browser_sign_in_track", { chromiumBrowserId, profileId, targetUrl, idpHost });
}

/** Window event asking the app to reopen a blocked sign-in in a Chromium tab of the same profile. */
export const SIGN_IN_HANDOFF_EVENT = "ferryx:browser-sign-in-handoff";

/**
 * `browserId` is the pre-generated id for the Chromium tab; `idpHost` is the identity provider
 * host the sign-in started on.
 */
export type SignInHandoffDetail = { url: string; profileId?: string; browserId?: string; idpHost?: string };

export const BROWSER_CHALLENGE_CLOSED_EVENT = "browser_challenge_closed";

/** A challenge is over (answered, timed out or cancelled by the engine). */
export type BrowserChallengeClosed = {
  browserId: string;
  challengeId: string;
};

export function onBrowserChallengeClosed(listener: (closed: BrowserChallengeClosed) => void): Promise<UnlistenFn> {
  return listen<BrowserChallengeClosed>(BROWSER_CHALLENGE_CLOSED_EVENT, (event) => listener(event.payload));
}

export type BrowserProfileDeleteResult = {
  removedUnified: boolean;
  removedLegacy: boolean;
};

export async function deleteBrowserProfileData(
  profileId: string,
): Promise<BrowserProfileDeleteResult> {
  if (!isTauri()) {
    return { removedUnified: false, removedLegacy: false };
  }
  return invoke<BrowserProfileDeleteResult>("cmd_browser_profile_delete_data", {
    profileId,
  });
}
