import { isHttpUrl, loadBrowserSettings } from "./browserSettings";
import { BROWSER_HISTORY_STORAGE_KEY, BROWSER_SCROLL_STORAGE_KEY } from "./storageKeys";

export { BROWSER_SCROLL_STORAGE_KEY };

export const BROWSER_HISTORY_EVENT = "ferryx:browser-history";
export const BROWSER_HISTORY_LIMIT = 100;
export const BROWSER_SCROLL_LIMIT = 200;

export type BrowserScrollPosition = {
  x: number;
  y: number;
};

export type BrowserHistoryEntry = {
  id: string;
  browserId: string;
  url: string;
  title: string | null;
  visitedAt: number;
  scrollPosition?: BrowserScrollPosition;
  scrollX?: number;
  scrollY?: number;
};

export function isSupportedHistoryUrl(url: string): boolean {
  const trimmed = url.trim();
  return isHttpUrl(trimmed) || /^file:\/\//i.test(trimmed);
}

function historyStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

function normalizeEntry(value: unknown): BrowserHistoryEntry | null {
  if (!value || typeof value !== "object") return null;
  const source = value as Partial<BrowserHistoryEntry>;
  const id = typeof source.id === "string" ? source.id : "";
  const browserId = typeof source.browserId === "string" ? source.browserId : "";
  const url = typeof source.url === "string" ? source.url : "";
  const title = typeof source.title === "string" && source.title.trim() ? source.title.trim() : null;
  const visitedAt = typeof source.visitedAt === "number" && Number.isFinite(source.visitedAt)
    ? source.visitedAt
    : 0;
  if (!id || !browserId || !isSupportedHistoryUrl(url) || visitedAt <= 0) return null;
  const rawScrollX = typeof source.scrollX === "number" && Number.isFinite(source.scrollX)
    ? Math.max(0, Math.round(source.scrollX))
    : undefined;
  const rawScrollY = typeof source.scrollY === "number" && Number.isFinite(source.scrollY)
    ? Math.max(0, Math.round(source.scrollY))
    : undefined;
  const scrollPosition = source.scrollPosition && typeof source.scrollPosition.x === "number" && typeof source.scrollPosition.y === "number"
    ? {
        x: Math.max(0, Math.round(Number.isFinite(source.scrollPosition.x) ? source.scrollPosition.x : 0)),
        y: Math.max(0, Math.round(Number.isFinite(source.scrollPosition.y) ? source.scrollPosition.y : 0)),
      }
    : rawScrollX !== undefined || rawScrollY !== undefined
      ? { x: rawScrollX ?? 0, y: rawScrollY ?? 0 }
      : undefined;

  return {
    id,
    browserId,
    url,
    title,
    visitedAt,
    ...(scrollPosition ? { scrollPosition, scrollX: scrollPosition.x, scrollY: scrollPosition.y } : {}),
  };
}

export function loadBrowserHistory(storage: Storage | null = historyStorage()): BrowserHistoryEntry[] {
  if (!storage) return [];
  try {
    const raw = storage.getItem(BROWSER_HISTORY_STORAGE_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed
      .map(normalizeEntry)
      .filter((entry): entry is BrowserHistoryEntry => entry !== null)
      .sort((left, right) => right.visitedAt - left.visitedAt)
      .slice(0, BROWSER_HISTORY_LIMIT);
  } catch {
    return [];
  }
}

function writeBrowserHistory(entries: BrowserHistoryEntry[], storage: Storage | null): void {
  try {
    storage?.setItem(BROWSER_HISTORY_STORAGE_KEY, JSON.stringify(entries.slice(0, BROWSER_HISTORY_LIMIT)));
  } catch {
    // Ignore disabled storage and quota failures.
  }
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent<BrowserHistoryEntry[]>(BROWSER_HISTORY_EVENT, { detail: entries }));
  }
}

