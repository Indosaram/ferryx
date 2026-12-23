// Maho Library mode: the 92dp category rail plus the list pane beside it.
//
// Source: maho_sidebar_library_rail_view.cc and maho_library_overlay_view.cc.
// Ferryx retains its working bookmarks/history managers alongside the ported panels.
//
// The pane reuses the shipped data layer instead of re-implementing it:
// `useBookmarks` / `addBookmark` / `updateBookmark` / `deleteBookmark` /
// `createBookmarkFolder` for host bookmarks, `listHostHistory` for the host visit
// store, `useBrowserDownloads` + `useBrowserDownloadActions` + `BrowserDownloadRow`
// for the download registry, and the global `browserStore` archive for closed tabs.
//
// OCCLUSION. `lib/nativeTerminalVisibility.tsx` has no imperative show/hide API: a
// surface owns input by *being* an input-owning overlay in the DOM. Overlaying a
// native page renders as `role="dialog"`, which is exactly what hides the native
// surface underneath and releases it again when this node unmounts. Inside the
// sidebar drawer the pane is in flow, so it must not claim a dialog role.

import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import {
  AlertTriangle,
  Archive,
  Bookmark,
  File,
  FileArchive,
  FileAudio,
  FileCode,
  FileImage,
  FileSpreadsheet,
  FileText,
  FileVideo,
  FolderPlus,
  Globe,
  History,
  Home,
  Images,
  ArrowDownToLine,
  Pencil,
  Search,
  Trash2,
  X,
  type LucideIcon,
} from "lucide-react";

import { browserErrorText, describeBrowserError } from "../../../lib/browserErrorText";
import { extractDownloadName, formatBytes } from "../../BrowserDownloadRow";
import { downloadFailureLabel } from "../../../lib/browserSystem";
import { useBrowserDownloadActions, useBrowserDownloads } from "../../BrowserDownloadsShelf";
import {
  addBookmark,
  createBookmarkFolder,
  deleteBookmark,
  listHostHistory,
  updateBookmark,
  useBookmarks,
  type HostHistoryEntry,
} from "../../../lib/browserLibrary";
import { copyTextToClipboard } from "../../../lib/clipboard";
import {
  handleContextMenuKeyDown,
  openContextMenu,
  type NativeMenuEntry,
  type NativeMenuPoint,
} from "../../../lib/contextMenu";
import { browserStore, selectSpaceList, useBrowserStore, type BrowserStore } from "../../../state/browserStore";
import { MAHO_LAYOUT_TOKENS } from "./mahoTokens";

const LIBRARY = MAHO_LAYOUT_TOKENS.library;
const HISTORY_LIMIT = 100;

export type MahoLibraryCategory = "archive" | "downloads" | "spaces" | "media" | "bookmarks" | "history";

/** The rail's four categories, in Maho's order. */
export const MAHO_LIBRARY_CATEGORIES: ReadonlyArray<{
  id: MahoLibraryCategory;
  label: string;
  icon: LucideIcon;
}> = [
  { id: "downloads", label: "Downloads", icon: ArrowDownToLine },
  { id: "archive", label: "Archived Tabs", icon: Archive },
  { id: "spaces", label: "Spaces", icon: Home },
  { id: "media", label: "Media", icon: Images },
];

/**
 * Ferryx keeps its bookmark and history managers beside the ported panels. Maho has no rail
 * entry for them (they live in the browser's own menus), so they sit below the four Maho
 * categories, after a divider, and stay reachable from the same rail.
 */
export const MAHO_LIBRARY_MANAGER_CATEGORIES: ReadonlyArray<{
  id: MahoLibraryCategory;
  label: string;
  icon: LucideIcon;
}> = [
  { id: "bookmarks", label: "Bookmarks", icon: Bookmark },
  { id: "history", label: "History", icon: History },
];

const RECOVERY_NOTICE: Readonly<Record<"recoveredFromBackup" | "resetCorrupt", string>> = {
  recoveredFromBackup: "Bookmarks were restored from a backup copy after the saved file could not be read.",
  resetCorrupt: "The bookmarks file was damaged and has been reset. Saved bookmarks start empty.",
};

export type MahoLibraryModeProps = {
  store?: BrowserStore;
  /** Controlled category; omit to let the rail own the selection. */
  category?: MahoLibraryCategory;
  defaultCategory?: MahoLibraryCategory;
  onCategoryChange?: (category: MahoLibraryCategory) => void;
  /** True when this surface covers a native page instead of sitting inside the drawer. */
  overlay?: boolean;
  onOpenTab?: (browserId: string) => void;
  onOpenUrl?: (url: string) => void;
  onClose?: () => void;
  showMedia?: boolean;
  thumbnails?: Readonly<Record<string, string>>;
  railOnly?: boolean;
  contentOnly?: boolean;
};

