import { useSyncExternalStore } from "react";
import { noteUpgradeSnapshotChange, themeBackgroundEntry } from "../remote/upgradeSnapshot";

export const MAX_THEME_BACKGROUND_BYTES = 16 * 1024 * 1024;
export const ALLOWED_THEME_BACKGROUND_MIMES = new Set([
  "image/png",
  "image/jpeg",
  "image/webp",
]);

const DB_NAME = "ferryx.themeBackgrounds";
const DB_VERSION = 1;
const STORE_NAME = "backgrounds";
const FETCH_TIMEOUT_MS = 15_000;
const CHANGE_CHANNEL = "ferryx:theme-backgrounds";

export type StoredThemeBackground = {
  themeId: string;
  mimeType: string;
  fileName: string;
  blob: Blob;
  updatedAt: number;
};

const memoryStore = new Map<string, StoredThemeBackground>();
const objectUrlCache = new Map<string, { blob: Blob; url: string }>();
const listeners = new Set<() => void>();
/** Ids with an image in IndexedDB; null until `loadStoredThemeBackgroundIds` has read them. */
let storedIds: Set<string> | null = null;
let storeVersion = 0;
/** Open while this window has listeners; tells the app's other windows which background changed. */
let changeChannel: BroadcastChannel | null = null;

function openChangeChannel(): BroadcastChannel | null {
  if (typeof BroadcastChannel === "undefined") return null;
  try {
    const channel = new BroadcastChannel(CHANGE_CHANNEL);
    channel.onmessage = (event: MessageEvent<{ themeId: string; stored: boolean }>) => {
      const { themeId, stored } = event.data;
      memoryStore.delete(themeId);
      revokeCachedUrl(themeId);
      markStored(themeId, stored);
      notifyListeners();
    };
    return channel;
  } catch {
    // An opaque origin has no channel; this window still notifies itself.
    return null;
  }
}

function markStored(themeId: string, stored: boolean): void {
  if (stored) storedIds?.add(themeId);
  else storedIds?.delete(themeId);
}

function notifyListeners(): void {
  storeVersion += 1;
  for (const listener of listeners) listener();
}

export function subscribeThemeBackgrounds(listener: () => void): () => void {
  if (listeners.size === 0) changeChannel = openChangeChannel();
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
    if (listeners.size > 0) return;
    changeChannel?.close();
    changeChannel = null;
  };
}

export function getThemeBackgroundStoreVersion(): number {
  return storeVersion;
}

export function useThemeBackgroundStoreVersion(): number {
  return useSyncExternalStore(
    subscribeThemeBackgrounds,
    getThemeBackgroundStoreVersion,
    getThemeBackgroundStoreVersion,
  );
}

export function extensionForBackgroundMime(mimeType: string): string {
  if (mimeType === "image/webp") return "webp";
  if (mimeType === "image/jpeg") return "jpg";
  return "png";
}

export function mimeForBackgroundFileName(fileName: string): string | null {
  const lower = fileName.trim().toLowerCase();
  if (lower.endsWith(".png")) return "image/png";
  if (lower.endsWith(".webp")) return "image/webp";
  if (lower.endsWith(".jpg") || lower.endsWith(".jpeg")) return "image/jpeg";
  return null;
}

export function isSupportedBackgroundFile(file: Pick<File, "name" | "type" | "size">): {
  ok: true;
  mimeType: string;
} | { ok: false; message: string } {
  if (file.size <= 0) return { ok: false, message: "Background image file is empty." };
  if (file.size > MAX_THEME_BACKGROUND_BYTES) {
    return { ok: false, message: "Background image exceeds the 16 MB limit." };
  }
  const mime = (file.type && ALLOWED_THEME_BACKGROUND_MIMES.has(file.type.toLowerCase())
    ? file.type.toLowerCase()
    : mimeForBackgroundFileName(file.name));
  if (!mime || !ALLOWED_THEME_BACKGROUND_MIMES.has(mime)) {
    return { ok: false, message: "Background image must be a PNG, JPEG, or WebP file." };
  }
  return { ok: true, mimeType: mime };
}

