import { MailError } from "../data/errors";
import {
  type ComposeClock,
  type DraftPayload,
  type DraftTransport,
  type IdGenerator,
  isNonEmptyString,
  isRecord,
  normalizeMailError,
  type SendPayload,
  type ValidationResult,
} from "./ports";
import { isValidRecipientEmail } from "./recipients";

/**
 * CHECK: All draft auto-save, send, retry, and offline queue timings are NOT SHOWN in the contract.
 * These defaults can be overridden via `DraftCoordinatorOptions` once backend limits are finalized.
 */
export const DRAFT_AUTOSAVE_DEBOUNCE_MS = 1_000;
export const OFFLINE_RETRY_BASE_MS = 1_000;
export const OFFLINE_RETRY_MAX_MS = 30_000;
export const OFFLINE_MAX_ATTEMPTS = 5;

export interface SavedDraftAnswer {
  readonly draftId: string;
  readonly updatedAtMs: number | null;
}

export interface SentMailAnswer {
  readonly messageId: string;
  readonly alreadySent: boolean;
}

export function parseSaveDraftAnswer(raw: unknown): ValidationResult<SavedDraftAnswer> {
  if (!isRecord(raw) || !isNonEmptyString(raw.draft_id)) {
    return {
      ok: false,
      error: new MailError("INVALID_DRAFT_RESPONSE", "Expected draft_id in saveDraft answer"),
    };
  }
  const updatedAtMs = typeof raw.updated_at_ms === "number" && Number.isFinite(raw.updated_at_ms)
    ? raw.updated_at_ms
    : null;
  return { ok: true, value: { draftId: raw.draft_id, updatedAtMs } };
}

export function parseSendMailAnswer(raw: unknown): ValidationResult<SentMailAnswer> {
  if (!isRecord(raw) || !isNonEmptyString(raw.message_id)) {
    return {
      ok: false,
      error: new MailError("INVALID_SEND_RESPONSE", "Expected message_id in sendMail answer"),
    };
  }
  return {
    ok: true,
    value: {
      messageId: raw.message_id,
      alreadySent: raw.already_sent === true,
    },
  };
}

/**
 * Determines whether a failed save/send should be queued for retry/reconnect.
 * CHECK: Exact retryable error codes are NOT SHOWN in the contract; aligned with `data/computer.ts` codes.
 */
export function isRetryableTransportError(error: MailError): boolean {
  return (
    error.code === "MAIL_UNREACHABLE" ||
    error.code === "MAIL_UNAVAILABLE" ||
    error.code === "NETWORK_OFFLINE" ||
    error.code === "RATE_LIMITED" ||
    error.code === "TIMEOUT"
  );
}

// ---------------------------------------------------------------------------
// Offline queue for draft saves & idempotent sends
// ---------------------------------------------------------------------------

export type QueuedComposeOp =
  | {
      readonly kind: "saveDraft";
      readonly localKey: string;
      readonly payload: DraftPayload;
      readonly attempts: number;
    }
  | {
      readonly kind: "sendMail";
      readonly localKey: string;
      readonly payload: SendPayload;
      readonly attempts: number;
    };

export interface OfflineQueueState {
  readonly online: boolean;
  readonly items: readonly QueuedComposeOp[];
  readonly draining: boolean;
}

export type ComposeDraftStatus =
  | "idle"
  | "dirty"
  | "saving"
  | "saved"
  | "queued_save"
  | "sending"
  | "queued_send"
  | "sent"
  | "error";

export interface ComposeDraftState {
  readonly localKey: string;
  readonly draftId: string | null;
  readonly accountId: string;
  readonly to: readonly string[];
  readonly cc: readonly string[];
  readonly bcc: readonly string[];
  readonly subject: string;
  readonly bodyHtml: string;
  readonly bodyText: string;
  readonly status: ComposeDraftStatus;
  readonly clientSendId: string | null;
  readonly sentMessageId: string | null;
  readonly lastSavedAtMs: number | null;
  readonly error: MailError | null;
  readonly queue: OfflineQueueState;
}

export interface DraftCoordinatorOptions {
  readonly localKey: string;
  readonly accountId: string;
  readonly initialDraftId?: string | null;
  readonly initialOnline?: boolean;
  readonly autosaveDebounceMs?: number;
  readonly retryBaseMs?: number;
  readonly retryMaxMs?: number;
  readonly maxAttempts?: number;
  readonly clock: ComposeClock;
  readonly transport: DraftTransport;
  readonly ids: IdGenerator;
  /** Optional boundary flush hook connected to `RichTextBuffer.flush`. */
  readonly flushEditor?: () => { readonly html: string; readonly text?: string };
}

