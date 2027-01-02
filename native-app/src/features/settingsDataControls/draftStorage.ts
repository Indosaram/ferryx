import { isRecord } from "./shared";

export const DRAFT_KEY_PREFIX = "ferryx.chatDraft.";
export const UNKNOWN_DRAFT_HOST = "direct";
export const SUPERVISOR_SERVED_BY = "ferryx.supervisorPane.servedBy.";
export const SUPERVISOR_HELD = "ferryx.supervisorPane.outbox.";

export interface LegacyDraftTargetRef {
  readonly hostId: string;
  readonly ownerId: string;
  readonly epoch: string;
  readonly backendSessionId: string;
}

export interface ScopedDraftTarget {
  readonly hostId: string;
  readonly supervisorId?: string | null;
  readonly sessionId?: string | null;
  readonly threadId?: string | null;
}

export type DraftTarget = LegacyDraftTargetRef | ScopedDraftTarget;

export interface DraftAttachment {
  readonly attachmentId: string;
  readonly mediaType: string;
  readonly sizeBytes: number;
  readonly sha256?: string;
  readonly name?: string;
}

export interface StoredChatDraft {
  readonly text: string;
  readonly attachments: readonly DraftAttachment[];
}

export interface SaveDraftResult {
  readonly ok: boolean;
  readonly quotaExceeded: boolean;
  readonly skippedDueToRevocation?: boolean;
}

export type DraftRevocationPredicate = (hostId: string) => boolean;
export type DraftRevocationListener = (revokes: DraftRevocationPredicate) => void;

/**
 * Async key-value storage abstraction for native Expo (AsyncStorage / MMKV adapter).
 */
export interface DraftKeyValueStore {
  getItem(key: string): Promise<string | null>;
  setItem(key: string, value: string): Promise<void>;
  removeItem(key: string): Promise<void>;
  getAllKeys(): Promise<readonly string[]>;
}

const EMPTY_DRAFT: StoredChatDraft = { text: "", attachments: [] };

function isLegacyTargetRef(target: DraftTarget): target is LegacyDraftTargetRef {
  return (
    "ownerId" in target &&
    typeof target.ownerId === "string" &&
    typeof target.epoch === "string" &&
    typeof target.backendSessionId === "string"
  );
}

export function draftKey(target: DraftTarget): string {
  if (isLegacyTargetRef(target)) {
    const encoded = encodeURIComponent(
      JSON.stringify([
        target.hostId,
        target.ownerId,
        target.epoch,
        target.backendSessionId,
      ]),
    );
    return `${DRAFT_KEY_PREFIX}${encoded}`;
  }
  const scope =
    target.supervisorId != null
      ? `supervisor:${target.supervisorId}`
      : `session:${target.sessionId ?? ""}`;
  const encoded = encodeURIComponent(
    JSON.stringify([target.hostId, scope, target.threadId ?? ""]),
  );
  return `${DRAFT_KEY_PREFIX}${encoded}`;
}

export function isQuotaExceededError(err: unknown): boolean {
  if (!isRecord(err)) {
    return false;
  }
  const name = err["name"];
  const code = err["code"];
  return (
    name === "QuotaExceededError" ||
    name === "NS_ERROR_DOM_QUOTA_REACHED" ||
    code === 22 ||
    code === 1014
  );
}

function isValidDraftAttachment(value: unknown): value is DraftAttachment {
  if (!isRecord(value)) {
    return false;
  }
  if (
    typeof value["attachmentId"] !== "string" ||
    typeof value["mediaType"] !== "string" ||
    typeof value["sizeBytes"] !== "number" ||
    !Number.isFinite(value["sizeBytes"]) ||
    value["sizeBytes"] < 0
  ) {
    return false;
  }
  if (value["sha256"] !== undefined && typeof value["sha256"] !== "string") {
    return false;
  }
  if (value["name"] !== undefined && typeof value["name"] !== "string") {
    return false;
  }
  return true;
}

export function parseStoredDraft(raw: string | null): StoredChatDraft {
  if (raw === null || raw === "") {
    return { text: EMPTY_DRAFT.text, attachments: [] };
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return { text: EMPTY_DRAFT.text, attachments: [] };
  }
  if (!isRecord(parsed)) {
    return { text: EMPTY_DRAFT.text, attachments: [] };
  }
  const text = parsed["text"];
  const attachments = parsed["attachments"];
  if (typeof text !== "string" || !Array.isArray(attachments)) {
    return { text: EMPTY_DRAFT.text, attachments: [] };
  }
  const validAttachments: DraftAttachment[] = [];
  for (const item of attachments) {
    if (!isValidDraftAttachment(item)) {
      // CHECK: Contract flags defect that original loadDraft did not validate attachment item shape.
      // Rejecting the whole entry vs filtering invalid items is unspecified; here any invalid item
      // invalidates the corrupt entry and falls back to EMPTY_DRAFT.
      return { text: EMPTY_DRAFT.text, attachments: [] };
    }
    validAttachments.push({
      attachmentId: item.attachmentId,
      mediaType: item.mediaType,
      sizeBytes: item.sizeBytes,
      ...(item.sha256 !== undefined ? { sha256: item.sha256 } : {}),
      ...(item.name !== undefined ? { name: item.name } : {}),
    });
  }
  return { text, attachments: validAttachments };
}