function openDb(): Promise<IDBDatabase | null> {
  if (typeof indexedDB === "undefined") return Promise.resolve(null);
  return new Promise((resolve) => {
    try {
      const request = indexedDB.open(DB_NAME, DB_VERSION);
      request.onupgradeneeded = () => {
        const db = request.result;
        if (!db.objectStoreNames.contains(STORE_NAME)) {
          db.createObjectStore(STORE_NAME, { keyPath: "themeId" });
        }
      };
      request.onsuccess = () => resolve(request.result);
      request.onerror = () => resolve(null);
    } catch {
      resolve(null);
    }
  });
}

/** Applies one change to the store. True when it is durable; without IndexedDB, memory is the store. */
async function writeStore(themeId: string, stored: boolean, change: (store: IDBObjectStore) => void): Promise<boolean> {
  if (typeof indexedDB === "undefined") return true;
  const db = await openDb();
  if (!db) return false;
  const committed = await new Promise<boolean>((resolve) => {
    try {
      const tx = db.transaction(STORE_NAME, "readwrite");
      tx.oncomplete = () => resolve(true);
      tx.onerror = () => resolve(false);
      tx.onabort = () => resolve(false);
      change(tx.objectStore(STORE_NAME));
    } catch {
      resolve(false);
    }
  });
  if (committed) {
    markStored(themeId, stored);
    changeChannel?.postMessage({ themeId, stored });
    noteUpgradeSnapshotChange(themeBackgroundEntry(themeId));
  }
  return committed;
}

function revokeCachedUrl(themeId: string): void {
  const cached = objectUrlCache.get(themeId);
  if (!cached) return;
  if (cached.url.startsWith("blob:") && typeof URL !== "undefined" && typeof URL.revokeObjectURL === "function") {
    try {
      URL.revokeObjectURL(cached.url);
    } catch {
      return;
    }
  }
  objectUrlCache.delete(themeId);
}

async function blobToRenderableUrl(themeId: string, blob: Blob, mimeType: string): Promise<string> {
  const cached = objectUrlCache.get(themeId);
  if (cached && cached.blob === blob) return cached.url;
  revokeCachedUrl(themeId);
  if (typeof URL !== "undefined" && typeof URL.createObjectURL === "function") {
    const url = URL.createObjectURL(blob);
    objectUrlCache.set(themeId, { blob, url });
    return url;
  }
  const bytes = new Uint8Array(await blob.arrayBuffer());
  let binary = "";
  for (let i = 0; i < bytes.length; i += 1) binary += String.fromCharCode(bytes[i]);
  const url = `data:${mimeType};base64,${btoa(binary)}`;
  objectUrlCache.set(themeId, { blob, url });
  return url;
}

export async function saveThemeBackground(
  themeId: string,
  blob: Blob,
  options?: { fileName?: string; mimeType?: string },
): Promise<{ ok: true; record: StoredThemeBackground } | { ok: false; message: string }> {
  const mime = (options?.mimeType ?? blob.type ?? "").toLowerCase()
    || (options?.fileName ? mimeForBackgroundFileName(options.fileName) ?? "" : "");
  if (!ALLOWED_THEME_BACKGROUND_MIMES.has(mime)) {
    return { ok: false, message: "Background image must be a PNG, JPEG, or WebP file." };
  }
  if (blob.size <= 0 || blob.size > MAX_THEME_BACKGROUND_BYTES) {
    return { ok: false, message: "Background image must be between 1 byte and 16 MB." };
  }
  const normalizedBlob = blob.type === mime ? blob : new Blob([blob], { type: mime });
  const ext = extensionForBackgroundMime(mime);
  const record: StoredThemeBackground = {
    themeId,
    mimeType: mime,
    fileName: options?.fileName?.trim() || `${themeId}.${ext}`,
    blob: normalizedBlob,
    updatedAt: Date.now(),
  };
  memoryStore.set(themeId, record);
  revokeCachedUrl(themeId);

  const committed = await writeStore(themeId, true, (store) => store.put(record));
  notifyListeners();
  if (!committed) {
    return { ok: false, message: "The background image could not be saved, so this change will be lost after a restart." };
  }
  return { ok: true, record };
}

export type ThemeBackgroundFetch = (
  url: string,
  init?: { signal?: AbortSignal },
) => Promise<{ ok: boolean; status: number; headers?: { get(name: string): string | null }; blob: () => Promise<Blob> }>;

