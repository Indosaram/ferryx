import { isMobileCompanion } from "../lib/clientRuntime";

/**
 * Keeps an encrypted copy of this phone app's storage for the React Native app that replaces it, and
 * takes back what that app changed when the user returns to this one. The rules, the merge and the
 * file are in `crates/ferryx-mobile-ffi/src/upgrade_store`; here is only the page's side.
 *
 * Nothing here may stop or break the app: a failed copy is tried again, a failed start is skipped.
 */

/** Which generation of the store this storage has seen. It stays in localStorage on purpose: when
 * the two part, the store tells which side is newer. */
const CURSOR_KEY = "ferryx.upgrade.cursor";
/** The longest the first screen waits for the store. */
const START_BUDGET_MS = 3_000;
/** Drafts change with every key press; the session is copied at once. */
const EXPORT_DELAY_MS = 1_000;

export const ATTACH_KEY_ENTRY = "idb:ferryx.account/ferryx.account.attachKey";
const BACKGROUND_PREFIX = "idb:ferryx.themeBackgrounds/";

export const themeBackgroundEntry = (themeId: string): string => `${BACKGROUND_PREFIX}${themeId}`;

type KeyRule = { key?: string; prefix?: string; scope: string };
type Entry = { key: string; value: string | null };
type Sync = { cursor: string; apply: Entry[]; wantedBlobs: string[] };
type Invoke = <T>(command: string, args?: Record<string, unknown>) => Promise<T>;
type StoredBackground = { themeId: string; mimeType: string; fileName: string; updatedAt: number; blob: Blob };

function openDatabase(name: string, store: string, keyPath?: string): Promise<IDBDatabase | null> {
  if (typeof indexedDB === "undefined") return Promise.resolve(null);
  return new Promise((resolve, reject) => {
    const request = indexedDB.open(name, 1);
    // The same store its owner would create.
    request.onupgradeneeded = () => {
      if (!request.result.objectStoreNames.contains(store)) {
        request.result.createObjectStore(store, keyPath ? { keyPath } : undefined);
      }
    };
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(new Error("IndexedDB could not be opened"));
  });
}

async function inStore<T>(
  key: string,
  mode: IDBTransactionMode,
  work: (store: IDBObjectStore, recordKey: string) => IDBRequest<T>,
): Promise<T | null> {
  const [database, recordKey] = key === ATTACH_KEY_ENTRY
    ? [await openDatabase("ferryx.account", "keys"), key.slice("idb:ferryx.account/".length)]
    : [await openDatabase("ferryx.themeBackgrounds", "backgrounds", "themeId"), key.slice(BACKGROUND_PREFIX.length)];
  if (!database) return null;
  try {
    return await new Promise<T>((resolve, reject) => {
      const transaction = database.transaction(key === ATTACH_KEY_ENTRY ? "keys" : "backgrounds", mode);
      const request = work(transaction.objectStore(key === ATTACH_KEY_ENTRY ? "keys" : "backgrounds"), recordKey);
      const failed = () => reject(new Error("IndexedDB could not be used"));
      transaction.oncomplete = () => resolve(request.result);
      transaction.onerror = failed;
      transaction.onabort = failed;
    });
  } finally {
    database.close();
  }
}

/** Property order is part of the value: both apps compare it as text. */
function describeBackground({ themeId, mimeType, fileName, updatedAt }: StoredBackground): string {
  return JSON.stringify({ themeId, mimeType, fileName, updatedAt });
}

async function readEntry(key: string): Promise<{ value: string | null; blob?: Blob }> {
  if (key === ATTACH_KEY_ENTRY) {
    const pair = await inStore<{ publicKey: string; privateKey: string } | undefined>(
      key, "readonly", (store, recordKey) => store.get(recordKey));
    return { value: pair ? JSON.stringify({ publicKey: pair.publicKey, privateKey: pair.privateKey }) : null };
  }
  if (key.startsWith(BACKGROUND_PREFIX)) {
    const record = await inStore<StoredBackground | undefined>(
      key, "readonly", (store, recordKey) => store.get(recordKey));
    return record ? { value: describeBackground(record), blob: record.blob } : { value: null };
  }
  return { value: localStorage.getItem(key) };
}

