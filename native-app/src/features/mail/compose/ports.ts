import { MailError, mailError } from "../data/errors";

/**
 * Injected clock compatible with `Clock` used in `data/arrivals.ts`, `data/computer.ts`, and `data/dueMail.ts`.
 * Declared here because `../../../connection/types` is not shown in the source excerpt.
 */
export interface ComposeClock {
  now(): number;
  after(ms: number, callback: () => void): () => void;
}

export interface IdGenerator {
  nextId(prefix: string): string;
}

export type ValidationResult<T> =
  | { readonly ok: true; readonly value: T }
  | { readonly ok: false; readonly error: MailError };

/** Contact item returned by contact search. */
export interface ContactSuggestion {
  readonly id: string;
  readonly email: string;
  readonly name: string | null;
  readonly is_vip: boolean;
}

/** Contact group item returned by group search. */
export interface ContactGroupSuggestion {
  readonly id: string;
  readonly name: string;
  readonly member_emails: readonly string[];
}

/**
 * Transport for recipient autocomplete (`api.searchContacts` / `api.searchContactGroups`).
 * Server endpoints, HTTP methods, and full schemas are NOT SHOWN in the contract.
 */
export interface RecipientSearchTransport {
  searchContacts(accountId: string, query: string, limit: number): Promise<unknown>;
  searchContactGroups(accountId: string, query: string): Promise<unknown>;
}

/**
 * Optional override for `parseRecipientsFn`, whose implementation is NOT SHOWN in the contract.
 */
export type RecipientParser = (raw: string) => readonly string[];

/**
 * Sanitizer port for `sanitizeEmailHtml`, whose implementation is NOT SHOWN in the contract.
 */
export interface HtmlSanitizer {
  sanitizeEmailHtml(rawHtml: string): string;
}

/**
 * Async image file reader port for inline image insertion (replaces DOM `FileReader` in native Expo).
 */
export interface InlineImageReader {
  readAsDataUrl(fileId: string): Promise<string>;
}

/**
 * Signature record stored by the mail engine.
 */
export interface MailSignature {
  readonly id: string;
  readonly account_id: string | null;
  readonly name: string;
  readonly body_html: string;
  readonly body_text: string | null;
  readonly is_default: boolean;
}

export interface MailSignatureUpsertPayload {
  readonly id?: string;
  readonly account_id: string | null;
  readonly name: string;
  readonly body_html: string;
  readonly body_text: string;
  readonly is_default: boolean;
}

/**
 * Transport for signature IPC/engine calls (`mailListSignatures`, `mailUpsertSignature`, `mailDeleteSignature`)
 * and external change notifications (`router.onMailSignaturesChanged`).
 */
export interface SignatureTransport {
  listSignatures(accountId: string | null): Promise<unknown>;
  upsertSignature(requestJson: string): Promise<unknown>;
  deleteSignature(signatureId: string): Promise<unknown>;
  subscribeChanges(listener: () => void): () => void;
}

/**
 * Error classification port for `classifyMailSettingsFailure` / `mailSettingsFailureKey`,
 * whose implementations are NOT SHOWN in the contract.
 */
export type SignatureFailureStatus = "unavailable" | "error";

export interface SignatureErrorClassifier {
  classify(error: unknown): {
    readonly status: SignatureFailureStatus;
    readonly messageKey: string;
  };
}

/**
 * Draft & send transport port.
 * CHECK: Draft persistence, conflict resolution, and send calls are NOT SHOWN in the contract
 * (only `SaveDraft` appears in `data/handoff.ts`). Wire this port to `MailSource.call` during integration.
 */
export interface DraftPayload {
  readonly draftId: string | null;
  readonly accountId: string;
  readonly to: readonly string[];
  readonly cc: readonly string[];
  readonly bcc: readonly string[];
  readonly subject: string;
  readonly bodyHtml: string;
  readonly bodyText: string;
}

export interface SendPayload extends DraftPayload {
  readonly clientSendId: string;
}

export interface DraftTransport {
  saveDraft(payload: DraftPayload): Promise<unknown>;
  deleteDraft(accountId: string, draftId: string): Promise<unknown>;
  sendMail(payload: SendPayload): Promise<unknown>;
}

/** Shared type guards for strict parsing of untrusted server answers. */
export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function isNonEmptyString(value: unknown): value is string {
  return typeof value === "string" && value.trim().length > 0;
}

export function normalizeMailError(error: unknown, fallbackCode: string): MailError {
  const normalized = mailError(error);
  if (normalized.code === "UNKNOWN") {
    return new MailError(fallbackCode, normalized.message, normalized.details);
  }
  return normalized;
}
