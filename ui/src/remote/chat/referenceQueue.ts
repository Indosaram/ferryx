/**
 * Held messages for the Herdr reference chat (task 8).
 *
 * Ported from `devswha/herdr-web-ui` @ `54e5a1f67090cb09552d182e7e30dd0ecc314918`
 * (`src/lib/messageQueue.ts`, MIT — see `docs/chat/HERDR_LICENSE`).
 *
 * The upstream queue is keyed by an opaque owner string. Ferryx keys it by the frozen
 * `referenceDraftKey(target)` from `referenceTypes.ts`, so a held row is scoped to the
 * owning host + backend session + daemon incarnation.
 *
 * Port obligations (task 8 acceptance):
 *  - held rows are *explicitly* sent: nothing here dispatches on reconnect, on a status
 *    change or on a remount — only a caller naming one row moves it;
 *  - an acknowledgement removes exactly its own row, in its own target, after the user has
 *    switched panes;
 *  - a storage failure is *visible* (`isUnsaved`) and never discards the in-memory rows.
 *
 * Pure state plus a `Storage` shim: no fetch, no timer, no DOM beyond the optional
 * `storage` listener that reconciles another tab's write before a mutation.
 */
import { legacyReferenceStorageKeys, referenceDraftKey, type ReferenceTargetRef } from "./referenceTypes";

/** Canonical `ferryx.*` prefix; the frozen target key is appended verbatim. */
export const REFERENCE_QUEUE_STORAGE_PREFIX = "ferryx.referenceChat.queue:";

export interface HeldMessage {
  readonly id: string;
  readonly text: string;
}

type QueueStorage = Pick<Storage, "getItem" | "setItem" | "removeItem"> & Partial<Pick<Storage, "key" | "length">>;

