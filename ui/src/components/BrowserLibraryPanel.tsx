import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Folder, FolderPlus, Globe, Pencil, Trash2, X } from "lucide-react";

import {
  BROWSER_LIBRARY_OPEN_EVENT,
  BOOKMARK_BAR_ROOT,
  BOOKMARK_OTHER_ROOT,
  bookmarkChildren,
  clearHostHistory,
  createBookmarkFolder,
  deleteBookmark,
  deleteHostHistoryUrl,
  errorCode,
  listHostHistory,
  moveBookmark,
  onBrowserLibraryChanged,
  updateBookmark,
  useBookmarks,
  type BookmarkTree,
  type HostHistoryEntry,
} from "../lib/browserLibrary";
import { browserErrorText } from "../lib/browserErrorText";
import { BrowserDownloadRow } from "./BrowserDownloadRow";
import { useBrowserDownloadActions, useBrowserDownloads } from "./BrowserDownloadsShelf";

export type BrowserLibraryView = "bookmarks" | "history" | "downloads";
const LIBRARY_VIEWS: readonly BrowserLibraryView[] = ["bookmarks", "history", "downloads"];

/** The library-open event's detail, with the downloads view this panel adds. */
export type BrowserLibraryOpenRequest = { browserId: string; view: BrowserLibraryView };

/** Opens a browser pane's library on `view`, including Downloads. */
export function openBrowserLibraryView(detail: BrowserLibraryOpenRequest): void {
  window.dispatchEvent(new CustomEvent<BrowserLibraryOpenRequest>(BROWSER_LIBRARY_OPEN_EVENT, { detail }));
}

interface BrowserLibraryPanelProps {
  view: BrowserLibraryView;
  onViewChange: (view: BrowserLibraryView) => void;
  onOpen: (url: string) => void;
  onClose: () => void;
  /** Injectable clock for the clear-range presets. */
  now?: () => number;
}

const HOUR = 3_600_000;
const DAY = 24 * HOUR;
const HISTORY_PAGE = 100;
const HISTORY_SEARCH_DEBOUNCE_MS = 150;
const LIBRARY_ROW_HEIGHT = 32;
const LIBRARY_WINDOW_THRESHOLD = 40;
const LIBRARY_WINDOW_OVERSCAN = 8;
const LIBRARY_DEFAULT_VIEWPORT_HEIGHT = 480;
const INLINE_MOVE_OPTIONS_FOLDER_LIMIT = 16;

const HISTORY_DATE_FORMAT = (() => {
  try {
    return new Intl.DateTimeFormat(undefined, { dateStyle: "short", timeStyle: "medium" });
  } catch {
    return null;
  }
})();

function formatHistoryTimestamp(ms: number): string {
  if (HISTORY_DATE_FORMAT) {
    try {
      return HISTORY_DATE_FORMAT.format(ms);
    } catch {
      // Fall through to Date.toLocaleString for out-of-range timestamps.
    }
  }
  return new Date(ms).toLocaleString();
}

function computeWindowRange(total: number, scrollTop: number, viewportHeight: number): { start: number; end: number } {
  if (total <= LIBRARY_WINDOW_THRESHOLD) {
    return { start: 0, end: total };
  }
  const effectiveHeight = viewportHeight > 0 ? viewportHeight : LIBRARY_DEFAULT_VIEWPORT_HEIGHT;
  const start = Math.max(0, Math.floor(scrollTop / LIBRARY_ROW_HEIGHT) - LIBRARY_WINDOW_OVERSCAN);
  const visibleCount = Math.ceil(effectiveHeight / LIBRARY_ROW_HEIGHT) + LIBRARY_WINDOW_OVERSCAN * 2;
  const end = Math.min(total, start + visibleCount);
  return { start, end };
}

