/**
 * Turns any error a surface can catch into one sentence a person can act on.
 *
 * Raw transport messages, provider payloads, error codes and session ids never reach the
 * screen: callers branch on the typed `code` for logic and render only this text.
 * `plainError` keeps the original as `detail`, which a surface shows only behind "Details".
 */

import { appLanguage, tr } from "../mail/app/i18n/language";
import { hubOnlyResumeText, LAUNCH_PROFILE_HUB_ONLY } from "./rolePanes";
import { isSupervisorConnectionFailure } from "./supervisorConnection";

export interface UserFacingErrorOptions {
  /** What the user was trying to do, e.g. "open this worktree". Lowercase, no trailing period. */
  action?: string;
  /** The whole first sentence, already in the app's language; replaces `action`. */
  lead?: string;
}

type CodeCopy = { message: string; hint?: string };

/** The relay no longer knows the computer: it left the account, or the name is stale. */
export const HOST_UNKNOWN = "HOST_UNKNOWN";

const CODE_COPY: Record<string, CodeCopy> = {
  STREAM_CLOSED: { message: "The connection to your computer dropped.", hint: "Reconnecting usually fixes this." },
  SOCKET_CLOSED: { message: "The connection to your computer dropped.", hint: "Reconnecting usually fixes this." },
  TUNNEL_CLOSED: { message: "The connection to your computer dropped.", hint: "Reconnecting usually fixes this." },
  NETWORK: { message: "You appear to be offline.", hint: "Check your connection and try again." },
  TIMEOUT: { message: "Your computer took too long to answer.", hint: "Try again in a moment." },
  RELAY_TIMEOUT: { message: "Couldn't reach the relay.", hint: "Check your connection and try again." },
  RELAY_UNREACHABLE: { message: "Couldn't reach the relay.", hint: "Check your connection and try again." },
  ACCOUNT_UNAVAILABLE: { message: "Your account can't be checked right now.", hint: "Try again in a few minutes." },
  UNAUTHORIZED: { message: "You were signed out.", hint: "Sign in again to continue." },
  FORBIDDEN: { message: "This account can't open that.", hint: "Check you're signed in with the right account." },
  MAIL_FAILED: { message: "We couldn't send the sign-in email.", hint: "Check the address and try again." },
  INVALID_EMAIL: { message: "That email address doesn't look right." },
  RATE_LIMITED: { message: "Too many attempts.", hint: "Wait a minute and try again." },
  MACHINE_OFFLINE: { message: "That computer is offline.", hint: "Open Ferryx on it, then try again." },
  MACHINE_KEY_CHANGED: { message: "That computer's identity changed.", hint: "Re-link it from the desktop app." },
  HOST_UNKNOWN: { message: "This computer is no longer connected to your account." },
  REPAIR_REQUIRED: {
    message: "This computer was added in a way Ferryx no longer supports.",
    hint: "Sign in to your Ferryx account to add it again.",
  },
  E2E_REQUIRED: {
    message: "Your relay requires encryption, and this phone can't connect until it's secured.",
    hint: "Sign in to your Ferryx account to secure it.",
  },
  E2E_UNSUPPORTED: {
    message: "Your relay can't encrypt this connection yet.",
    hint: "Update the relay, then try again.",
  },
  SESSION_GONE: { message: "That terminal has closed.", hint: "Pick another session or start a new one." },
  CONTROL_CONFLICT: {
    message: "This terminal is open on another device.",
    hint: "Take it over here, or close it there first.",
  },
  SESSION_EXPIRED: { message: "That terminal's session expired.", hint: "Open it again to continue." },
  SESSION_OWNERSHIP_CHANGED: {
    message: "Another device took this terminal over.",
    hint: "Switch back or open it again.",
  },
  EPOCH_CHANGED: { message: "That terminal was restarted on your computer.", hint: "Open it again to continue." },
  STALE_EPOCH: { message: "That terminal was restarted on your computer.", hint: "Open it again to continue." },
  NOT_FOUND: { message: "That item no longer exists." },
  PLAN_LIMIT: { message: "Your plan's limit has been reached." },
  HUB_UNAVAILABLE: { message: "The supervisor isn't running on that computer." },
  UNSUPPORTED: { message: "That computer's Ferryx version doesn't support this yet.", hint: "Update Ferryx on it." },
  AGENT_PROVIDER_UNREACHABLE: { message: "The agent couldn't reach its model provider" },
  AGENT_FAILED: { message: "The agent hit an error" },
  BROWSER_NOT_FOUND: { message: "That tab is closed, or that computer is showing another worktree." },
  BROWSER_ENGINE_NOT_INSTALLED: { message: "That computer has no background browser installed." },
  DAEMON_UPDATE_REQUIRED: { message: "Ferryx's background service is still the older version.", hint: "It updates once its sessions end." },
  BROWSER_INVALID_REFERENCE: { message: "That page element is no longer there.", hint: "Refresh the page view and try again." },
  PERMISSION_DENIED: { message: "Ferryx doesn't have permission to do that.", hint: "Check the access and try again." },
  INVALID_REQUEST: { message: "That value can't be used.", hint: "Check it and try again." },
  INVALID_ARGUMENT: { message: "That value can't be used.", hint: "Check it and try again." },
};

