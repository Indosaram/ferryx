import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

import {
  clearBrowserHistory,
  fuzzyMatchPrepared,
  isSupportedHistoryUrl,
  loadBrowserHistory,
  normalizeFuzzyText,
  prepareFuzzyQuery,
  type PreparedFuzzyQuery,
} from "./browserHistory";
import { plainBrowserError } from "./browserErrorText";
import { browserTabNavigation } from "./browserTabNavigation";
import { BROWSER_HISTORY_STORAGE_KEY } from "./storageKeys";

/** Host-side bookmarks and history (src-tauri/src/ipc/browser_library.rs). */

export const BOOKMARK_BAR_ROOT = "bar";
export const BOOKMARK_OTHER_ROOT = "other";
export const BROWSER_LIBRARY_CHANGED_EVENT = "browser_library_changed";
/** DOM event a pane listens to for opening its Library (bookmarks/history manager). */
export const BROWSER_LIBRARY_OPEN_EVENT = "ferryx:browser-library-open";

export type BookmarkFolder = { id: string; name: string; parentId: string; position: number; createdAt: number };
export type Bookmark = { id: string; title: string; url: string; parentId: string; position: number; createdAt: number };
export type BookmarkTree = { version: number; folders: BookmarkFolder[]; bookmarks: Bookmark[] };
export type BookmarksView = { tree: BookmarkTree; recovery: "recoveredFromBackup" | "resetCorrupt" | null };
export type HostHistoryEntry = {
  url: string;
  title: string | null;
  visitCount: number;
  lastVisitedAt: number;
  frecency: number;
};
export type BrowserLibraryOpenDetail = { browserId: string; view: "bookmarks" | "history" };

export const EMPTY_BOOKMARK_TREE: BookmarkTree = { version: 1, folders: [], bookmarks: [] };

export function getBookmarks(): Promise<BookmarksView> {
  return invoke<BookmarksView>("cmd_browser_bookmarks_get");
}
export function addBookmark(title: string, url: string, parentId: string = BOOKMARK_BAR_ROOT): Promise<Bookmark> {
  return invoke<Bookmark>("cmd_browser_bookmark_add", { title, url, parentId });
}
export function createBookmarkFolder(name: string, parentId: string = BOOKMARK_BAR_ROOT): Promise<BookmarkFolder> {
  return invoke<BookmarkFolder>("cmd_browser_bookmark_folder_create", { name, parentId });
}
export function updateBookmark(id: string, changes: { title?: string; url?: string }): Promise<BookmarksView> {
  return invoke<BookmarksView>("cmd_browser_bookmark_update", { id, title: changes.title ?? null, url: changes.url ?? null });
}
export function moveBookmark(id: string, parentId: string, index?: number): Promise<BookmarksView> {
  return invoke<BookmarksView>("cmd_browser_bookmark_move", { id, parentId, index: index ?? null });
}
export function deleteBookmark(id: string): Promise<BookmarksView> {
  return invoke<BookmarksView>("cmd_browser_bookmark_delete", { id });
}
export function listHostHistory(query = "", before?: number, limit = 200): Promise<HostHistoryEntry[]> {
  return invoke<HostHistoryEntry[]>("cmd_browser_history_list", { query, before: before ?? null, limit });
}
export function suggestHostHistory(query: string, limit = 8): Promise<HostHistoryEntry[]> {
  return invoke<HostHistoryEntry[]>("cmd_browser_history_suggest", { query, limit });
}
export function deleteHostHistoryUrl(url: string): Promise<boolean> {
  return invoke<boolean>("cmd_browser_history_delete", { url });
}
/** Clears visits in [from, to); no bounds clears everything. */
export function clearHostHistory(from?: number, to?: number): Promise<void> {
  return invoke<void>("cmd_browser_history_clear", { from: from ?? null, to: to ?? null });
}
export function setHostHistoryEnabled(enabled: boolean): Promise<void> {
  return invoke<void>("cmd_browser_history_set_enabled", { enabled });
}
export function fetchSearchSuggestions(engine: string, query: string): Promise<string[]> {
  return invoke<string[]>("cmd_browser_search_suggest", { engine, query });
}