const newId = () =>
  globalThis.crypto?.randomUUID?.() ??
  `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;

/** Target-scoped cache also lets an ACK remove its own item after the user switches panes. */
export class ReferenceQueueStore {
  private saved = new Map<string, string | null>();
  private unsaved = new Set<string>();
  /** keys whose stored value is not a v1 envelope (another build's): never written over */
  private foreign = new Set<string>();
  private queues = new Map<string, HeldMessage[]>();
  private listeners = new Set<() => void>();
  private pending = new Set<string>();

  constructor(private storage: () => QueueStorage = () => window.localStorage) {}

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  private notify(): void {
    for (const listener of this.listeners) listener();
  }

  ownerKey(owner: ReferenceTargetRef): string {
    return referenceDraftKey(owner);
  }

  storageKey(owner: ReferenceTargetRef): string {
    return REFERENCE_QUEUE_STORAGE_PREFIX + referenceDraftKey(owner);
  }

  isUnsaved(owner: ReferenceTargetRef): boolean {
    return this.unsaved.has(referenceDraftKey(owner));
  }

  isSending(id: string): boolean {
    return this.pending.has(id);
  }

  beginSend(owner: ReferenceTargetRef, id: string): boolean {
    const key = referenceDraftKey(owner);
    if (this.pending.has(id)) return false;
    this.pending.add(id);
    this.queues.set(key, [...this.read(owner)]);
    this.notify();
    return true;
  }

  endSend(owner: ReferenceTargetRef, id: string): void {
    const key = referenceDraftKey(owner);
    this.pending.delete(id);
    this.queues.set(key, [...this.read(owner)]);
    this.notify();
  }

  /** Reconcile storage before mutation; another tab may have written since our last render. */
  refresh(owner: ReferenceTargetRef): void {
    const key = referenceDraftKey(owner);
    if (this.unsaved.has(key)) return;
    try {
      const raw = this.storage().getItem(REFERENCE_QUEUE_STORAGE_PREFIX + key);
      if (this.saved.has(key) && raw === this.saved.get(key)) return;
      this.queues.delete(key);
      this.read(owner);
      this.notify();
    } catch {
      /* keep in-memory messages when storage cannot be read */
    }
  }

  refreshStorageKey(storageKey: string): void {
    if (!storageKey.startsWith(REFERENCE_QUEUE_STORAGE_PREFIX)) return;
    const key = storageKey.slice(REFERENCE_QUEUE_STORAGE_PREFIX.length);
    if (this.unsaved.has(key)) return;
    try {
      const raw = this.storage().getItem(storageKey);
      if (this.saved.has(key) && raw === this.saved.get(key)) return;
      this.queues.delete(key);
      this.readKey(key);
      this.notify();
    } catch {
      /* keep in-memory messages when storage cannot be read */
    }
  }

  read(owner: ReferenceTargetRef): HeldMessage[] {
    return this.readKey(referenceDraftKey(owner));
  }

  add(owner: ReferenceTargetRef, text: string): HeldMessage {
    const key = referenceDraftKey(owner);
    this.refresh(owner);
    const message: HeldMessage = { id: newId(), text };
    this.write(key, [...this.read(owner), message]);
    return message;
  }

  edit(owner: ReferenceTargetRef, id: string, text: string): void {
    const key = referenceDraftKey(owner);
    this.refresh(owner);
    this.write(
      key,
      this.read(owner).map((message) => (message.id === id ? { ...message, text } : message)),
    );
  }

  remove(owner: ReferenceTargetRef, id: string): void {
    const key = referenceDraftKey(owner);
    this.refresh(owner);
    this.write(
      key,
      this.read(owner).filter((message) => message.id !== id),
    );
  }

  /** The pane moved to the session that replaced its own: its held rows go with it, older first. */
  move(from: ReferenceTargetRef, to: ReferenceTargetRef): void {
    this.refresh(from);
    const rows = this.read(from);
    if (!rows.length) return;
    this.refresh(to);
    this.write(referenceDraftKey(to), [...rows, ...this.read(to)]);
    this.write(referenceDraftKey(from), []);
  }

  private readKey(key: string): HeldMessage[] {
    const cached = this.queues.get(key);
    if (cached) return cached;
    let raw: string | null = null;
    try {
      raw = this.storage().getItem(REFERENCE_QUEUE_STORAGE_PREFIX + key);
      if (raw === null) raw = this.migrateLegacy(key);
    } catch {
      /* private mode */
    }
    const parsed = parseHeld(raw);
    if (parsed === null) this.foreign.add(key);
    else this.foreign.delete(key);
    const messages = parsed ?? [];
    this.saved.set(key, raw);
    this.queues.set(key, messages);
    return messages;
  }

  /** Move held rows saved under every older owner-bearing key to the durable key, once. */
  private migrateLegacy(key: string): string | null {
    const storage = this.storage();
    const legacy = legacyReferenceStorageKeys(storage, REFERENCE_QUEUE_STORAGE_PREFIX, key);
    const found = legacy.flatMap((candidate) => {
      const raw = storage.getItem(candidate);
      return raw === null ? [] : [{ candidate, raw }];
    });
    if (!found.length) return null;
    let raw = found[0].raw;
    let moved = found;
    if (found.length > 1) {
      // several owners held rows for this session: keep all of them, in storage order, once each.
      // A value that is not a v1 envelope (another build) is left where it is, untouched.
      moved = found.filter((entry) => parseHeld(entry.raw) !== null);
      if (!moved.length) return null;
      const ids = new Set<string>();
      const messages = moved.flatMap((entry) => parseHeld(entry.raw) ?? []).filter((message) => {
        if (ids.has(message.id)) return false;
        ids.add(message.id);
        return true;
      });
      raw = JSON.stringify({ version: 1, messages });
    }
    try {
      storage.setItem(REFERENCE_QUEUE_STORAGE_PREFIX + key, raw);
      for (const entry of moved) storage.removeItem(entry.candidate);
    } catch {
      // the move could not be written: show the rows from memory and say they are unsaved
      this.unsaved.add(key);
    }
    return raw;
  }

  private write(key: string, messages: HeldMessage[]): void {
    this.queues.set(key, messages);
    if (this.foreign.has(key)) {
      // another build's value sits under this key: keep the rows in memory, visibly unsaved,
      // rather than overwrite what that build holds
      this.unsaved.add(key);
      this.notify();
      return;
    }
    try {
      const storageKey = REFERENCE_QUEUE_STORAGE_PREFIX + key;
      const raw = messages.length ? JSON.stringify({ version: 1, messages }) : null;
      if (raw !== null) this.storage().setItem(storageKey, raw);
      else this.storage().removeItem(storageKey);
      this.saved.set(key, raw);
      this.unsaved.delete(key);
    } catch {
      // storage refused the write: the rows are still readable and sendable in memory,
      // and the failure stays observable instead of being reported as persisted.
      this.unsaved.add(key);
    }
    this.notify();
  }
}

/** Held rows in a stored value, or null for an object that is not a v1 envelope. */
function parseHeld(raw: string | null): HeldMessage[] | null {
  let messages: HeldMessage[] = [];
  try {
    const data = JSON.parse(raw ?? "null");
    // a parsed primitive is a legacy plain-text message that happens to be valid JSON ("42")
    if (raw && (data === null || typeof data !== "object")) {
      messages = [{ id: newId(), text: raw }];
    }
    // an object or array that is not a v1 envelope (a future version, another build):
    // never surface the raw JSON as a sendable message, and leave the stored value alone
    if (data !== null && typeof data === "object" && !(data.version === 1 && Array.isArray(data.messages))) {
      return null;
    }
    if (data?.version === 1 && Array.isArray(data.messages)) {
      const ids = new Set<string>();
      messages = data.messages.filter((item: unknown): item is HeldMessage => {
        if (!item || typeof item !== "object") return false;
        const value = item as HeldMessage;
        if (typeof value.id !== "string" || typeof value.text !== "string" || ids.has(value.id)) {
          return false;
        }
        ids.add(value.id);
        return true;
      });
    }
  } catch {
    // previous versions stored a single plain-text message
    if (raw) messages = [{ id: newId(), text: raw }];
  }
  return messages;
}

// Machine switches remount the terminal; outstanding sends must share the same owner cache.
export const referenceQueues = new ReferenceQueueStore();

// React Native has a `window` without events; its queue lives in one process.
if (typeof window !== "undefined" && typeof window.addEventListener === "function") {
  const onStorage = (event: StorageEvent) => {
    if (event.key) referenceQueues.refreshStorageKey(event.key);
  };
  window.addEventListener("storage", onStorage);
  // A hot update re-evaluates this module: drop the old listener so they do not stack.
  import.meta.hot?.dispose(() => window.removeEventListener("storage", onStorage));
}