/** Bookmarks manager, full history and downloads, shown in place of the page inside a browser pane. */
export function BrowserLibraryPanel({ view, onViewChange, onOpen, onClose, now = Date.now }: BrowserLibraryPanelProps) {
  return (
    <div className="absolute inset-0 z-20 flex flex-col bg-background text-xs" data-testid="browser-library">
      <div className="flex items-center gap-1 border-b border-border px-3 py-1.5">
        <div role="tablist" aria-label="Library" className="flex gap-1">
          {LIBRARY_VIEWS.map((candidate) => (
            <button
              key={candidate}
              type="button"
              role="tab"
              aria-selected={view === candidate}
              onClick={() => onViewChange(candidate)}
              className={`rounded px-2 py-1 capitalize ${view === candidate ? "bg-accent" : "hover:bg-accent/60"}`}
            >
              {candidate}
            </button>
          ))}
        </div>
        <button type="button" aria-label="Close library" onClick={onClose} className="ml-auto rounded p-1 hover:bg-accent">
          <X className="size-3.5" />
        </button>
      </div>
      {view === "bookmarks" ? (
        <BookmarksManager onOpen={onOpen} />
      ) : view === "downloads" ? (
        <DownloadsPage />
      ) : (
        <HistoryPage onOpen={onOpen} now={now} />
      )}
    </div>
  );
}

/** Every download the registry still holds, live from `browser_download_updated`. */
function DownloadsPage() {
  const { downloads, loadErrorCode, loading } = useBrowserDownloads();
  const { missingFileIds, actionErrors, handleCancel, handlePause, handleOpen, handleReveal } =
    useBrowserDownloadActions();
  const sorted = useMemo(() => [...downloads].sort((a, b) => b.createdAtMs - a.createdAtMs), [downloads]);
  return (
    <div className="flex min-h-0 flex-1 flex-col gap-1.5 overflow-y-auto p-3" data-testid="browser-library-downloads">
      {loadErrorCode ? (
        <div className="rounded border border-destructive/40 bg-destructive/10 px-2.5 py-1.5 text-[11px] text-destructive">
          Could not read the download list. {browserErrorText(loadErrorCode)}
        </div>
      ) : null}
      {sorted.length === 0 && !loading && !loadErrorCode ? (
        <div className="py-6 text-center text-muted-foreground">No downloads yet.</div>
      ) : null}
      <div role="list" aria-label="Downloads" className="flex flex-col gap-1.5">
        {sorted.map((record) => (
          <div role="listitem" key={record.id}>
            <BrowserDownloadRow
              record={record}
              missing={missingFileIds.has(record.id)}
              actionError={actionErrors[record.id]}
              onCancel={(id) => void handleCancel(id)}
              onPause={(id, pause) => void handlePause(id, pause)}
              onOpen={(item) => void handleOpen(item)}
              onReveal={(item) => void handleReveal(item)}
            />
          </div>
        ))}
      </div>
    </div>
  );
}

function folderOptions(tree: BookmarkTree): Array<{ id: string; label: string }> {
  const byParent = new Map<string, BookmarkTree["folders"]>();
  for (const folder of tree.folders) {
    const bucket = byParent.get(folder.parentId);
    if (bucket) bucket.push(folder);
    else byParent.set(folder.parentId, [folder]);
  }
  for (const bucket of byParent.values()) {
    bucket.sort((a, b) => a.position - b.position);
  }
  const out: Array<{ id: string; label: string }> = [];
  const walk = (parentId: string, depth: number) => {
    const children = byParent.get(parentId);
    if (!children) return;
    const prefix = "  ".repeat(depth);
    for (const folder of children) {
      out.push({ id: folder.id, label: `${prefix}${folder.name}` });
      walk(folder.id, depth + 1);
    }
  };
  out.push({ id: BOOKMARK_BAR_ROOT, label: "Bookmarks bar" });
  walk(BOOKMARK_BAR_ROOT, 1);
  out.push({ id: BOOKMARK_OTHER_ROOT, label: "Other bookmarks" });
  walk(BOOKMARK_OTHER_ROOT, 1);
  return out;
}

