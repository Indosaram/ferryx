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
/** "signedIn" or "signedOut" while the store has not taken the page's last sign-in or sign-out, which
 * no cursor can date. */
const SESSION_KEY = "ferryx.upgrade.session";
const TOKEN_KEY = "ferryx_remote_token_account";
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

/** The value before a change; undefined when the page does not know it. */
type Base = string | null | undefined;

class UpgradeSnapshot {
  /** Changed keys with the value each had when the store last took it from here. */
  private readonly queued = new Map<string, Base>();
  private timer: ReturnType<typeof setTimeout> | null = null;
  private running: Promise<void> = Promise.resolve();
  /** The store compared this page's storage with its own in this run. Until then changes only queue:
   * the page may be behind, and single changes would overwrite newer values. */
  private met = false;
  /** The storage took everything the store had, so a new cursor is true. */
  private synced = false;
  /** The writes of a start come from the store and need no copy. */
  private taking = true;
  /** Databases that could not be read, by the start of their keys. The store does not have them. */
  private unread: string[] = [];
  private cursor: string | null = localStorage.getItem(CURSOR_KEY);
  private settling: Promise<void> = Promise.resolve();
  private native: Promise<{ invoke: Invoke; rules: KeyRule[] }> | null = null;
  private rules: KeyRule[] | null = null;
  /** Turns true once the app started without waiting any longer. */
  private readonly expired: () => boolean;

  constructor(expired: () => boolean) {
    this.expired = expired;
  }

  /** The commands, once the rules are known. Asked again after a failure. */
  private async connect(): Promise<Invoke> {
    this.native ??= (async () => {
      const { invoke } = await import("@tauri-apps/api/core");
      return { invoke, rules: await invoke<KeyRule[]>("upgrade_store_rules") };
    })();
    try {
      const { invoke, rules } = await this.native;
      this.rules = rules;
      return invoke;
    } catch (error) {
      this.native = null;
      throw error;
    }
  }

  private rule(key: string): KeyRule | undefined {
    return this.rules?.find((rule) => rule.key === key)
      ?? this.rules?.find((rule) => rule.prefix !== undefined && key.startsWith(rule.prefix) && key !== rule.prefix);
  }

  /** Each source on its own: a database that does not open says nothing about localStorage. */
  private async collect(): Promise<Entry[]> {
    const entries: Entry[] = [];
    for (let index = 0; index < localStorage.length; index += 1) {
      const key = localStorage.key(index)!;
      if (this.rule(key)) entries.push({ key, value: localStorage.getItem(key) });
    }
    this.unread = [];
    const sources: Array<[string, () => Promise<string[]>]> = [
      [ATTACH_KEY_ENTRY, async () => [ATTACH_KEY_ENTRY]],
      [BACKGROUND_PREFIX, async () => {
        const themes = await inStore<IDBValidKey[]>(BACKGROUND_PREFIX, "readonly", (store) => store.getAllKeys());
        return (themes ?? []).map((themeId) => themeBackgroundEntry(String(themeId)));
      }],
    ];
    for (const [prefix, list] of sources) {
      try {
        const found: Entry[] = [];
        for (const key of await list()) {
          const { value } = await readEntry(key);
          if (value !== null) found.push({ key, value });
        }
        entries.push(...found);
      } catch {
        // The error can name what was stored.
        console.warn("Ferryx could not read a database for its storage copy");
        this.unread.push(prefix);
      }
    }
    return entries;
  }

  /** Lets the store compare this page's storage with its own. */
  private async compare(invoke: Invoke, held: Base): Promise<Sync> {
    const token = localStorage.getItem(TOKEN_KEY);
    const session = localStorage.getItem(SESSION_KEY);
    const entries = await this.collect();
    const sync = await invoke<Sync>("upgrade_store_sync", {
      snapshot: { cursor: this.cursor, session, held: token === null ? held ?? null : null, entries },
    });
    this.taken(token);
    return sync;
  }

