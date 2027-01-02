// Signature preservation contract around body manipulation & signatures CRUD controller.
import {
  type HtmlSanitizer,
  isNonEmptyString,
  isRecord,
  type MailSignature,
  type MailSignatureUpsertPayload,
  type SignatureErrorClassifier,
  type SignatureFailureStatus,
  type SignatureTransport,
} from "./ports";
import type { BodyParts, BodySplitter } from "./sendPorts";

export interface RewrittenBodyResult {
  readonly bodyText: string;
  readonly bodyHtml: string;
}

/**
 * Splits a compose body into user-authored text, signature, and quoted reply using the
 * injected `BodySplitter` port. If no splitter is provided, treats the entire body as user text.
 */
export function splitComposeBody(
  bodyText: string,
  bodyHtml: string,
  splitter?: BodySplitter,
): BodyParts {
  if (!splitter) {
    return {
      userText: bodyText,
      signatureText: "",
      quoteText: "",
      signatureHtml: "",
      quoteHtml: "",
    };
  }
  return splitter.splitBody(bodyText, bodyHtml);
}

/**
 * Checks whether the user-authored portion (excluding signature and quoted reply) has content.
 */
export function hasUserBodyContent(
  bodyText: string,
  bodyHtml: string,
  splitter?: BodySplitter,
): boolean {
  const parts = splitComposeBody(bodyText, bodyHtml, splitter);
  return parts.userText.trim().length > 0;
}

/**
 * Reattaches `signatureText`/`quoteText` and `signatureHtml`/`quoteHtml` unchanged after
 * replacing the user-authored portion.
 */
export function reassembleBodyWithSignature(
  adjustedUserText: string,
  adjustedUserHtml: string,
  parts: BodyParts,
): RewrittenBodyResult {
  return {
    bodyText: adjustedUserText + parts.signatureText + parts.quoteText,
    bodyHtml: adjustedUserHtml + parts.signatureHtml + parts.quoteHtml,
  };
}

/**
 * Extracts normalized plain text from signature HTML after sanitizing:
 * converts `<br>` and closing block tags to newlines, strips remaining tags,
 * decodes basic HTML entities, and collapses 3+ consecutive newlines to 2.
 */