export function onBrowserLibraryChanged(
  listener: (kind: "bookmarks" | "history") => void,
): Promise<UnlistenFn> {
  return listen<{ kind: "bookmarks" | "history" }>(BROWSER_LIBRARY_CHANGED_EVENT, (event) => listener(event.payload.kind));
}

export function openBrowserLibrary(detail: BrowserLibraryOpenDetail): void {
  window.dispatchEvent(new CustomEvent<BrowserLibraryOpenDetail>(BROWSER_LIBRARY_OPEN_EVENT, { detail }));
}

/** Clears every trace of history: the host store and the legacy local copy with scroll positions. */
export async function clearAllBrowserHistory(): Promise<void> {
  clearBrowserHistory();
  // Saved per-tab back/forward stacks are browsing history too.
  browserTabNavigation.clear();
  await clearHostHistory();
}

let migration: Promise<number> | null = null;

/**
 * Moves the old localStorage history (cap 100) into the host store once. The host marks the
 * migration done, so another window or a later launch imports nothing; the local copy is
 * removed only after the host accepted it.
 */
export function migrateLegacyBrowserHistory(storage: Storage | null = safeLocalStorage()): Promise<number> {
  if (migration) return migration;
  const legacy = loadBrowserHistory(storage);
  const hasLegacyKey = Boolean(storage?.getItem(BROWSER_HISTORY_STORAGE_KEY));
  if (!hasLegacyKey) return Promise.resolve(0);
  migration = invoke<{ imported: number; alreadyMigrated: boolean }>("cmd_browser_history_migrate_legacy", {
    visits: legacy.map((entry) => ({ url: entry.url, title: entry.title, visitedAt: entry.visitedAt, visitCount: 1 })),
  }).then((result) => {
    storage?.removeItem(BROWSER_HISTORY_STORAGE_KEY);
    return result.imported;
  }).catch((error: unknown) => {
    migration = null;
    throw error;
  });
  return migration;
}

function safeLocalStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

/** Live bookmark tree; refreshes on `browser_library_changed`. */
export function useBookmarks(): { tree: BookmarkTree; error: string | null; errorDetail: string | null; refresh: () => void } {
  const [tree, setTree] = useState<BookmarkTree>(EMPTY_BOOKMARK_TREE);
  const [error, setError] = useState<string | null>(null);
  const [detail, setDetail] = useState<string | null>(null);
  const mountedRef = useRef(true);
  const requestSeqRef = useRef(0);
  const refresh = useCallback(() => {
    const seq = ++requestSeqRef.current;
    void Promise.resolve()
      .then(() => getBookmarks())
      .then((view) => {
        if (!mountedRef.current || seq !== requestSeqRef.current) return;
        setTree(view?.tree ?? EMPTY_BOOKMARK_TREE);
        setError(view?.recovery ?? null);
        setDetail(null);
      })
      .catch((err: unknown) => {
        if (!mountedRef.current || seq !== requestSeqRef.current) return;
        const plain = plainBrowserError(err);
        setError(plain.text);
        setDetail(plain.detail);
      });
  }, []);
  useEffect(() => {
    mountedRef.current = true;
    let disposed = false;
    let unlisten: UnlistenFn | undefined;
    refresh();
    void Promise.resolve()
      .then(() => onBrowserLibraryChanged((kind) => {
        if (!disposed && kind === "bookmarks") refresh();
      }))
      .then((cleanup) => {
        if (disposed) cleanup?.();
        else unlisten = cleanup;
      })
      .catch(() => undefined);
    return () => {
      mountedRef.current = false;
      disposed = true;
      unlisten?.();
    };
  }, [refresh]);
  return { tree, error, errorDetail: detail, refresh };
}

