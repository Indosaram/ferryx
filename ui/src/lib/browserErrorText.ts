import { extractBrowserErrorCode } from "./browserTauri";
import { errorDetail, type PlainError } from "./userFacingError";

export const VAULT_UNAVAILABLE_CODE = "BROWSER_VAULT_UNAVAILABLE";

export const VAULT_UNAVAILABLE_TEXT =
  "Saved passwords need the system keyring (Keychain, Credential Manager, or Secret Service/KWallet). It isn't available in this session.";

// Codes the browser UI can name in plain words. Unknown codes collapse to a generic readable
// sentence so raw backend/IPC identifiers never reach the user; callers needing the raw code for
// logs should call `extractBrowserErrorCode` directly.
const RAW_CODE_PATTERN =
  /^(?:[A-Za-z]+::[A-Za-z0-9_.:-]+|[A-Z][A-Z0-9_.:-]*|[a-z0-9]+(?:[_.:-][a-z0-9]+)+|[A-Za-z][a-z0-9]*(?:[A-Z][A-Za-z0-9]*)+|[A-Za-z0-9]+(?:[_.:-][A-Za-z0-9]+)+)$/;

const READABLE: Record<string, string> = {
  BROWSER_FIND_FAILED: "This page can't be searched.",
  BROWSER_NOT_FOUND: "This tab is no longer open.",
  BROWSER_NO_TAB: "This tab is no longer open.",
  BROWSER_TAB_NOT_FOUND: "This tab is no longer open.",
  WEBVIEW_NOT_FOUND: "This tab is no longer open.",
  BROWSER_CREATE_FAILED: "This tab's page could not be started.",
  BROWSER_HOST_UNAVAILABLE: "The Chromium (CEF) browser engine is not running or installed yet.",
  BROWSER_UNAVAILABLE: "The Chromium (CEF) browser engine isn't available.",
  BROWSER_PROFILE_ENGINE_UNAVAILABLE:
    "Ferryx browser tabs use Chromium (CEF) only. Install or restore the Chromium engine in Settings > Browser.",
  BROWSER_NAVIGATION_FAILED: "This page couldn't complete that action.",
  BROWSER_HISTORY_FAILED: "This tab's history could not be updated.",
  BROWSER_COOKIE_IMPORT_FAILED: "Cookies could not be imported.",
  BROWSER_CLOSE_FAILED: "This tab could not be closed.",
  BROWSER_STALE_REF: "The page changed before that action could run. Try again.",
  BROWSER_INVALID_REFERENCE: "That page item is no longer valid.",
  BROWSER_URL_INVALID: "That address isn't valid.",
  BROWSER_URL_SCHEME_DENIED: "This link uses an address type that isn't allowed.",
  BROWSER_BOUNDS_INVALID: "The browser view size couldn't be updated.",
  BROWSER_DIALOG_NOT_FOUND: "That page dialog is already closed.",
  BROWSER_DIALOG_BLOCKING: "A dialog on this page is blocking that action.",
  BROWSER_ZOOM_FAILED: "Zoom couldn't be changed on this page.",
  BROWSER_FORBIDDEN: "This action isn't allowed on this page.",
  BROWSER_DOWNLOAD_FAILED: "The download failed.",
  BROWSER_DOWNLOAD_CANCELLED: "The download was cancelled.",
  DOWNLOAD_ALREADY_FINISHED: "That download has already finished.",
  BROWSER_AUTOMATION_SNAPSHOT_STALE: "The page changed before that action could run. Try again.",
  BROWSER_AUTOMATION_TARGET_NOT_FOUND: "That page element could not be found.",
  BROWSER_AUTOMATION_FAILED: "That page action could not be completed.",
  BROWSER_CLI_UNAVAILABLE: "Browser automation isn't available right now.",
  BROWSER_WAIT_TIMEOUT: "Timed out waiting for the page.",
  BROWSER_SCREENSHOT_FAILED: "Couldn't capture a picture of this page.",
  BROWSER_ENGINE_INSTALL_FAILED: "The browser engine update could not finish.",
  BROWSER_IMPORT_FAILED: "Browser data could not be imported.",
  BROWSER_SESSION_SUPERSEDED: "This tab session was replaced by a newer one.",
  BROWSER_CREDENTIAL_BLOCKED: "Sign-in filling was blocked for this page.",
  BROWSER_FOCUS_REDIRECTED: "Focus moved away from the page field before typing.",
  BROWSER_DRIVER_BUSY: "The browser is busy with another request. Try again.",
  BROWSER_INVALID_SNAPSHOT: "The page snapshot is no longer valid.",
  BROWSER_INVALID_REQUEST: "That browser request isn't valid.",
  BROWSER_STALE_GENERATION: "This browser tab updated before the request finished.",
  BROWSER_ZOOM_UNSUPPORTED: "Zoom isn't supported for this view.",
  GEOLOCATION_UNAVAILABLE: "Location services aren't available here.",
  OPEN_EXTERNAL_FAILED: "Couldn't open this link in your default browser.",
  EVENT_LISTEN_FAILED: "Live updates couldn't start.",
  PATH_NOT_FOUND: "That file could not be found.",
  INVALID_PATH: "That file path isn't valid.",
  INVALID_ARGUMENT: "One of the provided details isn't valid.",
  INVALID_REQUEST: "That request isn't valid.",
  IO_ERROR: "Couldn't read or write the saved browser data.",
  INTERNAL_ERROR: "An internal browser error occurred.",
  NOT_FOUND: "That item could not be found.",
  PERMISSION_DENIED: "Permission was denied for that action.",
  TIMEOUT: "That action timed out.",
  PARSE_ERROR: "The page returned an unreadable response.",
  UNSUPPORTED: "This action isn't supported on this platform.",
  UNSUPPORTED_CAPABILITY: "This browser feature isn't supported here.",
  HOST_UNAVAILABLE: "The host connection isn't available.",
  PAYLOAD_TOO_LARGE: "That data is too large to process.",
  RATE_LIMITED: "Too many requests right now. Wait a moment and try again.",
  UNAUTHORIZED: "You aren't signed in for this action.",
  SYNC_NOT_SIGNED_IN: "Sign in to sync your browser data.",
  SYNC_DISABLED: "Browser sync is turned off.",
  SYNC_NEEDS_KEY: "Enter your recovery key to unlock browser sync.",
  SYNC_KEY_CHANGED: "Your browser sync key changed. Re-enter it to continue syncing.",
  SYNC_ACCOUNT_CHANGED: "Your signed-in account changed. Review sync settings.",
  SYNC_INVALID_RECOVERY_SECRET: "That sync recovery key isn't valid.",
  SYNC_RECOVERY_MISMATCH: "That recovery key doesn't match this sync account.",
  SYNC_CONFLICT: "Browser sync hit a conflict. Try syncing again.",
  SYNC_KEY_CONFLICT: "Browser sync key conflict. Review your sync key.",
  SYNC_QUOTA_EXCEEDED: "Your browser sync storage limit was reached.",
  SYNC_VAULT_UNAVAILABLE: VAULT_UNAVAILABLE_TEXT,
  SYNC_NETWORK: "Couldn't reach the sync server. Check your connection.",
  SYNC_LOCAL_STORAGE: "Couldn't access local sync storage.",
  SYNC_BAD_RESPONSE: "The sync server sent an unexpected response.",
  SYNC_SERVER_ERROR: "The sync server encountered an error.",
  SYNC_LOCK_HELD: "Another Ferryx process is currently syncing browser data.",
  BROWSER_SYNC_PAUSED_OLD_APP: "Browser sync is paused while an older Ferryx app is open.",
  TAB_CLOSED: "That tab was already closed.",
  BROWSER_REGISTRY_PRIVATE_TAB: "Private tabs and profiles stay on this device.",
  BROWSER_REGISTRY_UNSAFE_URL: "Only http:// and https:// pages can be synced.",
  BROWSER_REGISTRY_PROTECTED_RECORD: "Built-in profiles and the default Space can't be deleted.",
  BROWSER_REGISTRY_NOT_FOUND: "That browser item no longer exists.",
  BROWSER_REGISTRY_INVALID_OP: "That browser change wasn't valid.",
  BROWSER_REGISTRY_UNAVAILABLE: "The browser registry is temporarily unavailable.",
  DAEMON_UPGRADE_REQUIRED: "Restart Ferryx to finish upgrading the background service.",
  [VAULT_UNAVAILABLE_CODE]: VAULT_UNAVAILABLE_TEXT,
  BROWSER_VAULT_CORRUPTED: "The saved passwords file is damaged and can't be read.",
  BROWSER_VAULT_NOT_FOUND: "That saved login no longer exists.",
  BROWSER_VAULT_PROMPT_EXPIRED: "This offer expired. Sign in again to save the password.",
  BROWSER_VAULT_PRESENCE_REFUSED: "The save wasn't confirmed. Try again to save the password.",
  BROWSER_VAULT_REAUTH_FAILED: "Couldn't verify your identity for saved passwords.",
  BROWSER_APPROVAL_NOT_FOUND: "That approval request is no longer active.",
  DIALOG_FAILED: "The save dialog could not be opened.",
  SURFACE_LOST: "The page surface was interrupted.",
  ERR_NAME_NOT_RESOLVED: "That site's address could not be found.",
  ERR_CONNECTION_REFUSED: "The site refused the connection.",
  ERR_TIMED_OUT: "The site took too long to respond.",
  ERR_INTERNET_DISCONNECTED: "You appear to be offline.",
  ERR_CERT_AUTHORITY_INVALID: "This site's security certificate isn't trusted.",
  ERR_FAILED: "This page could not be loaded.",
  UNKNOWN_ERROR: "Something went wrong.",
};