export interface DraftCoordinator {
  getState(): ComposeDraftState;
  subscribe(listener: () => void): () => void;
  updateFields(
    patch: Partial<Pick<DraftPayload, "to" | "cc" | "bcc" | "subject" | "bodyHtml" | "bodyText">>,
  ): void;
  /** Marks dirty immediately on first buffered rich-text edit (contract Section 2 `onPendingEdit`). */
  markPendingEditorEdit(): void;
  /** Flushes editor and saves draft immediately (or queues if offline). */
  saveNow(): Promise<boolean>;
  /**
   * Idempotent send: validates recipients, flushes editor, assigns one stable `clientSendId`,
   * blocks double-taps, and queues for reconnect if offline or transiently unavailable.
   */
  send(): Promise<boolean>;
  /** Updates connectivity state; transitioning to `online = true` triggers queue drain. */
  setOnline(online: boolean): void;
  /** Attempts to drain queued offline operations immediately. */
  drainQueue(): Promise<void>;
  dispose(): void;
}

export function createDraftCoordinator(options: DraftCoordinatorOptions): DraftCoordinator {
  const autosaveMs = options.autosaveDebounceMs ?? DRAFT_AUTOSAVE_DEBOUNCE_MS;
  const retryBaseMs = options.retryBaseMs ?? OFFLINE_RETRY_BASE_MS;
  const retryMaxMs = options.retryMaxMs ?? OFFLINE_RETRY_MAX_MS;
  const maxAttempts = options.maxAttempts ?? OFFLINE_MAX_ATTEMPTS;

  const listeners = new Set<() => void>();
  let draftId: string | null = options.initialDraftId ?? null;
  let to: readonly string[] = [];
  let cc: readonly string[] = [];
  let bcc: readonly string[] = [];
  let subject = "";
  let bodyHtml = "";
  let bodyText = "";
  let status: ComposeDraftStatus = "idle";
  let clientSendId: string | null = null;
  let sentMessageId: string | null = null;
  let lastSavedAtMs: number | null = null;
  let error: MailError | null = null;

  let online = options.initialOnline ?? true;
  let queue: QueuedComposeOp[] = [];
  let draining = false;
  let saveSeq = 0;
  let sendInFlight = false;
  let cancelAutosave: (() => void) | null = null;
  let cancelRetry: (() => void) | null = null;
  let disposed = false;

  function isSendLocked(): boolean {
    return status === "sending" || status === "queued_send" || status === "sent";
  }

  let state: ComposeDraftState = buildState();

  function buildState(): ComposeDraftState {
    return {
      localKey: options.localKey,
      draftId,
      accountId: options.accountId,
      to,
      cc,
      bcc,
      subject,
      bodyHtml,
      bodyText,
      status,
      clientSendId,
      sentMessageId,
      lastSavedAtMs,
      error,
      queue: { online, items: [...queue], draining },
    };
  }

  function emit(): void {
    state = buildState();
    for (const listener of [...listeners]) {
      listener();
    }
  }

  function clearAutosave(): void {
    if (cancelAutosave !== null) {
      cancelAutosave();
      cancelAutosave = null;
    }
  }

  function clearRetry(): void {
    if (cancelRetry !== null) {
      cancelRetry();
      cancelRetry = null;
    }
  }

  function syncFromEditorBoundary(): void {
    if (!options.flushEditor) return;
    const flushed = options.flushEditor();
    bodyHtml = flushed.html;
    if (flushed.text !== undefined) {
      bodyText = flushed.text;
    }
  }

  function currentDraftPayload(): DraftPayload {
    return {
      draftId,
      accountId: options.accountId,
      to: [...to],
      cc: [...cc],
      bcc: [...bcc],
      subject,
      bodyHtml,
      bodyText,
    };
  }

  function enqueueSave(payload: DraftPayload, attempts: number): void {
    // Coalesce pending saves for this draft so only the latest snapshot is sent.
    const next: QueuedComposeOp = {
      kind: "saveDraft",
      localKey: options.localKey,
      payload,
      attempts,
    };
    const existingIdx = queue.findIndex((op) => op.kind === "saveDraft" && op.localKey === options.localKey);
    if (existingIdx >= 0) {
      queue = queue.map((op, i) => (i === existingIdx ? next : op));
    } else {
      queue = [...queue, next];
    }
  }

  function enqueueSend(payload: SendPayload, attempts: number): void {
    // A queued send supersedes any queued draft save for the same draft and deduplicates by clientSendId.
    const filtered = queue.filter(
      (op) =>
        !(op.kind === "saveDraft" && op.localKey === options.localKey) &&
        !(op.kind === "sendMail" && op.payload.clientSendId === payload.clientSendId),
    );
    queue = [
      ...filtered,
      {
        kind: "sendMail",
        localKey: options.localKey,
        payload,
        attempts,
      },
    ];
  }

  function scheduleRetry(attempts: number): void {
    clearRetry();
    if (disposed || !online || queue.length === 0) return;
    const delay = Math.min(retryBaseMs * 2 ** Math.max(0, attempts - 1), retryMaxMs);
    cancelRetry = options.clock.after(delay, () => {
      cancelRetry = null;
      void drainQueue();
    });
  }

  function scheduleAutosave(): void {
    clearAutosave();
    if (disposed || isSendLocked()) return;
    if (autosaveMs <= 0) {
      void saveNow();
      return;
    }
    cancelAutosave = options.clock.after(autosaveMs, () => {
      cancelAutosave = null;
      void saveNow();
    });
  }

  async function saveNow(): Promise<boolean> {
    if (disposed || isSendLocked()) {
      return false;
    }
    clearAutosave();
    syncFromEditorBoundary();
    const payload = currentDraftPayload();

    if (!online) {
      enqueueSave(payload, 0);
      status = "queued_save";
      error = null;
      emit();
      return true;
    }

    const mySeq = ++saveSeq;
    status = "saving";
    error = null;
    emit();

    try {
      const raw = await options.transport.saveDraft(payload);
      if (disposed || mySeq !== saveSeq || isSendLocked()) {
        return false;
      }
      const parsed = parseSaveDraftAnswer(raw);
      if (!parsed.ok) {
        status = "error";
        error = parsed.error;
        emit();
        return false;
      }
      draftId = parsed.value.draftId;
      lastSavedAtMs = parsed.value.updatedAtMs ?? options.clock.now();
      status = "saved";
      error = null;
      emit();
      return true;
    } catch (err: unknown) {
      if (disposed || mySeq !== saveSeq || isSendLocked()) return false;
      const normalized = normalizeMailError(err, "DRAFT_SAVE_FAILED");
      if (isRetryableTransportError(normalized)) {
        enqueueSave(payload, 1);
        status = "queued_save";
        error = normalized;
        emit();
        scheduleRetry(1);
        return false;
      }
      status = "error";
      error = normalized;
      emit();
      return false;
    }
  }

  function validateRecipientsForSend(): MailError | null {
    const all = [...to, ...cc, ...bcc];
    if (all.length === 0) {
      return new MailError("NO_RECIPIENTS", "At least one recipient is required to send");
    }
    const invalid = all.filter((addr) => !isValidRecipientEmail(addr));
    if (invalid.length > 0) {
      return new MailError("INVALID_RECIPIENTS", "One or more recipients are invalid", {
        invalid,
      });
    }
    return null;
  }

  async function send(): Promise<boolean> {
    // Idempotency & double-tap guard: never issue a second send while sending, queued, or already sent.
    if (disposed || sendInFlight || isSendLocked()) {
      return false;
    }

    clearAutosave();
    syncFromEditorBoundary();

    const recipientError = validateRecipientsForSend();
    if (recipientError) {
      status = "error";
      error = recipientError;
      emit();
      return false;
    }

    // Reuse existing clientSendId if retrying a previously failed send attempt.
    if (clientSendId === null) {
      clientSendId = options.ids.nextId("send");
    }

    const payload: SendPayload = {
      ...currentDraftPayload(),
      clientSendId,
    };

    if (!online) {
      enqueueSend(payload, 0);
      status = "queued_send";
      error = null;
      emit();
      return true;
    }

    sendInFlight = true;
    status = "sending";
    error = null;
    emit();

    try {
      const raw = await options.transport.sendMail(payload);
      if (disposed) return false;
      const parsed = parseSendMailAnswer(raw);
      sendInFlight = false;
      if (!parsed.ok) {
        status = "error";
        error = parsed.error;
        emit();
        return false;
      }
      sentMessageId = parsed.value.messageId;
      status = "sent";
      error = null;
      queue = queue.filter((op) => op.localKey !== options.localKey);
      emit();
      return true;
    } catch (err: unknown) {
      if (disposed) return false;
      sendInFlight = false;
      const normalized = normalizeMailError(err, "MAIL_SEND_FAILED");
      if (isRetryableTransportError(normalized)) {
        enqueueSend(payload, 1);
        status = "queued_send";
        error = normalized;
        emit();
        scheduleRetry(1);
        return false;
      }
      status = "error";
      error = normalized;
      emit();
      return false;
    }
  }

  async function drainQueue(): Promise<void> {
    if (disposed || !online || draining || queue.length === 0) return;
    clearRetry();
    draining = true;
    emit();

    while (!disposed && online && queue.length > 0) {
      const head = queue[0];
      if (!head) break;
      const mySeq = head.kind === "saveDraft" ? ++saveSeq : saveSeq;

      try {
        if (head.kind === "saveDraft") {
          const raw = await options.transport.saveDraft({ ...head.payload, draftId });
          if (disposed) break;
          queue = queue.filter((op) => op !== head);
          if (isSendLocked() || mySeq !== saveSeq) {
            // A newer save is on its way, but the next one must write to this draft instead of starting another.
            const stored = parseSaveDraftAnswer(raw);
            if (draftId === null && stored.ok) draftId = stored.value.draftId;
            emit();
            continue;
          }
          const parsed = parseSaveDraftAnswer(raw);
          if (!parsed.ok) {
            status = "error";
            error = parsed.error;
            emit();
            continue;
          }
          draftId = parsed.value.draftId;
          lastSavedAtMs = parsed.value.updatedAtMs ?? options.clock.now();
          if (status === "queued_save") {
            status = "saved";
            error = null;
          }
          emit();
        } else {
          const raw = await options.transport.sendMail({ ...head.payload, draftId });
          if (disposed) break;
          const parsed = parseSendMailAnswer(raw);
          if (!parsed.ok) {
            queue = queue.filter((op) => op !== head);
            status = "error";
            error = parsed.error;
            emit();
            continue;
          }
          sentMessageId = parsed.value.messageId;
          status = "sent";
          error = null;
          queue = queue.filter((op) => op !== head);
          emit();
        }
      } catch (err: unknown) {
        if (disposed) break;
        if (head.kind === "saveDraft" && (isSendLocked() || mySeq !== saveSeq)) {
          queue = queue.filter((op) => op !== head);
          emit();
          continue;
        }
        const normalized = normalizeMailError(err, head.kind === "sendMail" ? "MAIL_SEND_FAILED" : "DRAFT_SAVE_FAILED");
        const nextAttempts = head.attempts + 1;
        if (isRetryableTransportError(normalized) && nextAttempts < maxAttempts) {
          const updated: QueuedComposeOp = { ...head, attempts: nextAttempts };
          queue = queue.map((op) => (op === head ? updated : op));
          error = normalized;
          draining = false;
          emit();
          scheduleRetry(nextAttempts);
          return;
        }
        // Permanent failure or retry budget exhausted.
        queue = queue.filter((op) => op !== head);
        status = "error";
        error = normalized;
        emit();
      }
    }

    draining = false;
    emit();
  }

  return {
    getState: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    updateFields(patch) {
      if (disposed || isSendLocked()) return;
      if (patch.to !== undefined) to = [...patch.to];
      if (patch.cc !== undefined) cc = [...patch.cc];
      if (patch.bcc !== undefined) bcc = [...patch.bcc];
      if (patch.subject !== undefined) subject = patch.subject;
      if (patch.bodyHtml !== undefined) bodyHtml = patch.bodyHtml;
      if (patch.bodyText !== undefined) bodyText = patch.bodyText;
      status = "dirty";
      error = null;
      emit();
      scheduleAutosave();
    },
    markPendingEditorEdit() {
      if (disposed || isSendLocked()) return;
      if (status !== "dirty") {
        status = "dirty";
        error = null;
        emit();
      }
      scheduleAutosave();
    },
    saveNow,
    send,
    setOnline(nextOnline) {
      if (disposed || online === nextOnline) return;
      online = nextOnline;
      if (!online) {
        clearRetry();
        emit();
        return;
      }
      emit();
      void drainQueue();
    },
    drainQueue,
    dispose() {
      disposed = true;
      clearAutosave();
      clearRetry();
      listeners.clear();
    },
  };
}
