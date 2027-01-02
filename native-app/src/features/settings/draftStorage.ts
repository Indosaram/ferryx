import type {
  DraftAttachment,
  DraftKeyValueStore,
  DraftRevocationListener,
  DraftRevocationPredicate,
  DraftStorageController,
  DraftTarget,
  LegacyTargetRef,
  SaveDraftResult,
  StoredChatDraft,
} from "./types";

export const DRAFT_KEY_PREFIX = "ferryx.chatDraft.";
export const UNKNOWN_DRAFT_HOST = "direct";
export const SUPERVISOR_SERVED_BY = "ferryx.supervisorPane.servedBy.";
export const SUPERVISOR_HELD = "ferryx.supervisorPane.outbox.";

const EMPTY_DRAFT: StoredChatDraft = { text: "", attachments: [] };

function isLegacyTargetRef(target: DraftTarget): target is LegacyTargetRef {
  return (
    "ownerId" in target &&
    typeof target.ownerId === "string" &&
    "epoch" in target &&
    typeof target.epoch === "string" &&
    "backendSessionId" in target &&
    typeof target.backendSessionId === "string"
  );
}

export function draftKey(target: DraftTarget): string {
  if (isLegacyTargetRef(target)) {
    return `${DRAFT_KEY_PREFIX}${encodeURIComponent(
      JSON.stringify([target.hostId, target.ownerId, target.epoch, target.backendSessionId]),
    )}`;
  }
  const scope = target.supervisorId != null ? `supervisor:${target.supervisorId}` : `session:${target.sessionId ?? ""}`;
  return `${DRAFT_KEY_PREFIX}${encodeURIComponent(JSON.stringify([target.hostId, scope, target.threadId ?? ""]))}`;
}

export function isQuotaExceededError(err: unknown): boolean {
  if (typeof err !== "object" || err === null) return false;
  const candidate = err as { name?: unknown; code?: unknown };
  return (
    candidate.name === "QuotaExceededError" ||
    candidate.name === "NS_ERROR_DOM_QUOTA_REACHED" ||
    candidate.code === 22 ||
    candidate.code === 1014
  );
}

function isValidAttachment(item: unknown): item is DraftAttachment {
  if (typeof item !== "object" || item === null) return false;
  const candidate = item as Record<string, unknown>;
  return (
    typeof candidate.attachmentId === "string" &&
    typeof candidate.mediaType === "string" &&
    typeof candidate.sizeBytes === "number" &&
    (candidate.sha256 === undefined || typeof candidate.sha256 === "string") &&
    (candidate.name === undefined || typeof candidate.name === "string")
  );
}

function decodeDraftKey(key: string): { host: string; scope: string | null } | null {
  if (!key.startsWith(DRAFT_KEY_PREFIX)) return null;
  const encoded = key.slice(DRAFT_KEY_PREFIX.length).replace(/\.sent$/, "");
  try {
    const parsed: unknown = JSON.parse(decodeURIComponent(encoded));
    if (Array.isArray(parsed) && typeof parsed[0] === "string") {
      return { host: parsed[0], scope: typeof parsed[1] === "string" ? parsed[1] : null };
    }
    return null;
  } catch {
    return null;
  }
}

async function safeAllKeys(storage: DraftKeyValueStore): Promise<readonly string[]> {
  try {
    return await storage.getAllKeys();
  } catch {
    return [];
  }
}

