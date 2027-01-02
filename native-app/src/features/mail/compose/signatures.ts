import { MailError } from "../data/errors";
import {
  type HtmlSanitizer,
  isNonEmptyString,
  isRecord,
  type MailSignature,
  type MailSignatureUpsertPayload,
  normalizeMailError,
  type SignatureErrorClassifier,
  type SignatureFailureStatus,
  type SignatureTransport,
  type ValidationResult,
} from "./ports";

export interface EditingSignatureDraft {
  readonly id?: string;
  readonly account_id: string | null;
  readonly name: string;
  readonly body_html: string;
  readonly is_default: boolean;
}

export type SignaturesPaneStatus = "loading" | "ready" | SignatureFailureStatus;

export interface SignaturesState {
  readonly status: SignaturesPaneStatus;
  readonly statusErrorKey: string | null;
  readonly signatures: readonly MailSignature[];
  readonly editing: EditingSignatureDraft | null;
  readonly hasPendingBodyEdit: boolean;
  readonly saving: boolean;
  readonly deletingIds: ReadonlySet<string>;
  readonly formErrorKey: string | null;
  readonly canSave: boolean;
}

// ---------------------------------------------------------------------------
// Plain-text derivation (`signatureBodyText`)
// ---------------------------------------------------------------------------

function decodeBasicHtmlEntities(text: string): string {
  return text
    .replace(/&nbsp;/gi, " ")
    .replace(/&amp;/gi, "&")
    .replace(/&lt;/gi, "<")
    .replace(/&gt;/gi, ">")
    .replace(/&quot;/gi, '"')
    .replace(/&#39;/gi, "'");
}

/**
 * Derives plain text from sanitized signature HTML without browser `DOMParser`.
 * Matches contract rules: `<br>` -> `\n`, appends `\n` to `p, div, li, tr, h1..h6`,
 * collapses 3+ newlines to `\n\n`, trims.
 * CHECK: Native Expo has no browser `DOMParser`; this pure parser assumes HTML has already
 * been sanitized via `HtmlSanitizer.sanitizeEmailHtml`.
 */
export function signatureBodyText(rawHtml: string, sanitizer: HtmlSanitizer): string {
  const sanitized = sanitizer.sanitizeEmailHtml(rawHtml);
  const withBreaks = sanitized
    .replace(/<br\s*\/?>/gi, "\n")
    .replace(/<\/(?:p|div|li|tr|h[1-6])\s*>/gi, "\n")
    .replace(/<[^>]+>/g, "");
  return decodeBasicHtmlEntities(withBreaks)
    .replace(/\r\n?/g, "\n")
    .replace(/\n{3,}/g, "\n\n")
    .trim();
}

// ---------------------------------------------------------------------------
// Strict server answer parsing & validation
// ---------------------------------------------------------------------------

function parseSignatureRecord(raw: unknown): MailSignature | null {
  if (!isRecord(raw)) return null;
  if (!isNonEmptyString(raw.id) || typeof raw.name !== "string" || typeof raw.body_html !== "string") {
    return null;
  }
  const accountId =
    raw.account_id === null || raw.account_id === undefined
      ? null
      : typeof raw.account_id === "string"
        ? raw.account_id
        : null;
  const bodyText =
    raw.body_text === null || raw.body_text === undefined
      ? null
      : typeof raw.body_text === "string"
        ? raw.body_text
        : null;
  return {
    id: raw.id,
    account_id: accountId,
    name: raw.name,
    body_html: raw.body_html,
    body_text: bodyText,
    is_default: raw.is_default === true,
  };
}

export function parseListSignaturesAnswer(raw: unknown): ValidationResult<readonly MailSignature[]> {
  if (!isRecord(raw) || typeof raw.ok !== "boolean") {
    return {
      ok: false,
      error: new MailError("INVALID_SIGNATURE_RESPONSE", "Malformed list signatures response"),
    };
  }
  if (!raw.ok) {
    return {
      ok: false,
      error: new MailError(
        "SIGNATURE_LIST_FAILED",
        typeof raw.error === "string" ? raw.error : "Failed to list signatures",
      ),
    };
  }
  if (typeof raw.resultJson !== "string") {
    return {
      ok: false,
      error: new MailError("INVALID_SIGNATURE_RESPONSE", "Missing resultJson in list signatures response"),
    };
  }
  let parsedJson: unknown;
  try {
    parsedJson = JSON.parse(raw.resultJson);
  } catch {
    return {
      ok: false,
      error: new MailError("INVALID_SIGNATURE_JSON", "Invalid JSON in list signatures response"),
    };
  }
  if (!Array.isArray(parsedJson)) {
    return {
      ok: false,
      error: new MailError("INVALID_SIGNATURE_JSON", "Expected array of signatures"),
    };
  }
  const items: MailSignature[] = [];
  for (const entry of parsedJson) {
    const sig = parseSignatureRecord(entry);
    if (sig) items.push(sig);
  }
  // Ordering rule: preserves backend order.
  return { ok: true, value: items };
}

export function parseMutationAnswer(raw: unknown, fallbackCode: string): ValidationResult<void> {
  if (!isRecord(raw) || typeof raw.ok !== "boolean") {
    return {
      ok: false,
      error: new MailError("INVALID_SIGNATURE_RESPONSE", "Malformed signature mutation response"),
    };
  }
  if (!raw.ok) {
    return {
      ok: false,
      error: new MailError(fallbackCode, typeof raw.error === "string" ? raw.error : fallbackCode),
    };
  }
  return { ok: true, value: undefined };
}

// ---------------------------------------------------------------------------
// Signatures controller (fixes Defects #1, #2, #3, #4, #5, #6)
// ---------------------------------------------------------------------------

export interface SignaturesControllerOptions {
  readonly transport: SignatureTransport;
  readonly sanitizer: HtmlSanitizer;
  readonly errorClassifier: SignatureErrorClassifier;
  /**
   * Optional account scope.
   * CHECK: Fixes Defect #6 (contract code always passes `null` despite `Signature.account_id`).
   * Defaults to `null` to remain backward-compatible with global signatures.
   */
  readonly accountId?: string | null;
}

export interface SignaturesController {
  getState(): SignaturesState;
  subscribe(listener: () => void): () => void;
  load(): Promise<void>;
  startCreate(accountId?: string | null): void;
  startEdit(signature: MailSignature): void;
  updateEditing(patch: Partial<Pick<EditingSignatureDraft, "name" | "body_html" | "is_default" | "account_id">>): void;
  markBodyPendingEdit(): void;
  cancelEdit(): void;
  /**
   * Saves the active signature draft.
   * Pass `flushBody` to synchronously flush `RichTextEditor` before validation.
   */
  save(flushBody?: () => { readonly html: string }): Promise<boolean>;
  /**
   * Deletes a signature after caller confirmation.
   * Guarded per-ID against double-taps, wrapped in try/catch, and disposal-safe (fixes Defect #3).
   */
  deleteSignature(signatureId: string): Promise<boolean>;
  getSanitizedPreview(rawHtml: string): string;
  dispose(): void;
}

function hasNonEmptyBody(rawHtml: string, sanitizer: HtmlSanitizer): boolean {
  const plain = signatureBodyText(rawHtml, sanitizer);
  if (plain.length > 0) return true;
  // Allow image-only signatures (e.g. company logo `<img ...>`).
  return /<img\b/i.test(sanitizer.sanitizeEmailHtml(rawHtml));
}

export function createSignaturesController(options: SignaturesControllerOptions): SignaturesController {
  const listeners = new Set<() => void>();
  const sanitizedCache = new Map<string, string>();

  let defaultAccountId = options.accountId ?? null;
  let status: SignaturesPaneStatus = "loading";
  let statusErrorKey: string | null = null;
  let signatures: readonly MailSignature[] = [];
  let editing: EditingSignatureDraft | null = null;
  let hasPendingBodyEdit = false;
  let saving = false;
  let deletingIds = new Set<string>();
  let formErrorKey: string | null = null;
  let hasLoaded = false;
  let loadSeq = 0;
  let disposed = false;

  function computeCanSave(): boolean {
    if (saving || !editing) return false;
    if (editing.name.trim().length === 0) return false;
    // Fixes Defect #1: allow Save during the 150ms rich-text debounce window.
    if (hasPendingBodyEdit) return true;
    return hasNonEmptyBody(editing.body_html, options.sanitizer);
  }

  let state: SignaturesState = buildState();

  function buildState(): SignaturesState {
    return {
      status,
      statusErrorKey,
      signatures,
      editing,
      hasPendingBodyEdit,
      saving,
      deletingIds: new Set(deletingIds),
      formErrorKey,
      canSave: computeCanSave(),
    };
  }

  function emit(): void {
    state = buildState();
    for (const listener of [...listeners]) {
      listener();
    }
  }

  function pruneSanitizedCache(): void {
    const activeHtml = new Set<string>(signatures.map((s) => s.body_html));
    if (editing) activeHtml.add(editing.body_html);
    for (const key of [...sanitizedCache.keys()]) {
      if (!activeHtml.has(key)) {
        sanitizedCache.delete(key);
      }
    }
  }

  function getSanitizedPreview(rawHtml: string): string {
    const cached = sanitizedCache.get(rawHtml);
    if (cached !== undefined) return cached;
    const sanitized = options.sanitizer.sanitizeEmailHtml(rawHtml);
    sanitizedCache.set(rawHtml, sanitized);
    return sanitized;
  }

  async function load(): Promise<void> {
    if (disposed) return;
    const mySeq = ++loadSeq;
    if (!hasLoaded) {
      status = "loading";
      statusErrorKey = null;
      emit();
    }

    try {
      const raw = await options.transport.listSignatures(defaultAccountId);
      // Fixes Defect #4: ignore stale concurrent responses.
      if (disposed || mySeq !== loadSeq) return;
      const parsed = parseListSignaturesAnswer(raw);
      if (!parsed.ok) {
        const classified = options.errorClassifier.classify(parsed.error);
        status = classified.status;
        statusErrorKey = classified.messageKey;
        emit();
        return;
      }
      hasLoaded = true;
      signatures = parsed.value;
      status = "ready";
      statusErrorKey = null;
      pruneSanitizedCache();
      emit();
    } catch (err: unknown) {
      if (disposed || mySeq !== loadSeq) return;
      const classified = options.errorClassifier.classify(normalizeMailError(err, "SIGNATURE_LIST_FAILED"));
      status = classified.status;
      statusErrorKey = classified.messageKey;
      emit();
    }
  }

  const unsubscribeChanges = options.transport.subscribeChanges(() => {
    void load();
  });

  return {
    getState: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    load,
    startCreate(accountId) {
      editing = {
        account_id: accountId !== undefined ? accountId : defaultAccountId,
        name: "",
        body_html: "",
        is_default: false,
      };
      hasPendingBodyEdit = false;
      // Fixes Defect #5: clear stale error banner on Add.
      formErrorKey = null;
      emit();
    },
    startEdit(signature) {
      editing = {
        id: signature.id,
        account_id: signature.account_id,
        name: signature.name,
        body_html: signature.body_html,
        is_default: signature.is_default,
      };
      hasPendingBodyEdit = false;
      // Fixes Defect #5: clear stale error banner on Edit.
      formErrorKey = null;
      emit();
    },
    updateEditing(patch) {
      if (!editing) return;
      editing = { ...editing, ...patch };
      if (patch.body_html !== undefined) {
        hasPendingBodyEdit = false;
      }
      formErrorKey = null;
      emit();
    },
    markBodyPendingEdit() {
      if (!editing || hasPendingBodyEdit) return;
      hasPendingBodyEdit = true;
      emit();
    },
    cancelEdit() {
      if (saving) return;
      editing = null;
      hasPendingBodyEdit = false;
      formErrorKey = null;
      pruneSanitizedCache();
      emit();
    },
    async save(flushBody) {
      if (disposed || saving || !editing) return false;
      const flushedHtml = flushBody ? flushBody().html : editing.body_html;
      hasPendingBodyEdit = false;
      editing = { ...editing, body_html: flushedHtml };

      const trimmedName = editing.name.trim();
      // Fixes Defect #2: consistent trimmed name and non-empty body validation.
      if (trimmedName.length === 0 || !hasNonEmptyBody(flushedHtml, options.sanitizer)) {
        formErrorKey = "mailSettings.signatures.fillRequired";
        emit();
        return false;
      }

      saving = true;
      formErrorKey = null;
      emit();

      const bodyHtml = options.sanitizer.sanitizeEmailHtml(flushedHtml);
      const bodyText = signatureBodyText(bodyHtml, options.sanitizer);
      const payload: MailSignatureUpsertPayload = {
        ...(editing.id ? { id: editing.id } : {}),
        account_id: editing.account_id,
        name: trimmedName,
        body_html: bodyHtml,
        body_text: bodyText,
        is_default: editing.is_default,
      };

      try {
        const raw = await options.transport.upsertSignature(JSON.stringify(payload));
        if (disposed) return false;
        const parsed = parseMutationAnswer(raw, "SIGNATURE_SAVE_FAILED");
        if (!parsed.ok) {
          saving = false;
          formErrorKey = options.errorClassifier.classify(parsed.error).messageKey;
          emit();
          return false;
        }
        saving = false;
        editing = null;
        formErrorKey = null;
        emit();
        await load();
        return true;
      } catch (err: unknown) {
        if (disposed) return false;
        saving = false;
        formErrorKey = options.errorClassifier.classify(normalizeMailError(err, "SIGNATURE_SAVE_FAILED")).messageKey;
        emit();
        return false;
      }
    },
    async deleteSignature(signatureId) {
      // Fixes Defect #3: per-ID double-tap guard, try/catch, and disposal check.
      if (disposed || deletingIds.has(signatureId)) return false;
      deletingIds = new Set(deletingIds);
      deletingIds.add(signatureId);
      formErrorKey = null;
      emit();

      try {
        const raw = await options.transport.deleteSignature(signatureId);
        if (disposed) return false;
        const parsed = parseMutationAnswer(raw, "SIGNATURE_DELETE_FAILED");
        deletingIds = new Set(deletingIds);
        deletingIds.delete(signatureId);
        if (!parsed.ok) {
          formErrorKey = "mailSettings.signatures.deleteFailed";
          emit();
          return false;
        }
        formErrorKey = null;
        emit();
        await load();
        return true;
      } catch {
        if (disposed) return false;
        deletingIds = new Set(deletingIds);
        deletingIds.delete(signatureId);
        formErrorKey = "mailSettings.signatures.deleteFailed";
        emit();
        return false;
      }
    },
    getSanitizedPreview,
    dispose() {
      disposed = true;
      loadSeq += 1;
      unsubscribeChanges();
      sanitizedCache.clear();
      listeners.clear();
    },
  };
}
