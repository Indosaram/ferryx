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

/**
 * Removes every stored draft and unconfirmed send, or those of `hostId` and those whose computer was
 * not known: they may be its own.
 */
export function revokeDrafts(storage: Storage, hostId?: string): void {
  const revokes = (host: unknown) => hostId === undefined || host === hostId || host === UNKNOWN_DRAFT_HOST;
  if (hostId === undefined) fullRevocations += 1;
  else for (const host of new Set([hostId, UNKNOWN_DRAFT_HOST])) hostRevocations.set(host, (hostRevocations.get(host) ?? 0) + 1);
  for (const key of storedKeys(storage)) {
    if (key?.startsWith(DRAFT_KEY_PREFIX) && revokes(targetOfKey(key)?.[0])) {
      try {
        storage.removeItem(key);
      } catch {
        /* ignore storage removal failures during revocation */
      }
    }
  }
  for (const listener of revocationListeners) listener(revokes);
}

/** A supervisor bot's conversation, on the computer that serves it. */
export type SupervisorDraftTarget = { readonly hostId: string; readonly supervisorId: string; readonly threadId: string };

/** Where the same conversation is stored under other computers: they served the bot before. */
export function otherHostTargets(storage: Storage, target: SupervisorDraftTarget): readonly SupervisorDraftTarget[] {
  const hosts = new Set<string>();
  for (const key of storedKeys(storage)) {
    const [hostId, scope, threadId] = targetOfKey(key) ?? [];
    if (typeof hostId === "string" && hostId !== target.hostId && scope === `supervisor:${target.supervisorId}` && threadId === target.threadId) {
      hosts.add(hostId);
    }
  }
  return [...hosts].map((hostId) => ({ ...target, hostId }));
}

const joinDrafts = (drafts: readonly StoredChatDraft[]): StoredChatDraft => ({
  text: [...new Set(drafts.map((draft) => draft.text).filter(Boolean))].join("\n"),
  attachments: drafts.flatMap((draft) => draft.attachments),
});

/** The draft of `target`, joined by what was being written while another computer served the bot. */
export function adoptDraft(storage: Storage, target: SupervisorDraftTarget): StoredChatDraft {
  const own = loadDraft(storage, target);
  const moved = otherHostTargets(storage, target)
    .map((from) => ({ from, draft: loadDraft(storage, from) }))
    .filter(({ draft }) => draft.text !== "" || draft.attachments.length > 0);
  if (moved.length === 0) return own;
  const adopted = joinDrafts([own, ...moved.map(({ draft }) => draft)]);
  if (saveDraft(storage, target, adopted).ok) {
    for (const { from } of moved) saveDraft(storage, from, EMPTY_DRAFT);
  }
  return adopted;
}

/** A send whose outcome is not known: kept whole, so that a retry is that very send. */
export type UnconfirmedSend = {
  readonly requestId: string;
  readonly prompt: string;
  /** Absent from a send an earlier version kept. */
  readonly coreHarness?: string | null;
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

/** Files every draft and unconfirmed send stored under the bot id `from` under `to`. */
export function moveBotDrafts(storage: Storage, from: string, to: string): void {
  for (const key of storedKeys(storage)) {
    const [hostId, scope, threadId] = targetOfKey(key) ?? [];
    if (typeof hostId !== "string" || typeof threadId !== "string" || scope !== `supervisor:${from}`) continue;
    const source: SupervisorDraftTarget = { hostId, supervisorId: from, threadId };
    const target = { ...source, supervisorId: to };
    const draft = loadDraft(storage, source);
    const filled = draft.text !== "" || draft.attachments.length > 0;
    if (filled && saveDraft(storage, target, joinDrafts([loadDraft(storage, target), draft])).ok) saveDraft(storage, source, EMPTY_DRAFT);
    const sends = loadUnconfirmed(storage, source);
    for (const send of sends) keepUnconfirmed(storage, target, send);
    const kept = new Set(loadUnconfirmed(storage, target).map((send) => send.requestId));
    dropUnconfirmed(storage, source, sends.map((send) => send.requestId).filter((id) => kept.has(id)));
  }
}