function decodeDraftHost(key: string): string | null {
  if (!key.startsWith(DRAFT_KEY_PREFIX)) {
    return null;
  }
  const encoded = key.slice(DRAFT_KEY_PREFIX.length).replace(/\.sent$/, "");
  try {
    const decoded: unknown = JSON.parse(decodeURIComponent(encoded));
    if (Array.isArray(decoded) && typeof decoded[0] === "string") {
      return decoded[0];
    }
    return null;
  } catch {
    return null;
  }
}

export class DraftStorageManager {
  // CHECK: Contract notes in-memory revocation counters reset on reload and do not sync across contexts.
  // In a single-runtime native Expo app this is usually sufficient; if background tasks share storage,
  // persist counters or bridge them via an event bus.
  private fullRevocations = 0;
  private readonly hostRevocations = new Map<string, number>();
  private readonly revocationListeners = new Set<DraftRevocationListener>();
  private readonly storage: DraftKeyValueStore;

  constructor(storage: DraftKeyValueStore) {
    this.storage = storage;
  }

  draftRevocation(hostId: string): number {
    return this.fullRevocations + (this.hostRevocations.get(hostId) ?? 0);
  }

  onDraftsRevoked(listener: DraftRevocationListener): () => void {
    this.revocationListeners.add(listener);
    return () => {
      this.revocationListeners.delete(listener);
    };
  }

  async loadDraft(target: DraftTarget): Promise<StoredChatDraft> {
    const key = draftKey(target);
    try {
      const raw = await this.storage.getItem(key);
      return parseStoredDraft(raw);
    } catch {
      return { text: EMPTY_DRAFT.text, attachments: [] };
    }
  }

  async saveDraft(
    target: DraftTarget,
    draft: StoredChatDraft,
    expectedRevocation?: number,
  ): Promise<SaveDraftResult> {
    if (
      expectedRevocation !== undefined &&
      this.draftRevocation(target.hostId) !== expectedRevocation
    ) {
      return {
        ok: true,
        quotaExceeded: false,
        skippedDueToRevocation: true,
      };
    }

    const key = draftKey(target);
    try {
      if (draft.text === "" && draft.attachments.length === 0) {
        await this.storage.removeItem(key);
        return { ok: true, quotaExceeded: false };
      }
      await this.storage.setItem(
        key,
        JSON.stringify({
          text: draft.text,
          attachments: draft.attachments,
        }),
      );
      return { ok: true, quotaExceeded: false };
    } catch (err: unknown) {
      return { ok: false, quotaExceeded: isQuotaExceededError(err) };
    }
  }

  async revokeDrafts(hostId?: string): Promise<void> {
    // Step 1: Increment revocation counters first so in-flight sends see the new epoch.
    if (hostId === undefined) {
      this.fullRevocations += 1;
    } else {
      for (const host of new Set([hostId, UNKNOWN_DRAFT_HOST])) {
        this.hostRevocations.set(host, (this.hostRevocations.get(host) ?? 0) + 1);
      }
    }

    const revokes: DraftRevocationPredicate =
      hostId === undefined
        ? () => true
        : (candidate: string) =>
            candidate === hostId || candidate === UNKNOWN_DRAFT_HOST;

    // Step 2: Snapshot keys, clean up SUPERVISOR_SERVED_BY and SUPERVISOR_HELD keys.
    const bots = new Set<string>();
    const firstSnapshot = await this.safeGetAllKeys();
    for (const key of firstSnapshot) {
      if (!key.startsWith(SUPERVISOR_SERVED_BY)) {
        continue;
      }
      let servedHost: string | null = null;
      try {
        servedHost = await this.storage.getItem(key);
      } catch {
        continue;
      }
      if (servedHost !== null && revokes(servedHost)) {
        const bot = key.slice(SUPERVISOR_SERVED_BY.length);
        bots.add(`supervisor:${bot}`);
        await this.safeRemoveItem(`${SUPERVISOR_HELD}${bot}`);
        await this.safeRemoveItem(key);
      }
    }

    // Step 3: Snapshot keys again and remove matching draft keys (including `.sent` suffix).
    const secondSnapshot = await this.safeGetAllKeys();
    for (const key of secondSnapshot) {
      const host = decodeDraftHost(key);
      if (host !== null && (revokes(host) || bots.has(host))) {
        await this.safeRemoveItem(key);
      }
    }

    // Step 4: Notify all listeners, isolating any thrown errors.
    for (const listener of this.revocationListeners) {
      try {
        listener(revokes);
      } catch {
        // One throwing listener must not block remaining listeners.
      }
    }
  }

  private async safeGetAllKeys(): Promise<readonly string[]> {
    try {
      return await this.storage.getAllKeys();
    } catch {
      return [];
    }
  }

  private async safeRemoveItem(key: string): Promise<void> {
    try {
      await this.storage.removeItem(key);
    } catch {
      // Ignore individual removal failures so remaining keys and listeners still run.
    }
  }
}