export function MahoLibraryMode({
  store = browserStore,
  category,
  defaultCategory = "archive",
  onCategoryChange,
  overlay = false,
  onOpenTab,
  onOpenUrl,
  onClose,
  showMedia = false,
  thumbnails,
  railOnly = false,
  contentOnly = false,
}: MahoLibraryModeProps) {
  const [internalCategory, setInternalCategory] = useState<MahoLibraryCategory>(defaultCategory);
  const active = category ?? internalCategory;
  const activeLabel = MAHO_LIBRARY_CATEGORIES.find((candidate) => candidate.id === active)?.label ?? "Archive";

  useEffect(() => {
    if (!overlay || !onClose) return;
    const dismiss = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", dismiss);
    return () => window.removeEventListener("keydown", dismiss);
  }, [overlay, onClose]);

  const select = useCallback((next: MahoLibraryCategory) => {
    setInternalCategory(next);
    onCategoryChange?.(next);
  }, [onCategoryChange]);

  return (
    <LibraryFrame overlay={overlay}>
      <div className="flex h-full min-h-0 w-full">
        {!contentOnly ? <nav
          role="tablist"
          aria-label="Browser library"
          aria-orientation="vertical"
          className="maho-library-rail shrink-0"
          style={{
            width: LIBRARY.railWidth,
            flex: `0 0 ${LIBRARY.railWidth}px`,
            paddingTop: LIBRARY.railInsets.top,
            paddingBottom: LIBRARY.railInsets.bottom,
          }}
        >
          {MAHO_LIBRARY_CATEGORIES.filter((item) => item.id !== "media" || showMedia).map(({ id, label, icon: Icon }) => (
            <button
              key={id}
              type="button"
              role="tab"
              aria-selected={active === id}
              aria-label={label}
              title={label}
              data-category={id}
              className="maho-library-rail__item"
              style={{ paddingBlock: LIBRARY.itemVerticalInset }}
              onClick={() => select(id)}
            >
              <Icon aria-hidden="true" />
              <span className="maho-library-rail__label">{id === "archive" ? <>Archived<br />Tabs</> : label}</span>
            </button>
          ))}
          <span role="presentation" aria-hidden="true" className="maho-library-rail__divider" />
          {MAHO_LIBRARY_MANAGER_CATEGORIES.map(({ id, label, icon: Icon }) => (
            <button
              key={id}
              type="button"
              role="tab"
              aria-selected={active === id}
              aria-label={label}
              title={label}
              data-category={id}
              data-manager="true"
              className="maho-library-rail__item maho-library-rail__item--manager"
              style={{ paddingBlock: LIBRARY.itemVerticalInset }}
              onClick={() => select(id)}
            >
              <Icon aria-hidden="true" />
              <span className="maho-library-rail__label">{label}</span>
            </button>
          ))}
        </nav> : null}
        {!railOnly ? <section
          role="tabpanel"
          aria-label={activeLabel}
          className="maho-library-content flex min-h-0 min-w-0 flex-1 flex-col"
        >
          {onClose ? (
            <div className="maho-library-close">
              <button
                type="button"
                aria-label="Close library"
                onClick={onClose}
                className="rounded p-1 text-muted-foreground hover:bg-accent hover:text-foreground"
              >
                <X className="size-3.5" aria-hidden="true" />
              </button>
            </div>
          ) : null}
          {active === "archive" ? (
            <ArchivePanel store={store} onOpenTab={onOpenTab} />
          ) : active === "downloads" ? (
            <DownloadsPanel />
          ) : active === "spaces" ? (
            <LibrarySpaces store={store} onOpenTab={onOpenTab} />
          ) : active === "media" ? (
            <LibraryMedia store={store} onOpenTab={onOpenTab} thumbnails={thumbnails} />
          ) : active === "bookmarks" ? (
            <BookmarksPanel onOpenUrl={onOpenUrl} />
          ) : (
            <HistoryPanel onOpenUrl={onOpenUrl} />
          )}
        </section> : null}
      </div>
    </LibraryFrame>
  );
}

/**
 * The one place the overlay decision lives: a covering surface is a dialog (and so
 * hides the native page), an in-flow one is a plain panel.
 */
function LibraryFrame({ overlay, children }: { overlay: boolean; children: ReactNode }) {
  if (!overlay) {
    return (
      <div className="flex h-full min-h-0 w-full flex-col overflow-hidden" data-maho-library="true">
        {children}
      </div>
    );
  }
  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label="Browser library"
      data-maho-library="true"
      data-maho-library-overlay="true"
      className="maho-library-overlay absolute inset-y-0 start-0 z-30 flex min-h-0 flex-col overflow-hidden"
      style={{ width: LIBRARY.railWidth + LIBRARY.overlayContentWidth }}
    >
      {children}
    </div>
  );
}

function LibrarySpaces({ store, onOpenTab }: { store: BrowserStore; onOpenTab?: (id: string) => void }) {
  const state = useBrowserStore((snapshot) => snapshot, store);
  return <div className="maho-library-spaces">{selectSpaceList(state).map((space) => (
    <section key={space.id}>
      <button type="button" className="maho-library-space-title" onClick={() => store.setActiveSpace(space.id)}><Home aria-hidden="true" style={{ color: space.color }} />{space.name}</button>
      {Object.values(state.tabs).filter((tab) => tab.spaceId === space.id && tab.browserId !== state.miniBrowserId).map((tab) => <button type="button" key={tab.browserId} className="maho-library-row__open" onClick={() => onOpenTab?.(tab.browserId)}>{tab.title || compactLocation(tab.url)}</button>)}
    </section>
  ))}</div>;
}

function isSafeLocalImageSrc(src: string | undefined): src is string {
  if (!src) return false;
  const trimmed = src.trim();
  return /^data:image\//i.test(trimmed) || /^blob:/i.test(trimmed);
}