export function createDraftStorageController(storage: DraftKeyValueStore): DraftStorageController {
  let fullRevocations = 0;
  const hostRevocations = new Map<string, number>();
  const botRevocations = new Map<string, number>();
  const activeRevocations = new Set<DraftRevocationPredicate>();
  const revocationListeners = new Set<DraftRevocationListener>();

  const targetRevocation = (target: DraftTarget): number => {
    const base = fullRevocations + (hostRevocations.get(target.hostId) ?? 0);
    if (!isLegacyTargetRef(target) && target.supervisorId != null) {
      return base + (botRevocations.get(`supervisor:${target.supervisorId}`) ?? 0);
    }
    return base;
  };

  const isHostActivelyRevoked = (hostId: string): boolean =>
    Array.from(activeRevocations).some((pred) => pred(hostId));

  const saveDraft = async (target: DraftTarget, draft: StoredChatDraft): Promise<SaveDraftResult> => {
    const key = draftKey(target);
    const rev = targetRevocation(target);
    try {
      if (draft.text === "" && draft.attachments.length === 0) {
        await storage.removeItem(key);
        return { ok: true, quotaExceeded: false };
      }
      if (isHostActivelyRevoked(target.hostId)) {
        return { ok: false, quotaExceeded: false };
      }
      await storage.setItem(key, JSON.stringify({ text: draft.text, attachments: draft.attachments }));
      if (targetRevocation(target) !== rev || isHostActivelyRevoked(target.hostId)) {
        try {
          await storage.removeItem(key);
        } catch {
          // Best-effort cleanup of a draft written concurrently with revocation.
        }
        return { ok: false, quotaExceeded: false };
      }
      return { ok: true, quotaExceeded: false };
    } catch (err: unknown) {
      return { ok: false, quotaExceeded: isQuotaExceededError(err) };
    }
  };

  const loadDraft = async (target: DraftTarget): Promise<StoredChatDraft> => {
    try {
      const raw = await storage.getItem(draftKey(target));
      if (raw === null) return { text: EMPTY_DRAFT.text, attachments: [] };
      const parsed: unknown = JSON.parse(raw);
      if (typeof parsed !== "object" || parsed === null) {
        return { text: EMPTY_DRAFT.text, attachments: [] };
      }
      const record = parsed as { text?: unknown; attachments?: unknown };
      if (typeof record.text !== "string" || !Array.isArray(record.attachments)) {
        return { text: EMPTY_DRAFT.text, attachments: [] };
      }
      const attachments = record.attachments.filter(isValidAttachment);
      return { text: record.text, attachments };
    } catch {
      return { text: EMPTY_DRAFT.text, attachments: [] };
    }
  };

  const draftRevocation = (hostId: string): number => fullRevocations + (hostRevocations.get(hostId) ?? 0);

  const onDraftsRevoked = (listener: DraftRevocationListener): (() => void) => {
    revocationListeners.add(listener);
    return () => {
      revocationListeners.delete(listener);
    };
  };

  const revokeDrafts = async (hostId?: string): Promise<void> => {
    const revokes: DraftRevocationPredicate =
      hostId === undefined ? () => true : (candidate) => candidate === hostId || candidate === UNKNOWN_DRAFT_HOST;

    if (hostId === undefined) {
      fullRevocations += 1;
    } else {
      for (const host of new Set([hostId, UNKNOWN_DRAFT_HOST])) {
        hostRevocations.set(host, (hostRevocations.get(host) ?? 0) + 1);
      }
    }

    activeRevocations.add(revokes);
    try {
      const bots = new Set<string>();
      const supervisorKeys = await safeAllKeys(storage);
      for (const key of supervisorKeys) {
        if (!key.startsWith(SUPERVISOR_SERVED_BY)) continue;
        try {
          const servedHost = await storage.getItem(key);
          if (servedHost !== null && revokes(servedHost)) {
            const bot = key.slice(SUPERVISOR_SERVED_BY.length);
            const scope = `supervisor:${bot}`;
            bots.add(scope);
            botRevocations.set(scope, (botRevocations.get(scope) ?? 0) + 1);
            await storage.removeItem(`${SUPERVISOR_HELD}${bot}`);
            await storage.removeItem(key);
          }
        } catch {
          // Continue clearing remaining keys and notifying listeners.
        }
      }

      const draftKeys = await safeAllKeys(storage);
      for (const key of draftKeys) {
        if (!key.startsWith(DRAFT_KEY_PREFIX)) continue;
        const decoded = decodeDraftKey(key);
        if (
          decoded !== null &&
          (revokes(decoded.host) || bots.has(decoded.host) || (decoded.scope !== null && bots.has(decoded.scope)))
        ) {
          try {
            await storage.removeItem(key);
          } catch {
            // Continue clearing remaining keys.
          }
        }
      }
    } finally {
      activeRevocations.delete(revokes);
    }

    for (const listener of Array.from(revocationListeners)) {
      try {
        listener(revokes);
      } catch {
        // Isolate listener failures.
      }
    }
  };

  return {
    saveDraft,
    loadDraft,
    draftRevocation,
    onDraftsRevoked,
    revokeDrafts,
  };
}