function BookmarksManager({ onOpen }: { onOpen: (url: string) => void }) {
  const { tree, error: loadError } = useBookmarks();
  const [folderId, setFolderId] = useState(BOOKMARK_BAR_ROOT);
  const [query, setQuery] = useState("");
  const [editing, setEditing] = useState<{ id: string; title: string; url: string | null } | null>(null);
  const [activeMoveId, setActiveMoveId] = useState<string | null>(null);
  const [newFolderName, setNewFolderName] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const listRef = useRef<HTMLUListElement | null>(null);
  const [scrollTop, setScrollTop] = useState(0);
  const [viewportHeight, setViewportHeight] = useState(LIBRARY_DEFAULT_VIEWPORT_HEIGHT);
  const folders = useMemo(() => folderOptions(tree), [tree]);
  const inlineMoveOptions = folders.length <= INLINE_MOVE_OPTIONS_FOLDER_LIMIT;

  const run = (action: () => Promise<unknown>, label: string) => {
    void action().then(() => setError(null)).catch((err: unknown) => setError(`${label} failed: ${errorCode(err)}`));
  };

  // Inline editor instead of window.prompt, which WKWebView (wry) answers with null.
  const submitNewFolder = () => {
    const name = newFolderName?.trim();
    if (!name) return;
    setNewFolderName(null);
    run(() => createBookmarkFolder(name, folderId), "New folder");
  };

  const terms = useMemo(
    () => query.trim().toLowerCase().split(/\s+/).filter(Boolean),
    [query],
  );
  const rows = useMemo(
    () =>
      terms.length > 0
        ? tree.bookmarks
          .filter((b) => {
            const haystack = `${b.title} ${b.url}`.toLowerCase();
            return terms.every((term) => haystack.includes(term));
          })
          .map((item) => ({ kind: "bookmark" as const, item }))
        : bookmarkChildren(tree, folderId),
    [folderId, terms, tree],
  );

  const breadcrumb = useMemo(() => {
    const folderById = new Map(tree.folders.map((f) => [f.id, f]));
    const crumbs: Array<{ id: string; name: string }> = [];
    let cursor: string | undefined = folderId;
    const seen = new Set<string>();
    while (cursor && !seen.has(cursor)) {
      seen.add(cursor);
      const folder = folderById.get(cursor);
      if (!folder) {
        crumbs.unshift({ id: cursor, name: cursor === BOOKMARK_OTHER_ROOT ? "Other bookmarks" : "Bookmarks bar" });
        break;
      }
      crumbs.unshift({ id: folder.id, name: folder.name });
      cursor = folder.parentId;
    }
    return crumbs;
  }, [folderId, tree.folders]);

  useEffect(() => {
    setScrollTop(0);
    if (listRef.current) listRef.current.scrollTop = 0;
  }, [folderId, query]);

  const { start: windowStart, end: windowEnd } = computeWindowRange(rows.length, scrollTop, viewportHeight);
  const visibleRows = rows.length > LIBRARY_WINDOW_THRESHOLD ? rows.slice(windowStart, windowEnd) : rows;
  const topSpacerHeight = rows.length > LIBRARY_WINDOW_THRESHOLD ? windowStart * LIBRARY_ROW_HEIGHT : 0;
  const bottomSpacerHeight = rows.length > LIBRARY_WINDOW_THRESHOLD ? (rows.length - windowEnd) * LIBRARY_ROW_HEIGHT : 0;

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="flex flex-wrap items-center gap-2 border-b border-border px-3 py-1.5">
        <input
          aria-label="Search bookmarks"
          placeholder="Search bookmarks"
          value={query}
          onChange={(event) => setQuery(event.target.value)}
          className="h-7 min-w-40 flex-1 rounded border border-border bg-background px-2 outline-none focus:border-ring"
        />
        <select aria-label="Folder" value={folderId} onChange={(event) => setFolderId(event.target.value)} className="h-7 rounded border border-border bg-background px-1">
          {folders.map((folder) => <option key={folder.id} value={folder.id}>{folder.label}</option>)}
        </select>
        {newFolderName === null ? (
          <button
            type="button"
            onClick={() => setNewFolderName("")}
            className="flex items-center gap-1 rounded border border-border px-2 py-1 hover:bg-accent"
          >
            <FolderPlus className="size-3.5" /> New folder
          </button>
        ) : (
          <>
            <input
              aria-label="New folder name"
              placeholder="Folder name"
              autoFocus
              value={newFolderName}
              onChange={(event) => setNewFolderName(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Enter") {
                  event.preventDefault();
                  submitNewFolder();
                } else if (event.key === "Escape") {
                  event.preventDefault();
                  setNewFolderName(null);
                }
              }}
              className="h-7 min-w-32 rounded border border-border bg-background px-2 outline-none focus:border-ring"
            />
            <button type="button" onClick={submitNewFolder} className="rounded border border-border px-2 py-1 hover:bg-accent">Create</button>
            <button type="button" onClick={() => setNewFolderName(null)} className="rounded border border-border px-2 py-1 hover:bg-accent">Cancel</button>
          </>
        )}
      </div>
      {!terms.length ? (
        <nav aria-label="Folder path" className="flex gap-1 px-3 py-1 text-[11px] text-muted-foreground">
          {breadcrumb.map((crumb, index) => (
            <button key={crumb.id} type="button" onClick={() => setFolderId(crumb.id)} className="hover:text-foreground">
              {index > 0 ? "/ " : ""}{crumb.name}
            </button>
          ))}
        </nav>
      ) : null}
      {error || loadError ? <div role="alert" className="px-3 py-1 text-[11px] text-destructive">{error ?? `Bookmarks: ${loadError}`}</div> : null}
      <ul
        ref={listRef}
        aria-label="Bookmarks"
        onScroll={(event) => {
          const el = event.currentTarget;
          if (el.clientHeight > 0 && el.clientHeight !== viewportHeight) {
            setViewportHeight(el.clientHeight);
          }
          setScrollTop(el.scrollTop);
        }}
        className="min-h-0 flex-1 overflow-y-auto px-2 py-1"
      >
        {rows.length === 0 ? <li className="px-2 py-4 text-center text-muted-foreground">No bookmarks here.</li> : null}
        {topSpacerHeight > 0 ? <li aria-hidden="true" style={{ height: topSpacerHeight }} /> : null}
        {visibleRows.map((row) => {
          const isFolder = row.kind === "folder";
          const id = row.item.id;
          const title = isFolder ? row.item.name : row.item.title;
          const url = row.kind === "bookmark" ? row.item.url : null;
          if (editing?.id === id) {
            return (
              <li key={id} className="flex items-center gap-1 rounded px-2 py-1">
                <input aria-label="Bookmark name" value={editing.title} onChange={(event) => setEditing({ ...editing, title: event.target.value })} className="h-7 flex-1 rounded border border-border bg-background px-2" />
                {editing.url !== null ? (
                  <input aria-label="Bookmark URL" value={editing.url} onChange={(event) => setEditing({ ...editing, url: event.target.value })} className="h-7 flex-1 rounded border border-border bg-background px-2 font-mono" />
                ) : null}
                <button type="button" onClick={() => { const edit = editing; setEditing(null); run(() => updateBookmark(edit.id, { title: edit.title, url: edit.url ?? undefined }), "Save"); }} className="rounded border border-border px-2 py-1 hover:bg-accent">Save</button>
                <button type="button" onClick={() => setEditing(null)} className="rounded px-2 py-1 hover:bg-accent">Cancel</button>
              </li>
            );
          }
          const populateMoveOptions = inlineMoveOptions || activeMoveId === id;
          return (
            <li key={id} className="group flex items-center gap-2 rounded px-2 py-1 hover:bg-accent/60">
              {isFolder ? <Folder className="size-3.5 shrink-0 text-muted-foreground" /> : <Globe className="size-3.5 shrink-0 text-muted-foreground" />}
              <button type="button" onClick={() => (isFolder ? setFolderId(id) : url && onOpen(url))} className="min-w-0 flex-1 truncate text-left">
                {title}
                {url ? <span className="ml-2 font-mono text-[10px] text-muted-foreground">{url}</span> : null}
              </button>
              <select
                aria-label={`Move ${title}`}
                value=""
                onFocus={() => setActiveMoveId(id)}
                onMouseDown={() => setActiveMoveId(id)}
                onBlur={() => setActiveMoveId((current) => (current === id ? null : current))}
                onChange={(event) => {
                  const target = event.target.value;
                  setActiveMoveId(null);
                  if (target) run(() => moveBookmark(id, target), "Move");
                }}
                className="h-6 w-24 rounded border border-border bg-background text-[10px]"
              >
                <option value="">Move to…</option>
                {populateMoveOptions
                  ? folders.map((folder) => (folder.id !== id ? <option key={folder.id} value={folder.id}>{folder.label}</option> : null))
                  : null}
              </select>
              <button type="button" aria-label={`Edit ${title}`} onClick={() => setEditing({ id, title, url })} className="rounded p-1 hover:bg-accent"><Pencil className="size-3" /></button>
              <button type="button" aria-label={`Delete ${title}`} onClick={() => run(() => deleteBookmark(id), "Delete")} className="rounded p-1 hover:bg-accent"><Trash2 className="size-3" /></button>
            </li>
          );
        })}
        {bottomSpacerHeight > 0 ? <li aria-hidden="true" style={{ height: bottomSpacerHeight }} /> : null}
      </ul>
    </div>
  );
}