export function clearBrowserHistory(storage: Storage | null = historyStorage()): void {
  try {
    storage?.removeItem(BROWSER_HISTORY_STORAGE_KEY);
  } catch {
    // Ignore disabled storage failures.
  }
  // Scroll positions are keyed by visited URL, so they are browsing history too.
  clearBrowserScroll(storage);
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent<BrowserHistoryEntry[]>(BROWSER_HISTORY_EVENT, { detail: [] }));
  }
}

const BROWSER_SCROLL_DEBOUNCE_MS = 150;

type ScrollCacheEntry = {
  map: Map<string, BrowserScrollPosition>;
  lastRaw: string | null;
  dirty: boolean;
  timer: ReturnType<typeof setTimeout> | null;
};

const scrollCaches = new WeakMap<Storage, ScrollCacheEntry>();
const pendingScrollStorages = new Set<Storage>();
let scrollListenersAttached = false;

function isDefaultBrowserStorage(storage: Storage): boolean {
  if (typeof window === "undefined") return false;
  try {
    return storage === window.localStorage;
  } catch {
    return false;
  }
}

function hydrateScrollMap(raw: string | null): Map<string, BrowserScrollPosition> {
  const map = new Map<string, BrowserScrollPosition>();
  if (!raw) return map;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return map;
    for (const [key, value] of Object.entries(parsed as Record<string, unknown>)) {
      if (
        value
        && typeof value === "object"
        && typeof (value as BrowserScrollPosition).x === "number"
        && typeof (value as BrowserScrollPosition).y === "number"
      ) {
        const pos = value as BrowserScrollPosition;
        map.set(key, {
          x: Math.max(0, Math.round(Number.isFinite(pos.x) ? pos.x : 0)),
          y: Math.max(0, Math.round(Number.isFinite(pos.y) ? pos.y : 0)),
        });
      }
    }
  } catch {
    // Ignore malformed stored payloads.
  }
  return map;
}

function serializeScrollMap(map: Map<string, BrowserScrollPosition>): string {
  const out: Record<string, BrowserScrollPosition> = {};
  for (const [key, value] of map.entries()) {
    out[key] = value;
  }
  return JSON.stringify(out);
}

function getOrLoadScrollEntry(storage: Storage): ScrollCacheEntry {
  const cached = scrollCaches.get(storage);
  if (cached) {
    if (cached.dirty) return cached;
    const raw = storage.getItem(BROWSER_SCROLL_STORAGE_KEY);
    if (raw === cached.lastRaw) return cached;
    cached.map = hydrateScrollMap(raw);
    cached.lastRaw = raw;
    return cached;
  }
  const raw = storage.getItem(BROWSER_SCROLL_STORAGE_KEY);
  const entry: ScrollCacheEntry = {
    map: hydrateScrollMap(raw),
    lastRaw: raw,
    dirty: false,
    timer: null,
  };
  scrollCaches.set(storage, entry);
  return entry;
}

function flushAllPendingScrolls(): void {
  for (const storage of [...pendingScrollStorages]) {
    flushBrowserScroll(storage);
  }
}

function attachScrollListenersOnce(): void {
  if (scrollListenersAttached || typeof window === "undefined") return;
  scrollListenersAttached = true;
  window.addEventListener("pagehide", flushAllPendingScrolls);
  window.addEventListener("beforeunload", flushAllPendingScrolls);
  window.addEventListener("storage", (event: StorageEvent) => {
    if (event.key !== null && event.key !== BROWSER_SCROLL_STORAGE_KEY) return;
    const def = historyStorage();
    if (!def) return;
    const cached = scrollCaches.get(def);
    if (cached?.timer !== null && cached?.timer !== undefined) {
      clearTimeout(cached.timer);
    }
    pendingScrollStorages.delete(def);
    scrollCaches.delete(def);
  });
}

export function flushBrowserScroll(storage: Storage | null = historyStorage()): void {
  if (!storage) return;
  const entry = scrollCaches.get(storage);
  if (!entry) return;
  if (entry.timer !== null) {
    clearTimeout(entry.timer);
    entry.timer = null;
  }
  if (!entry.dirty) return;
  entry.dirty = false;
  pendingScrollStorages.delete(storage);
  try {
    const serialized = serializeScrollMap(entry.map);
    storage.setItem(BROWSER_SCROLL_STORAGE_KEY, serialized);
    entry.lastRaw = serialized;
  } catch {
    // Ignore disabled storage and quota failures.
  }
}

