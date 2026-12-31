import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useVirtualizer } from "@tanstack/react-virtual";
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
  listHostHistory,
  moveBookmark,
  onBrowserLibraryChanged,
  updateBookmark,
  useBookmarks,
  type BookmarkTree,
  type HostHistoryEntry,
} from "../lib/browserLibrary";
import { browserErrorText, plainBrowserError } from "../lib/browserErrorText";
import type { PlainError } from "../lib/userFacingError";
import { tr } from "../mail/app/i18n/language";
import { BrowserDownloadRow } from "./BrowserDownloadRow";
import { useBrowserDownloadActions, useBrowserDownloads } from "./BrowserDownloadsShelf";
import { ErrorNote } from "./ui/ErrorNote";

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
const VIRTUALIZE_THRESHOLD = 60;
const LAZY_FOLDER_PICKER_THRESHOLD = 40;
const BOOKMARK_ROW_HEIGHT = 32;
const DOWNLOAD_ROW_HEIGHT = 56;
const VIRTUAL_FALLBACK_LIMIT = 40;

const HISTORY_DATE_FORMAT = (() => {
  try {
    return new Intl.DateTimeFormat("en-US", { dateStyle: "short", timeStyle: "medium" });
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
  return new Date(ms).toLocaleString("en-US");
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
  const { downloads, loadError, loading } = useBrowserDownloads();
  const { missingFileIds, actionErrors, handleCancel, handlePause, handleOpen, handleReveal } =
    useBrowserDownloadActions();
  const sorted = useMemo(() => [...downloads].sort((a, b) => b.createdAtMs - a.createdAtMs), [downloads]);
  const scrollRef = useRef<HTMLDivElement>(null);
  const virtualize = sorted.length > VIRTUALIZE_THRESHOLD;
  const virtualizer = useVirtualizer({
    count: sorted.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => DOWNLOAD_ROW_HEIGHT,
    overscan: 8,
    enabled: virtualize,
  });
  const virtualItems = virtualize ? virtualizer.getVirtualItems() : [];
  const useFallbackWindow = virtualize && virtualItems.length === 0;

  const renderRow = (record: (typeof sorted)[number]) => (
    <BrowserDownloadRow
      record={record}
      missing={missingFileIds.has(record.id)}
      actionError={actionErrors[record.id]}
      onCancel={(id) => void handleCancel(id)}
      onPause={(id, pause) => void handlePause(id, pause)}
      onOpen={(item) => void handleOpen(item)}
      onReveal={(item) => void handleReveal(item)}
    />
  );

  return (
    <div ref={scrollRef} className="flex min-h-0 flex-1 flex-col gap-1.5 overflow-y-auto p-3" data-testid="browser-library-downloads">
      {loadError ? (
        <ErrorNote
          error={loadError}
          className="rounded border border-destructive/40 bg-destructive/10 px-2.5 py-1.5 text-[11px]"
        />
      ) : null}
      {sorted.length === 0 && !loading && !loadError ? (
        <div className="py-6 text-center text-muted-foreground">No downloads yet.</div>
      ) : null}
      {virtualize && !useFallbackWindow ? (
        <div
          role="list"
          aria-label="Downloads"
          className="relative w-full"
          style={{ height: `${virtualizer.getTotalSize()}px` }}
        >
          {virtualItems.map((virtualItem) => {
            const record = sorted[virtualItem.index];
            return (
              <div
                role="listitem"
                key={record.id}
                data-index={virtualItem.index}
                ref={virtualizer.measureElement}
                className="absolute left-0 top-0 w-full pb-1.5"
                style={{ transform: `translateY(${virtualItem.start}px)` }}
              >
                {renderRow(record)}
              </div>
            );
          })}
        </div>
      ) : (
        <div role="list" aria-label="Downloads" className="flex flex-col gap-1.5">
          {(useFallbackWindow ? sorted.slice(0, VIRTUAL_FALLBACK_LIMIT) : sorted).map((record) => (
            <div role="listitem" key={record.id}>
              {renderRow(record)}
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

/** O(F) Map-indexed DFS flatten of bookmark folders for picker dropdowns. */
export function folderOptions(tree: BookmarkTree): Array<{ id: string; label: string }> {
  const byParent = new Map<string, typeof tree.folders>();
  for (const folder of tree.folders) {
    let bucket = byParent.get(folder.parentId);
    if (!bucket) {
      bucket = [];
      byParent.set(folder.parentId, bucket);
    }
    bucket.push(folder);
  }
  for (const bucket of byParent.values()) {
    if (bucket.length > 1) bucket.sort((a, b) => a.position - b.position);
  }
  const out: Array<{ id: string; label: string }> = [];
  const walk = (parentId: string, depth: number) => {
    const children = byParent.get(parentId);
    if (!children) return;
    const indent = "  ".repeat(depth);
    for (const folder of children) {
      out.push({ id: folder.id, label: `${indent}${folder.name}` });
      walk(folder.id, depth + 1);
    }
  };
  out.push({ id: BOOKMARK_BAR_ROOT, label: "Bookmarks bar" });
  walk(BOOKMARK_BAR_ROOT, 1);
  out.push({ id: BOOKMARK_OTHER_ROOT, label: "Other bookmarks" });
  walk(BOOKMARK_OTHER_ROOT, 1);
  return out;
}

const NewFolderControls = memo(function NewFolderControls({
  onSubmit,
}: {
  onSubmit: (name: string) => void;
}) {
  const [newFolderName, setNewFolderName] = useState<string | null>(null);

  // Inline editor instead of window.prompt, which WKWebView (wry) answers with null.
  const submitNewFolder = () => {
    const name = newFolderName?.trim();
    if (!name) return;
    setNewFolderName(null);
    onSubmit(name);
  };

  if (newFolderName === null) {
    return (
      <button
        type="button"
        onClick={() => setNewFolderName("")}
        className="flex items-center gap-1 rounded border border-border px-2 py-1 hover:bg-accent"
      >
        <FolderPlus className="size-3.5" /> New folder
      </button>
    );
  }

  return (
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
  );
});

function bookmarkRecoveryNotice(kind: "recoveredFromBackup" | "resetCorrupt"): string {
  return kind === "recoveredFromBackup"
    ? tr(
        "Bookmarks were restored from a backup copy after the saved file could not be read.",
        "저장된 파일을 읽을 수 없어 백업 복사본에서 북마크를 복원했습니다.",
      )
    : tr(
        "The bookmarks file was damaged and has been reset. Saved bookmarks start empty.",
        "북마크 파일이 손상되어 초기화되었습니다. 저장된 북마크가 비어 있는 상태로 시작합니다.",
      );
}

function BookmarksManager({ onOpen }: { onOpen: (url: string) => void }) {
  const { tree, error: bookmarkError } = useBookmarks();
  const recovery = bookmarkError === "recoveredFromBackup" || bookmarkError === "resetCorrupt"
    ? bookmarkError
    : null;
  const loadError = recovery ? null : bookmarkError;
  const [folderId, setFolderId] = useState(BOOKMARK_BAR_ROOT);
  const [query, setQuery] = useState("");
  const [editing, setEditing] = useState<{ id: string; title: string; url: string | null } | null>(null);
  const [activeMoveRowId, setActiveMoveRowId] = useState<string | null>(null);
  const [error, setError] = useState<PlainError | null>(null);
  const listRef = useRef<HTMLUListElement>(null);
  const folders = useMemo(() => folderOptions(tree), [tree]);
  const folderById = useMemo(() => {
    const map = new Map<string, (typeof tree.folders)[number]>();
    for (const folder of tree.folders) map.set(folder.id, folder);
    return map;
  }, [tree.folders]);

  const run = useCallback((action: () => Promise<unknown>, lead: string) => {
    void action().then(() => setError(null)).catch((err: unknown) => setError(plainBrowserError(err, { lead })));
  }, []);

  const handleCreateFolder = useCallback((name: string) => {
    run(() => createBookmarkFolder(name, folderId), tr("Couldn't create the folder.", "폴더를 만들지 못했습니다."));
  }, [folderId, run]);

  const terms = useMemo(() => query.trim().toLowerCase().split(/\s+/).filter(Boolean), [query]);
  const rows = useMemo(
    () => (terms.length > 0
      ? tree.bookmarks
        .filter((b) => terms.every((term) => `${b.title} ${b.url}`.toLowerCase().includes(term)))
        .map((item) => ({ kind: "bookmark" as const, item }))
      : bookmarkChildren(tree, folderId)),
    [folderId, terms, tree],
  );

  const breadcrumb = useMemo(() => {
    const out: Array<{ id: string; name: string }> = [];
    let cursor: string | undefined = folderId;
    while (cursor) {
      const folder = folderById.get(cursor);
      if (!folder) {
        out.unshift({ id: cursor, name: cursor === BOOKMARK_OTHER_ROOT ? "Other bookmarks" : "Bookmarks bar" });
        break;
      }
      out.unshift({ id: folder.id, name: folder.name });
      cursor = folder.parentId;
    }
    return out;
  }, [folderById, folderId]);

  const virtualize = rows.length > VIRTUALIZE_THRESHOLD;
  const lazyFolderPicker = folders.length > LAZY_FOLDER_PICKER_THRESHOLD || rows.length > VIRTUALIZE_THRESHOLD;
  const virtualizer = useVirtualizer({
    count: rows.length,
    getScrollElement: () => listRef.current,
    estimateSize: () => BOOKMARK_ROW_HEIGHT,
    overscan: 8,
    enabled: virtualize,
  });
  const virtualItems = virtualize ? virtualizer.getVirtualItems() : [];
  const useFallbackWindow = virtualize && virtualItems.length === 0;

  const renderRow = (row: (typeof rows)[number], style?: React.CSSProperties) => {
    const isFolder = row.kind === "folder";
    const id = row.item.id;
    const title = isFolder ? row.item.name : row.item.title;
    const url = row.kind === "bookmark" ? row.item.url : null;
    if (editing?.id === id) {
      return (
        <li key={id} style={style} className="flex items-center gap-1 rounded px-2 py-1">
          <input aria-label="Bookmark name" value={editing.title} onChange={(event) => setEditing({ ...editing, title: event.target.value })} className="h-7 flex-1 rounded border border-border bg-background px-2" />
          {editing.url !== null ? (
            <input aria-label="Bookmark URL" value={editing.url} onChange={(event) => setEditing({ ...editing, url: event.target.value })} className="h-7 flex-1 rounded border border-border bg-background px-2 font-mono" />
          ) : null}
          <button type="button" onClick={() => { const edit = editing; setEditing(null); run(() => updateBookmark(edit.id, { title: edit.title, url: edit.url ?? undefined }), tr("Couldn't save the bookmark.", "북마크를 저장하지 못했습니다.")); }} className="rounded border border-border px-2 py-1 hover:bg-accent">Save</button>
          <button type="button" onClick={() => setEditing(null)} className="rounded px-2 py-1 hover:bg-accent">Cancel</button>
        </li>
      );
    }
    const populateOptions = !lazyFolderPicker || activeMoveRowId === id;
    return (
      <li key={id} style={style} className="group flex items-center gap-2 rounded px-2 py-1 hover:bg-accent/60">
        {isFolder ? <Folder className="size-3.5 shrink-0 text-muted-foreground" /> : <Globe className="size-3.5 shrink-0 text-muted-foreground" />}
        <button type="button" onClick={() => (isFolder ? setFolderId(id) : url && onOpen(url))} className="min-w-0 flex-1 truncate text-left">
          {title}
          {url ? <span className="ml-2 font-mono text-[10px] text-muted-foreground">{url}</span> : null}
        </button>
        <select
          aria-label={`Move ${title}`}
          value=""
          onFocus={lazyFolderPicker ? () => setActiveMoveRowId(id) : undefined}
          onPointerDown={lazyFolderPicker ? () => setActiveMoveRowId(id) : undefined}
          onKeyDown={lazyFolderPicker ? () => setActiveMoveRowId(id) : undefined}
          onChange={(event) => {
            const target = event.target.value;
            if (target) run(() => moveBookmark(id, target), tr("Couldn't move the bookmark.", "북마크를 옮기지 못했습니다."));
          }}
          className="h-6 w-24 rounded border border-border bg-background text-[10px]"
        >
          <option value="">Move to…</option>
          {populateOptions
            ? folders.filter((folder) => folder.id !== id).map((folder) => <option key={folder.id} value={folder.id}>{folder.label}</option>)
            : null}
        </select>
        <button type="button" aria-label={`Edit ${title}`} onClick={() => setEditing({ id, title, url })} className="rounded p-1 hover:bg-accent"><Pencil className="size-3" /></button>
        <button type="button" aria-label={`Delete ${title}`} onClick={() => run(() => deleteBookmark(id), tr("Couldn't delete the bookmark.", "북마크를 삭제하지 못했습니다."))} className="rounded p-1 hover:bg-accent"><Trash2 className="size-3" /></button>
      </li>
    );
  };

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
        <NewFolderControls onSubmit={handleCreateFolder} />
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
      {recovery ? (
        <div role="status" className="px-3 py-1 text-[11px] text-muted-foreground">
          {bookmarkRecoveryNotice(recovery)}
        </div>
      ) : null}
      {error ? (
        <ErrorNote error={error} className="px-3 py-1 text-[11px]" />
      ) : loadError ? (
        <ErrorNote
          error={{
            text: `${tr("Couldn't load bookmarks.", "북마크를 불러오지 못했습니다.")} ${browserErrorText(loadError)}`,
            detail: loadError,
          }}
          className="px-3 py-1 text-[11px]"
        />
      ) : null}
      <ul ref={listRef} aria-label="Bookmarks" className="min-h-0 flex-1 overflow-y-auto px-2 py-1">
        {rows.length === 0 ? <li className="px-2 py-4 text-center text-muted-foreground">No bookmarks here.</li> : null}
        {virtualize && !useFallbackWindow ? (
          <li role="presentation" className="relative w-full list-none" style={{ height: `${virtualizer.getTotalSize()}px` }}>
            <ul className="m-0 list-none p-0">
              {virtualItems.map((virtualItem) => {
                const row = rows[virtualItem.index];
                return renderRow(row, {
                  position: "absolute",
                  top: 0,
                  left: 0,
                  width: "100%",
                  transform: `translateY(${virtualItem.start}px)`,
                });
              })}
            </ul>
          </li>
        ) : (
          (useFallbackWindow ? rows.slice(0, VIRTUAL_FALLBACK_LIMIT) : rows).map((row) => renderRow(row))
        )}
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
  const [error, setError] = useState<PlainError | null>(null);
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
        setError(plainBrowserError(err, { lead: tr("Couldn't load browsing history.", "방문 기록을 불러오지 못했습니다.") }));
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
    void task
      .then(() => load())
      .catch((err: unknown) =>
        setError(plainBrowserError(err, { lead: tr("Couldn't clear browsing data.", "인터넷 사용 기록을 삭제하지 못했습니다.") })),
      );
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
      {error ? <ErrorNote error={error} className="px-3 py-1 text-[11px]" /> : null}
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
              onClick={() =>
                void deleteHostHistoryUrl(entry.url)
                  .then(() => load())
                  .catch((err: unknown) =>
                    setError(
                      plainBrowserError(err, {
                        lead: tr("Couldn't remove that history entry.", "방문 기록 항목을 삭제하지 못했습니다."),
                      }),
                    ),
                  )
              }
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