const CLEAR_RANGES: Array<{ id: string; label: string; span: number | null }> = [
  { id: "hour", label: "Last hour", span: HOUR },
  { id: "day", label: "Last 24 hours", span: DAY },
  { id: "week", label: "Last 7 days", span: 7 * DAY },
  { id: "all", label: "All time", span: null },
];

function HistoryPage({ onOpen, now }: { onOpen: (url: string) => void; now: () => number }) {
  const [query, setQuery] = useState("");
  const [debouncedQuery, setDebouncedQuery] = useState("");
  const [entries, setEntries] = useState<HostHistoryEntry[]>([]);
  // Until the first answer for the current query arrives the list is unknown, not empty.
  const [loaded, setLoaded] = useState(false);
  const [hasMore, setHasMore] = useState(false);
  const [range, setRange] = useState("hour");
  const [error, setError] = useState<string | null>(null);
  const listRef = useRef<HTMLUListElement | null>(null);
  const [scrollTop, setScrollTop] = useState(0);
  const [viewportHeight, setViewportHeight] = useState(LIBRARY_DEFAULT_VIEWPORT_HEIGHT);
  // Loads overlap (mount, a history change, search, paging) and their answers can arrive out of
  // order; only the latest request may set the list, so an older (empty) snapshot never
  // overwrites a newer one.
  const requestSeqRef = useRef(0);

  useEffect(() => {
    if (query === debouncedQuery) return;
    const timer = window.setTimeout(() => {
      setDebouncedQuery(query);
    }, HISTORY_SEARCH_DEBOUNCE_MS);
    return () => window.clearTimeout(timer);
  }, [debouncedQuery, query]);

  const load = useCallback((before?: number) => {
    const seq = ++requestSeqRef.current;
    void Promise.resolve()
      .then(() => listHostHistory(debouncedQuery, before, HISTORY_PAGE))
      .then((page) => {
        if (seq !== requestSeqRef.current) return;
        const rows = page ?? [];
        setEntries((current) => (before === undefined ? rows : [...current, ...rows]));
        setHasMore(rows.length === HISTORY_PAGE);
        setLoaded(true);
        setError(null);
      })
      .catch((err: unknown) => {
        if (seq !== requestSeqRef.current) return;
        setLoaded(true);
        setError(`History failed: ${errorCode(err)}`);
      });
  }, [debouncedQuery]);

  const loadRef = useRef(load);
  loadRef.current = load;

  useEffect(() => {
    setScrollTop(0);
    if (listRef.current) listRef.current.scrollTop = 0;
    load();
  }, [load]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void Promise.resolve()
      .then(() => onBrowserLibraryChanged((kind) => { if (kind === "history") loadRef.current(); }))
      .then((cleanup) => {
        if (disposed) {
          cleanup?.();
          return;
        }
        unlisten = cleanup;
        // A visit recorded between the first query and this subscription sent its change
        // event to nobody; query again now that changes are heard.
        loadRef.current();
      })
      .catch(() => undefined);
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  const clearRange = () => {
    const preset = CLEAR_RANGES.find((candidate) => candidate.id === range);
    if (!preset) return;
    const end = now();
    const task = preset.span === null ? clearHostHistory() : clearHostHistory(end - preset.span, end + 1);
    void task.then(() => load()).catch((err: unknown) => setError(`Clear failed: ${errorCode(err)}`));
  };

  const { start: windowStart, end: windowEnd } = computeWindowRange(entries.length, scrollTop, viewportHeight);
  const visibleEntries = entries.length > LIBRARY_WINDOW_THRESHOLD ? entries.slice(windowStart, windowEnd) : entries;
  const topSpacerHeight = entries.length > LIBRARY_WINDOW_THRESHOLD ? windowStart * LIBRARY_ROW_HEIGHT : 0;
  const bottomSpacerHeight = entries.length > LIBRARY_WINDOW_THRESHOLD ? (entries.length - windowEnd) * LIBRARY_ROW_HEIGHT : 0;

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="flex flex-wrap items-center gap-2 border-b border-border px-3 py-1.5">
        <input
          aria-label="Search history"
          placeholder="Search history"
          value={query}
          onChange={(event) => setQuery(event.target.value)}
          className="h-7 min-w-40 flex-1 rounded border border-border bg-background px-2 outline-none focus:border-ring"
        />
        <select aria-label="Clear range" value={range} onChange={(event) => setRange(event.target.value)} className="h-7 rounded border border-border bg-background px-1">
          {CLEAR_RANGES.map((candidate) => <option key={candidate.id} value={candidate.id}>{candidate.label}</option>)}
        </select>
        <button type="button" onClick={clearRange} className="rounded border border-border px-2 py-1 hover:bg-accent">Clear browsing data</button>
      </div>
      {error ? <div role="alert" className="px-3 py-1 text-[11px] text-destructive">{error}</div> : null}
      <ul
        ref={listRef}
        aria-label="History"
        onScroll={(event) => {
          const el = event.currentTarget;
          if (el.clientHeight > 0 && el.clientHeight !== viewportHeight) {
            setViewportHeight(el.clientHeight);
          }
          setScrollTop(el.scrollTop);
        }}
        className="min-h-0 flex-1 overflow-y-auto px-2 py-1"
      >
        {loaded && entries.length === 0 ? <li className="px-2 py-4 text-center text-muted-foreground">No browsing history.</li> : null}
        {topSpacerHeight > 0 ? <li aria-hidden="true" style={{ height: topSpacerHeight }} /> : null}
        {visibleEntries.map((entry) => (
          <li key={entry.url} className="flex items-center gap-2 rounded px-2 py-1 hover:bg-accent/60">
            <span className="w-28 shrink-0 font-mono text-[10px] text-muted-foreground">{formatHistoryTimestamp(entry.lastVisitedAt)}</span>
            <button type="button" onClick={() => onOpen(entry.url)} className="min-w-0 flex-1 truncate text-left">
              {entry.title || entry.url}
              <span className="ml-2 font-mono text-[10px] text-muted-foreground">{entry.url}</span>
            </button>
            <button
              type="button"
              aria-label={`Remove ${entry.title || entry.url} from history`}
              onClick={() => void deleteHostHistoryUrl(entry.url).then(() => load()).catch((err: unknown) => setError(`Remove failed: ${errorCode(err)}`))}
              className="rounded p-1 hover:bg-accent"
            >
              <Trash2 className="size-3" />
            </button>
          </li>
        ))}
        {bottomSpacerHeight > 0 ? <li aria-hidden="true" style={{ height: bottomSpacerHeight }} /> : null}
        {hasMore ? (
          <li className="py-2 text-center">
            <button type="button" onClick={() => load(entries[entries.length - 1]?.lastVisitedAt)} className="rounded border border-border px-2 py-1 hover:bg-accent">Load more</button>
          </li>
        ) : null}
      </ul>
    </div>
  );
}
