import {
  ChevronDown,
  ChevronLeft,
  ChevronRight,
  ChevronUp,
  ExternalLink,
  List,
  Maximize2,
  Minus,
  Plus,
  RotateCw,
  Search,
} from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import type { KeyboardEvent as ReactKeyboardEvent } from "react";
import pdfWorkerUrl from "pdfjs-dist/build/pdf.worker.min.mjs?url";

import { cn } from "../lib/cn";
import type { FilePreviewPdfProps } from "../lib/filePreviewTypes";
import { tr } from "../mail/app/i18n/language";

const MIN_SCALE = 0.4;
const MAX_SCALE = 4;
const SCALE_STEP = 0.2;

type PdfDocumentProxy = {
  numPages: number;
  getPage(pageNumber: number): Promise<PdfPageProxy>;
  getOutline?(): Promise<PdfOutlineItem[] | null>;
  getDestination?(dest: string): Promise<unknown[] | null>;
  getPageIndex?(ref: unknown): Promise<number>;
  destroy(): Promise<void> | void;
};

type PdfPageProxy = {
  getViewport(params: { scale: number; rotation?: number }): { width: number; height: number };
  render(params: { canvasContext: CanvasRenderingContext2D; viewport: { width: number; height: number } }): {
    promise: Promise<void>;
    cancel(): void;
  };
  getTextContent(): Promise<{ items: Array<{ str?: string }> }>;
};

type PdfOutlineItem = {
  title?: string;
  dest?: string | unknown[] | null;
  items?: PdfOutlineItem[];
};

type OutlineEntry = {
  readonly title: string;
  readonly pageNumber: number;
  readonly depth: number;
};

type PdfSearchHit = {
  readonly pageNumber: number;
  readonly count: number;
};

let cachedCanvas2dSupport: boolean | null = null;

function canUseCanvas2d(): boolean {
  if (cachedCanvas2dSupport !== null) return cachedCanvas2dSupport;
  if (typeof document === "undefined") {
    cachedCanvas2dSupport = false;
    return false;
  }
  try {
    const canvas = document.createElement("canvas");
    cachedCanvas2dSupport = Boolean(canvas.getContext?.("2d"));
  } catch {
    cachedCanvas2dSupport = false;
  }
  return cachedCanvas2dSupport;
}

export type ExtendedFilePreviewPdfProps = FilePreviewPdfProps & {
  /**
   * Enables the cross-platform PDF.js canvas viewer (search, zoom, page jump, rotation, outline,
   * no iframe focus trap). Falls back to read-only `<iframe>` when false or unavailable.
   */
  readonly interactive?: boolean;
};

