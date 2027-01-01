import { requireNativeModule } from "expo";
import type { KeyRule, StoreEntry } from "./store";

/** What the page of the old origin reads: every listed value, or one theme background. */
export type OldOriginRequest = { rules: KeyRule[] } | { background: string };
export type OldOriginAnswer = {
  cursor: string | null;
  /** The page's last sign-in or sign-out, when the store never got it. */
  session: string | null;
  entries: StoreEntry[];
  /** Databases that could not be read, by the start of their keys: unknown, not empty. */
  unread: string[];
  data: string | null;
};
export type ReadOldOrigin = (request: OldOriginRequest) => Promise<OldOriginAnswer>;

type FerryxMigration = {
  /** Loads `html` as the start page of the old app's origin in a hidden web view, fetches nothing
   * else, and resolves with the one message the page posts. */
  runInOldOrigin(html: string, timeoutMs: number): Promise<string>;
};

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
  const nothing = { cursor: null, session: null, entries: [], unread: [], data: null };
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
    cursor: localStorage.getItem("ferryx.upgrade.cursor"),
    session: localStorage.getItem("ferryx.upgrade.session"),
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

export const readOldOrigin: ReadOldOrigin = async (request) => {
  const native = requireNativeModule<FerryxMigration>("FerryxMigration");
  const answer = JSON.parse(await native.runInOldOrigin(page(request), TIMEOUT_MS)) as
    OldOriginAnswer | { failed: string };
  if ("failed" in answer) throw new Error("The old app's storage could not be read");
  return answer;
};
