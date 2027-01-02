// Structured mail backend errors. `callMail` keeps the daemon's `{ code, message, details }`
// and every UI branch decides on `code` (or a structured `details` field), never on the
// message text, which is the backend's human-readable diagnostic and may change or be
// localized.

import {
  errorDetail,
  userFacingCode,
  userFacingError,
  type PlainError,
} from "../../lib/userFacingError";

export interface MailErrorInfo {
  readonly code: string;
  readonly message: string;
  readonly details: Record<string, unknown>;
}

/** Wire codes the mail UI branches on. Unknown codes fall through to the generic path. */
export const MAIL_ERROR_CODES = {
  /** The backend ran the call and it failed (message is the diagnostic). */
  failed: "MAIL_FAILED",
  /** The backend refused before running (not initialized, validated input). */
  rejected: "MAIL_REJECTED",
  /** The daemon's mail backend is not available. */
  unavailable: "MAIL_UNAVAILABLE",
  /** The account needs the user to sign in again. */
  authRequired: "MAIL_AUTH_REQUIRED",
  /** The provider throttled the request (HTTP 429 / quota). */
  rateLimited: "MAIL_RATE_LIMITED",
  /** Delete would expunge permanently because the account has no Trash folder. */
  noTrash: "MAIL_NO_TRASH",
  /** A pinned loopback certificate changed and has to be confirmed again. */
  certificateChanged: "MAIL_CERTIFICATE_CHANGED",
  /** A server (IMAP/SMTP host) change needs the password entered again. */
  credentialsRequired: "MAIL_CREDENTIALS_REQUIRED",
  /** Only the Ferryx GUI (not an agent or other same-user process) may run this call. */
  ownerOnly: "MAIL_OWNER_ONLY",
  /** The attachment type may not be opened directly; `details.saveInstead` offers Save. */
  attachmentBlocked: "MAIL_ATTACHMENT_BLOCKED",
  /** No AI provider is configured; offer the AI settings. */
  aiNotConfigured: "MAIL_AI_NOT_CONFIGURED",
  /** The owner keeps this account from the assistant. */
  assistantExcluded: "ASSISTANT_EXCLUDED",
  /** The RSVP is saved; its reply to the organizer waits offline and a later sync sends it. */
  rsvpReplyQueued: "MAIL_RSVP_REPLY_QUEUED",
  /** The PGP private key is protected; ask for its passphrase and call again with it. */
  pgpPassphraseRequired: "MAIL_PGP_PASSPHRASE_REQUIRED",
  /** The passphrase given does not open the PGP private key. */
  pgpPassphraseIncorrect: "MAIL_PGP_PASSPHRASE_INCORRECT",
} as const;

export class MailCallError extends Error {
  readonly code: string;
  readonly details: Record<string, unknown>;

  constructor(info: MailErrorInfo) {
    super(info.message);
    this.name = "MailCallError";
    this.code = info.code;
    this.details = info.details;
  }

  toInfo(): MailErrorInfo {
    return { code: this.code, message: this.message, details: this.details };
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** The structured error of `error`, or `UNKNOWN` for anything that did not come from the backend. */
export function mailErrorInfo(error: unknown): MailErrorInfo {
  if (error instanceof MailCallError) return error.toInfo();
  if (isRecord(error) && typeof error.code === "string" && typeof error.message === "string") {
    return {
      code: error.code,
      message: error.message,
      details: isRecord(error.details) ? error.details : {},
    };
  }
  return {
    code: "UNKNOWN",
    message: error instanceof Error ? error.message : typeof error === "string" ? error : "",
    details: {},
  };
}

export function mailErrorCode(error: unknown): string {
  return mailErrorInfo(error).code;
}

function detailKind(info: MailErrorInfo): string | null {
  const kind = info.details.kind ?? info.details.error_type;
  return typeof kind === "string" ? kind : null;
}

/** The account must be signed in again (structured code or `details.kind == "auth"`). */
export function isMailAuthError(error: unknown): boolean {
  const info = mailErrorInfo(error);
  return info.code === MAIL_ERROR_CODES.authRequired || detailKind(info) === "auth";
}

export function isMailRateLimited(error: unknown): boolean {
  const info = mailErrorInfo(error);
  return info.code === MAIL_ERROR_CODES.rateLimited || detailKind(info) === "rate_limit";
}

export function isMailUnavailable(error: unknown): boolean {
  return mailErrorCode(error) === MAIL_ERROR_CODES.unavailable;
}

export function isMailNoTrash(error: unknown): boolean {
  return mailErrorCode(error) === MAIL_ERROR_CODES.noTrash;
}

export function isMailRsvpReplyQueued(error: unknown): boolean {
  return mailErrorCode(error) === MAIL_ERROR_CODES.rsvpReplyQueued;
}

function normalizeMailError(error: unknown): unknown {
  const info = mailErrorInfo(error);
  // `lib/userFacingError` maps `MAIL_FAILED` to sign-in email copy; mail backend calls use it
  // as a generic failure code, so strip it before delegating while keeping `errorDetail` intact.
  if (info.code === MAIL_ERROR_CODES.failed) return {};
  if (isMailAuthError(error)) return { code: "UNAUTHORIZED" };
  if (isMailRateLimited(error)) return { code: "RATE_LIMITED" };
  return error;
}

function toLeadSentence(lead: string): string {
  const trimmed = lead.trim();
  if (!trimmed) return "";
  return /[.!?…]$/.test(trimmed) ? trimmed : `${trimmed}.`;
}

/** A plain user-facing message for a mail failure; never exposes raw backend prose or codes. */
export function mailErrorMessage(error: unknown, fallback: string): string {
  const normalized = normalizeMailError(error);
  const code = userFacingCode(normalized);
  const trimmedFallback = fallback.trim();
  if (!trimmedFallback) return userFacingError(normalized);
  if (code && code !== "UNKNOWN" && code !== MAIL_ERROR_CODES.failed && !code.startsWith("MAIL_")) {
    return userFacingError(normalized, { lead: toLeadSentence(trimmedFallback) });
  }
  return trimmedFallback;
}

/** A plain mail error with the original code/message tucked away for "Details". */
export function mailPlainError(error: unknown, lead: string): PlainError {
  return {
    text: mailErrorMessage(error, lead),
    detail: errorDetail(error),
  };
}