const CODE_COPY_KO: Record<string, CodeCopy> = {
  STREAM_CLOSED: { message: "컴퓨터와의 연결이 끊겼습니다.", hint: "보통 다시 연결하면 해결됩니다." },
  SOCKET_CLOSED: { message: "컴퓨터와의 연결이 끊겼습니다.", hint: "보통 다시 연결하면 해결됩니다." },
  TUNNEL_CLOSED: { message: "컴퓨터와의 연결이 끊겼습니다.", hint: "보통 다시 연결하면 해결됩니다." },
  NETWORK: { message: "인터넷에 연결되어 있지 않은 것 같습니다.", hint: "연결을 확인하고 다시 시도하세요." },
  TIMEOUT: { message: "컴퓨터의 응답이 너무 오래 걸렸습니다.", hint: "잠시 후 다시 시도하세요." },
  RELAY_TIMEOUT: { message: "Ferryx 서버에 연결하지 못했습니다.", hint: "연결을 확인하고 다시 시도하세요." },
  RELAY_UNREACHABLE: { message: "Ferryx 서버에 연결하지 못했습니다.", hint: "연결을 확인하고 다시 시도하세요." },
  ACCOUNT_UNAVAILABLE: { message: "지금은 계정을 확인할 수 없습니다.", hint: "몇 분 후 다시 시도하세요." },
  UNAUTHORIZED: { message: "로그아웃되었습니다.", hint: "계속하려면 다시 로그인하세요." },
  FORBIDDEN: { message: "이 계정으로는 열 수 없습니다.", hint: "올바른 계정으로 로그인했는지 확인하세요." },
  MAIL_FAILED: { message: "로그인 메일을 보내지 못했습니다.", hint: "주소를 확인하고 다시 시도하세요." },
  INVALID_EMAIL: { message: "이메일 주소가 올바르지 않습니다." },
  RATE_LIMITED: { message: "시도 횟수가 너무 많습니다.", hint: "잠시 기다린 뒤 다시 시도하세요." },
  MACHINE_OFFLINE: { message: "그 컴퓨터가 오프라인입니다.", hint: "그 컴퓨터에서 Ferryx를 연 뒤 다시 시도하세요." },
  MACHINE_KEY_CHANGED: { message: "그 컴퓨터의 보안 키가 바뀌었습니다.", hint: "데스크톱 앱에서 다시 연결하세요." },
  HOST_UNKNOWN: { message: "이 컴퓨터는 더 이상 계정에 연결되어 있지 않습니다." },
  REPAIR_REQUIRED: { message: "이 컴퓨터는 Ferryx가 더 이상 지원하지 않는 방식으로 추가되었습니다.", hint: "Ferryx 계정에 로그인해 다시 추가하세요." },
  E2E_REQUIRED: { message: "서버가 암호화를 요구해 보안 설정 전에는 이 휴대폰을 연결할 수 없습니다.", hint: "Ferryx 계정에 로그인해 보안을 설정하세요." },
  E2E_UNSUPPORTED: { message: "서버가 아직 이 연결을 암호화하지 못합니다.", hint: "서버를 업데이트한 뒤 다시 시도하세요." },
  SESSION_GONE: { message: "그 터미널은 닫혔습니다.", hint: "다른 세션을 고르거나 새로 시작하세요." },
  CONTROL_CONFLICT: { message: "이 터미널은 다른 기기에서 열려 있습니다.", hint: "여기로 가져오거나 그 기기에서 먼저 닫으세요." },
  SESSION_EXPIRED: { message: "그 터미널 세션이 만료되었습니다.", hint: "계속하려면 다시 여세요." },
  SESSION_OWNERSHIP_CHANGED: { message: "다른 기기가 이 터미널을 가져갔습니다.", hint: "다시 전환하거나 다시 여세요." },
  EPOCH_CHANGED: { message: "그 터미널은 컴퓨터에서 다시 시작되었습니다.", hint: "계속하려면 다시 여세요." },
  STALE_EPOCH: { message: "그 터미널은 컴퓨터에서 다시 시작되었습니다.", hint: "계속하려면 다시 여세요." },
  NOT_FOUND: { message: "그 항목은 더 이상 없습니다." },
  PLAN_LIMIT: { message: "요금제 한도에 도달했습니다." },
  HUB_UNAVAILABLE: { message: "그 컴퓨터에서 수퍼바이저가 실행되고 있지 않습니다." },
  UNSUPPORTED: { message: "그 컴퓨터의 Ferryx 버전은 아직 이 기능을 지원하지 않습니다.", hint: "그 컴퓨터의 Ferryx를 업데이트하세요." },
  AGENT_PROVIDER_UNREACHABLE: { message: "에이전트가 모델 제공자에 연결하지 못했습니다" },
  AGENT_FAILED: { message: "에이전트에 오류가 발생했습니다" },
  BROWSER_NOT_FOUND: { message: "그 탭이 닫혔거나 그 컴퓨터가 다른 워크트리를 보고 있습니다." },
  BROWSER_ENGINE_NOT_INSTALLED: { message: "그 컴퓨터에 백그라운드 브라우저가 설치되어 있지 않습니다." },
  DAEMON_UPDATE_REQUIRED: { message: "Ferryx 백그라운드 서비스가 아직 이전 버전입니다.", hint: "세션이 끝나면 업데이트됩니다." },
  BROWSER_INVALID_REFERENCE: { message: "그 페이지 요소가 더 이상 없습니다.", hint: "페이지를 새로 고친 뒤 다시 시도하세요." },
  PERMISSION_DENIED: { message: "권한이 없습니다.", hint: "접근 권한을 확인하고 다시 시도하세요." },
  INVALID_REQUEST: { message: "입력한 값을 사용할 수 없습니다.", hint: "값을 확인하고 다시 시도하세요." },
  INVALID_ARGUMENT: { message: "입력한 값을 사용할 수 없습니다.", hint: "값을 확인하고 다시 시도하세요." },
};