export function recordBrowserScroll(
  browserId: string,
  url: string,
  position: BrowserScrollPosition,
  storage: Storage | null = historyStorage(),
  options?: { debounceMs?: number },
): void {
  if (!browserId || !url || !isSupportedHistoryUrl(url) || !storage) return;
  const cleanPos: BrowserScrollPosition = {
    x: Math.max(0, Math.round(Number.isFinite(position.x) ? position.x : 0)),
    y: Math.max(0, Math.round(Number.isFinite(position.y) ? position.y : 0)),
  };
  try {
    const entry = getOrLoadScrollEntry(storage);
    // Delete-then-set moves the written keys to the end of Map insertion order, so the oldest
    // keys come first and eviction is O(1) least-recently-written.
    for (const key of [`${browserId}:${url}`, url]) {
      entry.map.delete(key);
      entry.map.set(key, cleanPos);
    }
    while (entry.map.size > BROWSER_SCROLL_LIMIT) {
      const oldest = entry.map.keys().next().value;
      if (oldest === undefined) break;
      entry.map.delete(oldest);
    }
    const debounceMs = options?.debounceMs ?? (isDefaultBrowserStorage(storage) ? BROWSER_SCROLL_DEBOUNCE_MS : 0);
    entry.dirty = true;
    if (debounceMs <= 0) {
      flushBrowserScroll(storage);
      return;
    }
    pendingScrollStorages.add(storage);
    attachScrollListenersOnce();
    if (entry.timer === null) {
      entry.timer = setTimeout(() => {
        entry.timer = null;
        flushBrowserScroll(storage);
      }, debounceMs);
    }
  } catch {
    // Ignore disabled storage and quota failures.
  }
}

export function getBrowserScroll(
  browserId: string,
  url: string,
  storage: Storage | null = historyStorage(),
): BrowserScrollPosition | null {
  if (!url || !storage) return null;
  try {
    const entry = getOrLoadScrollEntry(storage);
    const found = entry.map.get(`${browserId}:${url}`) ?? entry.map.get(url);
    if (found) {
      return { x: found.x, y: found.y };
    }
  } catch {
    // Ignore disabled storage or parse failures.
  }
  return null;
}

export function clearBrowserScroll(storage: Storage | null = historyStorage()): void {
  if (storage) {
    const cached = scrollCaches.get(storage);
    if (cached?.timer !== null && cached?.timer !== undefined) {
      clearTimeout(cached.timer);
    }
    pendingScrollStorages.delete(storage);
    scrollCaches.delete(storage);
  }
  try {
    storage?.removeItem(BROWSER_SCROLL_STORAGE_KEY);
  } catch {
    // Ignore disabled storage failures.
  }
}

