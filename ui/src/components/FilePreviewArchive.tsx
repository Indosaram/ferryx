import { ArrowDown, ArrowUp, Archive, Copy, FileText, Folder, Search, X } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { KeyboardEvent as ReactKeyboardEvent } from "react";

import { copyTextToClipboard } from "../lib/clipboard";
import {
  formatPreviewBytes,
  type ArchiveEntry,
  type ArchiveEntryPreview,
  type FilePreviewStructuredPayload,
} from "../lib/filePreviewExtras";
import type { PlainError } from "../lib/userFacingError";
import { ErrorNote } from "./ui/ErrorNote";

type ArchivePayload = Extract<FilePreviewStructuredPayload, { kind: "archive" }>;

export function FilePreviewArchive({
  payload,
  loadingEntry,
  entryError,
  onSelectEntry,
  onClearEntry,
}: {
  readonly payload: ArchivePayload;
  readonly loadingEntry?: boolean;
  readonly entryError?: PlainError | string | null;
  readonly onSelectEntry?: (entryPath: string) => void;
  readonly onClearEntry?: () => void;
}) {
  const [query, setQuery] = useState("");
  const [sortBy, setSortBy] = useState<"name" | "size">("name");
  const [sortDir, setSortDir] = useState<"asc" | "desc">("asc");
  const [copiedEntry, setCopiedEntry] = useState(false);
  const searchRef = useRef<HTMLInputElement | null>(null);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(
    () => () => {
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
    },
    [],
  );

  const stats = useMemo(() => {
    let files = 0;
    let dirs = 0;
    let totalSize = 0;
    for (const e of payload.entries) {
      if (e.isDir) dirs += 1;
      else {
        files += 1;
        totalSize += e.size;
      }
    }
    return { files, dirs, totalSize };
  }, [payload.entries]);

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    const list = q
      ? payload.entries.filter((entry) => entry.path.toLowerCase().includes(q))
      : payload.entries;
    const mult = sortDir === "asc" ? 1 : -1;
    return [...list].sort((a, b) => {
      if (sortBy === "size") return mult * (a.size - b.size);
      return mult * a.path.localeCompare(b.path);
    });
  }, [payload.entries, query, sortBy, sortDir]);

  const toggleSort = useCallback(
    (col: "name" | "size") => {
      if (sortBy === col) setSortDir((d) => (d === "asc" ? "desc" : "asc"));
      else {
        setSortBy(col);
        setSortDir(col === "size" ? "desc" : "asc");
      }
    },
    [sortBy],
  );

  const handleKeyDown = useCallback((event: ReactKeyboardEvent<HTMLDivElement>) => {
    if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "f") {
      event.preventDefault();
      event.stopPropagation();
      searchRef.current?.focus();
      searchRef.current?.select();
    }
  }, []);

  const entryPreview: ArchiveEntryPreview | null = payload.entryPreview;

  return (
    <div
      data-testid="file-preview-archive"
      onKeyDown={handleKeyDown}
      className="flex h-full min-h-0 w-full flex-col bg-card text-foreground"
    >
      <div className="flex h-9 shrink-0 items-center gap-2 border-b border-border px-2.5 text-[11px] text-muted-foreground">
        <span className="inline-flex items-center gap-1 font-mono uppercase">
          <Archive className="size-3.5" aria-hidden />
          {payload.format}
        </span>
        <label className="flex h-7 items-center gap-1.5 rounded-md bg-background px-2 focus-within:ring-1 focus-within:ring-ring">
          <Search aria-hidden className="size-3.5 shrink-0 text-muted-foreground" />
          <span className="sr-only">Filter archive entries</span>
          <input
            ref={searchRef}
            type="search"
            data-testid="file-preview-archive-search"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder="Filter entries"
            className="h-6 w-32 bg-transparent text-[12px] text-foreground outline-none placeholder:text-muted-foreground"
          />
        </label>
        <span className="ml-auto whitespace-nowrap font-mono tabular-nums">
          {stats.files} files{stats.dirs > 0 ? `, ${stats.dirs} dirs` : ""} · {formatPreviewBytes(payload.byteLength)}
          {stats.totalSize > 0 ? ` → ${formatPreviewBytes(stats.totalSize)}` : ""}
        </span>
      </div>

      <div className="flex min-h-0 flex-1 overflow-hidden">
        <div className="min-h-0 flex-1 overflow-auto">
          <table className="w-full border-collapse text-left text-[12px]">
            <thead>
              <tr className="sticky top-0 z-10 border-b border-border bg-card text-[11px] text-muted-foreground">
                <th className="px-3 py-1.5 font-medium">
                  <button
                    type="button"
                    onClick={() => toggleSort("name")}
                    className="inline-flex items-center gap-1 hover:text-foreground"
                  >
                    Path
                    {sortBy === "name" ? (
                      sortDir === "asc" ? <ArrowUp className="size-3" /> : <ArrowDown className="size-3" />
                    ) : null}
                  </button>
                </th>
                <th className="w-28 px-3 py-1.5 text-right font-medium">
                  <button
                    type="button"
                    onClick={() => toggleSort("size")}
                    className="inline-flex items-center gap-1 hover:text-foreground"
                  >
                    Size
                    {sortBy === "size" ? (
                      sortDir === "asc" ? <ArrowUp className="size-3" /> : <ArrowDown className="size-3" />
                    ) : null}
                  </button>
                </th>
              </tr>
            </thead>
            <tbody>
              {filtered.map((entry: ArchiveEntry, idx: number) => {
                const selected = entryPreview?.path === entry.path;
                const clickable = !entry.isDir && Boolean(onSelectEntry) && payload.format !== "gz";
                return (
                  <tr
                    key={`${entry.path}-${idx}`}
                    data-testid="file-preview-archive-row"
                    className={selected ? "border-b border-border/40 bg-accent/70" : "border-b border-border/40 hover:bg-accent/40"}
                  >
                    <td className="px-3 py-1.5 font-mono text-[12px]">
                      {clickable ? (
                        <button
                          type="button"
                          onClick={() => onSelectEntry?.(entry.path)}
                          className="inline-flex w-full items-center gap-1.5 text-left hover:text-primary"
                        >
                          <FileText className="size-3.5 shrink-0 text-muted-foreground" aria-hidden />
                          <span className="truncate">{entry.path}</span>
                        </button>
                      ) : (
                        <span className="inline-flex items-center gap-1.5 text-muted-foreground">
                          {entry.isDir ? (
                            <Folder className="size-3.5 shrink-0" aria-hidden />
                          ) : (
                            <FileText className="size-3.5 shrink-0" aria-hidden />
                          )}
                          <span className="truncate">{entry.path}</span>
                        </span>
                      )}
                    </td>
                    <td className="px-3 py-1.5 text-right font-mono text-[11px] tabular-nums text-muted-foreground">
                      {entry.isDir ? "—" : formatPreviewBytes(entry.size)}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
          {payload.truncated ? (
            <p className="py-2 text-center text-[11px] text-muted-foreground">
              Showing {payload.entries.length} of {payload.totalEntries} entries
            </p>
          ) : null}
        </div>

        {entryPreview || loadingEntry || entryError ? (
          <div
            data-testid="file-preview-archive-entry-preview"
            className="flex w-1/2 min-w-[260px] flex-col border-l border-border bg-background"
          >
            <div className="flex h-8 shrink-0 items-center justify-between gap-2 border-b border-border bg-card px-2.5 text-[11px]">
              <span className="truncate font-mono text-foreground">{entryPreview?.path ?? "Entry preview"}</span>
              <div className="flex shrink-0 items-center gap-1">
                {entryPreview ? (
                  <button
                    type="button"
                    onClick={() => {
                      void copyTextToClipboard(entryPreview.text).then((ok) => {
                        if (!ok) return;
                        setCopiedEntry(true);
                        if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
                        copyTimerRef.current = setTimeout(() => setCopiedEntry(false), 1500);
                      });
                    }}
                    className="inline-flex items-center gap-1 rounded px-1.5 py-0.5 text-muted-foreground hover:bg-accent hover:text-foreground"
                  >
                    <Copy className="size-3" aria-hidden />
                    {copiedEntry ? "Copied" : "Copy"}
                  </button>
                ) : null}
                {onClearEntry ? (
                  <button
                    type="button"
                    aria-label="Close entry preview"
                    onClick={onClearEntry}
                    className="inline-flex size-5 items-center justify-center rounded text-muted-foreground hover:bg-accent hover:text-foreground"
                  >
                    <X className="size-3.5" aria-hidden />
                  </button>
                ) : null}
              </div>
            </div>
            {loadingEntry ? (
              <div className="flex flex-1 items-center justify-center text-xs text-muted-foreground">
                Reading entry…
              </div>
            ) : entryError ? (
              <ErrorNote error={entryError} className="p-4 text-xs" />
            ) : entryPreview ? (
              <pre className="selectable min-h-0 flex-1 overflow-auto p-3 font-mono text-[12px] leading-5 whitespace-pre-wrap break-words">
                {entryPreview.text}
                {entryPreview.truncated ? "\n\n[Truncated at 256 KB]" : ""}
              </pre>
            ) : null}
          </div>
        ) : null}
      </div>
    </div>
  );
}