function LibraryMedia({
  store,
  onOpenTab,
  thumbnails,
}: {
  store: BrowserStore;
  onOpenTab?: (id: string) => void;
  thumbnails?: Readonly<Record<string, string>>;
}) {
  const state = useBrowserStore((snapshot) => snapshot, store);
  const media = Object.values(state.tabs).filter(
    (tab) =>
      !tab.private
      && tab.browserId !== state.miniBrowserId
      && /\.(?:mp4|webm|mp3|ogg|wav|png|jpe?g|gif|webp)(?:[?#]|$)/i.test(tab.url),
  );
  if (media.length === 0) {
    return (
      <div className="maho-library-media" data-testid="maho-library-media">
        <div className="maho-library-empty">
          <Images aria-hidden="true" />
          <strong>No media tabs</strong>
          <span>Open an image, audio, or video tab to see it here.</span>
        </div>
      </div>
    );
  }
  return (
    <div className="maho-library-media" data-testid="maho-library-media">
      {media.map((tab) => {
        const thumbnail = !tab.private ? thumbnails?.[tab.browserId] : undefined;
        return (
          <button type="button" key={tab.browserId} onClick={() => onOpenTab?.(tab.browserId)}>
            {isSafeLocalImageSrc(thumbnail) ? <img src={thumbnail} alt="" /> : <Images aria-hidden="true" />}
            <span>{tab.title || compactLocation(tab.url)}</span>
          </button>
        );
      })}
    </div>
  );
}

function SearchField({
  label,
  placeholder,
  value,
  onChange,
  autoFocus = false,
}: {
  label: string;
  placeholder: string;
  value: string;
  onChange: (value: string) => void;
  autoFocus?: boolean;
}) {
  return (
    <div className="maho-library-search-wrap">
      <label className="maho-library-search">
      <Search className="size-3.5 shrink-0" aria-hidden="true" />
      <input
        aria-label={label}
        autoFocus={autoFocus}
        placeholder={placeholder}
        value={value}
        onChange={(event) => onChange(event.target.value)}
        className="min-w-0 flex-1 bg-transparent outline-none"
      />
      </label>
    </div>
  );
}

function searchTerms(query: string): string[] {
  return query.trim().toLowerCase().split(/\s+/).filter(Boolean);
}

function matchesTerms(terms: readonly string[], haystack: string): boolean {
  if (terms.length === 0) return true;
  const lower = haystack.toLowerCase();
  return terms.every((term) => lower.includes(term));
}

/** Closed/cleared tabs from the global store, restorable to Today in one click. */
function ArchivePanel({ store, onOpenTab }: { store: BrowserStore; onOpenTab?: (browserId: string) => void }) {
  const archive = useBrowserStore((state) => state.archive, store);
  const [query, setQuery] = useState("");
  const [filter, setFilter] = useState("Any time");
  const [error, setError] = useState<string | null>(null);
  const menuAbortRef = useRef<AbortController | null>(null);
  useEffect(() => () => menuAbortRef.current?.abort(), []);
  const deleteEntry = (id: string) => {
    try {
      const exists = store.getState().archive.some((entry) => entry.tab.browserId === id);
      if (!exists) {
        setError("Delete failed: That archived tab is no longer available.");
        return;
      }
      store.setState((state) => ({ ...state, archive: state.archive.filter((entry) => entry.tab.browserId !== id) }));
      setError(null);
    } catch (err: unknown) {
      setError(`Delete failed: ${describeBrowserError(err)}`);
    }
  };
  const terms = useMemo(() => searchTerms(query), [query]);
  const rows = useMemo(() => {
    const today = new Date().setHours(0, 0, 0, 0);
    const week = today - 7 * 86_400_000;
    return archive
      .filter((entry) => matchesTerms(terms, `${entry.tab.title} ${entry.tab.url}`)
        && (filter === "Any time" || (filter === "Today" ? entry.archivedAt >= today
          : filter === "Past week" ? entry.archivedAt >= week : entry.archivedAt < week)))
      // Newest first, so each date bucket is one contiguous run.
      .sort((left, right) => right.archivedAt - left.archivedAt);
  }, [archive, terms, filter]);

  // Maho groups the archive into date sections and shows each section's own count; the
  // sections are built once per result set instead of being recomputed per row.
  const sections = useMemo(() => groupArchiveRows(rows), [rows]);

  const restore = (browserId: string) => {
    try {
      const result = store.restoreFromArchive(browserId);
      if (!result.ok) {
        const detail = result.error === "unknown-archive-entry"
          ? "That archived tab is no longer available."
          : "Could not restore that archived tab.";
        setError(`Restore failed: ${detail}`);
        return;
      }
      setError(null);
      onOpenTab?.(browserId);
    } catch (err: unknown) {
      setError(`Restore failed: ${describeBrowserError(err)}`);
    }
  };

  const openArchiveMenu = (browserId: string, url: string, position: NativeMenuPoint) => {
    menuAbortRef.current?.abort();
    const controller = new AbortController();
    menuAbortRef.current = controller;
    const hasUrl = Boolean(url.trim() && url !== "about:blank");
    const items: NativeMenuEntry[] = [
      { kind: "item", id: "restore", label: "Restore" },
      ...(hasUrl ? [{ kind: "item" as const, id: "copy-url", label: "Copy URL" }] : []),
      { kind: "separator" },
      { kind: "item", id: "delete", label: "Delete", destructive: true },
    ];
    void openContextMenu(
      "cmd_native_sidebar_context_menu",
      items,
      position,
      (id) => {
        if (id === "restore") restore(browserId);
        else if (id === "copy-url" && hasUrl) void copyTextToClipboard(url);
        else if (id === "delete") deleteEntry(browserId);
      },
      { signal: controller.signal, ariaLabel: "Archived tab actions" },
    ).catch(() => undefined);
  };

  return (
    <div className="flex min-h-0 flex-1 flex-col" data-testid="maho-library-archive">
      <SearchField label="Search Archive" placeholder="Search archived tabs..." value={query} onChange={setQuery} autoFocus />
      <div className="maho-library-filter">
        <span data-testid="maho-library-archive-count">{archiveCountText(rows.length, archive.length)}</span>
        <select aria-label="Filter archived tabs" value={filter} onChange={(event) => setFilter(event.target.value)}>
          {["Any time", "Today", "Past week", "Older"].map((value) => <option key={value}>{value}</option>)}
        </select>
      </div>
      {error ? (
        <div role="alert" className="px-2 py-1 text-[11px] text-destructive">
          {error}
        </div>
      ) : null}
      <ul aria-label="Archived tabs" className="maho-library-list">
        {rows.length === 0 ? (
          <li className="maho-library-empty">
            <svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round"><rect x="3" y="3" width="18" height="4" rx="1" /><path d="M5 7v13h14V7M10 11h4" /></svg>
            <strong>{archive.length === 0 ? "Nothing archived yet" : "No matching tabs"}</strong>
            <span>{archive.length === 0 ? "Tabs you archive will stay here until you bring them back." : "Clear the search or adjust the filter to see archived tabs."}</span>
          </li>
        ) : null}
        {sections.map((section) => (
          <li key={section.title} className="maho-library-section">
            <div className="maho-library-date" role="group" aria-label={`${section.title}, ${archiveCountText(section.entries.length, section.entries.length)}`}>
              <span>{section.title}</span>
              <span className="maho-library-date__count" data-testid={`archive-group-count-${section.title}`}>{section.entries.length}</span>
            </div>
            <ul aria-label={section.title} className="maho-library-section__list">
              {section.entries.map((entry) => {
                const label = entry.tab.title.trim() || compactLocation(entry.tab.url);
                return (
                  <li key={entry.tab.browserId}>
                    <div
                      className="maho-library-row"
                      onKeyDown={(event) => {
                        handleContextMenuKeyDown(event, (position) => openArchiveMenu(entry.tab.browserId, entry.tab.url, position));
                      }}
                      onContextMenu={(event) => {
                        event.preventDefault();
                        event.stopPropagation();
                        openArchiveMenu(entry.tab.browserId, entry.tab.url, { x: event.clientX, y: event.clientY });
                      }}
                    >
                      <button type="button" aria-label={`Restore archived tab ${label}`} onClick={() => restore(entry.tab.browserId)} className="maho-library-row__open">
                        <span className="maho-library-tile" aria-hidden="true">{entry.tab.faviconUrl ? <img src={entry.tab.faviconUrl} alt="" /> : label.charAt(0).toUpperCase()}</span>
                        <span className="min-w-0 flex-1">
                          <span className="maho-library-row__title">{label}</span>
                          <span className="maho-library-row__subtitle">{compactLocation(entry.tab.url)}</span>
                        </span>
                      </button>
                      <button type="button" className="maho-library-row__delete" aria-label={`Delete archived tab ${label}`} onClick={() => deleteEntry(entry.tab.browserId)}>
                        <Trash2 aria-hidden="true" />
                      </button>
                    </div>
                  </li>
                );
              })}
            </ul>
          </li>
        ))}
      </ul>
    </div>
  );
}

/** Maho's archive section label for one archived-at stamp. */
export function archiveDateGroup(timestamp: number, now = Date.now()): string {
  if (!timestamp) return "Earlier";
  const date = new Date(timestamp);
  const today = new Date(now);
  const days = Math.max(0, Math.round((Date.UTC(today.getFullYear(), today.getMonth(), today.getDate()) - Date.UTC(date.getFullYear(), date.getMonth(), date.getDate())) / 86_400_000));
  if (days === 0) return "Today";
  if (days === 1) return "Yesterday";
  if (days <= 7) return `${days} days ago`;
  if (days <= 14) return "Last 2 weeks";
  if (days <= 21) return "3 weeks ago";
  if (days <= 28) return "4 weeks ago";
  return "Earlier";
}

/** `N tabs` / `1 tab`, and `N of M` when the list is filtered. */
export function archiveCountText(visible: number, total: number): string {
  if (visible === 0) return total === 0 ? "No tabs" : `No matching tabs of ${total}`;
  const label = `${visible} ${visible === 1 ? "tab" : "tabs"}`;
  return visible === total ? label : `${label} of ${total}`;
}

/** Groups already-filtered archive rows into Maho's ordered date sections. */
export function groupArchiveRows<T extends { archivedAt: number }>(
  rows: readonly T[],
): Array<{ title: string; entries: T[] }> {
  const sections: Array<{ title: string; entries: T[] }> = [];
  for (const row of rows) {
    const title = archiveDateGroup(row.archivedAt);
    const last = sections[sections.length - 1];
    if (last && last.title === title) last.entries.push(row);
    else sections.push({ title, entries: [row] });
  }
  return sections;
}

function compactLocation(url: string): string {
  try {
    const parsed = new URL(url);
    const path = parsed.pathname.replace(/^\/+|\/+$/g, "");
    return parsed.host + (path ? ` / ${path.length > 28 ? `${path.slice(0, 25)}...` : path}` : "");
  } catch {
    return url;
  }
}

const IN_PROGRESS_STATUSES: ReadonlySet<string> = new Set(["pending", "inProgress", "paused"]);

/** Maho's download sections: unfinished work first, then the dated history. */
export function downloadDateGroup(status: string, timestamp: number, now = Date.now()): string {
  if (IN_PROGRESS_STATUSES.has(status)) return "In Progress";
  const today = new Date(now).setHours(0, 0, 0, 0);
  if (timestamp >= today) return "Today";
  if (timestamp >= today - 86_400_000) return "Yesterday";
  if (timestamp >= today - 7 * 86_400_000) return "Last Week";
  return "Older";
}

/** Section order: `In Progress` first, then Today, Yesterday, Last Week, Older. */
const DOWNLOAD_GROUP_ORDER: ReadonlyArray<string> = ["In Progress", "Today", "Yesterday", "Last Week", "Older"];

/** The file kind a download's extension names, mirroring Maho's download visual loader. */
export type DownloadFileKind = "image" | "video" | "audio" | "archive" | "document" | "spreadsheet" | "code" | "file";

const DOWNLOAD_EXTENSION_KINDS: Readonly<Record<string, DownloadFileKind>> = {
  png: "image", jpg: "image", jpeg: "image", gif: "image", webp: "image", svg: "image", bmp: "image", avif: "image", heic: "image", ico: "image",
  mp4: "video", webm: "video", mov: "video", mkv: "video", avi: "video", m4v: "video",
  mp3: "audio", ogg: "audio", wav: "audio", flac: "audio", m4a: "audio", aac: "audio", opus: "audio",
  zip: "archive", tar: "archive", gz: "archive", tgz: "archive", bz2: "archive", xz: "archive", "7z": "archive", rar: "archive", dmg: "archive", pkg: "archive", msi: "archive",
  pdf: "document", doc: "document", docx: "document", txt: "document", md: "document", rtf: "document", odt: "document", epub: "document",
  csv: "spreadsheet", xls: "spreadsheet", xlsx: "spreadsheet", ods: "spreadsheet", numbers: "spreadsheet",
  js: "code", jsx: "code", ts: "code", tsx: "code", json: "code", html: "code", css: "code", py: "code", rs: "code", go: "code", java: "code", sh: "code", yml: "code", yaml: "code", toml: "code", xml: "code",
};

const DOWNLOAD_KIND_ICONS: Readonly<Record<DownloadFileKind, LucideIcon>> = {
  image: FileImage,
  video: FileVideo,
  audio: FileAudio,
  archive: FileArchive,
  document: FileText,
  spreadsheet: FileSpreadsheet,
  code: FileCode,
  file: File,
};

/** The kind for a file name; unknown and extensionless names are plain files. */
export function downloadFileKind(fileName: string): DownloadFileKind {
  const dot = fileName.lastIndexOf(".");
  if (dot < 0 || dot === fileName.length - 1) return "file";
  return DOWNLOAD_EXTENSION_KINDS[fileName.slice(dot + 1).toLowerCase()] ?? "file";
}

/** The file-type glyph for a download, chosen by extension like Maho's visual loader. */
export function downloadFileIcon(fileName: string): LucideIcon {
  return DOWNLOAD_KIND_ICONS[downloadFileKind(fileName)];
}

/** Maho's download timestamp: the time of day for today and yesterday, else the date. */
export function downloadTimestampText(timestamp: number, now = Date.now()): string {
  if (!Number.isFinite(timestamp) || timestamp <= 0) return "";
  const date = new Date(timestamp);
  const days = Math.max(0, Math.round((new Date(now).setHours(0, 0, 0, 0) - new Date(timestamp).setHours(0, 0, 0, 0)) / 86_400_000));
  if (days <= 1) return date.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
  return date.toLocaleDateString([], { month: "short", day: "numeric" });
}

function DownloadsPanel() {
  const [query, setQuery] = useState("");
  const menuAbortRef = useRef<AbortController | null>(null);
  useEffect(() => () => menuAbortRef.current?.abort(), []);
  const { downloads, loadErrorCode, loading } = useBrowserDownloads();
  const { missingFileIds, actionErrors, handleCancel, handlePause, handleOpen, handleReveal } =
    useBrowserDownloadActions();
  const sorted = useMemo(() => [...downloads]
    .filter((record) => matchesTerms(searchTerms(query), `${extractDownloadName(record.filePath, record.url)} ${record.url}`))
    .sort((left, right) => {
      // In Progress first, then newest first inside each dated section.
      const leftGroup = downloadDateGroup(left.status, left.createdAtMs);
      const rightGroup = downloadDateGroup(right.status, right.createdAtMs);
      const rank = DOWNLOAD_GROUP_ORDER.indexOf(leftGroup) - DOWNLOAD_GROUP_ORDER.indexOf(rightGroup);
      return rank !== 0 ? rank : right.createdAtMs - left.createdAtMs;
    }), [downloads, query]);

  const sections = useMemo(() => {
    const grouped: Array<{ title: string; records: typeof sorted }> = [];
    for (const record of sorted) {
      const title = downloadDateGroup(record.status, record.createdAtMs);
      const last = grouped[grouped.length - 1];
      if (last && last.title === title) last.records.push(record);
      else grouped.push({ title, records: [record] });
    }
    return grouped;
  }, [sorted]);

  const openDownloadMenu = (record: (typeof sorted)[number], position: NativeMenuPoint) => {
    menuAbortRef.current?.abort();
    const controller = new AbortController();
    menuAbortRef.current = controller;
    const isInProgress = IN_PROGRESS_STATUSES.has(record.status);
    const isCompletedPresent = record.status === "completed" && !missingFileIds.has(record.id);
    const items: NativeMenuEntry[] = [];
    if (isCompletedPresent) {
      items.push({ kind: "item", id: "open", label: "Open" });
      items.push({ kind: "item", id: "reveal", label: "Show in Folder" });
    }
    if (isInProgress) {
      if (record.canPause) {
        items.push({ kind: "item", id: "pause", label: record.status === "paused" ? "Resume Download" : "Pause Download" });
      }
      if (record.canCancel !== false) {
        items.push({ kind: "item", id: "cancel", label: "Cancel Download", destructive: true });
      }
    }
    if (record.url.trim()) {
      items.push({ kind: "separator" });
      items.push({ kind: "item", id: "copy-url", label: "Copy URL" });
    }
    if (items.length === 0) return;
    void openContextMenu(
      "cmd_native_sidebar_context_menu",
      items,
      position,
      (id) => {
        if (id === "open") void handleOpen(record);
        else if (id === "reveal") void handleReveal(record);
        else if (id === "pause") void handlePause(record.id, record.status !== "paused");
        else if (id === "cancel") void handleCancel(record.id);
        else if (id === "copy-url") void copyTextToClipboard(record.url);
      },
      { signal: controller.signal, ariaLabel: "Download actions" },
    ).catch(() => undefined);
  };

  return (
    <div className="flex min-h-0 flex-1 flex-col" data-testid="maho-library-downloads">
      <SearchField label="Search downloads" placeholder="Search downloads..." value={query} onChange={setQuery} />
      {loadErrorCode ? (
        <div role="alert" className="rounded border border-destructive/40 bg-destructive/10 px-2 py-1 text-[11px] text-destructive">
          Could not read the download list: {browserErrorText(loadErrorCode)}
        </div>
      ) : null}
      {sorted.length === 0 && !loading && !loadErrorCode ? (
        <div className="maho-library-empty">
          <ArrowDownToLine aria-hidden="true" />
          <strong>{downloads.length ? "No matching downloads" : "No downloads yet"}</strong>
          <span>{downloads.length ? "Clear the search to see all downloads." : "Files you download will show up here."}</span>
        </div>
      ) : null}
      <div role="list" aria-label="Downloads" className="maho-library-list maho-library-download-list">
        {sections.map((section) => (
          <div role="group" key={section.title} aria-label={`${section.title}, ${section.records.length}`} className="maho-library-section">
            <div className="maho-library-date">
              <span>{section.title}</span>
              <span className="maho-library-date__count" data-testid={`download-group-count-${section.title}`}>{section.records.length}</span>
            </div>
            {section.records.map((record) => {
              const name = extractDownloadName(record.filePath, record.url);
              const FileIcon = downloadFileIcon(name);
              const timestamp = downloadTimestampText(record.createdAtMs);
              return (
                <div role="listitem" key={record.id}>
                  <div
                    className="maho-library-download-row"
                    data-testid={`download-row-${record.id}`}
                    data-file-kind={downloadFileKind(name)}
                    onKeyDown={(event) => {
                      handleContextMenuKeyDown(event, (position) => openDownloadMenu(record, position));
                    }}
                    onContextMenu={(event) => {
                      event.preventDefault();
                      event.stopPropagation();
                      openDownloadMenu(record, { x: event.clientX, y: event.clientY });
                    }}
                  >
                    <span className="maho-library-tile" aria-hidden="true"><FileIcon /></span>
                    <div className="min-w-0 flex-1">
                      <span className="maho-library-row__title">{name}</span>
                      <span className="maho-library-row__subtitle">
                        {record.status === "failed" ? downloadFailureLabel(record.failure, record.error) : missingFileIds.has(record.id) ? "Deleted on disk" : record.status === "cancelled" ? "Cancelled" : `${record.status === "paused" ? "Paused - " : ""}${formatBytes(record.receivedBytes)}${record.totalBytes && record.status !== "completed" ? ` of ${formatBytes(record.totalBytes)}` : ""} from ${compactLocation(record.url).split(" / ")[0]}`}
                      </span>
                      {timestamp ? <span className="maho-library-row__timestamp" data-testid={`download-time-${record.id}`}>{timestamp}</span> : null}
                      {actionErrors[record.id] ? <span role="alert" className="text-destructive text-xs">{browserErrorText(actionErrors[record.id])}</span> : null}
                    </div>
                    <div className="maho-library-download-actions">
                      {IN_PROGRESS_STATUSES.has(record.status) ? (
                        <>
                          <progress aria-label="Download progress" max={record.totalBytes || undefined} value={record.totalBytes ? record.receivedBytes : undefined} />
                          {record.canPause ? <button type="button" aria-label={record.status === "paused" ? "Resume download" : "Pause download"} onClick={() => void handlePause(record.id, record.status !== "paused")}>{record.status === "paused" ? "Resume" : "Pause"}</button> : null}
                          {record.canCancel !== false ? <button type="button" aria-label="Cancel download" onClick={() => void handleCancel(record.id)}>Cancel</button> : null}
                        </>
                      ) : record.status === "completed" && !missingFileIds.has(record.id) ? (
                        <>
                          <button type="button" aria-label="Open download" onClick={() => void handleOpen(record)}>Open</button>
                          <button type="button" aria-label="Reveal in folder" onClick={() => void handleReveal(record)}>Show in folder</button>
                        </>
                      ) : null}
                    </div>
                  </div>
                </div>
              );
            })}
          </div>
        ))}
      </div>
    </div>
  );
}

function BookmarksPanel({ onOpenUrl }: { onOpenUrl?: (url: string) => void }) {
  const { tree, error: bookmarkError, refresh } = useBookmarks();
  const [query, setQuery] = useState("");
  const [title, setTitle] = useState("");
  const [url, setUrl] = useState("");
  const [editing, setEditing] = useState<{ id: string; title: string; url: string } | null>(null);
  const [creatingFolder, setCreatingFolder] = useState(false);
  const [folderName, setFolderName] = useState("");
  const [savingBookmark, setSavingBookmark] = useState(false);
  const [savingFolder, setSavingFolder] = useState(false);
  const [savingEdit, setSavingEdit] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const menuAbortRef = useRef<AbortController | null>(null);
  useEffect(() => () => menuAbortRef.current?.abort(), []);

  const mountedRef = useRef(true);
  const savingBookmarkRef = useRef(false);
  const savingFolderRef = useRef(false);
  const savingEditRef = useRef(false);
  const titleRef = useRef(title);
  const urlRef = useRef(url);
  const folderNameRef = useRef(folderName);
  const editingRef = useRef(editing);
  titleRef.current = title;
  urlRef.current = url;
  folderNameRef.current = folderName;
  editingRef.current = editing;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // `useBookmarks` reports the host's recovery marker through the same channel as a
  // load failure; the two are different states and must never share a message.
  const recovery = bookmarkError === "recoveredFromBackup" || bookmarkError === "resetCorrupt"
    ? bookmarkError
    : null;
  const loadError = recovery ? null : bookmarkError;

  const run = (action: () => Promise<unknown>, label: string) => {
    void action()
      .then(() => {
        if (!mountedRef.current) return;
        setError(null);
        refresh();
      })
      .catch((err: unknown) => {
        if (!mountedRef.current) return;
        setError(`${label} failed: ${describeBrowserError(err)}`);
      });
  };

  const submitBookmark = () => {
    if (savingBookmarkRef.current) return;
    const submittedTitle = title;
    const submittedUrl = url;
    const nextTitle = submittedTitle.trim();
    const nextUrl = submittedUrl.trim();
    if (!nextTitle || !nextUrl) return;
    savingBookmarkRef.current = true;
    setSavingBookmark(true);
    void addBookmark(nextTitle, nextUrl)
      .then(() => {
        if (!mountedRef.current) return;
        setError(null);
        if (titleRef.current === submittedTitle) setTitle("");
        if (urlRef.current === submittedUrl) setUrl("");
        refresh();
      })
      .catch((err: unknown) => {
        if (!mountedRef.current) return;
        setError(`Add bookmark failed: ${describeBrowserError(err)}`);
      })
      .finally(() => {
        savingBookmarkRef.current = false;
        if (mountedRef.current) setSavingBookmark(false);
      });
  };

  const submitFolder = () => {
    if (savingFolderRef.current) return;
    const submittedName = folderName;
    const name = submittedName.trim();
    if (!name) return;
    savingFolderRef.current = true;
    setSavingFolder(true);
    void createBookmarkFolder(name)
      .then(() => {
        if (!mountedRef.current) return;
        setError(null);
        if (folderNameRef.current === submittedName) {
          setCreatingFolder(false);
          setFolderName("");
        }
        refresh();
      })
      .catch((err: unknown) => {
        if (!mountedRef.current) return;
        setError(`New folder failed: ${describeBrowserError(err)}`);
      })
      .finally(() => {
        savingFolderRef.current = false;
        if (mountedRef.current) setSavingFolder(false);
      });
  };

  const submitEdit = () => {
    const submittedEdit = editing;
    if (savingEditRef.current || !submittedEdit) return;
    if (!submittedEdit.title.trim() || !submittedEdit.url.trim()) return;
    savingEditRef.current = true;
    setSavingEdit(true);
    void updateBookmark(submittedEdit.id, { title: submittedEdit.title, url: submittedEdit.url })
      .then(() => {
        if (!mountedRef.current) return;
        setError(null);
        const current = editingRef.current;
        if (
          current
          && current.id === submittedEdit.id
          && current.title === submittedEdit.title
          && current.url === submittedEdit.url
        ) {
          setEditing(null);
        }
        refresh();
      })
      .catch((err: unknown) => {
        if (!mountedRef.current) return;
        setError(`Save bookmark failed: ${describeBrowserError(err)}`);
      })
      .finally(() => {
        savingEditRef.current = false;
        if (mountedRef.current) setSavingEdit(false);
      });
  };

  const terms = useMemo(() => searchTerms(query), [query]);
  const rows = useMemo(
    () => tree.bookmarks.filter((mark) => matchesTerms(terms, `${mark.title} ${mark.url}`)),
    [terms, tree.bookmarks],
  );

  return (
    <div className="flex min-h-0 flex-1 flex-col" data-testid="maho-library-bookmarks">
      <SearchField label="Search bookmarks" placeholder="Search bookmarks" value={query} onChange={setQuery} />
      <form
        className="flex items-center gap-1 border-b border-border px-2 py-1.5"
        onSubmit={(event) => {
          event.preventDefault();
          submitBookmark();
        }}
      >
        <input
          aria-label="New bookmark title"
          placeholder="Title"
          value={title}
          onChange={(event) => setTitle(event.target.value)}
          className="h-7 min-w-0 flex-1 rounded border border-border bg-background px-2 text-xs outline-none focus:border-ring"
        />
        <input
          aria-label="New bookmark URL"
          placeholder="https://"
          value={url}
          onChange={(event) => setUrl(event.target.value)}
          className="h-7 min-w-0 flex-1 rounded border border-border bg-background px-2 font-mono text-xs outline-none focus:border-ring"
        />
        <button
          type="submit"
          aria-label="Add bookmark"
          disabled={savingBookmark || !title.trim() || !url.trim()}
          className="shrink-0 rounded border border-border px-1.5 py-1 text-[10px] hover:bg-accent disabled:opacity-40"
        >
          Add
        </button>
        <button
          type="button"
          aria-label="New folder"
          aria-expanded={creatingFolder}
          onClick={() => setCreatingFolder((current) => !current)}
          className="shrink-0 rounded border border-border p-1 hover:bg-accent"
        >
          <FolderPlus className="size-3" aria-hidden="true" />
        </button>
      </form>
      {creatingFolder ? (
        <form
          className="flex items-center gap-1 border-b border-border px-2 py-1.5"
          onSubmit={(event) => {
            event.preventDefault();
            submitFolder();
          }}
        >
          <input
            aria-label="New folder name"
            placeholder="Folder name"
            value={folderName}
            onChange={(event) => setFolderName(event.target.value)}
            className="h-7 min-w-0 flex-1 rounded border border-border bg-background px-2 text-xs outline-none focus:border-ring"
          />
          <button
            type="submit"
            disabled={savingFolder || !folderName.trim()}
            className="rounded border border-border px-1.5 py-1 text-[10px] hover:bg-accent disabled:opacity-40"
          >
            Create folder
          </button>
          <button
            type="button"
            disabled={savingFolder}
            onClick={() => {
              setCreatingFolder(false);
              setFolderName("");
            }}
            className="rounded px-1.5 py-1 text-[10px] hover:bg-accent disabled:opacity-40"
          >
            Cancel
          </button>
        </form>
      ) : null}
      {recovery ? (
        <div
          role="status"
          data-testid="maho-library-bookmark-recovery"
          className="flex items-start gap-1.5 border-b border-status-warning-border bg-status-warning-container px-2 py-1.5 text-[11px] text-status-warning-on"
        >
          <AlertTriangle className="mt-0.5 size-3.5 shrink-0" aria-hidden="true" />
          <span className="min-w-0 flex-1">{RECOVERY_NOTICE[recovery]}</span>
        </div>
      ) : null}
      {loadError ? (
        <div role="alert" className="px-2 py-1 text-[11px] text-destructive">
          Bookmarks: {browserErrorText(loadError)}
        </div>
      ) : null}
      {error ? (
        <div role="alert" className="px-2 py-1 text-[11px] text-destructive">
          {error}
        </div>
      ) : null}
      <ul aria-label="Bookmarks" className="maho-library-manager-list min-h-0 flex-1 overflow-y-auto">
        {rows.length === 0 ? (
          <li className="px-2 py-6 text-center text-[11px] text-muted-foreground">No bookmarks here.</li>
        ) : null}
        {rows.map((mark) => {
          if (editing?.id === mark.id) {
            return (
              <li key={mark.id} className="flex items-center gap-1 rounded px-1.5 py-1">
                <input
                  aria-label="Bookmark name"
                  value={editing.title}
                  onChange={(event) => setEditing({ ...editing, title: event.target.value })}
                  className="h-7 min-w-0 flex-1 rounded border border-border bg-background px-2 text-xs"
                />
                <input
                  aria-label="Bookmark URL"
                  value={editing.url}
                  onChange={(event) => setEditing({ ...editing, url: event.target.value })}
                  className="h-7 min-w-0 flex-1 rounded border border-border bg-background px-2 font-mono text-xs"
                />
                <button
                  type="button"
                  disabled={savingEdit || !editing.title.trim() || !editing.url.trim()}
                  onClick={submitEdit}
                  className="rounded border border-border px-1.5 py-1 text-[10px] hover:bg-accent disabled:opacity-40"
                >
                  Save
                </button>
                <button
                  type="button"
                  disabled={savingEdit}
                  onClick={() => setEditing(null)}
                  className="rounded px-1.5 py-1 text-[10px] hover:bg-accent disabled:opacity-40"
                >
                  Cancel
                </button>
              </li>
            );
          }
          const openBookmarkMenu = (position: NativeMenuPoint) => {
            menuAbortRef.current?.abort();
            const controller = new AbortController();
            menuAbortRef.current = controller;
            const items: NativeMenuEntry[] = [
              ...(onOpenUrl ? [{ kind: "item" as const, id: "open", label: "Open" }] : []),
              { kind: "item", id: "copy-url", label: "Copy URL" },
              { kind: "separator" },
              { kind: "item", id: "edit", label: "Edit" },
              { kind: "item", id: "delete", label: "Delete", destructive: true },
            ];
            void openContextMenu(
              "cmd_native_sidebar_context_menu",
              items,
              position,
              (id) => {
                if (id === "open") onOpenUrl?.(mark.url);
                else if (id === "copy-url") void copyTextToClipboard(mark.url);
                else if (id === "edit") setEditing({ id: mark.id, title: mark.title, url: mark.url });
                else if (id === "delete") run(() => deleteBookmark(mark.id), "Delete bookmark");
              },
              { signal: controller.signal, ariaLabel: "Bookmark actions" },
            ).catch(() => undefined);
          };
          return (
            <li
              key={mark.id}
              className="group flex items-center gap-1.5 rounded px-1.5 py-1 hover:bg-accent/60"
              onKeyDown={(event) => {
                handleContextMenuKeyDown(event, openBookmarkMenu);
              }}
              onContextMenu={(event) => {
                event.preventDefault();
                event.stopPropagation();
                openBookmarkMenu({ x: event.clientX, y: event.clientY });
              }}
            >
              <Globe className="size-3 shrink-0 text-muted-foreground" aria-hidden="true" />
              <button
                type="button"
                onClick={() => onOpenUrl?.(mark.url)}
                className="min-w-0 flex-1 truncate text-left text-[11px]"
              >
                {mark.title}
                <span className="ml-1.5 font-mono text-[10px] text-muted-foreground">{mark.url}</span>
              </button>
              <button
                type="button"
                aria-label={`Edit ${mark.title}`}
                onClick={() => setEditing({ id: mark.id, title: mark.title, url: mark.url })}
                className="rounded p-1 hover:bg-accent"
              >
                <Pencil className="size-3" aria-hidden="true" />
              </button>
              <button
                type="button"
                aria-label={`Delete ${mark.title}`}
                onClick={() => run(() => deleteBookmark(mark.id), "Delete bookmark")}
                className="rounded p-1 hover:bg-accent"
              >
                <Trash2 className="size-3" aria-hidden="true" />
              </button>
            </li>
          );
        })}
      </ul>
    </div>
  );
}

function HistoryPanel({ onOpenUrl }: { onOpenUrl?: (url: string) => void }) {
  const [query, setQuery] = useState("");
  const [entries, setEntries] = useState<HostHistoryEntry[]>([]);
  // Unknown until the first answer arrives; "empty" and "not read yet" are different states.
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // Overlapping reads resolve out of order; only the newest query may set the list.
  const requestSeqRef = useRef(0);
  const menuAbortRef = useRef<AbortController | null>(null);
  useEffect(() => () => menuAbortRef.current?.abort(), []);

  useEffect(() => {
    const seq = ++requestSeqRef.current;
    void Promise.resolve()
      .then(() => listHostHistory(query, undefined, HISTORY_LIMIT))
      .then((page) => {
        if (seq !== requestSeqRef.current) return;
        setEntries(page ?? []);
        setLoaded(true);
        setError(null);
      })
      .catch((err: unknown) => {
        if (seq !== requestSeqRef.current) return;
        setLoaded(true);
        setError(`History failed: ${describeBrowserError(err)}`);
      });
  }, [query]);

  const terms = useMemo(() => searchTerms(query), [query]);
  // The host already searches, but filtering here keeps one contract for every backend:
  // the list only ever shows rows that match what is typed.
  const rows = useMemo(
    () => entries.filter((entry) => matchesTerms(terms, `${entry.title ?? ""} ${entry.url}`)),
    [entries, terms],
  );

  return (
    <div className="flex min-h-0 flex-1 flex-col" data-testid="maho-library-history">
      <SearchField label="Search history" placeholder="Search history" value={query} onChange={setQuery} />
      {error ? (
        <div role="alert" className="px-2 py-1 text-[11px] text-destructive">
          {error}
        </div>
      ) : null}
      <ul aria-label="History" className="maho-library-manager-list min-h-0 flex-1 overflow-y-auto">
        {loaded && rows.length === 0 ? (
          <li className="px-2 py-6 text-center text-[11px] text-muted-foreground">No browsing history.</li>
        ) : null}
        {rows.map((entry) => {
          const label = entry.title || entry.url;
          const openHistoryMenu = (position: NativeMenuPoint) => {
            menuAbortRef.current?.abort();
            const controller = new AbortController();
            menuAbortRef.current = controller;
            const items: NativeMenuEntry[] = [
              ...(onOpenUrl ? [{ kind: "item" as const, id: "open", label: "Open" }] : []),
              { kind: "item", id: "copy-url", label: "Copy URL" },
            ];
            void openContextMenu(
              "cmd_native_sidebar_context_menu",
              items,
              position,
              (id) => {
                if (id === "open") onOpenUrl?.(entry.url);
                else if (id === "copy-url") void copyTextToClipboard(entry.url);
              },
              { signal: controller.signal, ariaLabel: "History entry actions" },
            ).catch(() => undefined);
          };
          return (
            <li
              key={entry.url}
              className="flex items-center gap-2 rounded px-1.5 py-1 hover:bg-accent/60"
              onKeyDown={(event) => {
                handleContextMenuKeyDown(event, openHistoryMenu);
              }}
              onContextMenu={(event) => {
                event.preventDefault();
                event.stopPropagation();
                openHistoryMenu({ x: event.clientX, y: event.clientY });
              }}
            >
              <span className="w-[64px] shrink-0 font-mono text-[10px] text-muted-foreground">
                {new Date(entry.lastVisitedAt).toLocaleTimeString()}
              </span>
              <button
                type="button"
                aria-label={`History: ${label}`}
                onClick={() => onOpenUrl?.(entry.url)}
                className="min-w-0 flex-1 truncate text-left text-[11px]"
              >
                {label}
                <span className="ml-1.5 font-mono text-[10px] text-muted-foreground">{entry.url}</span>
              </button>
            </li>
          );
        })}
      </ul>
    </div>
  );
}