async function toBase64(blob: Blob): Promise<string> {
  const url = await new Promise<string>((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(reader.result as string);
    reader.onerror = () => reject(new Error("The background could not be read"));
    reader.readAsDataURL(blob);
  });
  return url.slice(url.indexOf(",") + 1);
}

function fromBase64(data: string): Uint8Array<ArrayBuffer> {
  const binary = atob(data);
  const bytes = new Uint8Array(binary.length);
  for (let index = 0; index < binary.length; index += 1) bytes[index] = binary.charCodeAt(index);
  return bytes;
}

/** The error's code only: its text could name what was stored. */
function errorCode(error: unknown): string {
  const code = (error as { code?: unknown } | null)?.code;
  return typeof code === "string" ? code : "UPGRADE_COPY_FAILED";
}

class UpgradeSnapshot {
  private readonly queued = new Set<string>();
  private timer: ReturnType<typeof setTimeout> | null = null;
  private running: Promise<void> = Promise.resolve();
  /** The storage has everything the store had, so a new cursor is true. */
  private synced = false;
  /** The writes of a start come from the store and need no copy. */
  private taking = false;
  private settling: Promise<void> = Promise.resolve();
  private readonly invoke: Invoke;
  private readonly rules: KeyRule[];
  /** Turns true once the app started without waiting any longer. */
  private readonly expired: () => boolean;

  constructor(invoke: Invoke, rules: KeyRule[], expired: () => boolean) {
    this.invoke = invoke;
    this.rules = rules;
    this.expired = expired;
  }

  private rule(key: string): KeyRule | undefined {
    return this.rules.find((rule) => rule.key === key)
      ?? this.rules.find((rule) => rule.prefix !== undefined && key.startsWith(rule.prefix) && key !== rule.prefix);
  }

  private async collect(): Promise<Entry[]> {
    const keys = Array.from({ length: localStorage.length }, (_, index) => localStorage.key(index)!)
      .filter((key) => this.rule(key));
    keys.push(ATTACH_KEY_ENTRY);
    const themes = await inStore<IDBValidKey[]>(BACKGROUND_PREFIX, "readonly", (store) => store.getAllKeys());
    for (const themeId of themes ?? []) keys.push(themeBackgroundEntry(String(themeId)));
    const entries: Entry[] = [];
    for (const key of keys) {
      const { value } = await readEntry(key);
      if (value !== null) entries.push({ key, value });
    }
    return entries;
  }

  private async apply({ key, value }: Entry): Promise<void> {
    if (key === ATTACH_KEY_ENTRY) {
      if (value === null) return;
      const pair: unknown = JSON.parse(value);
      await inStore(key, "readwrite", (store, recordKey) => store.put(pair, recordKey));
    } else if (key.startsWith(BACKGROUND_PREFIX)) {
      if (value === null) {
        await inStore(key, "readwrite", (store, recordKey) => store.delete(recordKey));
        return;
      }
      const data = await this.invoke<string | null>("upgrade_store_blob", { key });
      // The store lost the image; the one here, if any, is better than none.
      if (data === null) return;
      const record = JSON.parse(value) as Omit<StoredBackground, "blob">;
      const blob = new Blob([fromBase64(data)], { type: record.mimeType });
      await inStore(key, "readwrite", (store) => store.put({ ...record, blob }));
    } else if (value === null) {
      localStorage.removeItem(key);
    } else {
      localStorage.setItem(key, value);
    }
  }

  /** Takes over what the other app changed. */
  async start(): Promise<void> {
    this.taking = true;
    try {
      await this.take();
    } finally {
      this.taking = false;
    }
  }

  private async take(): Promise<void> {
    const entries = await this.collect();
    const sync = await this.invoke<Sync>("upgrade_store_sync", {
      snapshot: { cursor: localStorage.getItem(CURSOR_KEY), entries },
    });
    for (const entry of sync.apply) {
      if (this.expired()) return;
      await this.apply(entry);
    }
    if (this.expired()) return;
    // Last, so an interrupted start is done again.
    localStorage.setItem(CURSOR_KEY, sync.cursor);
    this.synced = true;
    this.taking = false;
    for (const key of sync.wantedBlobs) this.changed(key);
  }