export function signatureBodyText(rawHtml: string, sanitizer: HtmlSanitizer): string {
  const sanitized = sanitizer.sanitizeEmailHtml(rawHtml);
  return sanitized
    .replace(/\r\n?/g, "\n")
    .replace(/<br\s*\/?>/gi, "\n")
    .replace(/<\/(p|div|li|tr|h[1-6]|blockquote)>/gi, "\n")
    .replace(/<[^>]+>/g, "")
    .replace(/&nbsp;/gi, " ")
    .replace(/&amp;/gi, "&")
    .replace(/&lt;/gi, "<")
    .replace(/&gt;/gi, ">")
    .replace(/&quot;/gi, '"')
    .replace(/&#39;/gi, "'")
    .replace(/\n{3,}/g, "\n\n")
    .trim();
}

export interface EditingSignature {
  readonly id?: string;
  readonly account_id: string | null;
  readonly name: string;
  readonly body_html: string;
  readonly is_default: boolean;
}

export type SignaturesPaneStatus = "loading" | "ready" | SignatureFailureStatus;

export interface SignaturesState {
  readonly status: SignaturesPaneStatus;
  readonly signatures: readonly MailSignature[];
  readonly errorMessageKey: string | null;
  readonly editing: EditingSignature | null;
  readonly hasPendingBodyEdit: boolean;
  readonly canSave: boolean;
  readonly saving: boolean;
  readonly deletingIds: ReadonlySet<string>;
  readonly formErrorKey: string | null;
}

export interface SignaturesControllerOptions {
  readonly transport: SignatureTransport;
  readonly sanitizer: HtmlSanitizer;
  readonly errorClassifier: SignatureErrorClassifier;
  readonly accountId?: string | null;
}

export interface SignaturesController {
  getState(): SignaturesState;
  subscribe(listener: () => void): () => void;
  load(): Promise<void>;
  startCreate(): void;
  startEdit(signature: MailSignature): void;
  cancelEdit(): void;
  updateEditing(
    patch: Partial<Pick<EditingSignature, "name" | "body_html" | "is_default">>,
  ): void;
  markBodyPendingEdit(): void;
  save(flushBody?: () => { readonly html: string }): Promise<boolean>;
  deleteSignature(signatureId: string): Promise<boolean>;
  dispose(): void;
}

function parseSignaturesJson(rawJson: string): readonly MailSignature[] {
  const parsed: unknown = JSON.parse(rawJson);
  if (!Array.isArray(parsed)) return [];
  const result: MailSignature[] = [];
  for (const item of parsed) {
    if (!isRecord(item)) continue;
    if (
      !isNonEmptyString(item.id) ||
      typeof item.name !== "string" ||
      typeof item.body_html !== "string"
    ) {
      continue;
    }
    result.push({
      id: item.id,
      account_id: typeof item.account_id === "string" ? item.account_id : null,
      name: item.name,
      body_html: item.body_html,
      body_text: typeof item.body_text === "string" ? item.body_text : null,
      is_default: item.is_default === true,
    });
  }
  return result;
}

export function createSignaturesController(
  options: SignaturesControllerOptions,
): SignaturesController {
  const accountId = options.accountId ?? null;
  const listeners = new Set<() => void>();

  let status: SignaturesPaneStatus = "loading";
  let signatures: readonly MailSignature[] = [];
  let errorMessageKey: string | null = null;
  let editing: EditingSignature | null = null;
  let hasPendingBodyEdit = false;
  let saving = false;
  const deletingIds = new Set<string>();
  let formErrorKey: string | null = null;
  let hasLoaded = false;
  let loadSeq = 0;
  let disposed = false;

  const computeCanSave = (): boolean => {
    if (saving || editing === null) return false;
    if (editing.name.trim().length === 0) return false;
    if (hasPendingBodyEdit) return true;
    return signatureBodyText(editing.body_html, options.sanitizer).length > 0;
  };

  const buildState = (): SignaturesState => ({
    status,
    signatures,
    errorMessageKey,
    editing,
    hasPendingBodyEdit,
    canSave: computeCanSave(),
    saving,
    deletingIds: new Set(deletingIds),
    formErrorKey,
  });

  let state: SignaturesState = buildState();

  const emit = (): void => {
    state = buildState();
    for (const listener of [...listeners]) {
      listener();
    }
  };

  const load = async (): Promise<void> => {
    if (disposed) return;
    const mySeq = ++loadSeq;
    if (!hasLoaded) {
      status = "loading";
      errorMessageKey = null;
      emit();
    }
    try {
      const response = await options.transport.listSignatures(accountId);
      if (disposed || mySeq !== loadSeq) return;
      if (!isRecord(response) || response.ok !== true) {
        const classified = options.errorClassifier.classify(response);
        status = classified.status;
        errorMessageKey = classified.messageKey;
        emit();
        return;
      }
      const rawJson = typeof response.resultJson === "string" ? response.resultJson : "[]";
      signatures = parseSignaturesJson(rawJson);
      hasLoaded = true;
      status = "ready";
      errorMessageKey = null;
      emit();
    } catch (error: unknown) {
      if (disposed || mySeq !== loadSeq) return;
      const classified = options.errorClassifier.classify(error);
      status = classified.status;
      errorMessageKey = classified.messageKey;
      emit();
    }
  };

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

    startCreate() {
      formErrorKey = null;
      hasPendingBodyEdit = false;
      editing = {
        account_id: accountId,
        name: "",
        body_html: "",
        is_default: false,
      };
      emit();
    },

    startEdit(signature) {
      formErrorKey = null;
      hasPendingBodyEdit = false;
      editing = {
        id: signature.id,
        account_id: signature.account_id,
        name: signature.name,
        body_html: signature.body_html,
        is_default: signature.is_default,
      };
      emit();
    },

    cancelEdit() {
      if (saving) return;
      editing = null;
      hasPendingBodyEdit = false;
      formErrorKey = null;
      emit();
    },

    updateEditing(patch) {
      if (!editing) return;
      if (patch.body_html !== undefined) {
        hasPendingBodyEdit = false;
      }
      editing = { ...editing, ...patch };
      formErrorKey = null;
      emit();
    },

    markBodyPendingEdit() {
      if (!editing || hasPendingBodyEdit) return;
      hasPendingBodyEdit = true;
      emit();
    },

    async save(flushBody) {
      if (disposed || saving || !editing) return false;
      const rawHtml = flushBody ? flushBody().html : editing.body_html;
      const trimmedName = editing.name.trim();
      const sanitizedHtml = options.sanitizer.sanitizeEmailHtml(rawHtml);
      const bodyText = signatureBodyText(sanitizedHtml, options.sanitizer);

      if (!trimmedName || !bodyText) {
        hasPendingBodyEdit = false;
        formErrorKey = "mailSettings.signatures.fillRequired";
        emit();
        return false;
      }

      saving = true;
      formErrorKey = null;
      emit();

      try {
        const payload: MailSignatureUpsertPayload = {
          ...(editing.id ? { id: editing.id } : {}),
          account_id: editing.account_id,
          name: trimmedName,
          body_html: sanitizedHtml,
          body_text: bodyText,
          is_default: editing.is_default,
        };
        const response = await options.transport.upsertSignature(JSON.stringify(payload));
        if (disposed) return false;
        if (!isRecord(response) || response.ok !== true) {
          formErrorKey = "mailSettings.signatures.saveFailed";
          saving = false;
          emit();
          return false;
        }
        editing = null;
        hasPendingBodyEdit = false;
        saving = false;
        emit();
        await load();
        return true;
      } catch {
        if (disposed) return false;
        formErrorKey = "mailSettings.signatures.saveFailed";
        saving = false;
        emit();
        return false;
      }
    },

    async deleteSignature(signatureId) {
      if (disposed || deletingIds.has(signatureId)) return false;
      deletingIds.add(signatureId);
      formErrorKey = null;
      emit();

      let deleted = false;
      try {
        const response = await options.transport.deleteSignature(signatureId);
        if (disposed) return false;
        deleted = isRecord(response) && response.ok === true;
        if (!deleted) {
          formErrorKey = "mailSettings.signatures.deleteFailed";
        } else if (editing?.id === signatureId) {
          editing = null;
          hasPendingBodyEdit = false;
        }
      } catch {
        if (disposed) return false;
        formErrorKey = "mailSettings.signatures.deleteFailed";
      } finally {
        deletingIds.delete(signatureId);
        if (!disposed) emit();
      }

      if (deleted && !disposed) {
        await load();
      }
      return deleted;
    },

    dispose() {
      disposed = true;
      unsubscribeChanges();
      listeners.clear();
    },
  };
}
