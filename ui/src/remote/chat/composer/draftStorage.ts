import type { AttachmentReceipt, TargetRef } from "../../../lib/scopedContracts";
import type { PermissionMode } from "../../../lib/supervisorChatTypes";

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

let revocations = 0;

/** Changes with every `revokeDrafts`: a send that began before one must not store its text after it. */
export function draftRevocation(): number {
  return revocations;
}

/** The host a stored key belongs to; the unconfirmed sends' suffix follows the encoded target. */
function hostOfKey(key: string): unknown {
  try {
    const target: unknown = JSON.parse(decodeURIComponent(key.slice(DRAFT_KEY_PREFIX.length).replace(/\.sent$/, "")));
    return Array.isArray(target) ? target[0] : undefined;
  } catch {
    return undefined;
  }
}

/** Removes every stored draft and unconfirmed send, or only those of `hostIds`. */
export function revokeDrafts(storage: Storage, hostIds?: readonly string[]): void {
  revocations += 1;
  const keys = Array.from({ length: storage.length }, (_, i) => storage.key(i));
  for (const key of keys) {
    if (key?.startsWith(DRAFT_KEY_PREFIX) && (!hostIds || hostIds.some((hostId) => hostId === hostOfKey(key)))) {
      try {
        storage.removeItem(key);
      } catch {
        /* ignore storage removal failures during revocation */
      }
    }
  }
}

/** A send whose outcome is not known: kept whole, so that a retry is that very send. */
export type UnconfirmedSend = {
  readonly requestId: string;
  readonly prompt: string;
  readonly modelOverride: string | null;
  readonly effortOverride: string | null;
  readonly permissionOverride: PermissionMode | null;
  /** The images are not stored: without them in hand there is nothing to retry with. */
  readonly hadImages: boolean;
  readonly sentAt: string;
};

// Under the draft's own key, so revoking drafts removes it too.
const sentKey = (target: ChatDraftTarget) => `${draftKey(target)}.sent`;

export function loadUnconfirmed(storage: Storage, target: ChatDraftTarget): readonly UnconfirmedSend[] {
  try {
    const parsed: unknown = JSON.parse(storage.getItem(sentKey(target)) ?? "[]");
    if (!Array.isArray(parsed)) return [];
    return (parsed as Partial<UnconfirmedSend>[]).filter(
      (send): send is UnconfirmedSend => typeof send?.requestId === "string" && typeof send.prompt === "string",
    );
  } catch {
    return [];
  }
}

function writeUnconfirmed(storage: Storage, target: ChatDraftTarget, sends: readonly UnconfirmedSend[]): void {
  try {
    if (sends.length > 0) storage.setItem(sentKey(target), JSON.stringify(sends));
    else storage.removeItem(sentKey(target));
  } catch {
    /* a full or blocked storage only loses the send across a remount */
  }
}

/** Keeps `send`, in the place of an earlier attempt under the same id. */
export function keepUnconfirmed(storage: Storage, target: ChatDraftTarget, send: UnconfirmedSend): void {
  const others = loadUnconfirmed(storage, target).filter((item) => item.requestId !== send.requestId);
  writeUnconfirmed(storage, target, [...others, send]);
}

export function dropUnconfirmed(storage: Storage, target: ChatDraftTarget, requestIds: readonly string[]): void {
  writeUnconfirmed(storage, target, loadUnconfirmed(storage, target).filter((item) => !requestIds.includes(item.requestId)));
}