  /** Watches the storage for changes of the listed keys. */
  observe(): void {
    const changed = (storage: Storage, key: string) => {
      if (storage === localStorage) this.changed(key);
    };
    const everyKey = (storage: Storage) =>
      Array.from({ length: storage.length }, (_, index) => storage.key(index)!);
    const { setItem, removeItem, clear } = Storage.prototype;
    Storage.prototype.setItem = function (key, value) {
      setItem.call(this, key, value);
      changed(this, String(key));
    };
    Storage.prototype.removeItem = function (key) {
      removeItem.call(this, key);
      changed(this, String(key));
    };
    Storage.prototype.clear = function () {
      const keys = everyKey(this);
      clear.call(this);
      for (const key of keys) changed(this, key);
    };
    document.addEventListener("visibilitychange", () => {
      if (document.hidden) void this.flush();
      else void this.settle(false);
    });
    window.addEventListener("pagehide", () => void this.flush());
  }

  changed(key: string): void {
    if (this.taking && !this.expired()) return;
    const rule = this.rule(key);
    if (!rule) return;
    this.queued.add(key);
    if (rule.scope === "session" || rule.scope === "attachKey") {
      // After the code that writes token, issuer and identity one by one.
      queueMicrotask(() => void this.flush());
      return;
    }
    this.timer ??= setTimeout(() => void this.flush(), EXPORT_DELAY_MS);
  }

  /** Copies every queued change. What fails stays queued for the next one. */
  flush(): Promise<void> {
    if (this.timer !== null) clearTimeout(this.timer);
    this.timer = null;
    this.running = this.running.then(() => this.drain());
    return this.running;
  }

  private async drain(): Promise<void> {
    while (this.queued.size > 0) {
      const keys = [...this.queued];
      this.queued.clear();
      try {
        await this.copy(keys);
      } catch (error) {
        for (const key of keys) this.queued.add(key);
        console.warn("Ferryx could not copy its storage for the next version", errorCode(error));
        return;
      }
    }
    if (document.hidden) await this.settle(true);
  }

  private async copy(keys: string[]): Promise<void> {
    const entries: Entry[] = [];
    for (const key of keys) {
      const { value, blob } = await readEntry(key);
      if (blob && value !== null) {
        const data = await toBase64(blob);
        this.seen(await this.invoke<string>("upgrade_store_put_blob", { key, value, data }));
      } else {
        entries.push({ key, value });
      }
    }
    if (entries.length > 0) this.seen(await this.invoke<string>("upgrade_store_record", { entries }));
  }

  private seen(cursor: string): void {
    if (this.synced) localStorage.setItem(CURSOR_KEY, cursor);
  }

  /** Tells the store whether it has all this page has. If not, the next app reads the page's storage. */
  private settle(settled: boolean): Promise<void> {
    if (settled && !this.synced) return this.settling;
    // One after the other: going away and coming back must not swap places.
    this.settling = this.settling
      .then(() => this.invoke<void>("upgrade_store_settle", { settled }))
      .catch((error: unknown) => console.warn("Ferryx could not mark its storage copy", errorCode(error)));
    return this.settling;
  }
}

let snapshot: UpgradeSnapshot | null = null;

/** Before the phone app reads its storage. Never throws and never waits longer than its budget. */
export async function startUpgradeSnapshot(): Promise<void> {
  if (snapshot || !isMobileCompanion() || !("__TAURI_INTERNALS__" in window)) return;
  let expired = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const budget = new Promise<void>((resolve) => {
    timer = setTimeout(() => {
      expired = true;
      resolve();
    }, START_BUDGET_MS);
  });
  const work = async () => {
    const { invoke } = await import("@tauri-apps/api/core");
    const rules = await invoke<KeyRule[]>("upgrade_store_rules");
    snapshot = new UpgradeSnapshot(invoke, rules, () => expired);
    // Before the start, which can fail or be late: what the user does then, above all a sign-out, is
    // copied all the same.
    snapshot.observe();
    await snapshot.start();
  };
  await Promise.race([
    work().catch((error: unknown) => {
      console.warn("Ferryx starts without its storage copy", errorCode(error));
    }),
    budget,
  ]);
  clearTimeout(timer);
}

/** For writers of IndexedDB, which has no event of its own. */
export function noteUpgradeSnapshotChange(key: string): void {
  snapshot?.changed(key);
}
