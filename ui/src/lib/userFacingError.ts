/**
 * Turns any error a surface can catch into one sentence a person can act on.
 *
 * Raw transport messages, provider payloads, error codes and session ids never reach the
 * screen: callers branch on the typed `code` for logic and render only this text.
 * `plainError` keeps the original as `detail`, which a surface shows only behind "Details".
 */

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
  SESSION_NOT_GRANTED_TO_DEVICE: {
    message: "This device isn't allowed to open that terminal.",
    hint: "On the desktop, approve this device under Settings > Remote, then try again.",
  },
  SESSION_OUT_OF_DEVICE_SCOPE: {
    message: "This device isn't allowed to open that terminal.",
    hint: "Choose another terminal, or widen this device's access on the desktop under Settings > Remote.",
  },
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
    body = CODE_COPY[code];
  } else if (isSupervisorConnectionFailure(error)) {
    body = {
      message: "Ferryx is reconnecting.",
      hint: "Try again in a moment.",
    };
  } else if (code === "SERVER") {
    body = {
      message: "Something went wrong on our side.",
      hint: "Try again in a moment.",
    };
  } else {
    body = { message: "Something went wrong.", hint: "Try again." };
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
