import { requireNativeModule } from "expo";
import { AppState } from "react-native";
import type { KeyRule, StoreEntry } from "./store";

/** What the page of the old origin reads: every listed value, or one theme background. */
export type OldOriginRequest = { rules: KeyRule[] } | { background: string };
export type OldOriginAnswer = {
  /** The page's mark: `<handover id>:<edit number>`. */
  mark: string | null;
  entries: StoreEntry[];
  /** Databases that could not be read, by the start of their keys: unknown, not empty. */
  unread: string[];
  data: string | null;
};
export type ReadOldOrigin = (request: OldOriginRequest) => Promise<OldOriginAnswer>;

type FerryxMigration = {
  /** Loads `html` as the start page of the old app's origin in a hidden web view, fetches nothing
   * else, and resolves with the one message the page posts. */
  runInOldOrigin(html: string): Promise<string>;
  /** Gives up on that page; its promise rejects. */
  stopOldOrigin(): void;
};

/** How long a page may take while the app is on screen. */
const TIMEOUT_MS = 15_000;

/**
 * Runs in the page. It opens the databases without creating them, changes nothing, and posts names of
 * failures only. The values are written as `ui/src/remote/upgradeSnapshot.ts` writes them.
 */
export const PAGE_SCRIPT = `
async function readOldStorage(request) {
  const records = (name, store, work) => new Promise((resolve, reject) => {
    const opening = indexedDB.open(name);
    opening.onupgradeneeded = () => opening.transaction.abort();
    opening.onerror = () => opening.error && opening.error.name === "AbortError"
      ? resolve(undefined) : reject(new Error("IndexedDB"));
    opening.onsuccess = () => {
      const database = opening.result;
      if (!database.objectStoreNames.contains(store)) return resolve(undefined);
      const reading = work(database.transaction(store, "readonly").objectStore(store));
      reading.onsuccess = () => { database.close(); resolve(reading.result); };
      reading.onerror = () => { database.close(); reject(new Error("IndexedDB")); };
    };
  });
  const backgrounds = "idb:ferryx.themeBackgrounds/";
  const nothing = { mark: null, entries: [], unread: [], data: null };
  if (request.background) {
    const id = request.background.slice(backgrounds.length);
    const record = await records("ferryx.themeBackgrounds", "backgrounds", (store) => store.get(id));
    if (!record) return { ...nothing };
    const url = await new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(reader.result);
      reader.onerror = () => reject(new Error("FileReader"));
      reader.readAsDataURL(record.blob);
    });
    return { ...nothing, data: url.slice(url.indexOf(",") + 1) };
  }
  const listed = (key) => request.rules.some((rule) =>
    rule.key === key || (rule.prefix && key.startsWith(rule.prefix) && key !== rule.prefix));
  const entries = [];
  for (let index = 0; index < localStorage.length; index += 1) {
    const key = localStorage.key(index);
    if (listed(key)) entries.push({ key, value: localStorage.getItem(key) });
  }
  const unread = [];
  try {
    const pair = await records("ferryx.account", "keys", (store) => store.get("ferryx.account.attachKey"));
    if (pair) entries.push({
      key: "idb:ferryx.account/ferryx.account.attachKey",
      value: JSON.stringify({ publicKey: pair.publicKey, privateKey: pair.privateKey }),
    });
  } catch {
    unread.push("idb:ferryx.account/");
  }
  try {
    for (const { themeId, mimeType, fileName, updatedAt } of
      await records("ferryx.themeBackgrounds", "backgrounds", (store) => store.getAll()) || []) {
      entries.push({ key: backgrounds + themeId, value: JSON.stringify({ themeId, mimeType, fileName, updatedAt }) });
    }
  } catch {
    unread.push(backgrounds);
  }
  return {
    ...nothing, entries, unread,
    mark: localStorage.getItem("ferryx.upgrade.mark"),
  };
}`;

function page(request: OldOriginRequest): string {
  // "<" could end the script element.
  const input = JSON.stringify(request).replaceAll("<", "\\u003c");
  return `<!doctype html><meta charset="utf-8"><script>${PAGE_SCRIPT}
const post = (message) => {
  const text = JSON.stringify(message);
  if (window.webkit) window.webkit.messageHandlers.ferryxMigration.postMessage(text);
  else window.ferryxMigration.postMessage(text);
};
readOldStorage(${input}).then(post, (error) => post({ failed: error.message }));
</script>`;
}

const onScreen = () => AppState.currentState !== "background";

/** Resolves once the app is on screen. */
function returned(): Promise<void> {
  if (onScreen()) return Promise.resolve();
  return new Promise((resolve) => {
    const subscription = AppState.addEventListener("change", () => {
      if (!onScreen()) return;
      subscription.remove();
      resolve();
    });
  });
}

/** Loads the page once, and says whether the app left the screen meanwhile. */
async function load(native: FerryxMigration, html: string): Promise<{ answer: OldOriginAnswer | null; left: boolean }> {
  let left = false;
  let remaining = TIMEOUT_MS;
  let started = 0;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const count = () => {
    if (timer !== undefined) {
      clearTimeout(timer);
      timer = undefined;
      remaining -= Date.now() - started;
    }
    if (!onScreen()) {
      left = true;
      return;
    }
    started = Date.now();
    timer = setTimeout(() => native.stopOldOrigin(), Math.max(remaining, 0));
  };
  const subscription = AppState.addEventListener("change", count);
  count();
  try {
    const answer = JSON.parse(await native.runInOldOrigin(html)) as OldOriginAnswer | { failed: string };
    return { answer: "failed" in answer ? null : answer, left };
  } catch {
    // The error can name a page or a value.
    return { answer: null, left };
  } finally {
    clearTimeout(timer);
    subscription.remove();
  }
}

export const readOldOrigin: ReadOldOrigin = async (request) => {
  const native = requireNativeModule<FerryxMigration>("FerryxMigration");
  for (;;) {
    const { answer, left } = await load(native, page(request));
    if (answer && (!left || (answer.unread ?? []).length === 0)) return answer;
    // The system stops pages and closes databases of an app that is not on screen.
    if (!left) throw new Error("The old app's storage could not be read");
    await returned();
  }
};