export function recordBrowserHistory(
  entry: Omit<BrowserHistoryEntry, "id" | "visitedAt"> & { visitedAt?: number },
  storage: Storage | null = historyStorage(),
): BrowserHistoryEntry[] {
  if (!loadBrowserSettings(storage).rememberBrowsingHistory || !isSupportedHistoryUrl(entry.url)) {
    return loadBrowserHistory(storage);
  }

  const visitedAt = entry.visitedAt ?? Date.now();
  const rawScrollX = typeof entry.scrollX === "number" && Number.isFinite(entry.scrollX)
    ? Math.max(0, Math.round(entry.scrollX))
    : undefined;
  const rawScrollY = typeof entry.scrollY === "number" && Number.isFinite(entry.scrollY)
    ? Math.max(0, Math.round(entry.scrollY))
    : undefined;
  const scrollPosition = entry.scrollPosition && typeof entry.scrollPosition.x === "number" && typeof entry.scrollPosition.y === "number"
    ? {
        x: Math.max(0, Math.round(Number.isFinite(entry.scrollPosition.x) ? entry.scrollPosition.x : 0)),
        y: Math.max(0, Math.round(Number.isFinite(entry.scrollPosition.y) ? entry.scrollPosition.y : 0)),
      }
    : rawScrollX !== undefined || rawScrollY !== undefined
      ? { x: rawScrollX ?? 0, y: rawScrollY ?? 0 }
      : getBrowserScroll(entry.browserId, entry.url, storage) ?? undefined;

  if (scrollPosition) {
    recordBrowserScroll(entry.browserId, entry.url, scrollPosition, storage);
  }

  const nextEntry: BrowserHistoryEntry = {
    id: `${entry.browserId}:${visitedAt}:${entry.url}`,
    browserId: entry.browserId,
    url: entry.url,
    title: entry.title?.trim() || null,
    visitedAt,
    ...(scrollPosition ? { scrollPosition, scrollX: scrollPosition.x, scrollY: scrollPosition.y } : {}),
  };
  const previous = loadBrowserHistory(storage).filter(
    (candidate) => !(candidate.browserId === nextEntry.browserId && candidate.url === nextEntry.url),
  );
  const next = [nextEntry, ...previous].slice(0, BROWSER_HISTORY_LIMIT);
  writeBrowserHistory(next, storage);
  return next;
}

function decodeUriSafe(value: string): string {
  try {
    return decodeURI(value);
  } catch {
    return value;
  }
}

function parsesAsHttpHost(auth: string): boolean {
  try {
    new URL(`http://${auth}`);
    return true;
  } catch {
    return false;
  }
}

function isCompleteTypedHost(auth: string): boolean {
  if (!auth) return false;
  if (/^(?:localhost|127\.0\.0\.1)(?::\d{1,5})?$/i.test(auth)) return parsesAsHttpHost(auth);
  if (/^\d{1,3}(?:\.\d{1,3}){3}(?::\d{1,5})?$/.test(auth)) return parsesAsHttpHost(auth);
  if (/^\[[0-9a-fA-F:.]+\](?::\d{1,5})?$/.test(auth)) return parsesAsHttpHost(auth);
  if (/^[a-zA-Z0-9-]+:\d{1,5}$/.test(auth) && !/^(?:tel|sms|mailto|about|file|ftp):/i.test(auth)) {
    return parsesAsHttpHost(auth);
  }
  if (/^([a-zA-Z0-9-]+\.)+([a-zA-Z]{2,}|xn--[a-zA-Z0-9-]+)(?::\d{1,5})?$/.test(auth)) {
    return parsesAsHttpHost(auth);
  }
  return false;
}

