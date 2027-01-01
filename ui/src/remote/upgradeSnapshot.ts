import { isMobileCompanion } from "../lib/clientRuntime";
import { appLanguage } from "../mail/app/i18n/language";

/**
 * The phone app's side of the change to the React Native app and back. One app owns the data at a
 * time; `crates/ferryx-mobile-ffi/src/upgrade_store` has the rules and says whose it is.
 *
 * While this app is the owner, its storage is the truth and the store is a copy of all of it. A copy
 * that fails is tried again and never stops the app. When the other app is the owner, or this storage
 * was emptied or went back, the app waits until it has all of the store's data, or until the user
 * decides to go on without.
 */

/** `<handover id>:<edit number>`. Raised with each change, so that an older storage shows. */
const MARK_KEY = "ferryx.upgrade.mark";
/** All marks are equally long: one can replace another in a storage that is full. */
const EDIT_DIGITS = 16;
const NO_MARK = "-".repeat(36 + 1 + EDIT_DIGITS);
const TOKEN_KEY = "ferryx_remote_token_account";
/** Drafts change with every key press; the session is copied at once. */
const EXPORT_DELAY_MS = 1_000;
/** How long a step of a hand over may take while the app is in front. */
const STALL_MS = 10_000;
/** How long a page that owns the data waits for the store before it starts without an answer. */
const ANSWER_MS = 3_000;
const PROGRESS_AFTER_MS = 1_000;
const LOCKED_RETRY_MS = 1_000;

export const ATTACH_KEY_ENTRY = "idb:ferryx.account/ferryx.account.attachKey";
const ACCOUNT_DATABASE = "idb:ferryx.account/";
const BACKGROUND_PREFIX = "idb:ferryx.themeBackgrounds/";
const DATABASES = [ACCOUNT_DATABASE, BACKGROUND_PREFIX] as const;

export const themeBackgroundEntry = (themeId: string): string => `${BACKGROUND_PREFIX}${themeId}`;

type KeyRule = { key?: string; prefix?: string; scope: string };
type Entry = { key: string; value: string | null };
type Mark = { id: string; edit: number };
type Snapshot = { id: string | null; edit: number; entries: Entry[]; unread: string[] };
type State = { owner: "none" | "web" | "native" | "unknown"; id: string | null; edit: number; restorePending: string[]; ended: boolean };
/**
 * What the shell read from the store file before it opened the page, at each start of the process. The
 * other app cannot run while this process lives, so a page that was the owner then still is. The reverse
 * may be out of date after a reload, and only makes the page wait for the store.
 */
type Shell = Pick<State, "owner" | "id" | "edit"> & { rules: KeyRule[] };
type StoredBackground = { themeId: string; mimeType: string; fileName: string; updatedAt: number; blob: Blob };

// The app sees no write of this module: it keeps the methods it found.
const write = Storage.prototype.setItem;
const remove = Storage.prototype.removeItem;
const store = (key: string, value: string) => write.call(localStorage, key, value);
const drop = (key: string) => remove.call(localStorage, key);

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
  signal?: AbortSignal,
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
      signal?.addEventListener("abort", () => transaction.abort(), { once: true });
      transaction.oncomplete = () => resolve(request.result);
      transaction.onerror = failed;
      transaction.onabort = failed;
    });
  } finally {
    database.close();
  }
}

/** Property order is part of the value: it is compared as text. */
function describeBackground({ themeId, mimeType, fileName, updatedAt }: StoredBackground): string {
  return JSON.stringify({ themeId, mimeType, fileName, updatedAt });
}

