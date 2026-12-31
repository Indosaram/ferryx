import { ArrowDown, ArrowUp, ArrowUpDown, Search, X } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { KeyboardEvent as ReactKeyboardEvent, PointerEvent as ReactPointerEvent } from "react";

import { ErrorNote } from "./ui/ErrorNote";
import { toast } from "./ui/sonner";
import { detectDelimiter, parseDelimited } from "../lib/csvParse";
import { copyTextToClipboard } from "../lib/clipboard";
import { toastError } from "../lib/toastError";
import { errorDetail, type PlainError } from "../lib/userFacingError";
import { useLineWindow } from "../lib/useLineWindow";
import { tr } from "../mail/app/i18n/language";

const DEFAULT_MAX_DISPLAY_ROWS = 5000;
/** Tables with more body rows than this mount only the visible rows (plus overscan). */
export const CSV_TABLE_WINDOW_THRESHOLD = 500;
/** Raw text with more lines than this mounts only the visible lines (plus overscan). */
export const CSV_RAW_WINDOW_THRESHOLD = 2000;
const CSV_TABLE_ROW_HEIGHT = 33;
const CSV_RAW_LINE_HEIGHT = 20;

type SortState = { readonly col: number; readonly dir: "asc" | "desc" } | null;

function compareCells(a: string, b: string): number {
  const trimmedA = a.trim();
  const trimmedB = b.trim();
  if (trimmedA === trimmedB) return 0;
  if (trimmedA === "") return 1;
  if (trimmedB === "") return -1;
  const numA = Number(trimmedA.replace(/,/g, ""));
  const numB = Number(trimmedB.replace(/,/g, ""));
  if (Number.isFinite(numA) && Number.isFinite(numB)) {
    return numA - numB;
  }
  return trimmedA.localeCompare(trimmedB, undefined, { numeric: true, sensitivity: "base" });
}