function splitUrlParts(raw: string): { scheme: string | null; auth: string; rest: string } {
  const schemeMatch = raw.match(/^([a-z][a-z0-9+.-]*:\/\/)/i);
  const scheme = schemeMatch ? schemeMatch[1].toLowerCase() : null;
  const body = scheme ? raw.slice(scheme.length) : raw;
  const sepIdx = body.search(/[/?#]/);
  const auth = (sepIdx < 0 ? body : body.slice(0, sepIdx)).toLowerCase();
  const rest = sepIdx < 0 ? "" : body.slice(sepIdx);
  return { scheme, auth, rest };
}

/**
 * Returns true when `query` is a purposeful URL/host prefix for `url` (after stripping scheme and
 * optional `www.`), rather than a loose substring, title, or subsequence hit. Scheme and host are
 * compared case-insensitively while path/query/hash are compared case-sensitively. A complete typed
 * host requires a host boundary and does not preselect deeper pages.
 */
export function isStrongUrlMatch(query: string, url: string): boolean {
  const q = query.trim().normalize("NFC");
  if (!q || /\s/.test(q)) return false;

  const { scheme: qScheme, auth: qAuth, rest: qRest } = splitUrlParts(q);
  if (qScheme !== null && !qAuth && !qRest) return false;
  if (qScheme === null && (qAuth === "www" || qAuth === "www.") && !qRest) return false;

  const completeHost = isCompleteTypedHost(qAuth);
  const candidates = [url.trim().normalize("NFC"), decodeUriSafe(url).trim().normalize("NFC")];
  for (const candidate of candidates) {
    const { scheme: cScheme, auth: cAuth, rest: cRest } = splitUrlParts(candidate);
    if (!cScheme) continue;
    if (qScheme !== null && qScheme !== cScheme) continue;

    const authOptions = qScheme !== null || qAuth.startsWith("www.")
      ? [cAuth]
      : (() => {
        const stripped = cAuth.replace(/^www\./, "");
        return stripped !== cAuth ? [cAuth, stripped] : [cAuth];
      })();

    if (qRest !== "") {
      if (!authOptions.includes(qAuth)) continue;
      if (qRest === "/") {
        if (cRest === "" || cRest === "/") return true;
        continue;
      }
      if (
        cRest.startsWith(qRest)
        || (cRest.startsWith("/") && (qRest.startsWith("?") || qRest.startsWith("#")) && cRest.slice(1).startsWith(qRest))
      ) {
        return true;
      }
    } else if (completeHost) {
      if (authOptions.includes(qAuth) && (cRest === "" || cRest === "/")) return true;
    } else if (authOptions.some((auth) => auth.startsWith(qAuth))) {
      return true;
    }
  }
  return false;
}

/**
 * Computes a fuzzy relevance score for matching an omnibox query against a candidate string.
 * Higher scores reflect closer matches:
 * - 100: exact match
 * - 80: prefix match
 * - 60: word/path boundary prefix match (e.g. "x.html" matching "/tmp/x.html")
 * - 40: substring match
 * - 20: fuzzy subsequence match (characters appear in order)
 * - 0: no match
 */
export function fuzzyMatchScore(query: string, candidate: string): number {
  const q = query.trim().normalize("NFC").toLowerCase();
  const c = candidate.normalize("NFC").toLowerCase();
  if (!q) return 1;
  if (!c) return 0;
  if (c === q) return 100;
  if (c.startsWith(q)) return 80;

  const segments = c.split(/[/.\-_ \t]+/);
  for (const seg of segments) {
    if (seg.startsWith(q)) return 60;
  }

  if (c.includes(q)) return 40;

  let qIdx = 0;
  for (let cIdx = 0; cIdx < c.length && qIdx < q.length; cIdx++) {
    if (c[cIdx] === q[qIdx]) qIdx++;
  }
  if (qIdx === q.length) return 20;

  return 0;
}

/**
 * Filters and ranks history entries using fuzzy matching against title, full URL,
 * and compact URL (scheme stripped). Ties are broken by visit recency.
 */
export function searchBrowserHistory(
  entries: BrowserHistoryEntry[],
  query: string,
  limit = 8,
): BrowserHistoryEntry[] {
  const q = query.trim().normalize("NFC").toLowerCase();
  if (!q) {
    return entries.slice(0, limit);
  }

  const scored: { entry: BrowserHistoryEntry; score: number }[] = [];

  for (const entry of entries) {
    const url = entry.url;
    const decodedUrl = decodeUriSafe(url);
    const compactUrl = url.replace(/^https?:\/\//i, "").replace(/^file:\/\/\/?/i, "");
    const decodedCompactUrl = decodedUrl.replace(/^https?:\/\//i, "").replace(/^file:\/\/\/?/i, "");
    const title = entry.title ?? "";

    const urlScore = Math.max(fuzzyMatchScore(q, url), fuzzyMatchScore(q, decodedUrl));
    const compactScore = Math.max(fuzzyMatchScore(q, compactUrl), fuzzyMatchScore(q, decodedCompactUrl));
    const titleScore = title ? fuzzyMatchScore(q, title) : 0;

    const maxScore = Math.max(urlScore, compactScore, titleScore);
    if (maxScore > 0) {
      scored.push({ entry, score: maxScore });
    }
  }

  scored.sort((a, b) => {
    if (b.score !== a.score) return b.score - a.score;
    return b.entry.visitedAt - a.entry.visitedAt;
  });

  return scored.slice(0, limit).map((s) => s.entry);
}