function lookupReadable(code: string): string | null {
  const trimmed = code.trim();
  if (!trimmed) return null;
  if (trimmed in READABLE) return READABLE[trimmed];
  if (trimmed in READABLE) return READABLE[trimmed];
  const stripped = trimmed.replace(/^net::/i, "");
  if (stripped in READABLE) return READABLE[stripped];
  if (stripped in READABLE) return READABLE[stripped];
  const upper = stripped.toUpperCase();
  if (upper in READABLE) return READABLE[upper];
  if (upper in READABLE) return READABLE[upper];
  return null;
}

function structuredBrowserErrorCode(error: unknown): string | null {
  if (!error) return null;
  if (typeof error === "object") {
    const code = (error as { code?: unknown }).code;
    return typeof code === "string" && code.trim() ? code.trim() : null;
  }
  if (typeof error === "string" && error.trim()) {
    return error.trim();
  }
  return null;
}

export function isRawBrowserErrorCode(code: string): boolean {
  const trimmed = code.trim();
  if (!trimmed) return false;
  const stripped = trimmed.replace(/^net::/i, "");
  return trimmed in READABLE || stripped in READABLE || stripped.toUpperCase() in READABLE || RAW_CODE_PATTERN.test(trimmed);
}

/** Log an original browser error before converting it for display, never logging URLs or page
 * content when the error comes from a private tab. */
