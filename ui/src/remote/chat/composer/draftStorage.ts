import type { AttachmentReceipt, TargetRef } from "../../../lib/scopedContracts";

export const DRAFT_KEY_PREFIX = "ferryx.chatDraft.";

export interface ScopedDraftTarget {
  readonly hostId: string;
  readonly supervisorId?: string | null;
  readonly sessionId?: string | null;
  readonly threadId?: string | null;
}

export type ChatDraftTarget = TargetRef | ScopedDraftTarget;

export type DraftAttachment =
  | AttachmentReceipt
  | {
      readonly attachmentId: string;
      readonly mediaType: string;
      readonly sizeBytes: number;
      readonly sha256?: string;
      readonly name?: string;
    };

export interface StoredChatDraft<A extends DraftAttachment = DraftAttachment> {
  readonly text: string;
  readonly attachments: readonly A[];
}

export interface SaveDraftResult {
  readonly ok: boolean;
  readonly quotaExceeded: boolean;
}

const EMPTY_DRAFT: StoredChatDraft = Object.freeze({ text: "", attachments: [] });

function isLegacyTargetRef(target: ChatDraftTarget): target is TargetRef {
  return (
    "ownerId" in target &&
    typeof target.ownerId === "string" &&
    "epoch" in target &&
    typeof target.epoch === "string" &&
    "backendSessionId" in target &&
    typeof target.backendSessionId === "string"
  );
}

/**
 * Compute a collision-free localStorage key for a chat draft.
 *
 * - Legacy `TargetRef` tuples preserve exact parity with `reference_chat::types::reference_draft_key`:
 *   `ferryx.chatDraft.<encoded [hostId, ownerId, epoch, backendSessionId]>`
 * - Scoped chat targets key by `(hostId, supervisorId | sessionId, threadId)` with a kind
 *   discriminator so supervisor IDs and session IDs can never collide:
 *   `ferryx.chatDraft.<encoded [hostId, "supervisor:<id>" | "session:<id>", threadId]>`
 */
export function draftKey(target: ChatDraftTarget): string {
  if (isLegacyTargetRef(target)) {
    return `${DRAFT_KEY_PREFIX}${encodeURIComponent(
      JSON.stringify([target.hostId, target.ownerId, target.epoch, target.backendSessionId]),
    )}`;
  }
  const scoped =
    target.supervisorId != null
      ? `supervisor:${target.supervisorId}`
      : `session:${target.sessionId ?? ""}`;
  return `${DRAFT_KEY_PREFIX}${encodeURIComponent(
    JSON.stringify([target.hostId, scoped, target.threadId ?? ""]),
  )}`;
}

export function isQuotaExceededError(err: unknown): boolean {
  if (!err || typeof err !== "object") return false;
  const candidate = err as { name?: unknown; code?: unknown };
  return (
    candidate.name === "QuotaExceededError" ||
    candidate.name === "NS_ERROR_DOM_QUOTA_REACHED" ||
    candidate.code === 22 ||
    candidate.code === 1014
  );
}

export function saveDraft(
  storage: Storage,
  target: ChatDraftTarget,
  draft: StoredChatDraft,
): SaveDraftResult {
  const key = draftKey(target);
  try {
    if (draft.text === "" && draft.attachments.length === 0) {
      storage.removeItem(key);
      return { ok: true, quotaExceeded: false };
    }
    storage.setItem(key, JSON.stringify({ text: draft.text, attachments: draft.attachments }));
    return { ok: true, quotaExceeded: false };
  } catch (err) {
    return { ok: false, quotaExceeded: isQuotaExceededError(err) };
  }
}

export function loadDraft(storage: Storage, target: ChatDraftTarget): StoredChatDraft {
  try {
    const raw = storage.getItem(draftKey(target));
    if (raw === null) return { text: EMPTY_DRAFT.text, attachments: [] };
    const parsed: unknown = JSON.parse(raw);
    if (
      parsed &&
      typeof parsed === "object" &&
      typeof (parsed as StoredChatDraft).text === "string" &&
      Array.isArray((parsed as StoredChatDraft).attachments)
    ) {
      return {
        text: (parsed as StoredChatDraft).text,
        attachments: (parsed as StoredChatDraft).attachments,
      };
    }
  } catch {
    /* corrupt or unreadable entry falls back to an empty draft */
  }
  return { text: EMPTY_DRAFT.text, attachments: [] };
}

export function revokeDrafts(storage: Storage): void {
  const keys = Array.from({ length: storage.length }, (_, i) => storage.key(i));
  for (const key of keys) {
    if (key?.startsWith(DRAFT_KEY_PREFIX)) {
      try {
        storage.removeItem(key);
      } catch {
        /* ignore storage removal failures during revocation */
      }
    }
  }
}

/** The request id a message was last sent under, kept beside its draft until the send is settled. */
export type SentRequest = { readonly requestId: string; readonly digest: string };

// Under the draft's own key, so revoking drafts removes it too.
const sentKey = (target: ChatDraftTarget) => `${draftKey(target)}.sent`;

/** Tells whether two sends are the same one, without storing the message a second time. */
export function sendDigest(parts: unknown): string {
  const text = JSON.stringify(parts);
  let low = 0x811c9dc5;
  let high = 0x01000193;
  for (let index = 0; index < text.length; index += 1) {
    const code = text.charCodeAt(index);
    low = Math.imul(low ^ code, 0x01000193);
    high = Math.imul(high ^ code, 0x85ebca6b);
  }
  return `${text.length}:${(low >>> 0).toString(36)}:${(high >>> 0).toString(36)}`;
}

export function saveSentRequest(storage: Storage, target: ChatDraftTarget, sent: SentRequest | null): void {
  try {
    if (sent) storage.setItem(sentKey(target), JSON.stringify(sent));
    else storage.removeItem(sentKey(target));
  } catch {
    /* a full or blocked storage only loses the reuse of the id across a remount */
  }
}

export function loadSentRequest(storage: Storage, target: ChatDraftTarget): SentRequest | null {
  try {
    const parsed = JSON.parse(storage.getItem(sentKey(target)) ?? "null") as Partial<SentRequest> | null;
    return typeof parsed?.requestId === "string" && typeof parsed.digest === "string" ? { requestId: parsed.requestId, digest: parsed.digest } : null;
  } catch {
    return null;
  }
}