const HTTP_COPY: Array<[number, number, string]> = [
  [401, 401, "UNAUTHORIZED"],
  [403, 403, "FORBIDDEN"],
  [404, 404, "NOT_FOUND"],
  [408, 408, "TIMEOUT"],
  [429, 429, "RATE_LIMITED"],
  [500, 599, "SERVER"],
];

function readCode(error: unknown): string | null {
  if (!error || typeof error !== "object") return null;
  const code = (error as { code?: unknown }).code;
  return typeof code === "string" && code.length > 0 ? code : null;
}

function readStatus(error: unknown): number | null {
  if (!error || typeof error !== "object") return null;
  const status = (error as { status?: unknown }).status;
  return typeof status === "number" ? status : null;
}

function readMessage(error: unknown): string {
  if (typeof error === "string") return error;
  if (!error || typeof error !== "object") return "";
  const message = (error as { message?: unknown }).message;
  return typeof message === "string" ? message : "";
}

const HOST_UNKNOWN_CODES = new Set([HOST_UNKNOWN, "UNKNOWN_HOST", "HOST_NOT_FOUND", "MACHINE_NOT_FOUND"]);
const HOST_UNKNOWN_TEXT = /\b(?:unknown|no such) (?:host|machine)\b/i;
const HTTP_STATUS_TEXT = /\bHTTP[ _]?(\d{3})\b/;