export function errorCode(err: unknown): string {
  if (err && typeof err === "object" && typeof (err as { code?: unknown }).code === "string") {
    return (err as { code: string }).code;
  }
  return "UNKNOWN_ERROR";
}

export function bookmarkChildren(tree: BookmarkTree, parentId: string): Array<
  { kind: "folder"; item: BookmarkFolder } | { kind: "bookmark"; item: Bookmark }
> {
  return [
    ...tree.folders.filter((f) => f.parentId === parentId).map((item) => ({ kind: "folder" as const, item })),
    ...tree.bookmarks.filter((b) => b.parentId === parentId).map((item) => ({ kind: "bookmark" as const, item })),
  ].sort((a, b) => a.item.position - b.item.position);
}

/** The comparison key for "same page": lowercase scheme/host, no fragment, no trailing slash. */
export function normalizeSuggestionUrl(raw: string): string {
  try {
    const url = new URL(raw.trim());
    url.hash = "";
    const text = url.href;
    return text.endsWith("/") ? text.slice(0, -1) : text;
  } catch {
    return raw.trim().toLowerCase().replace(/#.*$/, "").replace(/\/$/, "");
  }
}

type BookmarkUrlIndex = {
  length: number;
  first: Bookmark | undefined;
  last: Bookmark | undefined;
  byUrl: Map<string, Bookmark>;
  rawUrlByBookmark: WeakMap<Bookmark, string>;
  keyByBookmark: WeakMap<Bookmark, string>;
};

const bookmarkListIndexCache = new WeakMap<readonly Bookmark[], BookmarkUrlIndex>();
const bookmarkTreeIndexCache = new WeakMap<BookmarkTree, { bookmarksRef: readonly Bookmark[]; index: BookmarkUrlIndex }>();

function buildBookmarkUrlIndex(bookmarks: readonly Bookmark[]): BookmarkUrlIndex {
  const byUrl = new Map<string, Bookmark>();
  const rawUrlByBookmark = new WeakMap<Bookmark, string>();
  const keyByBookmark = new WeakMap<Bookmark, string>();
  for (const bookmark of bookmarks) {
    const key = normalizeSuggestionUrl(bookmark.url);
    rawUrlByBookmark.set(bookmark, bookmark.url);
    keyByBookmark.set(bookmark, key);
    if (!byUrl.has(key)) {
      byUrl.set(key, bookmark);
    }
  }
  return {
    length: bookmarks.length,
    first: bookmarks[0],
    last: bookmarks[bookmarks.length - 1],
    byUrl,
    rawUrlByBookmark,
    keyByBookmark,
  };
}

function getBookmarkUrlIndexForList(bookmarks: readonly Bookmark[]): BookmarkUrlIndex {
  const cached = bookmarkListIndexCache.get(bookmarks);
  if (
    cached &&
    cached.length === bookmarks.length &&
    cached.first === bookmarks[0] &&
    cached.last === bookmarks[bookmarks.length - 1]
  ) {
    return cached;
  }
  const index = buildBookmarkUrlIndex(bookmarks);
  bookmarkListIndexCache.set(bookmarks, index);
  return index;
}

function getBookmarkUrlIndexForTree(tree: BookmarkTree): BookmarkUrlIndex {
  const cached = bookmarkTreeIndexCache.get(tree);
  if (
    cached &&
    cached.bookmarksRef === tree.bookmarks &&
    cached.index.length === tree.bookmarks.length &&
    cached.index.first === tree.bookmarks[0] &&
    cached.index.last === tree.bookmarks[tree.bookmarks.length - 1]
  ) {
    return cached.index;
  }
  const index = getBookmarkUrlIndexForList(tree.bookmarks);
  bookmarkTreeIndexCache.set(tree, { bookmarksRef: tree.bookmarks, index });
  return index;
}

export function findBookmarkByUrl(tree: BookmarkTree, url: string): Bookmark | null {
  const key = normalizeSuggestionUrl(url);
  const index = getBookmarkUrlIndexForTree(tree);
  const hit = index.byUrl.get(key);
  if (hit) {
    // Guard against in-place `bookmark.url` mutation on an existing array element.
    if (index.rawUrlByBookmark.get(hit) === hit.url) return hit;
    const rebuilt = buildBookmarkUrlIndex(tree.bookmarks);
    bookmarkListIndexCache.set(tree.bookmarks, rebuilt);
    bookmarkTreeIndexCache.set(tree, { bookmarksRef: tree.bookmarks, index: rebuilt });
    return rebuilt.byUrl.get(key) ?? null;
  }
  return null;
}

export type OmniboxSuggestion = {
  id: string;
  kind: "history" | "bookmark" | "tab" | "search";
  url: string;
  title: string | null;
  /** Open-tab suggestions switch to that tab instead of navigating. */
  browserId?: string;
  /** For search suggestions: the query text. */
  query?: string;
  bookmarked: boolean;
  score: number;
};

export type OmniboxSources = {
  history: HostHistoryEntry[];
  bookmarks: Bookmark[];
  tabs: Array<{ browserId: string; url: string; title: string | null }>;
  searchSuggestions: string[];
  currentBrowserId?: string;
};

type PreparedOmniboxItem = {
  url: string;
  title: string | null;
  supported: boolean;
  normalizedUrl: string | null;
  urlNorm: string;
  compactNorm: string;
  titleNorm: string;
};

const preparedOmniboxCache = new WeakMap<object, PreparedOmniboxItem>();

function getPreparedOmniboxItem(item: object, url: string, title: string | null): PreparedOmniboxItem {
  const cached = preparedOmniboxCache.get(item);
  if (cached && cached.url === url && cached.title === title) return cached;
  const compact = url.replace(/^https?:\/\/(www\.)?/i, "").replace(/^file:\/\/\/?/i, "");
  const prepared: PreparedOmniboxItem = {
    url,
    title,
    supported: isSupportedHistoryUrl(url),
    normalizedUrl: null,
    urlNorm: normalizeFuzzyText(url),
    compactNorm: normalizeFuzzyText(compact),
    titleNorm: title ? normalizeFuzzyText(title) : "",
  };
  preparedOmniboxCache.set(item, prepared);
  return prepared;
}

function getOmniboxNormalizedUrl(prepared: PreparedOmniboxItem): string {
  if (prepared.normalizedUrl === null) {
    prepared.normalizedUrl = normalizeSuggestionUrl(prepared.url);
  }
  return prepared.normalizedUrl;
}

function matchScorePrepared(preparedQuery: PreparedFuzzyQuery, item: PreparedOmniboxItem): number {
  if (!preparedQuery.q) return 1;
  return Math.max(
    fuzzyMatchPrepared(preparedQuery, item.urlNorm),
    fuzzyMatchPrepared(preparedQuery, item.compactNorm),
    item.titleNorm ? fuzzyMatchPrepared(preparedQuery, item.titleNorm) : 0,
  );
}

/**
 * Merges the omnibox sources into one ranked list with one row per page (normalized URL). Match
 * quality decides first; then bookmarks, open tabs and frecency add weight. Search-engine
 * suggestions trail the local results.
 */
export function rankOmniboxSuggestions(query: string, sources: OmniboxSources, limit = 8): OmniboxSuggestion[] {
  const trimmedQuery = query.trim();
  const preparedQuery = prepareFuzzyQuery(trimmedQuery);
  const byUrl = new Map<string, OmniboxSuggestion>();
  const bookmarkIndex = getBookmarkUrlIndexForList(sources.bookmarks);
  const bookmarkedUrls = bookmarkIndex.byUrl;
  let cutoffScore = -Infinity;
  const compactTopK = () => {
    if (limit <= 0 || byUrl.size <= limit) return;
    const sorted = [...byUrl.entries()].sort((a, b) => b[1].score - a[1].score);
    byUrl.clear();
    for (let i = 0; i < limit; i += 1) {
      byUrl.set(sorted[i][0], sorted[i][1]);
    }
    cutoffScore = sorted[limit - 1][1].score;
  };
  const put = (candidate: Omit<OmniboxSuggestion, "id" | "bookmarked">, key: string) => {
    const bookmarked = bookmarkedUrls.has(key);
    const existing = byUrl.get(key);
    if (!existing) {
      byUrl.set(key, { ...candidate, id: `${candidate.kind}:${key}`, bookmarked });
      if (limit > 0 && byUrl.size >= limit * 4) {
        compactTopK();
      }
      return;
    }
    // Keep one row; an open tab wins the action (switch), and the best title and score stay.
    const kind = existing.kind === "tab" || candidate.kind !== "tab" ? existing.kind : "tab";
    byUrl.set(key, {
      ...existing,
      kind,
      browserId: kind === "tab" ? existing.browserId ?? candidate.browserId : undefined,
      id: `${kind}:${key}`,
      title: existing.title || candidate.title,
      score: Math.max(existing.score, candidate.score) + 5,
    });
  };
  for (const entry of sources.history) {
    const prepared = getPreparedOmniboxItem(entry, entry.url, entry.title);
    if (!prepared.supported) continue;
    const match = matchScorePrepared(preparedQuery, prepared);
    if (match <= 0) continue;
    put({ kind: "history", url: entry.url, title: entry.title, score: match * 10 + Math.log10(1 + Math.max(0, entry.frecency)) * 10 }, getOmniboxNormalizedUrl(prepared));
  }
  if (trimmedQuery) {
    if (limit > 0 && byUrl.size >= limit) compactTopK();
    for (const mark of sources.bookmarks) {
      const prepared = getPreparedOmniboxItem(mark, mark.url, mark.title);
      if (!prepared.supported) continue;
      const match = matchScorePrepared(preparedQuery, prepared);
      if (match <= 0) continue;
      const score = match * 10 + 25;
      const key = bookmarkIndex.keyByBookmark.get(mark) ?? getOmniboxNormalizedUrl(prepared);
      // Skip bookmarks that cannot enter top-`limit` even with a later +5 tab merge bonus.
      if (cutoffScore !== -Infinity && score + 5 <= cutoffScore && !byUrl.has(key)) continue;
      put({ kind: "bookmark", url: mark.url, title: mark.title, score }, key);
    }
    if (limit > 0 && byUrl.size >= limit) compactTopK();
    for (const tab of sources.tabs) {
      if (tab.browserId === sources.currentBrowserId) continue;
      const prepared = getPreparedOmniboxItem(tab, tab.url, tab.title);
      if (!prepared.supported) continue;
      const match = matchScorePrepared(preparedQuery, prepared);
      if (match <= 0) continue;
      const score = match * 10 + 15;
      const key = getOmniboxNormalizedUrl(prepared);
      if (cutoffScore !== -Infinity && score <= cutoffScore && !byUrl.has(key)) continue;
      put({ kind: "tab", browserId: tab.browserId, url: tab.url, title: tab.title, score }, key);
    }
  }
  const local = [...byUrl.values()].sort((a, b) => b.score - a.score);
  const seenSuggestions = new Set<string>([trimmedQuery.toLowerCase()]);
  const uniqueSuggestions: string[] = [];
  for (const raw of sources.searchSuggestions) {
    const trimmed = raw.trim();
    const key = trimmed.toLowerCase();
    if (!trimmed || seenSuggestions.has(key)) continue;
    seenSuggestions.add(key);
    uniqueSuggestions.push(trimmed);
    if (uniqueSuggestions.length >= 4) break;
  }
  const remote: OmniboxSuggestion[] = uniqueSuggestions.map((text, index) => ({
    id: `search:${text.toLowerCase()}`,
    kind: "search",
    url: "",
    title: text,
    query: text,
    bookmarked: false,
    score: -index,
  }));
  const localSlots = Math.max(0, limit - Math.min(remote.length, trimmedQuery ? 3 : 0));
  return [...local.slice(0, localSlots), ...remote].slice(0, limit);
}