export function FilePreviewPdf({ payload, interactive = false }: ExtendedFilePreviewPdfProps) {
  const url = payload.mediaUrl;
  const [useNativeFrame, setUseNativeFrame] = useState(() => !interactive || !canUseCanvas2d());
  const [pdfDoc, setPdfDoc] = useState<PdfDocumentProxy | null>(null);
  const [loading, setLoading] = useState(false);
  const [loadFailed, setLoadFailed] = useState(false);
  const [numPages, setNumPages] = useState(0);
  const [currentPage, setCurrentPage] = useState(1);
  const [pageInput, setPageInput] = useState("1");
  const [scale, setScale] = useState(1.2);
  const [rotation, setRotation] = useState(0);
  const [showOutline, setShowOutline] = useState(false);
  const [outline, setOutline] = useState<OutlineEntry[]>([]);
  const [searchQuery, setSearchQuery] = useState("");
  const [searchHits, setSearchHits] = useState<PdfSearchHit[]>([]);
  const [activeHitIdx, setActiveHitIdx] = useState(0);

  const scrollerRef = useRef<HTMLDivElement | null>(null);
  const searchInputRef = useRef<HTMLInputElement | null>(null);
  const pageInputRef = useRef<HTMLInputElement | null>(null);
  const pageRefs = useRef<Map<number, HTMLDivElement>>(new Map());
  const pageTextsRef = useRef<Map<number, string>>(new Map());

  useEffect(() => {
    setUseNativeFrame(!interactive || !canUseCanvas2d());
    setOutline([]);
    setShowOutline(false);
  }, [interactive, url]);

  useEffect(() => {
    if (!url || useNativeFrame) {
      setPdfDoc(null);
      setNumPages(0);
      return;
    }
    let cancelled = false;
    let loadedDoc: PdfDocumentProxy | null = null;
    let loadingTask: { promise: Promise<unknown>; destroy?: () => Promise<void> | void } | null = null;
    setLoading(true);
    setLoadFailed(false);
    setOutline([]);
    pageTextsRef.current.clear();

    void (async () => {
      try {
        const pdfjs = await import("pdfjs-dist");
        if (!pdfjs.GlobalWorkerOptions.workerSrc) {
          pdfjs.GlobalWorkerOptions.workerSrc = pdfWorkerUrl;
        }
        // Use a simple CORS GET without Range preflight so the GET/HEAD-only capability server
        // serves every PDF reliably under `tauri://localhost`.
        const task = pdfjs.getDocument({ url, disableRange: true, disableStream: true });
        loadingTask = task as unknown as { promise: Promise<unknown>; destroy?: () => Promise<void> | void };
        const doc = (await task.promise) as unknown as PdfDocumentProxy;
        if (cancelled) {
          void doc.destroy();
          return;
        }
        loadedDoc = doc;
        setPdfDoc(doc);
        setNumPages(doc.numPages);
        setCurrentPage(1);
        setPageInput("1");
        setLoading(false);

        // Load outline bookmarks in the background.
        if (doc.getOutline) {
          const rawOutline = await doc.getOutline().catch(() => null);
          if (!cancelled && rawOutline && rawOutline.length > 0) {
            const entries: OutlineEntry[] = [];
            const walk = async (items: PdfOutlineItem[], depth: number) => {
              for (const item of items) {
                if (entries.length >= 200) break;
                let pageNumber = 1;
                try {
                  let dest = item.dest;
                  if (typeof dest === "string" && doc.getDestination) {
                    dest = await doc.getDestination(dest);
                  }
                  if (Array.isArray(dest) && dest[0] && doc.getPageIndex) {
                    pageNumber = (await doc.getPageIndex(dest[0])) + 1;
                  }
                } catch {
                  // Default to page 1 when destination lookup fails.
                }
                if (item.title) {
                  entries.push({ title: item.title, pageNumber, depth });
                }
                if (item.items && item.items.length > 0) {
                  await walk(item.items, Math.min(3, depth + 1));
                }
              }
            };
            await walk(rawOutline, 0);
            if (!cancelled) setOutline(entries);
          }
        }
      } catch {
        if (!cancelled) {
          setLoading(false);
          setLoadFailed(true);
          setUseNativeFrame(true);
        }
      }
    })();

    return () => {
      cancelled = true;
      if (loadingTask?.destroy) void loadingTask.destroy();
      if (loadedDoc) void loadedDoc.destroy();
    };
  }, [url, useNativeFrame]);

  // Non-passive Ctrl/Cmd+wheel zoom on the PDF scroller.
  useEffect(() => {
    const host = scrollerRef.current;
    if (!host || useNativeFrame) return;
    const onWheel = (event: WheelEvent) => {
      if (!event.ctrlKey && !event.metaKey) return;
      event.preventDefault();
      event.stopPropagation();
      setScale((prev) => {
        const next = prev * Math.exp(-event.deltaY * 0.004);
        return Math.min(MAX_SCALE, Math.max(MIN_SCALE, Number(next.toFixed(2))));
      });
    };
    host.addEventListener("wheel", onWheel, { passive: false });
    return () => host.removeEventListener("wheel", onWheel);
  }, [useNativeFrame]);

  const jumpToPage = useCallback(
    (page: number) => {
      if (numPages <= 0) return;
      const clamped = Math.max(1, Math.min(numPages, Math.trunc(page)));
      setCurrentPage(clamped);
      setPageInput(String(clamped));
      const el = pageRefs.current.get(clamped);
      el?.scrollIntoView({ behavior: "smooth", block: "start" });
    },
    [numPages],
  );

  // Track visible page on scroll.
  const handleScroll = useCallback(() => {
    const host = scrollerRef.current;
    if (!host || numPages <= 0) return;
    const hostTop = host.getBoundingClientRect().top;
    let bestPage = 1;
    let bestDist = Infinity;
    for (let p = 1; p <= numPages; p += 1) {
      const el = pageRefs.current.get(p);
      if (!el) continue;
      const dist = Math.abs(el.getBoundingClientRect().top - hostTop);
      if (dist < bestDist) {
        bestDist = dist;
        bestPage = p;
      }
    }
    setCurrentPage(bestPage);
    if (document.activeElement !== pageInputRef.current) {
      setPageInput(String(bestPage));
    }
  }, [numPages]);

  // Across-document text search.
  useEffect(() => {
    const q = searchQuery.trim().toLowerCase();
    if (!pdfDoc || !q) {
      setSearchHits([]);
      setActiveHitIdx(0);
      return;
    }
    let cancelled = false;
    void (async () => {
      const hits: PdfSearchHit[] = [];
      for (let p = 1; p <= pdfDoc.numPages; p += 1) {
        if (cancelled) return;
        let text = pageTextsRef.current.get(p);
        if (text === undefined) {
          try {
            const page = await pdfDoc.getPage(p);
            const content = await page.getTextContent();
            text = content.items.map((item) => item.str ?? "").join(" ").toLowerCase();
            pageTextsRef.current.set(p, text);
          } catch {
            text = "";
          }
        }
        let count = 0;
        let pos = 0;
        while ((pos = text.indexOf(q, pos)) >= 0) {
          count += 1;
          pos += q.length;
        }
        if (count > 0) hits.push({ pageNumber: p, count });
      }
      if (!cancelled) {
        setSearchHits(hits);
        setActiveHitIdx(0);
        if (hits[0]) jumpToPage(hits[0].pageNumber);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [pdfDoc, searchQuery, jumpToPage]);

  const stepSearchHit = useCallback(
    (dir: 1 | -1) => {
      if (searchHits.length === 0) return;
      const next = (activeHitIdx + dir + searchHits.length) % searchHits.length;
      setActiveHitIdx(next);
      const target = searchHits[next];
      if (target) jumpToPage(target.pageNumber);
    },
    [activeHitIdx, jumpToPage, searchHits],
  );

  const fitToWidth = useCallback(async () => {
    if (!pdfDoc || !scrollerRef.current) return;
    try {
      const page = await pdfDoc.getPage(currentPage);
      const vp = page.getViewport({ scale: 1, rotation });
      const avail = Math.max(240, scrollerRef.current.clientWidth - 40);
      setScale(Math.min(MAX_SCALE, Math.max(MIN_SCALE, Number((avail / vp.width).toFixed(2)))));
    } catch {
      // Ignore viewport measurement error.
    }
  }, [currentPage, pdfDoc, rotation]);

  const handleKeyDown = useCallback(
    (event: ReactKeyboardEvent<HTMLDivElement>) => {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "f") {
        event.preventDefault();
        event.stopPropagation();
        searchInputRef.current?.focus();
        searchInputRef.current?.select();
        return;
      }
      if (event.target instanceof HTMLInputElement) return;
      if (event.key === "+" || event.key === "=") {
        event.preventDefault();
        setScale((s) => Math.min(MAX_SCALE, Number((s + SCALE_STEP).toFixed(2))));
      } else if (event.key === "-") {
        event.preventDefault();
        setScale((s) => Math.max(MIN_SCALE, Number((s - SCALE_STEP).toFixed(2))));
      } else if (event.key === "0") {
        event.preventDefault();
        void fitToWidth();
      } else if (event.key === "r" && !event.metaKey && !event.ctrlKey) {
        event.preventDefault();
        setRotation((r) => (r + 90) % 360);
      }
    },
    [fitToWidth],
  );

  if (!url) {
    return (
      <p data-testid="file-preview-pdf-missing" className="px-4 py-6 text-sm text-muted-foreground">
        {tr("This PDF has no preview stream.", "이 PDF를 미리 볼 수 없습니다.")}
      </p>
    );
  }

  if (useNativeFrame) {
    return (
      <div className="flex h-full min-h-0 w-full flex-col bg-background">
        {interactive && canUseCanvas2d() ? (
          <div className="flex h-8 shrink-0 items-center justify-between border-b border-border bg-card px-2.5 text-[11px] text-muted-foreground">
            <span>
              {loadFailed
                ? tr("Showing native PDF viewer (fallback)", "기본 PDF 뷰어로 표시 중")
                : tr("Native PDF viewer", "기본 PDF 뷰어")}
            </span>
            <button
              type="button"
              data-testid="file-preview-pdf-switch-interactive"
              onClick={() => {
                setLoadFailed(false);
                setUseNativeFrame(false);
              }}
              className="rounded px-2 py-0.5 text-foreground hover:bg-accent"
            >
              Interactive viewer
            </button>
          </div>
        ) : null}
        <iframe
          data-testid="file-preview-pdf-frame"
          title={payload.displayName}
          src={url}
          className="min-h-0 flex-1 w-full border-0 bg-background"
        />
      </div>
    );
  }

  const totalSearchMatches = searchHits.reduce((sum, hit) => sum + hit.count, 0);

  return (
    <div
      data-testid="file-preview-pdf-viewer"
      tabIndex={0}
      onKeyDown={handleKeyDown}
      className="flex h-full min-h-0 w-full flex-col bg-background outline-none"
    >
      <div className="flex h-9 shrink-0 items-center gap-1.5 overflow-x-auto border-b border-border bg-card px-2 text-[11px] text-muted-foreground">
        {outline.length > 0 ? (
          <button
            type="button"
            aria-label="Toggle PDF outline"
            aria-pressed={showOutline}
            data-testid="file-preview-pdf-outline-toggle"
            onClick={() => setShowOutline((v) => !v)}
            className={cn(
              "inline-flex size-7 shrink-0 items-center justify-center rounded-md hover:bg-accent hover:text-foreground",
              showOutline && "bg-accent text-foreground",
            )}
          >
            <List className="size-3.5" aria-hidden />
          </button>
        ) : null}

        <div className="flex shrink-0 items-center gap-0.5">
          <button
            type="button"
            aria-label="Previous page"
            disabled={currentPage <= 1}
            onClick={() => jumpToPage(currentPage - 1)}
            className="inline-flex size-6 items-center justify-center rounded hover:bg-accent hover:text-foreground disabled:opacity-40"
          >
            <ChevronLeft className="size-3.5" aria-hidden />
          </button>
          <form
            className="flex items-center gap-1"
            onSubmit={(event) => {
              event.preventDefault();
              const parsed = parseInt(pageInput, 10);
              if (Number.isFinite(parsed)) jumpToPage(parsed);
            }}
          >
            <input
              ref={pageInputRef}
              type="text"
              inputMode="numeric"
              aria-label="Current page"
              data-testid="file-preview-pdf-page-input"
              value={pageInput}
              onChange={(event) => setPageInput(event.target.value)}
              className="h-6 w-10 rounded border border-border bg-background px-1 text-center font-mono text-[11px] text-foreground outline-none focus:ring-1 focus:ring-ring"
            />
            <span className="font-mono text-[11px] tabular-nums">/ {numPages || "–"}</span>
          </form>
          <button
            type="button"
            aria-label="Next page"
            disabled={currentPage >= numPages}
            onClick={() => jumpToPage(currentPage + 1)}
            className="inline-flex size-6 items-center justify-center rounded hover:bg-accent hover:text-foreground disabled:opacity-40"
          >
            <ChevronRight className="size-3.5" aria-hidden />
          </button>
        </div>

        <div className="flex shrink-0 items-center gap-0.5 border-l border-border/60 pl-1.5">
          <button
            type="button"
            aria-label="Zoom out PDF"
            disabled={scale <= MIN_SCALE}
            onClick={() => setScale((s) => Math.max(MIN_SCALE, Number((s - SCALE_STEP).toFixed(2))))}
            className="inline-flex size-6 items-center justify-center rounded hover:bg-accent hover:text-foreground disabled:opacity-40"
          >
            <Minus className="size-3.5" aria-hidden />
          </button>
          <span data-testid="file-preview-pdf-zoom" className="min-w-10 text-center font-mono tabular-nums">
            {Math.round(scale * 100)}%
          </span>
          <button
            type="button"
            aria-label="Zoom in PDF"
            disabled={scale >= MAX_SCALE}
            onClick={() => setScale((s) => Math.min(MAX_SCALE, Number((s + SCALE_STEP).toFixed(2))))}
            className="inline-flex size-6 items-center justify-center rounded hover:bg-accent hover:text-foreground disabled:opacity-40"
          >
            <Plus className="size-3.5" aria-hidden />
          </button>
          <button
            type="button"
            aria-label="Fit PDF to width"
            title="Fit to width (0)"
            onClick={() => void fitToWidth()}
            className="inline-flex size-6 items-center justify-center rounded hover:bg-accent hover:text-foreground"
          >
            <Maximize2 className="size-3.5" aria-hidden />
          </button>
          <button
            type="button"
            aria-label="Rotate PDF 90°"
            title="Rotate 90° (r)"
            onClick={() => setRotation((r) => (r + 90) % 360)}
            className="inline-flex size-6 items-center justify-center rounded hover:bg-accent hover:text-foreground"
          >
            <RotateCw className="size-3.5" aria-hidden />
          </button>
        </div>

        <div className="ml-auto flex shrink-0 items-center gap-1">
          <label className="flex h-7 items-center gap-1.5 rounded-md bg-background px-2 focus-within:ring-1 focus-within:ring-ring">
            <Search aria-hidden className="size-3.5 shrink-0 text-muted-foreground" />
            <span className="sr-only">Search PDF</span>
            <input
              ref={searchInputRef}
              type="search"
              data-testid="file-preview-pdf-search"
              value={searchQuery}
              onChange={(event) => setSearchQuery(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Escape") {
                  event.preventDefault();
                  if (searchQuery) setSearchQuery("");
                  else event.currentTarget.blur();
                } else if (event.key === "Enter") {
                  event.preventDefault();
                  stepSearchHit(event.shiftKey ? -1 : 1);
                }
              }}
              placeholder="Search PDF"
              className="h-6 w-28 bg-transparent text-[12px] text-foreground outline-none placeholder:text-muted-foreground"
            />
          </label>
          {searchQuery.trim() ? (
            <>
              <span className="whitespace-nowrap font-mono text-[11px] tabular-nums">
                {searchHits.length === 0
                  ? "No matches"
                  : `p.${searchHits[activeHitIdx]?.pageNumber ?? 1} (${totalSearchMatches})`}
              </span>
              <button
                type="button"
                aria-label="Previous PDF match"
                disabled={searchHits.length === 0}
                onClick={() => stepSearchHit(-1)}
                className="inline-flex size-6 items-center justify-center rounded hover:bg-accent hover:text-foreground disabled:opacity-40"
              >
                <ChevronUp className="size-3.5" aria-hidden />
              </button>
              <button
                type="button"
                aria-label="Next PDF match"
                disabled={searchHits.length === 0}
                onClick={() => stepSearchHit(1)}
                className="inline-flex size-6 items-center justify-center rounded hover:bg-accent hover:text-foreground disabled:opacity-40"
              >
                <ChevronDown className="size-3.5" aria-hidden />
              </button>
            </>
          ) : null}
          <button
            type="button"
            data-testid="file-preview-pdf-switch-native"
            title="Open in native browser PDF plugin"
            onClick={() => setUseNativeFrame(true)}
            className="inline-flex h-6 shrink-0 items-center gap-1 rounded px-1.5 text-[11px] hover:bg-accent hover:text-foreground"
          >
            <ExternalLink className="size-3" aria-hidden />
            Native
          </button>
        </div>
      </div>

      <div className="flex min-h-0 flex-1 overflow-hidden">
        {showOutline && outline.length > 0 ? (
          <aside className="w-56 shrink-0 overflow-y-auto border-r border-border bg-card/50 p-2.5 text-[12px]">
            <div className="mb-2 text-[11px] font-semibold uppercase tracking-wider text-muted-foreground">
              Outline
            </div>
            <nav className="flex flex-col gap-0.5">
              {outline.map((entry, idx) => (
                <button
                  key={`${entry.pageNumber}-${idx}`}
                  type="button"
                  onClick={() => jumpToPage(entry.pageNumber)}
                  style={{ paddingLeft: `${entry.depth * 10 + 4}px` }}
                  className={cn(
                    "flex items-center justify-between gap-2 rounded px-1.5 py-1 text-left hover:bg-accent hover:text-foreground",
                    currentPage === entry.pageNumber ? "bg-accent font-medium text-foreground" : "text-muted-foreground",
                  )}
                  title={entry.title}
                >
                  <span className="truncate">{entry.title}</span>
                  <span className="shrink-0 font-mono text-[10px] opacity-70">{entry.pageNumber}</span>
                </button>
              ))}
            </nav>
          </aside>
        ) : null}

        <div
          ref={scrollerRef}
          onScroll={handleScroll}
          className="min-h-0 flex-1 overflow-auto bg-muted/30 p-4"
        >
          {loading ? (
            <div className="flex h-full items-center justify-center text-xs text-muted-foreground">
              Loading PDF…
            </div>
          ) : (
            <div className="mx-auto flex flex-col items-center gap-4">
              {Array.from({ length: numPages }, (_, idx) => {
                const pageNumber = idx + 1;
                const isSearchMatchPage = searchHits.some((h) => h.pageNumber === pageNumber);
                return (
                  <div
                    key={pageNumber}
                    ref={(el) => {
                      if (el) pageRefs.current.set(pageNumber, el);
                      else pageRefs.current.delete(pageNumber);
                    }}
                    className={cn(
                      "rounded shadow-md bg-white",
                      isSearchMatchPage && "ring-2 ring-status-warning",
                    )}
                  >
                    {pdfDoc ? (
                      <PdfCanvasPage
                        doc={pdfDoc}
                        pageNumber={pageNumber}
                        scale={scale}
                        rotation={rotation}
                      />
                    ) : null}
                  </div>
                );
              })}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}

function PdfCanvasPage({
  doc,
  pageNumber,
  scale,
  rotation,
}: {
  doc: PdfDocumentProxy;
  pageNumber: number;
  scale: number;
  rotation: number;
}) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const wrapperRef = useRef<HTMLDivElement | null>(null);
  const [visible, setVisible] = useState(pageNumber <= 3);
  const [measuredSize, setMeasuredSize] = useState<{ w: number; h: number } | null>(null);

  useEffect(() => {
    const el = wrapperRef.current;
    if (!el || typeof IntersectionObserver === "undefined") {
      setVisible(true);
      return;
    }
    const observer = new IntersectionObserver(
      (entries) => {
        const isIn = entries.some((e) => e.isIntersecting);
        setVisible(isIn);
      },
      { rootMargin: "400px 0px" },
    );
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!visible) {
      // Release GPU/RAM backing store for far-offscreen pages to prevent multi-GB leaks on long PDFs.
      if (canvas) {
        canvas.width = 0;
        canvas.height = 0;
      }
      return;
    }
    let cancelled = false;
    let renderTask: { promise: Promise<void>; cancel(): void } | null = null;

    void (async () => {
      try {
        const page = await doc.getPage(pageNumber);
        if (cancelled) return;
        const target = canvasRef.current;
        if (!target) return;
        const ctx = target.getContext("2d");
        if (!ctx) return;

        const dpr = Math.min(window.devicePixelRatio || 1, 2);
        const cssViewport = page.getViewport({ scale, rotation });
        const renderViewport = page.getViewport({ scale: scale * dpr, rotation });
        const cssW = Math.floor(cssViewport.width);
        const cssH = Math.floor(cssViewport.height);
        setMeasuredSize({ w: cssW, h: cssH });
        target.width = Math.floor(renderViewport.width);
        target.height = Math.floor(renderViewport.height);
        target.style.width = `${cssW}px`;
        target.style.height = `${cssH}px`;

        renderTask = page.render({ canvasContext: ctx, viewport: renderViewport });
        await renderTask.promise;
      } catch {
        // Ignore cancelled render task errors.
      }
    })();

    return () => {
      cancelled = true;
      renderTask?.cancel();
      if (canvas) {
        canvas.width = 0;
        canvas.height = 0;
      }
    };
  }, [doc, pageNumber, scale, rotation, visible]);

  return (
    <div
      ref={wrapperRef}
      data-testid={`file-preview-pdf-page-${pageNumber}`}
      style={measuredSize ? { width: `${measuredSize.w}px`, height: `${measuredSize.h}px` } : undefined}
      className="min-h-[200px] min-w-[200px]"
    >
      <canvas ref={canvasRef} className="block" />
    </div>
  );
}