  /** The store has this session of the page. */
  private taken(token: string | null): void {
    if (localStorage.getItem(TOKEN_KEY) === token) localStorage.removeItem(SESSION_KEY);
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
      const data = await (await this.connect())<string | null>("upgrade_store_blob", { key });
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

  /** Takes over what the other app changed, before the app reads its storage. */
  async start(): Promise<void> {
    try {
      const sync = await this.compare(await this.connect(), undefined);
      for (const entry of sync.apply) {
        if (this.expired()) return;
        if (!this.unread.some((prefix) => entry.key.startsWith(prefix))) await this.apply(entry);
      }
      if (this.expired()) return;
      this.met = true;
      this.synced = true;
      // Last, so an interrupted start is done again.
      this.seen(sync.cursor);
      this.taking = false;
      for (const key of sync.wantedBlobs) this.changed(key);
    } finally {
      this.taking = false;
    }
  }

  /**
   * The first contact of a page whose start had none. The store takes what is newer here. What is
   * newer there waits for the next launch: this page already works with its values, and above all its
   * session must not change under it. So the cursor stays where it was, and the store refuses later
   * changes of this page to those records.
   */
  private async meet(): Promise<void> {
    const queued = new Map(this.queued);
    this.queued.clear();
    try {
      const sync = await this.compare(await this.connect(), queued.get(TOKEN_KEY));
      this.met = true;
      for (const key of sync.wantedBlobs) this.changed(key);
      // Databases have no state to compare but their own entries.
      for (const [key, base] of queued) {
        if (this.unread.some((prefix) => key.startsWith(prefix))) this.requeue(key, base);
      }
    } catch (error) {
      for (const [key, base] of queued) this.requeue(key, base);
      throw error;
    }
  }

  private requeue(key: string, base: Base): void {
    // The older base: the store has not seen the change between.
    this.queued.set(key, base);
  }

  /** Watches the storage for changes of the listed keys. */
  observe(): void {
    const before = (storage: Storage, key: string) => (storage === localStorage ? storage.getItem(key) : null);
    const changed = (storage: Storage, key: string, base: string | null) => {
      if (storage === localStorage && storage.getItem(key) !== base) this.changed(key, base);
    };
    const everything = (storage: Storage) =>
      Array.from({ length: storage.length }, (_, index) => storage.key(index)!)
        .map((key) => [key, before(storage, key)] as const);
    const { setItem, removeItem, clear } = Storage.prototype;
    Storage.prototype.setItem = function (key, value) {
      const base = before(this, key);
      setItem.call(this, key, value);
      changed(this, String(key), base);
    };
    Storage.prototype.removeItem = function (key) {
      const base = before(this, key);
      removeItem.call(this, key);
      changed(this, String(key), base);
    };
    Storage.prototype.clear = function () {
      const entries = everything(this);
      clear.call(this);
      for (const [key, base] of entries) changed(this, key, base);
    };
    document.addEventListener("visibilitychange", () => {
      if (document.hidden) void this.flush();
      else void this.settle(false);
    });
    window.addEventListener("pagehide", () => void this.flush());
  }

  changed(key: string, base?: string | null): void {
    if (this.taking && !this.expired()) return;
    if (key === CURSOR_KEY || key === SESSION_KEY) return;
    const rule = this.rule(key);
    if (this.rules && !rule) return;
    if (key === TOKEN_KEY) {
      localStorage.setItem(SESSION_KEY, localStorage.getItem(key) === null ? "signedOut" : "signedIn");
    }
    if (!this.queued.has(key)) this.queued.set(key, base);
    if (key === TOKEN_KEY || rule?.scope === "session" || rule?.scope === "attachKey") {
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
    if (this.taking && !this.expired()) return;
    try {
      if (!this.met) await this.meet();
      while (this.queued.size > 0) {
        const changes = [...this.queued];
        this.queued.clear();
        if (!(await this.copy(changes))) return;
      }
    } catch (error) {
      console.warn("Ferryx could not copy its storage for the next version", errorCode(error));
      return;
    }
    if (document.hidden) await this.settle(true);
  }

  /** False when a part could not be read. It waits; the rest is copied. */
  private async copy(changes: Array<[string, Base]>): Promise<boolean> {
    const invoke = await this.connect();
    const entries: Array<Entry & { base?: Base }> = [];
    const sent: Array<[string, Base]> = [];
    let complete = true;
    for (const [key, base] of changes) {
      if (!this.rule(key)) continue;
      try {
        const { value, blob } = await readEntry(key);
        if (blob && value !== null) {
          const data = await toBase64(blob);
          this.seen(await invoke<string>("upgrade_store_put_blob", { cursor: this.cursor, key, value, data }));
        } else {
          entries.push(base === undefined ? { key, value } : { key, value, base });
          sent.push([key, base]);
        }
      } catch (error) {
        console.warn("Ferryx could not copy a stored value for the next version", errorCode(error));
        this.requeue(key, base);
        complete = false;
      }
    }
    if (entries.length === 0) return complete;
    try {
      this.seen(await invoke<string>("upgrade_store_record", { changes: { cursor: this.cursor, entries } }));
    } catch (error) {
      for (const [key, base] of sent) this.requeue(key, base);
      throw error;
    }
    const token = entries.find(({ key }) => key === TOKEN_KEY);
    if (token) this.taken(token.value);
    return complete;
  }

  private seen(cursor: string): void {
    if (!this.synced) return;
    this.cursor = cursor;
    localStorage.setItem(CURSOR_KEY, cursor);
  }

  /** Tells the store whether it has all this page has. If not, the next app reads the page's storage. */
  private settle(settled: boolean): Promise<void> {
    if (settled && (!this.synced || this.unread.length > 0)) return this.settling;
    // One after the other: going away and coming back must not swap places.
    this.settling = this.settling
      .then(async () => (await this.connect())<void>("upgrade_store_settle", { settled }))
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
  const started = new UpgradeSnapshot(() => expired);
  snapshot = started;
  // Before the start, which can fail or be late: what the user does then, above all a sign-out, is
  // not lost.
  started.observe();
  await Promise.race([
    started.start().catch((error: unknown) => {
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