export function FilePreviewCsv({
  text,
  displayName,
  hideFilename = false,
}: {
  text: string;
  displayName: string;
  hideFilename?: boolean;
}) {
  const [showRaw, setShowRaw] = useState(false);
  const [showAllRows, setShowAllRows] = useState(false);
  const [filterQuery, setFilterQuery] = useState("");
  const [sort, setSort] = useState<SortState>(null);
  const [colWidthsPx, setColWidthsPx] = useState<Record<number, number>>({});
  const [selectedCell, setSelectedCell] = useState<{
    value: string;
    row: number;
    column: number;
    rowValues: readonly string[];
  } | null>(null);
  const [copyError, setCopyError] = useState<PlainError | string | null>(null);
  const detailRef = useRef<HTMLDialogElement | null>(null);
  const searchInputRef = useRef<HTMLInputElement | null>(null);
  const resizeRef = useRef<{ col: number; startX: number; startWidth: number } | null>(null);
  const resizeCleanupRef = useRef<(() => void) | null>(null);

  useEffect(
    () => () => {
      resizeCleanupRef.current?.();
      resizeCleanupRef.current = null;
    },
    [],
  );

  useEffect(() => {
    setCopyError(null);
    if (selectedCell) detailRef.current?.showModal();
    else if (detailRef.current?.open) detailRef.current.close();
  }, [selectedCell]);

  useEffect(() => {
    setShowAllRows(false);
    setSort(null);
    setColWidthsPx({});
    setSelectedCell(null);
  }, [text, displayName]);

  const delimiter = useMemo(() => detectDelimiter(displayName, text), [displayName, text]);
  const rows = useMemo(() => parseDelimited(text, delimiter), [text, delimiter]);

  const headerRow = rows.length > 0 ? rows[0] : null;
  const allBodyRows = useMemo(
    () => (rows.length > 1 ? rows.slice(1).map((cells, idx) => ({ cells, rowNumber: idx + 1 })) : []),
    [rows],
  );
  const totalBodyRows = allBodyRows.length;

  const filteredAndSortedRows = useMemo(() => {
    const q = filterQuery.trim().toLowerCase();
    let list = q
      ? allBodyRows.filter(({ cells }) => cells.some((cell) => cell.toLowerCase().includes(q)))
      : allBodyRows;
    if (sort) {
      const { col, dir } = sort;
      const mult = dir === "asc" ? 1 : -1;
      list = [...list].sort((a, b) => mult * compareCells(a.cells[col] ?? "", b.cells[col] ?? ""));
    }
    return list;
  }, [allBodyRows, filterQuery, sort]);

  const isTruncated = !showAllRows && filteredAndSortedRows.length > DEFAULT_MAX_DISPLAY_ROWS;
  const bodyRows = useMemo(
    () => (isTruncated ? filteredAndSortedRows.slice(0, DEFAULT_MAX_DISPLAY_ROWS) : filteredAndSortedRows),
    [filteredAndSortedRows, isTruncated],
  );

  const columnWidths = useMemo(() => {
    const widths: number[] = [];
    for (const row of rows.slice(0, DEFAULT_MAX_DISPLAY_ROWS + 1)) {
      row.forEach((cell, index) => {
        const longest = cell.split(/\r\n|\r|\n/).reduce((length, line) => Math.max(length, line.length + 2), 0);
        widths[index] = Math.min(48, Math.max(widths[index] ?? 12, longest));
      });
    }
    return widths;
  }, [rows]);
  const columnCount = 1 + columnWidths.length;

  const rawLines = useMemo(() => {
    if (!showRaw) return [];
    const split = text.split(/\r\n|\r|\n/);
    const q = filterQuery.trim().toLowerCase();
    return q ? split.filter((line) => line.toLowerCase().includes(q)) : split;
  }, [showRaw, text, filterQuery]);

  const tableWindow = useLineWindow({
    count: bodyRows.length,
    enabled: !showRaw && bodyRows.length > CSV_TABLE_WINDOW_THRESHOLD,
    estimatedRowHeight: CSV_TABLE_ROW_HEIGHT,
    contentKey: `${text}:${filterQuery}:${sort?.col ?? ""}:${sort?.dir ?? ""}:${showAllRows}`,
  });
  const rawWindow = useLineWindow({
    count: rawLines.length,
    enabled: showRaw && rawLines.length > CSV_RAW_WINDOW_THRESHOLD,
    estimatedRowHeight: CSV_RAW_LINE_HEIGHT,
    contentKey: `${text}:${filterQuery}`,
  });
  const tableWindowed = tableWindow.active;

  const toggleSort = useCallback((col: number) => {
    setSort((current) => {
      if (!current || current.col !== col) return { col, dir: "asc" };
      if (current.dir === "asc") return { col, dir: "desc" };
      return null;
    });
  }, []);

  const handleCopyRow = useCallback((cells: readonly string[], rowNumber: number) => {
    void copyTextToClipboard(cells.join("\t")).then(
      (ok) => {
        if (ok) toast.success(`Copied row ${rowNumber}`);
        else toast.error(tr("Could not copy row.", "행을 복사하지 못했습니다."));
      },
      (error) => toastError(error, tr("Could not copy row.", "행을 복사하지 못했습니다.")),
    );
  }, []);

  const handleStartResize = useCallback((col: number, event: ReactPointerEvent<HTMLSpanElement>) => {
    event.preventDefault();
    event.stopPropagation();
    resizeCleanupRef.current?.();
    const th = event.currentTarget.closest("th");
    const startWidth = th ? th.getBoundingClientRect().width : 120;
    resizeRef.current = { col, startX: event.clientX, startWidth };
    const onMove = (e: PointerEvent) => {
      const active = resizeRef.current;
      if (!active) return;
      const next = Math.max(64, Math.min(800, Math.round(active.startWidth + (e.clientX - active.startX))));
      setColWidthsPx((prev) => ({ ...prev, [active.col]: next }));
    };
    const cleanup = () => {
      resizeRef.current = null;
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", cleanup);
      window.removeEventListener("pointercancel", cleanup);
      if (resizeCleanupRef.current === cleanup) resizeCleanupRef.current = null;
    };
    resizeCleanupRef.current = cleanup;
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", cleanup);
    window.addEventListener("pointercancel", cleanup);
  }, []);

  const handleKeyDown = useCallback((event: ReactKeyboardEvent<HTMLDivElement>) => {
    if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "f") {
      event.preventDefault();
      event.stopPropagation();
      searchInputRef.current?.focus();
      searchInputRef.current?.select();
    }
  }, []);

  return (
    <div
      className="flex h-full min-h-0 w-full flex-col bg-card text-foreground"
      onKeyDown={handleKeyDown}
    >
      <div className="flex h-9 shrink-0 items-center gap-2 border-b border-border px-2.5">
        {!hideFilename ? (
          <span className="hidden sm:inline truncate text-[12px] font-medium text-foreground max-w-[160px]">
            {displayName}
          </span>
        ) : null}
        <label className="flex h-7 min-w-0 items-center gap-1.5 rounded-md bg-background px-2 focus-within:ring-1 focus-within:ring-ring">
          <Search aria-hidden className="size-3.5 shrink-0 text-muted-foreground" />
          <span className="sr-only">Filter rows</span>
          <input
            ref={searchInputRef}
            type="search"
            data-testid="file-preview-csv-search"
            value={filterQuery}
            onChange={(event) => setFilterQuery(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Escape") {
                event.preventDefault();
                if (filterQuery) setFilterQuery("");
                else event.currentTarget.blur();
              }
            }}
            placeholder="Filter rows"
            className="h-6 w-32 min-w-0 bg-transparent text-[12px] text-foreground outline-none placeholder:text-muted-foreground"
          />
        </label>
        <span
          data-testid="file-preview-csv-stats"
          className="whitespace-nowrap font-mono text-[11px] tabular-nums text-muted-foreground"
        >
          {filterQuery.trim()
            ? `${filteredAndSortedRows.length} / ${totalBodyRows} rows`
            : `${totalBodyRows} rows × ${columnWidths.length} cols`}
        </span>
        {sort ? (
          <button
            type="button"
            data-testid="file-preview-csv-clear-sort"
            onClick={() => setSort(null)}
            className="inline-flex h-6 items-center gap-1 rounded border border-border px-1.5 text-[11px] text-muted-foreground hover:bg-accent hover:text-foreground"
          >
            <X className="size-3" aria-hidden />
            Clear sort
          </button>
        ) : null}
        <span className="flex-1" />
        <button
          type="button"
          data-testid="file-preview-csv-raw-toggle"
          onClick={() => setShowRaw((prev) => !prev)}
          className="inline-flex items-center rounded-md border border-border bg-background px-2 py-1 text-[12px] font-medium text-foreground hover:bg-accent"
        >
          {showRaw ? "Table" : "Raw"}
        </button>
      </div>

      {showRaw ? (
        <div key="raw" ref={rawWindow.scrollRef} className="min-h-0 flex-1 overflow-auto">
          {rawWindow.active ? (
            <pre
              data-testid="file-preview-csv-raw"
              data-windowed="true"
              className="selectable p-3 font-mono text-[12px] leading-5 text-foreground"
            >
              <span ref={rawWindow.listRef} className="block">
                {rawWindow.padTop > 0 ? (
                  <span aria-hidden className="block" style={{ height: rawWindow.padTop }} />
                ) : null}
                {rawLines.slice(rawWindow.start, rawWindow.end).map((line, offset) => (
                  <span
                    key={rawWindow.start + offset}
                    data-line-window-row=""
                    data-testid={`file-preview-csv-raw-line-${rawWindow.start + offset + 1}`}
                    className="block h-5"
                  >
                    {line}
                  </span>
                ))}
                {rawWindow.padBottom > 0 ? (
                  <span aria-hidden className="block" style={{ height: rawWindow.padBottom }} />
                ) : null}
              </span>
            </pre>
          ) : (
            <pre
              data-testid="file-preview-csv-raw"
              className="selectable p-3 font-mono text-[12px] text-foreground"
            >
              {filterQuery.trim() ? rawLines.join("\n") : text}
            </pre>
          )}
        </div>
      ) : (
        <div key="table" ref={tableWindow.scrollRef} className="min-h-0 flex-1 overflow-auto">
          <div className="p-3">
            <table
              data-testid="file-preview-csv"
              data-windowed={tableWindowed ? "true" : undefined}
              className="selectable table-fixed border-collapse text-left text-[12px]"
              style={{
                width:
                  Object.keys(colWidthsPx).length > 0
                    ? undefined
                    : `${6 + columnWidths.reduce((sum, width) => sum + width, 0)}ch`,
                minWidth: "100%",
              }}
            >
              <colgroup>
                <col style={{ width: "6ch" }} />
                {columnWidths.map((width, index) => (
                  <col
                    key={index}
                    style={{ width: colWidthsPx[index] ? `${colWidthsPx[index]}px` : `${width}ch` }}
                  />
                ))}
              </colgroup>
              {headerRow && (
                <thead>
                  <tr className="border-b border-border">
                    <th className="sticky top-0 z-10 border-b border-border bg-card px-3 py-2 text-right font-medium text-muted-foreground select-none">
                      #
                    </th>
                    {headerRow.map((cell, index) => {
                      const activeDir = sort?.col === index ? sort.dir : null;
                      return (
                        <th
                          key={index}
                          aria-sort={
                            activeDir === "asc"
                              ? "ascending"
                              : activeDir === "desc"
                                ? "descending"
                                : "none"
                          }
                          className="group relative sticky top-0 z-10 border-b border-border bg-card px-3 py-2 font-medium text-foreground select-none"
                        >
                          <button
                            type="button"
                            data-testid={`file-preview-csv-sort-${index}`}
                            onClick={() => toggleSort(index)}
                            className="inline-flex w-full items-center gap-1 text-left hover:text-primary"
                          >
                            <span className="truncate">{cell}</span>
                            {activeDir === "asc" ? (
                              <ArrowUp className="size-3 shrink-0 text-primary" aria-hidden />
                            ) : activeDir === "desc" ? (
                              <ArrowDown className="size-3 shrink-0 text-primary" aria-hidden />
                            ) : (
                              <ArrowUpDown className="size-3 shrink-0 opacity-0 group-hover:opacity-50" aria-hidden />
                            )}
                          </button>
                          <span
                            aria-hidden
                            onPointerDown={(event) => handleStartResize(index, event)}
                            className="absolute right-0 top-0 bottom-0 w-1.5 cursor-col-resize hover:bg-primary/50"
                          />
                        </th>
                      );
                    })}
                  </tr>
                </thead>
              )}
              <tbody ref={tableWindow.listRef}>
                {tableWindow.padTop > 0 ? (
                  <tr aria-hidden data-testid="file-preview-csv-spacer-top" style={{ height: tableWindow.padTop }}>
                    <td colSpan={columnCount} className="p-0" />
                  </tr>
                ) : null}
                {bodyRows.slice(tableWindow.start, tableWindow.end).map((item) => (
                  <tr
                    key={item.rowNumber}
                    data-line-window-row=""
                    className="border-b border-border/50 hover:bg-accent/40"
                  >
                    <td
                      title={`Click to copy row ${item.rowNumber}`}
                      onClick={() => handleCopyRow(item.cells, item.rowNumber)}
                      className="cursor-pointer px-3 py-1.5 text-right font-mono leading-5 text-muted-foreground select-none hover:text-foreground"
                    >
                      {item.rowNumber}
                    </td>
                    {item.cells.map((cell, cellIndex) => (
                      <td key={cellIndex} className="px-3 py-1.5 text-foreground whitespace-pre-wrap break-words leading-5">
                        <button
                          type="button"
                          className="selectable w-full text-left whitespace-pre-wrap break-words"
                          aria-label={`View row ${item.rowNumber}, column ${cellIndex + 1}`}
                          onClick={() =>
                            setSelectedCell({
                              value: cell,
                              row: item.rowNumber,
                              column: cellIndex + 1,
                              rowValues: item.cells,
                            })
                          }
                        >
                          {cell}
                        </button>
                      </td>
                    ))}
                  </tr>
                ))}
                {tableWindow.padBottom > 0 ? (
                  <tr aria-hidden data-testid="file-preview-csv-spacer-bottom" style={{ height: tableWindow.padBottom }}>
                    <td colSpan={columnCount} className="p-0" />
                  </tr>
                ) : null}
              </tbody>
            </table>

            {isTruncated && (
              <div className="mt-3 flex items-center justify-center gap-3 text-[12px] text-muted-foreground">
                <p data-testid="file-preview-csv-truncated">
                  Showing {DEFAULT_MAX_DISPLAY_ROWS} of {filteredAndSortedRows.length} rows
                </p>
                <button
                  type="button"
                  data-testid="file-preview-csv-show-all"
                  onClick={() => setShowAllRows(true)}
                  className="rounded-md border border-border px-2 py-0.5 text-[11px] font-medium text-foreground hover:bg-accent"
                >
                  Show all rows
                </button>
              </div>
            )}
          </div>
        </div>
      )}
      <dialog
        ref={detailRef}
        onClose={() => setSelectedCell(null)}
        className="max-h-[80vh] max-w-[90vw] rounded-md border border-border bg-card p-4 text-foreground"
        aria-label="Cell contents"
      >
        {selectedCell && (
          <>
            <p className="mb-3 text-[12px]">
              Row {selectedCell.row}, column {selectedCell.column}
            </p>
            <pre className="selectable max-h-[60vh] overflow-auto whitespace-pre-wrap break-words">
              {selectedCell.value}
            </pre>
            <div className="mt-3 flex justify-end gap-3">
              <button
                type="button"
                onClick={() => handleCopyRow(selectedCell.rowValues, selectedCell.row)}
              >
                Copy row
              </button>
              <button
                type="button"
                onClick={() => {
                  const message = tr(
                    "Could not copy the cell. Select its contents to copy manually.",
                    "셀을 복사하지 못했습니다. 내용을 선택해 직접 복사하세요.",
                  );
                  void copyTextToClipboard(selectedCell.value).then(
                    (copied) => setCopyError(copied ? null : message),
                    (error) => setCopyError({ text: message, detail: errorDetail(error) }),
                  );
                }}
              >
                Copy
              </button>
              <button type="button" onClick={() => setSelectedCell(null)}>
                Close
              </button>
            </div>
            {copyError && <ErrorNote error={copyError} className="mt-2" />}
          </>
        )}
      </dialog>
    </div>
  );
}
