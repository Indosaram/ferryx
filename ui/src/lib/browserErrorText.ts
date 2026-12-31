import { appLanguage } from "../mail/app/i18n/language";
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

const VAULT_UNAVAILABLE_TEXT_KO =
  "저장된 비밀번호를 사용하려면 시스템 키링(Keychain, 자격 증명 관리자 또는 Secret Service/KWallet)이 필요합니다. 이 세션에서는 사용할 수 없습니다.";

const READABLE_KO: Record<string, string> = {
  BROWSER_FIND_FAILED: "이 페이지에서는 검색할 수 없습니다.",
  BROWSER_NOT_FOUND: "이 탭은 더 이상 열려 있지 않습니다.",
  BROWSER_NO_TAB: "이 탭은 더 이상 열려 있지 않습니다.",
  BROWSER_TAB_NOT_FOUND: "이 탭은 더 이상 열려 있지 않습니다.",
  WEBVIEW_NOT_FOUND: "이 탭은 더 이상 열려 있지 않습니다.",
  BROWSER_CREATE_FAILED: "이 탭의 페이지를 시작하지 못했습니다.",
  BROWSER_HOST_UNAVAILABLE: "Chromium(CEF) 브라우저 엔진이 아직 실행 중이 아니거나 설치되지 않았습니다.",
  BROWSER_UNAVAILABLE: "Chromium(CEF) 브라우저 엔진을 사용할 수 없습니다.",
  BROWSER_PROFILE_ENGINE_UNAVAILABLE:
    "Ferryx 브라우저 탭은 Chromium(CEF)만 사용합니다. 설정 > 브라우저에서 Chromium 엔진을 설치하거나 복구하세요.",
  BROWSER_NAVIGATION_FAILED: "이 페이지에서 해당 작업을 완료하지 못했습니다.",
  BROWSER_HISTORY_FAILED: "이 탭의 방문 기록을 업데이트하지 못했습니다.",
  BROWSER_COOKIE_IMPORT_FAILED: "쿠키를 가져오지 못했습니다.",
  BROWSER_CLOSE_FAILED: "이 탭을 닫지 못했습니다.",
  BROWSER_STALE_REF: "작업을 실행하기 전에 페이지가 바뀌었습니다. 다시 시도하세요.",
  BROWSER_INVALID_REFERENCE: "해당 페이지 항목은 더 이상 유효하지 않습니다.",
  BROWSER_URL_INVALID: "올바른 주소가 아닙니다.",
  BROWSER_URL_SCHEME_DENIED: "이 링크는 허용되지 않는 주소 형식을 사용합니다.",
  BROWSER_BOUNDS_INVALID: "브라우저 화면 크기를 업데이트하지 못했습니다.",
  BROWSER_DIALOG_NOT_FOUND: "해당 페이지 대화상자는 이미 닫혔습니다.",
  BROWSER_DIALOG_BLOCKING: "이 페이지의 대화상자가 해당 작업을 막고 있습니다.",
  BROWSER_ZOOM_FAILED: "이 페이지의 확대/축소를 변경하지 못했습니다.",
  BROWSER_FORBIDDEN: "이 페이지에서는 해당 작업이 허용되지 않습니다.",
  BROWSER_DOWNLOAD_FAILED: "다운로드에 실패했습니다.",
  BROWSER_DOWNLOAD_CANCELLED: "다운로드가 취소되었습니다.",
  DOWNLOAD_ALREADY_FINISHED: "이미 완료된 다운로드입니다.",
  BROWSER_AUTOMATION_SNAPSHOT_STALE: "작업을 실행하기 전에 페이지가 바뀌었습니다. 다시 시도하세요.",
  BROWSER_AUTOMATION_TARGET_NOT_FOUND: "해당 페이지 요소를 찾지 못했습니다.",
  BROWSER_AUTOMATION_FAILED: "해당 페이지 작업을 완료하지 못했습니다.",
  BROWSER_CLI_UNAVAILABLE: "지금은 브라우저 자동화를 사용할 수 없습니다.",
  BROWSER_WAIT_TIMEOUT: "페이지를 기다리는 시간이 초과되었습니다.",
  BROWSER_SCREENSHOT_FAILED: "이 페이지의 화면을 캡처하지 못했습니다.",
  BROWSER_ENGINE_INSTALL_FAILED: "브라우저 엔진 업데이트를 완료하지 못했습니다.",
  BROWSER_IMPORT_FAILED: "브라우저 데이터를 가져오지 못했습니다.",
  BROWSER_SESSION_SUPERSEDED: "이 탭 세션이 새 세션으로 대체되었습니다.",
  BROWSER_CREDENTIAL_BLOCKED: "이 페이지에서는 로그인 자동 입력이 차단되었습니다.",
  BROWSER_FOCUS_REDIRECTED: "입력하기 전에 페이지 입력란에서 포커스가 벗어났습니다.",
  BROWSER_DRIVER_BUSY: "브라우저가 다른 요청을 처리 중입니다. 다시 시도하세요.",
  BROWSER_INVALID_SNAPSHOT: "페이지 스냅샷이 더 이상 유효하지 않습니다.",
  BROWSER_INVALID_REQUEST: "올바른 브라우저 요청이 아닙니다.",
  BROWSER_STALE_GENERATION: "요청이 끝나기 전에 브라우저 탭이 업데이트되었습니다.",
  BROWSER_ZOOM_UNSUPPORTED: "이 화면에서는 확대/축소를 지원하지 않습니다.",
  GEOLOCATION_UNAVAILABLE: "여기서는 위치 서비스를 사용할 수 없습니다.",
  OPEN_EXTERNAL_FAILED: "기본 브라우저에서 이 링크를 열지 못했습니다.",
  EVENT_LISTEN_FAILED: "실시간 업데이트를 시작하지 못했습니다.",
  PATH_NOT_FOUND: "해당 파일을 찾지 못했습니다.",
  INVALID_PATH: "올바른 파일 경로가 아닙니다.",
  INVALID_ARGUMENT: "입력한 내용 중 올바르지 않은 값이 있습니다.",
  INVALID_REQUEST: "올바른 요청이 아닙니다.",
  IO_ERROR: "저장된 브라우저 데이터를 읽거나 쓰지 못했습니다.",
  INTERNAL_ERROR: "내부 브라우저 오류가 발생했습니다.",
  NOT_FOUND: "해당 항목을 찾지 못했습니다.",
  PERMISSION_DENIED: "해당 작업에 대한 권한이 거부되었습니다.",
  TIMEOUT: "작업 시간이 초과되었습니다.",
  PARSE_ERROR: "페이지에서 읽을 수 없는 응답을 반환했습니다.",
  UNSUPPORTED: "이 플랫폼에서는 해당 작업을 지원하지 않습니다.",
  UNSUPPORTED_CAPABILITY: "이 브라우저 기능은 여기에서 지원되지 않습니다.",
  HOST_UNAVAILABLE: "호스트 연결을 사용할 수 없습니다.",
  PAYLOAD_TOO_LARGE: "데이터가 너무 커서 처리할 수 없습니다.",
  RATE_LIMITED: "요청이 너무 많습니다. 잠시 후 다시 시도하세요.",
  UNAUTHORIZED: "이 작업을 수행하려면 로그인해야 합니다.",
  SYNC_NOT_SIGNED_IN: "브라우저 데이터를 동기화하려면 로그인하세요.",
  SYNC_DISABLED: "브라우저 동기화가 꺼져 있습니다.",
  SYNC_NEEDS_KEY: "브라우저 동기화를 잠금 해제하려면 복구 키를 입력하세요.",
  SYNC_KEY_CHANGED: "브라우저 동기화 키가 바뀌었습니다. 계속 동기화하려면 다시 입력하세요.",
  SYNC_ACCOUNT_CHANGED: "로그인된 계정이 바뀌었습니다. 동기화 설정을 확인하세요.",
  SYNC_INVALID_RECOVERY_SECRET: "올바른 동기화 복구 키가 아닙니다.",
  SYNC_RECOVERY_MISMATCH: "복구 키가 이 동기화 계정과 일치하지 않습니다.",
  SYNC_CONFLICT: "브라우저 동기화 충돌이 발생했습니다. 다시 동기화해 보세요.",
  SYNC_KEY_CONFLICT: "브라우저 동기화 키 충돌이 발생했습니다. 동기화 키를 확인하세요.",
  SYNC_QUOTA_EXCEEDED: "브라우저 동기화 저장 용량 한도에 도달했습니다.",
  SYNC_VAULT_UNAVAILABLE: VAULT_UNAVAILABLE_TEXT_KO,
  SYNC_NETWORK: "동기화 서버에 연결하지 못했습니다. 연결을 확인하세요.",
  SYNC_LOCAL_STORAGE: "로컬 동기화 저장소에 접근하지 못했습니다.",
  SYNC_BAD_RESPONSE: "동기화 서버에서 예상치 못한 응답을 보냈습니다.",
  SYNC_SERVER_ERROR: "동기화 서버에 오류가 발생했습니다.",
  SYNC_LOCK_HELD: "다른 Ferryx 프로세스가 현재 브라우저 데이터를 동기화하고 있습니다.",
  BROWSER_SYNC_PAUSED_OLD_APP: "이전 버전의 Ferryx 앱이 열려 있어 브라우저 동기화가 일시 중지되었습니다.",
  TAB_CLOSED: "이미 닫힌 탭입니다.",
  BROWSER_REGISTRY_PRIVATE_TAB: "프라이빗 탭과 프로필은 이 기기에만 유지됩니다.",
  BROWSER_REGISTRY_UNSAFE_URL: "http:// 및 https:// 페이지만 동기화할 수 있습니다.",
  BROWSER_REGISTRY_PROTECTED_RECORD: "기본 프로필과 기본 Space는 삭제할 수 없습니다.",
  BROWSER_REGISTRY_NOT_FOUND: "해당 브라우저 항목은 더 이상 존재하지 않습니다.",
  BROWSER_REGISTRY_INVALID_OP: "올바른 브라우저 변경 작업이 아닙니다.",
  BROWSER_REGISTRY_UNAVAILABLE: "브라우저 레지스트리를 일시적으로 사용할 수 없습니다.",
  DAEMON_UPGRADE_REQUIRED: "백그라운드 서비스 업그레이드를 완료하려면 Ferryx를 다시 시작하세요.",
  [VAULT_UNAVAILABLE_CODE]: VAULT_UNAVAILABLE_TEXT_KO,
  BROWSER_VAULT_CORRUPTED: "저장된 비밀번호 파일이 손상되어 읽을 수 없습니다.",
  BROWSER_VAULT_NOT_FOUND: "해당 저장된 로그인 정보는 더 이상 존재하지 않습니다.",
  BROWSER_VAULT_PROMPT_EXPIRED: "이 요청이 만료되었습니다. 비밀번호를 저장하려면 다시 로그인하세요.",
  BROWSER_VAULT_PRESENCE_REFUSED: "저장이 확인되지 않았습니다. 비밀번호를 저장하려면 다시 시도하세요.",
  BROWSER_VAULT_REAUTH_FAILED: "저장된 비밀번호에 대한 본인 확인에 실패했습니다.",
  BROWSER_APPROVAL_NOT_FOUND: "해당 승인 요청은 더 이상 유효하지 않습니다.",
  DIALOG_FAILED: "저장 대화상자를 열지 못했습니다.",
  SURFACE_LOST: "페이지 화면 연결이 중단되었습니다.",
  ERR_NAME_NOT_RESOLVED: "해당 사이트의 주소를 찾지 못했습니다.",
  ERR_CONNECTION_REFUSED: "사이트에서 연결을 거부했습니다.",
  ERR_TIMED_OUT: "사이트의 응답이 너무 오래 걸렸습니다.",
  ERR_INTERNET_DISCONNECTED: "인터넷에 연결되어 있지 않은 것 같습니다.",
  ERR_CERT_AUTHORITY_INVALID: "이 사이트의 보안 인증서를 신뢰할 수 없습니다.",
  ERR_FAILED: "이 페이지를 불러오지 못했습니다.",
  UNKNOWN_ERROR: "문제가 생겼습니다.",
};

function readableTable(): Record<string, string> {
  return appLanguage() === "ko" ? READABLE_KO : READABLE;
}

function lookupReadable(code: string): string | null {
  const table = readableTable();
  const trimmed = code.trim();
  if (!trimmed) return null;
  if (trimmed in table) return table[trimmed];
  if (trimmed in READABLE) return READABLE[trimmed];
  const stripped = trimmed.replace(/^net::/i, "");
  if (stripped in table) return table[stripped];
  if (stripped in READABLE) return READABLE[stripped];
  const upper = stripped.toUpperCase();
  if (upper in table) return table[upper];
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
  const fallback = readableTable().UNKNOWN_ERROR;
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
  return (code ? lookupReadable(code) : null) ?? readableTable().UNKNOWN_ERROR;
}

/** A caught browser failure as a plain localized sentence, keeping the original only for "Details". */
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
