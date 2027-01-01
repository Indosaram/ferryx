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

/** Stands in for the computer of a draft written before the one serving the chat was known. */
export const UNKNOWN_DRAFT_HOST = "direct";

/** `[hostId, scope, threadId]` of a stored key; the unconfirmed sends' suffix follows the encoded target. */
function targetOfKey(key: string | null): readonly unknown[] | null {
  if (!key?.startsWith(DRAFT_KEY_PREFIX)) return null;
  try {
    const target: unknown = JSON.parse(decodeURIComponent(key.slice(DRAFT_KEY_PREFIX.length).replace(/\.sent$/, "")));
    return Array.isArray(target) ? target : null;
  } catch {
    return null;
  }
}

const storedKeys = (storage: Storage) => Array.from({ length: storage.length }, (_, i) => storage.key(i));

let fullRevocations = 0;
const hostRevocations = new Map<string, number>();
const revocationListeners = new Set<(revokes: (hostId: string) => boolean) => void>();

/** Changes when `hostId`'s drafts are revoked: a send that began before must not store its text after. */
export function draftRevocation(hostId: string): number {
  return fullRevocations + (hostRevocations.get(hostId) ?? 0);
}

/** Tells an open composer that drafts were revoked: its text must not be stored again. */
export function onDraftsRevoked(listener: (revokes: (hostId: string) => boolean) => void): () => void {
  revocationListeners.add(listener);
  return () => void revocationListeners.delete(listener);
}

/** Keys of the supervisor pane chat: the computer that serves a bot, and the messages held for it. */
export const SUPERVISOR_SERVED_BY = "ferryx.supervisorPane.servedBy.";
export const SUPERVISOR_HELD = "ferryx.supervisorPane.outbox.";

/**
 * Removes every stored draft and unconfirmed send, or those of `hostId` and those whose computer was
 * not known: they may be its own.
 */
export function revokeDrafts(storage: Storage, hostId?: string): void {
  const revokes = (host: unknown) => hostId === undefined || host === hostId || host === UNKNOWN_DRAFT_HOST;
  if (hostId === undefined) fullRevocations += 1;
  else for (const host of new Set([hostId, UNKNOWN_DRAFT_HOST])) hostRevocations.set(host, (hostRevocations.get(host) ?? 0) + 1);
  // Supervisor pane drafts are filed by bot; what serves the bot says whose they are.
  const bots = new Set<string>();
  for (const key of storedKeys(storage)) {
    if (!key?.startsWith(SUPERVISOR_SERVED_BY) || !revokes(storage.getItem(key))) continue;
    const bot = key.slice(SUPERVISOR_SERVED_BY.length);
    bots.add(`supervisor:${bot}`);
    storage.removeItem(`${SUPERVISOR_HELD}${bot}`);
    storage.removeItem(key);
  }
  for (const key of storedKeys(storage)) {
    const host = key?.startsWith(DRAFT_KEY_PREFIX) ? targetOfKey(key)?.[0] : undefined;
    if (key?.startsWith(DRAFT_KEY_PREFIX) && (revokes(host) || bots.has(host as string))) {
      try {
        storage.removeItem(key);
      } catch {
        /* ignore storage removal failures during revocation */
      }
    }
  }
  for (const listener of revocationListeners) listener(revokes);
}