export function logBrowserError(context: string, error: unknown, options: { privateTab?: boolean } = {}): void {
  const code = extractBrowserErrorCode(error);
  if (options.privateTab) {
    // An error without a code yields its message here, which can name the page.
    console.warn(`[browser] ${context} failed (${isRawBrowserErrorCode(code) ? code : "UNKNOWN_ERROR"})`);
    return;
  }
  console.warn(`[browser] ${context} failed (${code})`, error);
}

/** Plain-words text for a browser error code, collapsing unknown raw codes to a safe sentence
 * while leaving already-translated user prose untouched. */
export function browserErrorText(code: string): string {
  const trimmed = code.trim();
  const fallback = READABLE.UNKNOWN_ERROR;
  if (!trimmed) return fallback;
  const matched = lookupReadable(trimmed);
  if (matched) return matched;
  if (RAW_CODE_PATTERN.test(trimmed)) return fallback;
  return trimmed;
}

/** Plain-words text for a rejected browser IPC call; never exposes raw error messages or codes. */
export function describeBrowserError(
  error: unknown,
  logOptions?: { context?: string; privateTab?: boolean },
): string {
  if (logOptions?.context) {
    logBrowserError(logOptions.context, error, { privateTab: logOptions.privateTab });
  }
  const code = structuredBrowserErrorCode(error);
  return (code ? lookupReadable(code) : null) ?? READABLE.UNKNOWN_ERROR;
}

/** A caught browser failure as a plain sentence, keeping the original only for "Details". */
export function plainBrowserError(
  error: unknown,
  options?: { lead?: string; context?: string; privateTab?: boolean },
): PlainError {
  const body = describeBrowserError(
    error,
    options?.context ? { context: options.context, privateTab: options.privateTab } : undefined,
  );
  const text = options?.lead ? `${options.lead} ${body}` : body;
  return { text, detail: errorDetail(error) };
}

export function isVaultUnavailable(error: unknown): boolean {
  return extractBrowserErrorCode(error) === VAULT_UNAVAILABLE_CODE;
}