/**
 * The relay (or the computer's hub) no longer knows the computer: a typed code, or a 400/404 whose
 * text says "unknown host". Such a computer is offline or removed, never an error to show.
 */
export function isHostUnknownError(error: unknown): boolean {
  const code = readCode(error);
  if (code && HOST_UNKNOWN_CODES.has(code)) return true;
  const message = readMessage(error);
  if (!HOST_UNKNOWN_TEXT.test(message)) return false;
  const status = readStatus(error) ?? Number(HTTP_STATUS_TEXT.exec(message)?.[1] ?? Number.NaN);
  return Number.isNaN(status) || status === 400 || status === 404;
}

function isNetworkFailure(error: unknown): boolean {
  if (typeof navigator !== "undefined" && navigator.onLine === false) return true;
  // fetch() rejects with a TypeError on network failure in every engine.
  return error instanceof TypeError;
}

export function userFacingCode(error: unknown): string | null {
  if (isHostUnknownError(error)) return HOST_UNKNOWN;
  const code = readCode(error);
  if (code) {
    if (CODE_COPY[code]) return code;
    if (code.endsWith("_CLOSED") || code.endsWith("_CLOSE") || code.includes("STREAM")) return "STREAM_CLOSED";
    if (code.includes("TIMEOUT")) return "TIMEOUT";
    if (code.includes("OFFLINE")) return "MACHINE_OFFLINE";
    if (code.includes("EPOCH")) return "EPOCH_CHANGED";
    if (code.startsWith("PLAN_LIMIT") || code.endsWith("_LIMIT")) return "PLAN_LIMIT";
    if (code.includes("UNSUPPORTED")) return "UNSUPPORTED";
  }
  const status = readStatus(error);
  if (status !== null) {
    for (const [lo, hi, mapped] of HTTP_COPY) if (status >= lo && status <= hi) return mapped;
  }
  if (isNetworkFailure(error)) return "NETWORK";
  return code;
}

export function userFacingError(error: unknown, options: UserFacingErrorOptions = {}): string {
  // A role conversation resumed outside its hub: say what to do instead, in the app's language.
  if (readCode(error) === LAUNCH_PROFILE_HUB_ONLY) return hubOnlyResumeText();
  const lead = options.lead ?? (options.action ? `Couldn't ${options.action}.` : "");
  const code = userFacingCode(error);
  let body: CodeCopy;
  if (code && CODE_COPY[code]) {
    body = (appLanguage() === "ko" ? CODE_COPY_KO[code] : undefined) ?? CODE_COPY[code];
  } else if (isSupervisorConnectionFailure(error)) {
    body = {
      message: tr("Ferryx is reconnecting.", "Ferryx가 다시 연결하는 중입니다."),
      hint: tr("Try again in a moment.", "잠시 후 다시 시도하세요."),
    };
  } else if (code === "SERVER") {
    body = {
      message: tr("Something went wrong on our side.", "Ferryx 서버에 문제가 생겼습니다."),
      hint: tr("Try again in a moment.", "잠시 후 다시 시도하세요."),
    };
  } else {
    body = { message: tr("Something went wrong.", "문제가 생겼습니다."), hint: tr("Try again.", "다시 시도하세요.") };
  }
  return [lead, body.message, body.hint].filter(Boolean).join(" ");
}

/** An error as a surface keeps it: the sentence it shows, and the original for "Details". */
export interface PlainError {
  readonly text: string;
  readonly detail: string | null;
}

/** The original code and message, for "Details" and for copying into a report; never shown first. */
export function errorDetail(error: unknown): string | null {
  const code = readCode(error);
  const message = readMessage(error).trim();
  if (code && message && !message.startsWith(code)) return `${code}: ${message}`;
  return message || code;
}

/** `lead` says what did not work, as a whole sentence in the app's language. */
export function plainError(error: unknown, lead: string): PlainError {
  return { text: userFacingError(error, { lead }), detail: errorDetail(error) };
}