async function readDatabase(prefix: string): Promise<Entry[]> {
  if (prefix === ACCOUNT_DATABASE) {
    const pair = await inStore<{ publicKey: string; privateKey: string } | undefined>(
      ATTACH_KEY_ENTRY, "readonly", (records, key) => records.get(key));
    if (!pair) return [];
    return [{ key: ATTACH_KEY_ENTRY, value: JSON.stringify({ publicKey: pair.publicKey, privateKey: pair.privateKey }) }];
  }
  const records = await inStore<StoredBackground[]>(prefix, "readonly", (all) => all.getAll());
  return (records ?? []).map((record) => ({ key: themeBackgroundEntry(record.themeId), value: describeBackground(record) }));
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

let core: Promise<typeof import("@tauri-apps/api/core")> | null = null;
const tauri = () => (core ??= import("@tauri-apps/api/core"));

async function request<T>(command: string, args: Record<string, unknown> = {}): Promise<T> {
  const { invoke } = await tauri();
  return invoke<T>("upgrade_store_request", { request: { command, ...args } });
}

function readMark(): Mark | null {
  const [id, edit] = (localStorage.getItem(MARK_KEY) ?? "").split(":");
  return id && /^\d+$/.test(edit ?? "") ? { id, edit: Number(edit) } : null;
}

const markText = ({ id, edit }: Mark) => `${id}:${String(edit).padStart(EDIT_DIGITS, "0")}`;

function writeMark(mark: Mark): void {
  const value = markText(mark);
  store(MARK_KEY, value);
  if (localStorage.getItem(MARK_KEY) !== value) throw new Error("The storage does not keep what is written");
}

/** Resolves once the app is in front. A start for a notification must not move any data. */
function inFront(): Promise<void> {
  if (!document.hidden) return Promise.resolve();
  return new Promise((resolve) => {
    const check = () => {
      if (document.hidden) return;
      document.removeEventListener("visibilitychange", check);
      resolve();
    };
    document.addEventListener("visibilitychange", check);
  });
}

/** Ends work that stands still. Time in the background does not count. */
class Progress {
  private readonly stop = new AbortController();
  private left: number;
  private readonly timer = setInterval(() => {
    if (document.hidden) return;
    this.left -= 250;
    if (this.left <= 0) this.stop.abort();
  }, 250);
  readonly signal = this.stop.signal;

  constructor(private readonly limit: number) {
    this.left = limit;
  }

  /** Awaits one step. Nothing more is written once the work was stopped. */
  async step<T>(work: () => Promise<T> | T): Promise<T> {
    const stopped = () => new Error("The store stood still");
    if (this.signal.aborted) throw stopped();
    const result = await new Promise<T>((resolve, reject) => {
      const abort = () => reject(stopped());
      this.signal.addEventListener("abort", abort, { once: true });
      Promise.resolve().then(work).then(resolve, reject).finally(() => this.signal.removeEventListener("abort", abort));
    });
    this.left = this.limit;
    return result;
  }

  end(): void {
    clearInterval(this.timer);
  }
}

/** Runs work the start of the app waits for, and says so when it takes long. */
async function held<T>(limit: number, work: (progress: Progress) => Promise<T>): Promise<T> {
  const progress = new Progress(limit);
  const notice = setTimeout(() => void showNotice(text().loading, []), PROGRESS_AFTER_MS);
  try {
    return await work(progress);
  } finally {
    clearTimeout(notice);
    progress.end();
  }
}

class PhoneStorage {
  private mark: Mark | null = readMark();
  private timer: ReturnType<typeof setTimeout> | null = null;
  private running: Promise<void> = Promise.resolve();
  private settling: Promise<void> = Promise.resolve();
  private changes = false;
  /** How long the last copy took. Large data is copied less often. */
  private cost = 0;
  /** What the databases had when they were last read. `null`: unreadable. */
  private readonly databases = new Map<string, Entry[] | null>();
  private restorePending: string[] = [];

  constructor(private readonly shell: Shell) {}

  private rule(key: string): KeyRule | undefined {
    const { rules } = this.shell;
    return rules.find((rule) => rule.key === key)
      ?? rules.find((rule) => rule.prefix !== undefined && key.startsWith(rule.prefix) && key !== rule.prefix);
  }

  private listedKeys(): string[] {
    return Array.from({ length: localStorage.length }, (_, index) => localStorage.key(index)!)
      .filter((key) => this.rule(key));
  }

  /** All listed data. Each database on its own: one that does not open says nothing about the rest. */
  private async collect(): Promise<Snapshot> {
    for (const prefix of DATABASES) {
      if (this.databases.get(prefix)) continue;
      this.databases.set(prefix, await readDatabase(prefix).catch(() => {
        // The error can name what was stored.
        console.warn("Ferryx could not read a database for its storage copy");
        return null;
      }));
    }
    // After the databases, so that the mark and the values are of one moment.
    const entries = this.listedKeys().map((key) => ({ key, value: localStorage.getItem(key) }));
    for (const found of this.databases.values()) entries.push(...(found ?? []));
    const unread = DATABASES.filter((prefix) => !this.databases.get(prefix));
    return { id: this.mark?.id ?? null, edit: this.mark?.edit ?? 0, entries, unread };
  }

  /** Returns once the app may start. */
  async start(): Promise<void> {
    for (;;) {
      try {
        await this.open();
        return;
      } catch (error) {
        console.warn("Ferryx could not load its data", errorCode(error));
        if (errorCode(error) === "UPGRADE_KEY_UNAVAILABLE") {
          // Locked. The data is there, so there is nothing to choose.
          void showNotice(text().locked, []);
          await new Promise((resolve) => setTimeout(resolve, LOCKED_RETRY_MS));
          continue;
        }
        if (await this.askUser()) return;
      }
    }
  }

  /** This storage is the truth: no hand over ever happened, or it has all the store has. */
  private owns({ owner, id, edit }: Pick<State, "owner" | "id" | "edit">): boolean {
    return owner === "none" || (owner === "web" && this.mark?.id === id && this.mark.edit >= edit);
  }

  private async whose(): Promise<State> {
    const owner = this.owns(this.shell);
    try {
      return await held(owner ? ANSWER_MS : STALL_MS, (progress) => progress.step(() =>
        request<State>("state", { token: localStorage.getItem(TOKEN_KEY) })));
    } catch (error) {
      if (!owner) throw error;
      console.warn("Ferryx starts without an answer of the store", errorCode(error));
      return { ...this.shell, restorePending: [], ended: false };
    }
  }

  private async open(): Promise<void> {
    const state = await this.whose();
    if (state.owner === "unknown") throw new Error("The store is damaged");
    if (!this.owns(state)) {
      await inFront();
      await this.takeBack();
      return;
    }
    if (state.ended) this.dropSession();
    this.restorePending = state.restorePending;
    try {
      // Also with a mark: 1.4.0 can have changed the values without raising it.
      this.setMark({ id: this.mark?.id ?? crypto.randomUUID(), edit: (this.mark?.edit ?? 0) + 1 });
      this.changes = true;
    } catch {
      console.warn("Ferryx has no room to mark its storage");
    }
    await this.restoreDatabases();
  }

  /** The session was ended in the other app, or this storage lost the sign-out. */
  private dropSession(): void {
    for (const key of this.listedKeys()) {
      if (["session", "account"].includes(this.rule(key)!.scope)) drop(key);
    }
  }

  private setMark({ id, edit }: Mark): void {
    writeMark({ id, edit });
    this.mark = { id, edit };
  }

  /** Replaces this storage by all of the store's data. */
  private takeBack(): Promise<void> {
    return held(STALL_MS, async (progress) => {
      this.databases.clear();
      const page = await progress.step(() => this.collect());
      const handover = await progress.step(() => request<Mark & { entries: Entry[] }>("begin", { snapshot: page }));
      const notWritten = await this.replaceStorage(handover.entries, handover, progress);
      await progress.step(() => request("commit", { id: handover.id, notWritten }));
      this.restorePending = notWritten;
    });
  }

  /**
   * Swaps the listed values. The mark goes first and is not back yet at the end, so an interrupted
   * storage never looks whole; its room is kept. Without room for everything the old values stay.
   */
  private swapValues(entries: Entry[]): void {
    const before = this.listedKeys().map((key) => ({ key, value: localStorage.getItem(key) }));
    const replace = (values: Entry[]) => {
      drop(MARK_KEY);
      for (const key of this.listedKeys()) drop(key);
      for (const { key, value } of values) {
        if (value !== null && !key.startsWith("idb:")) store(key, value);
      }
    };
    this.mark = null;
    try {
      replace(entries);
      store(MARK_KEY, NO_MARK);
    } catch (error) {
      replace(before);
      throw error;
    }
  }

  /** Returns the databases that could not be written. */
  private async replaceStorage(entries: Entry[], mark: Mark, progress: Progress): Promise<string[]> {
    this.swapValues(entries);
    const notWritten: string[] = [];
    for (const prefix of DATABASES) {
      try {
        await this.writeDatabase(prefix, entries.filter(({ key }) => key.startsWith(prefix)), progress);
      } catch (error) {
        if (progress.signal.aborted) throw error;
        console.warn("Ferryx could not write a database");
        notWritten.push(prefix);
      }
    }
    this.databases.clear();
    this.setMark(mark);
    return notWritten;
  }

  private async writeDatabase(prefix: string, entries: Entry[], progress: Progress): Promise<void> {
    const records: Array<[string, unknown]> = [];
    for (const { key, value } of entries) {
      if (key === ATTACH_KEY_ENTRY) {
        records.push([key, JSON.parse(value!)]);
        continue;
      }
      const data = await progress.step(() => request<string | null>("blob", { key }));
      // The store lost the image; the theme works without.
      if (data === null) continue;
      const record = JSON.parse(value!) as Omit<StoredBackground, "blob">;
      records.push([key, { ...record, blob: new Blob([fromBase64(data)], { type: record.mimeType }) }]);
    }
    await progress.step(() => inStore(prefix, "readwrite", (all) => all.clear(), progress.signal));
    for (const [key, record] of records) {
      await progress.step(() => inStore(key, "readwrite", (all, recordKey) =>
        key === ATTACH_KEY_ENTRY ? all.put(record, recordKey) : all.put(record), progress.signal));
    }
  }

  /** Tries the databases again that an earlier hand over could not write. */
  private async restoreDatabases(): Promise<void> {
    if (this.restorePending.length === 0) return;
    const progress = new Progress(STALL_MS);
    try {
      const entries = await progress.step(() => request<Entry[]>("restoreEntries"));
      for (const prefix of [...this.restorePending]) {
        await this.writeDatabase(prefix, entries.filter(({ key }) => key.startsWith(prefix)), progress);
        await progress.step(() => request("restored", { databases: [prefix] }));
        this.restorePending = this.restorePending.filter((pending) => pending !== prefix);
      }
    } catch (error) {
      console.warn("Ferryx could not restore a database", errorCode(error));
    } finally {
      progress.end();
    }
  }

  /** True when the user chose to go on with this phone's older data, and the store has noted it. */
  private async askUser(): Promise<boolean> {
    const t = text();
    let entries: Entry[];
    try {
      entries = await held(STALL_MS, async (progress) => {
        const page = await progress.step(() => this.collect());
        return progress.step(() => request<Entry[]>("olderData", { entries: page.entries }));
      });
    } catch (error) {
      console.warn("Ferryx could not ask for its older data", errorCode(error));
      // The choice could not be noted either, and a later start would overwrite all work until then.
      await showNotice(t.failed, [{ label: t.retry }]);
      return false;
    }
    const signedIn = entries.some(({ key }) => key === TOKEN_KEY);
    const choice = signedIn
      ? { label: t.older, explain: t.olderLoses }
      : { label: t.fresh, explain: t.freshLoses };
    const chosen = await showNotice(t.failed, [{ label: t.retry }, choice]);
    if (chosen !== 1) return false;
    void showNotice(t.loading, []);
    const progress = new Progress(STALL_MS);
    try {
      // The pictures here stay: a theme without one still works.
      const kept = entries.filter(({ key }) => !key.startsWith(BACKGROUND_PREFIX));
      this.swapValues(kept);
      await this.writeDatabase(ACCOUNT_DATABASE, kept.filter(({ key }) => key.startsWith(ACCOUNT_DATABASE)), progress)
        .catch((error: unknown) => {
          if (progress.signal.aborted) throw error;
        });
      this.databases.clear();
      this.setMark({ id: crypto.randomUUID(), edit: 0 });
      await this.copy(true, progress);
      this.restorePending = [];
      return true;
    } catch (error) {
      console.warn("Ferryx could not go on with the older data", errorCode(error));
      drop(MARK_KEY);
      this.mark = null;
      return false;
    } finally {
      progress.end();
    }
  }

  /** Watches the storage from now on. */
  observe(): void {
    const { clear } = Storage.prototype;
    const page = this;
    Storage.prototype.setItem = function setItem(key: string, value: string) {
      const name = String(key);
      const listed = this === localStorage && page.rule(name) !== undefined;
      const before = listed ? this.getItem(name) : null;
      if (!listed || before === String(value)) return write.call(this, key, value);
      // First the mark: after a crash in between, an older storage must not pass for this one.
      page.raise();
      write.call(this, key, value);
      page.changed(name, before);
    };
    Storage.prototype.removeItem = function removeItem(key: string) {
      const name = String(key);
      const before = this === localStorage && page.rule(name) ? this.getItem(name) : null;
      remove.call(this, key);
      if (before === null) return;
      // A removal must work in a full storage, so nothing that could fail comes before it. Killed in
      // between, the next start raises the mark and copies this storage, without the value.
      page.raiseIfPossible();
      page.changed(name, before);
    };
    Storage.prototype.clear = function clearStorage() {
      if (this !== localStorage) return clear.call(this);
      const token = this.getItem(TOKEN_KEY);
      clear.call(this);
      page.raiseIfPossible();
      page.changed(TOKEN_KEY, token);
    };
    const settle = () => {
      if (document.hidden) void this.flush();
      else void this.settle(false);
    };
    document.addEventListener("visibilitychange", settle);
    window.addEventListener("pagehide", () => void this.flush());
    if (this.changes) void this.flush();
  }

  private raise(): void {
    if (!this.mark) return;
    const next = { id: this.mark.id, edit: this.mark.edit + 1 };
    store(MARK_KEY, markText(next));
    this.mark = next;
  }

  private raiseIfPossible(): void {
    try {
      this.raise();
    } catch {
      console.warn("Ferryx has no room to mark its storage");
    }
  }

  /** A listed value changed. `before` is known for localStorage only. */
  changed(key: string, before: string | null = null): void {
    if (!this.rule(key)) return;
    this.changes = true;
    const scope = this.rule(key)!.scope;
    if (key === TOKEN_KEY && before !== null && localStorage.getItem(key) !== before) {
      request("endSession", { token: before }).catch((error: unknown) =>
        console.warn("Ferryx could not note a sign-out", errorCode(error)));
    }
    if (scope === "session" || scope === "attachKey") {
      // After the code that writes token, issuer and identity one by one.
      queueMicrotask(() => void this.flush());
      return;
    }
    this.timer ??= setTimeout(() => void this.flush(), Math.max(EXPORT_DELAY_MS, 20 * this.cost));
  }

  /** A change in IndexedDB, which has no event of its own. */
  databaseChanged(key: string): void {
    const prefix = DATABASES.find((name) => key.startsWith(name));
    if (!prefix) return;
    this.databases.delete(prefix);
    this.raiseIfPossible();
    this.changed(key);
  }

  /** Copies what changed. A failure leaves it for the next change or the next start. */
  flush(): Promise<void> {
    if (this.timer !== null) clearTimeout(this.timer);
    this.timer = null;
    this.running = this.running.then(async () => {
      try {
        while (this.changes) await this.copy(false);
        if (document.hidden) await this.settle(true);
      } catch (error) {
        this.changes = true;
        console.warn("Ferryx could not copy its storage for the next version", errorCode(error));
      }
    });
    return this.running;
  }

  private async copy(replace: boolean, progress?: Progress): Promise<void> {
    const step = <T>(work: () => Promise<T>) => (progress ? progress.step(work) : work());
    this.changes = false;
    // Without a mark the next app reads this storage itself.
    if (!this.mark) return;
    const started = performance.now();
    const snapshot = await step(() => this.collect());
    const wanted = await step(() => request<string[]>("export", { snapshot, replace }));
    for (const key of wanted) {
      const record = await step(() => inStore<StoredBackground | undefined>(
        key, "readonly", (records, themeId) => records.get(themeId)));
      const value = snapshot.entries.find((entry) => entry.key === key)!.value;
      if (!record || describeBackground(record) !== value) {
        // It changed meanwhile.
        this.databases.delete(BACKGROUND_PREFIX);
        this.changes = true;
        if (replace) throw new Error("The pictures changed");
        return;
      }
      const data = await step(() => toBase64(record.blob));
      await step(() => request("stageBlob", { key, value, data }));
    }
    if (wanted.length > 0 && (await step(() => request<string[]>("export", { snapshot, replace }))).length > 0) {
      throw new Error("The pictures were not taken");
    }
    this.cost = performance.now() - started;
  }

  /** Tells the store whether it has all this page has. If not, the next app reads the page's storage. */
  private settle(settled: boolean): Promise<void> {
    const mark = this.mark;
    if (!mark) return this.settling;
    const whole = DATABASES.every((prefix) => this.databases.get(prefix));
    // One after the other: going away and coming back must not swap places.
    this.settling = this.settling
      .then(() => request<void>("settle", { settled: settled && whole, ...mark }))
      .catch((error: unknown) => console.warn("Ferryx could not mark its storage copy", errorCode(error)));
    return this.settling;
  }
}

const TEXT = {
  en: {
    loading: "Loading your data...",
    locked: "Unlock your phone to open Ferryx.",
    failed: "Your newest data could not be loaded.",
    retry: "Try again",
    older: "Start with the older data on this phone",
    olderLoses: "Changes made in the new app are lost. You may have to sign in again. Messages that were waiting come back as drafts.",
    fresh: "Sign in fresh",
    freshLoses: "Changes made in the new app are lost, and you have to sign in again.",
  },
  ko: {
    loading: "데이터를 불러오는 중...",
    locked: "Ferryx를 열려면 휴대폰의 잠금을 해제하세요.",
    failed: "최신 데이터를 불러오지 못했습니다.",
    retry: "다시 시도",
    older: "이 휴대폰의 이전 데이터로 시작",
    olderLoses: "새 앱에서 바꾼 내용은 사라집니다. 다시 로그인해야 할 수 있습니다. 전송을 기다리던 메시지는 초안으로 돌아옵니다.",
    fresh: "새로 로그인",
    freshLoses: "새 앱에서 바꾼 내용은 사라지고 다시 로그인해야 합니다.",
  },
} as const;
const text = () => TEXT[appLanguage() === "ko" ? "ko" : "en"];

/** Plain DOM: nothing of the app has run yet. Resolves with the index of the button. */
function showNotice(message: string, buttons: Array<{ label: string; explain?: string }>): Promise<number> {
  const screen = document.createElement("main");
  screen.setAttribute("role", "alert");
  screen.style.cssText =
    "min-height:100dvh;display:flex;flex-direction:column;align-items:center;justify-content:center;gap:1rem;" +
    "padding:max(env(safe-area-inset-top),1.5rem) 1.5rem max(env(safe-area-inset-bottom),1.5rem);" +
    "font:1rem/1.5 system-ui,sans-serif;text-align:center;box-sizing:border-box";
  const paragraph = (content: string) => {
    const element = document.createElement("p");
    element.textContent = content;
    element.style.cssText = "margin:0;max-width:24rem";
    return element;
  };
  screen.append(paragraph(message));
  const chosen = new Promise<number>((resolve) => {
    buttons.forEach(({ label, explain }, index) => {
      const button = document.createElement("button");
      button.type = "button";
      button.textContent = label;
      button.style.cssText = "font:inherit;min-height:44px;padding:.5rem 1.25rem;border:1px solid currentColor;border-radius:.5rem;background:none;color:inherit";
      button.addEventListener("click", () => {
        for (const other of screen.querySelectorAll("button")) other.disabled = true;
        resolve(index);
      });
      screen.append(button, ...(explain ? [paragraph(explain)] : []));
    });
  });
  document.getElementById("root")?.replaceChildren(screen);
  return chosen;
}

let page: PhoneStorage | null = null;

/** Before the phone app reads its storage. Only data of the other app can hold up the start. */
export async function startUpgradeSnapshot(): Promise<void> {
  if (page || !isMobileCompanion() || !("__TAURI_INTERNALS__" in window)) return;
  page = new PhoneStorage((window as unknown as { __FERRYX_UPGRADE__: Shell }).__FERRYX_UPGRADE__);
  await page.start();
  document.getElementById("root")?.replaceChildren();
  page.observe();
}

/** For writers of IndexedDB. */
export function noteUpgradeSnapshotChange(key: string): void {
  page?.databaseChanged(key);
}