export async function saveThemeBackgroundFromUrl(
  themeId: string,
  url: string,
  options?: { fileName?: string; fetchImpl?: ThemeBackgroundFetch },
): Promise<{ ok: true; record: StoredThemeBackground } | { ok: false; message: string }> {
  const fetchImpl = options?.fetchImpl ?? (fetch as unknown as ThemeBackgroundFetch);
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), FETCH_TIMEOUT_MS);
  try {
    const response = await fetchImpl(url, { signal: controller.signal });
    if (!response.ok) {
      return { ok: false, message: `Background image download failed with HTTP ${response.status}.` };
    }
    const blob = await response.blob();
    const headerMime = response.headers?.get("content-type")?.split(";")[0]?.trim().toLowerCase();
    const fallbackMime = mimeForBackgroundFileName(options?.fileName ?? url);
    const mimeType = (blob.type && ALLOWED_THEME_BACKGROUND_MIMES.has(blob.type.toLowerCase()) ? blob.type.toLowerCase() : null)
      ?? (headerMime && ALLOWED_THEME_BACKGROUND_MIMES.has(headerMime) ? headerMime : null)
      ?? fallbackMime
      ?? undefined;
    return await saveThemeBackground(themeId, blob, {
      fileName: options?.fileName,
      mimeType,
    });
  } catch (error) {
    return {
      ok: false,
      message: `Could not download theme background: ${error instanceof Error ? error.message : String(error)}`,
    };
  } finally {
    clearTimeout(timer);
  }
}

export async function loadThemeBackgroundRecord(themeId: string): Promise<StoredThemeBackground | null> {
  const mem = memoryStore.get(themeId);
  if (mem) return mem;
  const db = await openDb();
  if (!db) return null;
  const loaded = await new Promise<StoredThemeBackground | null>((resolve) => {
    try {
      const tx = db.transaction(STORE_NAME, "readonly");
      const req = tx.objectStore(STORE_NAME).get(themeId);
      req.onsuccess = () => resolve((req.result as StoredThemeBackground | undefined) ?? null);
      req.onerror = () => resolve(null);
    } catch {
      resolve(null);
    }
  });
  if (loaded) memoryStore.set(themeId, loaded);
  return loaded;
}

export async function loadThemeBackgroundUrl(themeId: string): Promise<string | null> {
  const record = await loadThemeBackgroundRecord(themeId);
  if (!record) return null;
  return blobToRenderableUrl(themeId, record.blob, record.mimeType);
}

export function hasCachedThemeBackground(themeId: string): boolean {
  return memoryStore.has(themeId);
}

/** Reads which themes have an image on disk, without loading the images, and notifies once known. */
export async function loadStoredThemeBackgroundIds(): Promise<void> {
  if (storedIds) return;
  const db = await openDb();
  if (!db) return;
  try {
    const request = db.transaction(STORE_NAME, "readonly").objectStore(STORE_NAME).getAllKeys();
    // A failed read leaves the ids unknown, so the next call tries again.
    request.onsuccess = () => {
      storedIds = new Set(request.result as string[]);
      notifyListeners();
    };
  } catch (error) {
    console.warn("Ferryx could not list stored theme backgrounds", error);
  }
}

/** Whether the theme has an image, loaded or not. Needs `loadStoredThemeBackgroundIds`. */
export function hasStoredThemeBackground(themeId: string): boolean {
  return memoryStore.has(themeId) || storedIds?.has(themeId) === true;
}

export async function deleteThemeBackground(themeId: string): Promise<{ ok: true } | { ok: false; message: string }> {
  memoryStore.delete(themeId);
  revokeCachedUrl(themeId);
  const committed = await writeStore(themeId, false, (store) => store.delete(themeId));
  notifyListeners();
  // A theme known to have nothing on disk loses nothing when the disk cannot be reached.
  if (committed || (storedIds && !storedIds.has(themeId))) return { ok: true };
  return { ok: false, message: "Stored background images could not be updated, so one saved for this theme may remain." };
}

export function _resetThemeBackgroundStoreForTest(): void {
  for (const themeId of [...objectUrlCache.keys()]) revokeCachedUrl(themeId);
  memoryStore.clear();
  storedIds = null;
  notifyListeners();
}
