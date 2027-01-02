import { ArrowDown, ArrowUp, Copy, FileSpreadsheet, FileText, Presentation, Search } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { KeyboardEvent as ReactKeyboardEvent } from "react";

import { cn } from "../lib/cn";
import { copyTextToClipboard } from "../lib/clipboard";
import type { FilePreviewStructuredPayload, OfficeDocBlock } from "../lib/filePreviewExtras";
import { useLineWindow } from "../lib/useLineWindow";

const OFFICE_TABLE_WINDOW_THRESHOLD = 300;
const OFFICE_TABLE_ROW_HEIGHT = 28;

type OfficePayload = Exclude<FilePreviewStructuredPayload, { kind: "archive" }>;

export function FilePreviewOffice({ payload }: { readonly payload: OfficePayload }) {
  if (payload.kind === "spreadsheet") return <SpreadsheetView payload={payload} />;
  if (payload.kind === "document") return <DocumentView payload={payload} />;
  return <PresentationView payload={payload} />;
}

function SpreadsheetView({
  payload,
}: {
  readonly payload: Extract<OfficePayload, { kind: "spreadsheet" }>;
}) {
  const [sheetIndex, setSheetIndex] = useState(0);
  const [query, setQuery] = useState("");
  const [sort, setSort] = useState<{ col: number; dir: "asc" | "desc" } | null>(null);
  const searchRef = useRef<HTMLInputElement | null>(null);

  useEffect(() => {
    setSheetIndex(0);
    setSort(null);
  }, [payload]);

  const sheet = payload.sheets[sheetIndex] ?? payload.sheets[0];
  const headerRow = sheet?.rows[0] ?? [];
  const rawBody = useMemo(() => (sheet ? sheet.rows.slice(1) : []), [sheet]);

  const rows = useMemo(() => {
    const q = query.trim().toLowerCase();
    let list = q
      ? rawBody.filter((row) => row.some((cell) => cell.toLowerCase().includes(q)))
      : rawBody;
    if (sort) {
      const mult = sort.dir === "asc" ? 1 : -1;
      list = [...list].sort((a, b) => {
        const av = (a[sort.col] ?? "").trim();
        const bv = (b[sort.col] ?? "").trim();
        const an = Number(av.replace(/,/g, ""));
        const bn = Number(bv.replace(/,/g, ""));
        if (av !== "" && bv !== "" && Number.isFinite(an) && Number.isFinite(bn)) return mult * (an - bn);
        return mult * av.localeCompare(bv, undefined, { numeric: true, sensitivity: "base" });
      });
    }
    return list;
  }, [query, rawBody, sort]);

  const tableWindow = useLineWindow({
    count: rows.length,
    enabled: rows.length > OFFICE_TABLE_WINDOW_THRESHOLD,
    estimatedRowHeight: OFFICE_TABLE_ROW_HEIGHT,
    contentKey: `${payload.resolvedPath}:${sheetIndex}:${query}:${sort?.col ?? ""}:${sort?.dir ?? ""}`,
  });

  const handleKeyDown = useCallback((event: ReactKeyboardEvent<HTMLDivElement>) => {
    if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "f") {
      event.preventDefault();
      event.stopPropagation();
      searchRef.current?.focus();
      searchRef.current?.select();
    }
  }, []);

  return (
    <div
      data-testid="file-preview-office-spreadsheet"
      onKeyDown={handleKeyDown}
      className="flex h-full min-h-0 w-full flex-col bg-card text-foreground"
    >
      <div className="flex h-9 shrink-0 items-center gap-2 overflow-x-auto border-b border-border px-2.5 text-[11px]">
        <FileSpreadsheet className="size-3.5 shrink-0 text-muted-foreground" aria-hidden />
        <div className="flex items-center gap-1">
          {payload.sheets.map((s, idx) => (
            <button
              key={`${s.name}-${idx}`}
              type="button"
              data-testid={`office-sheet-tab-${idx}`}
              onClick={() => {
                setSheetIndex(idx);
                setSort(null);
              }}
              className={cn(
                "rounded px-2 py-1 text-[11px] font-medium transition-colors",
                idx === sheetIndex
                  ? "bg-accent text-foreground"
                  : "text-muted-foreground hover:bg-accent/50 hover:text-foreground",
              )}
            >
              {s.name}
            </button>
          ))}
        </div>
        <label className="ml-auto flex h-7 items-center gap-1.5 rounded-md bg-background px-2 focus-within:ring-1 focus-within:ring-ring">
          <Search aria-hidden className="size-3.5 shrink-0 text-muted-foreground" />
          <span className="sr-only">Filter spreadsheet rows</span>
          <input
            ref={searchRef}
            type="search"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder="Filter rows"
            className="h-6 w-28 bg-transparent text-[12px] text-foreground outline-none placeholder:text-muted-foreground"
          />
        </label>
        <span className="whitespace-nowrap font-mono text-muted-foreground tabular-nums">
          {rows.length} rows
        </span>
      </div>

      <div ref={tableWindow.scrollRef} className="min-h-0 flex-1 overflow-auto p-3">
        {!sheet || sheet.rows.length === 0 ? (
          <p className="text-xs text-muted-foreground">This sheet is empty.</p>
        ) : (
          <table className="selectable w-full border-collapse text-left text-[12px]">
            <thead>
              <tr className="sticky top-0 z-10 border-b border-border bg-card">
                <th className="w-10 px-2 py-1.5 text-right font-mono text-muted-foreground">#</th>
                {headerRow.map((col, idx) => (
                  <th key={idx} className="px-3 py-1.5 font-medium text-foreground">
                    <button
                      type="button"
                      onClick={() =>
                        setSort((cur) =>
                          !cur || cur.col !== idx
                            ? { col: idx, dir: "asc" }
                            : cur.dir === "asc"
                              ? { col: idx, dir: "desc" }
                              : null,
                        )
                      }
                      className="inline-flex items-center gap-1 hover:text-primary"
                    >
                      <span>{col || `Col ${idx + 1}`}</span>
                      {sort?.col === idx ? (
                        sort.dir === "asc" ? <ArrowUp className="size-3" /> : <ArrowDown className="size-3" />
                      ) : null}
                    </button>
                  </th>
                ))}
              </tr>
            </thead>
            <tbody ref={tableWindow.listRef}>
              {tableWindow.padTop > 0 ? (
                <tr aria-hidden style={{ height: tableWindow.padTop }}>
                  <td colSpan={headerRow.length + 1} className="p-0" />
                </tr>
              ) : null}
              {rows.slice(tableWindow.start, tableWindow.end).map((row, offset) => {
                const rowIdx = tableWindow.start + offset;
                return (
                  <tr key={rowIdx} data-line-window-row="" className="border-b border-border/40 hover:bg-accent/40">
                    <td className="px-2 py-1 text-right font-mono text-muted-foreground select-none">
                      {rowIdx + 1}
                    </td>
                    {row.map((cell, cellIdx) => (
                      <td key={cellIdx} className="px-3 py-1 whitespace-pre-wrap break-words">
                        {cell}
                      </td>
                    ))}
                  </tr>
                );
              })}
              {tableWindow.padBottom > 0 ? (
                <tr aria-hidden style={{ height: tableWindow.padBottom }}>
                  <td colSpan={headerRow.length + 1} className="p-0" />
                </tr>
              ) : null}
            </tbody>
          </table>
        )}
        {sheet?.truncated ? (
          <p className="mt-2 text-center text-[11px] text-muted-foreground">
            Sheet preview truncated at 5,000 rows.
          </p>
        ) : null}
      </div>
    </div>
  );
}

function DocumentView({
  payload,
}: {
  readonly payload: Extract<OfficePayload, { kind: "document" }>;
}) {
  const [query, setQuery] = useState("");
  const [copied, setCopied] = useState(false);
  const searchRef = useRef<HTMLInputElement | null>(null);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(
    () => () => {
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
    },
    [],
  );

  const visibleBlocks = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return payload.blocks;
    return payload.blocks.filter((block) => {
      if (block.kind === "table") {
        return block.rows.some((r) => r.some((c) => c.toLowerCase().includes(q)));
      }
      return block.text.toLowerCase().includes(q);
    });
  }, [payload.blocks, query]);

  const handleCopyAll = useCallback(() => {
    const text = payload.blocks
      .map((b: OfficeDocBlock) =>
        b.kind === "table" ? b.rows.map((r) => r.join("\t")).join("\n") : b.text,
      )
      .join("\n\n");
    void copyTextToClipboard(text).then((ok) => {
      if (!ok) return;
      setCopied(true);
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
      copyTimerRef.current = setTimeout(() => setCopied(false), 1500);
    });
  }, [payload.blocks]);

  return (
    <div
      data-testid="file-preview-office-document"
      onKeyDown={(event) => {
        if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "f") {
          event.preventDefault();
          searchRef.current?.focus();
          searchRef.current?.select();
        }
      }}
      className="flex h-full min-h-0 w-full flex-col bg-card text-foreground"
    >
      <div className="flex h-9 shrink-0 items-center gap-2 border-b border-border px-2.5 text-[11px] text-muted-foreground">
        <FileText className="size-3.5 shrink-0" aria-hidden />
        <span>Word Document</span>
        <label className="ml-auto flex h-7 items-center gap-1.5 rounded-md bg-background px-2 focus-within:ring-1 focus-within:ring-ring">
          <Search aria-hidden className="size-3.5 shrink-0 text-muted-foreground" />
          <span className="sr-only">Filter document paragraphs</span>
          <input
            ref={searchRef}
            type="search"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder="Filter text"
            className="h-6 w-28 bg-transparent text-[12px] text-foreground outline-none placeholder:text-muted-foreground"
          />
        </label>
        <button
          type="button"
          onClick={handleCopyAll}
          className="inline-flex h-7 items-center gap-1 rounded-md px-2 text-[11px] hover:bg-accent hover:text-foreground"
        >
          <Copy className="size-3.5" aria-hidden />
          {copied ? "Copied" : "Copy"}
        </button>
      </div>
      <div className="selectable min-h-0 flex-1 overflow-auto px-6 py-5">
        <article className="mx-auto max-w-[74ch] space-y-3 text-[14px] leading-6">
          {visibleBlocks.length === 0 ? (
            <p className="text-xs text-muted-foreground">No document text to display.</p>
          ) : (
            visibleBlocks.map((block, idx) => {
              if (block.kind === "heading") {
                const sizeClass =
                  block.level <= 1
                    ? "text-2xl font-semibold mt-5 mb-2"
                    : block.level === 2
                      ? "text-xl font-semibold mt-4 mb-1.5"
                      : "text-base font-semibold mt-3 mb-1";
                return (
                  <h2 key={idx} className={sizeClass}>
                    {block.text}
                  </h2>
                );
              }
              if (block.kind === "listItem") {
                return (
                  <p key={idx} className="pl-4">
                    • {block.text}
                  </p>
                );
              }
              if (block.kind === "table") {
                return (
                  <div key={idx} className="overflow-x-auto my-3">
                    <table className="w-full border-collapse border border-border text-[12px]">
                      <tbody>
                        {block.rows.map((row, rIdx) => (
                          <tr key={rIdx} className="border-b border-border/60">
                            {row.map((cell, cIdx) => (
                              <td
                                key={cIdx}
                                className={cn(
                                  "border-r border-border/60 px-2.5 py-1.5 whitespace-pre-wrap",
                                  rIdx === 0 && "bg-muted/40 font-medium",
                                )}
                              >
                                {cell}
                              </td>
                            ))}
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                );
              }
              return (
                <p key={idx} className="whitespace-pre-wrap">
                  {block.text}
                </p>
              );
            })
          )}
        </article>
      </div>
    </div>
  );
}

function PresentationView({
  payload,
}: {
  readonly payload: Extract<OfficePayload, { kind: "presentation" }>;
}) {
  const [query, setQuery] = useState("");
  const searchRef = useRef<HTMLInputElement | null>(null);

  const visibleSlides = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return payload.slides;
    return payload.slides.filter(
      (s) =>
        (s.title?.toLowerCase().includes(q) ?? false) ||
        s.paragraphs.some((p) => p.toLowerCase().includes(q)),
    );
  }, [payload.slides, query]);

  return (
    <div
      data-testid="file-preview-office-presentation"
      onKeyDown={(event) => {
        if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "f") {
          event.preventDefault();
          searchRef.current?.focus();
          searchRef.current?.select();
        }
      }}
      className="flex h-full min-h-0 w-full flex-col bg-background text-foreground"
    >
      <div className="flex h-9 shrink-0 items-center gap-2 border-b border-border bg-card px-2.5 text-[11px] text-muted-foreground">
        <Presentation className="size-3.5 shrink-0" aria-hidden />
        <span>{payload.slides.length} slides</span>
        <label className="ml-auto flex h-7 items-center gap-1.5 rounded-md bg-background px-2 focus-within:ring-1 focus-within:ring-ring">
          <Search aria-hidden className="size-3.5 shrink-0 text-muted-foreground" />
          <span className="sr-only">Filter slides</span>
          <input
            ref={searchRef}
            type="search"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder="Filter slides"
            className="h-6 w-28 bg-transparent text-[12px] text-foreground outline-none placeholder:text-muted-foreground"
          />
        </label>
      </div>
      <div className="selectable min-h-0 flex-1 overflow-auto p-5">
        <div className="mx-auto max-w-3xl space-y-4">
          {visibleSlides.map((slide) => (
            <section
              key={slide.index}
              data-testid={`office-slide-${slide.index}`}
              className="rounded-lg border border-border bg-card p-5 shadow-sm"
            >
              <div className="mb-2 flex items-center justify-between gap-2">
                <span className="rounded bg-muted px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground">
                  Slide {slide.index}
                </span>
              </div>
              {slide.title ? <h3 className="mb-2 text-lg font-semibold text-foreground">{slide.title}</h3> : null}
              {slide.paragraphs.length > 0 ? (
                <ul className="space-y-1.5 text-[13px] leading-5 text-foreground/90">
                  {slide.paragraphs.map((p, idx) => (
                    <li key={idx} className="whitespace-pre-wrap">
                      {p}
                    </li>
                  ))}
                </ul>
              ) : null}
            </section>
          ))}
        </div>
      </div>
    </div>
  );
}
