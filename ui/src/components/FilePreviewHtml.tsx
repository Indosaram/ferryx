import { ChevronDown, ChevronUp, Code2, Copy, Eye, Search, Shield, WrapText } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { KeyboardEvent as ReactKeyboardEvent } from "react";

import { cn } from "../lib/cn";
import { copyTextToClipboard } from "../lib/clipboard";
import type { FilePreviewHtmlProps } from "../lib/filePreviewTypes";
import { hasLocalHtmlAssets, inlineHtmlAssets, type InlinedHtml } from "../lib/previewHtmlAssets";
import { highlightLines } from "../lib/previewHighlight";
import { useAssetLoader } from "./preview/documentAssets";
import { findPreviewMatches, splitPreviewLines, type PreviewMatch } from "../lib/previewMarkdown";
import { useLineWindow, LINE_WINDOW_ROW_ATTRIBUTE } from "../lib/useLineWindow";
import { userFacingError } from "../lib/userFacingError";
import { tr } from "../mail/app/i18n/language";
import { HTML_RENDER_SANDBOX } from "../remote/chat/messages/htmlRenderFrame";

const SOURCE_WINDOW_THRESHOLD = 2000;
const SOURCE_LINE_HEIGHT = 20;

/**
 * Read-only HTML renderer for local and remote previews.
 *
 * Renders inside `sandbox="allow-scripts"` (no `allow-same-origin`) so the page
 * runs in an opaque origin that cannot reach Ferryx. Source mode provides
 * syntax highlighting, Cmd/Ctrl+F search, word wrap, and copy while keeping the
 * line-windowed renderer for large HTML files.
 */
export function FilePreviewHtml({ payload, sourceMode, onSourceModeChange, readAsset }: FilePreviewHtmlProps) {
  const html = payload.text ?? "";
  const needsAssets = useMemo(() => Boolean(readAsset) && hasLocalHtmlAssets(html), [readAsset, html]);
  const loader = useAssetLoader(needsAssets && !sourceMode ? (readAsset ?? null) : null);
  const [inlined, setInlined] = useState<(InlinedHtml & { readonly source: string }) | null>(null);
  const [query, setQuery] = useState("");
  const [requestedMatch, setRequestedMatch] = useState(0);
  const [wordWrap, setWordWrap] = useState(true);
  const [copied, setCopied] = useState(false);
  const searchRef = useRef<HTMLInputElement | null>(null);
  const sourceRef = useRef<HTMLDivElement | null>(null);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(
    () => () => {
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
    },
    [],
  );

  useEffect(() => {
    if (!loader) return;
    let alive = true;
    inlineHtmlAssets(html, loader).then(
      (result) => alive && setInlined({ ...result, source: html }),
      (error: unknown) =>
        alive &&
        setInlined({
          source: html,
          html,
          skipped: [userFacingError(error, { lead: tr("Couldn't load page assets.", "페이지 리소스를 불러오지 못했습니다.") })],
        }),
    );
    return () => {
      alive = false;
    };
  }, [html, loader]);

  const page = !needsAssets ? { html, skipped: [] } : inlined?.source === html ? inlined : null;
  const lines = useMemo(() => splitPreviewLines(html), [html]);
  const highlightedLines = useMemo(() => (sourceMode ? highlightLines(html, "xml") : null), [html, sourceMode]);

  const matches = useMemo(
    () => (sourceMode ? findPreviewMatches(lines, query) : []),
    [sourceMode, lines, query],
  );
  const activeMatch = matches.length === 0 ? -1 : Math.min(requestedMatch, matches.length - 1);

  useEffect(() => {
    setRequestedMatch(0);
  }, [query, html]);

  const matchesByLine = useMemo(() => {
    const byLine = new Map<number, { items: PreviewMatch[]; firstIndex: number }>();
    for (let i = 0; i < matches.length; i += 1) {
      const m = matches[i]!;
      const bucket = byLine.get(m.line);
      if (bucket) bucket.items.push(m);
      else byLine.set(m.line, { items: [m], firstIndex: i });
    }
    return byLine;
  }, [matches]);

  const lineWindow = useLineWindow({
    count: lines.length,
    enabled: sourceMode && lines.length > SOURCE_WINDOW_THRESHOLD,
    estimatedRowHeight: SOURCE_LINE_HEIGHT,
    contentKey: `${wordWrap}:${html}`,
  });
  const { scrollRef: setWindowScroller, scrollToIndex } = lineWindow;
  const setSourceElement = useCallback(
    (element: HTMLDivElement | null) => {
      sourceRef.current = element;
      setWindowScroller(element);
    },
    [setWindowScroller],
  );

  const pendingMatchRef = useRef<{ index: number; attempted: boolean } | null>(null);

  useEffect(() => {
    pendingMatchRef.current = sourceMode && activeMatch >= 0 ? { index: activeMatch, attempted: false } : null;
  }, [activeMatch, matches, sourceMode]);

  useEffect(() => {
    const pending = pendingMatchRef.current;
    if (!sourceMode || !pending) return;
    const host = sourceRef.current;
    const match = matches[pending.index];
    if (!host || !match) return;
    const mark = host.querySelector(`[data-testid="file-preview-html-match-${pending.index}"]`);
    if (mark instanceof HTMLElement) {
      pendingMatchRef.current = null;
      mark.scrollIntoView({ block: "center" });
    } else if (lineWindow.active && !pending.attempted) {
      pending.attempted = scrollToIndex(match.line);
    } else {
      pendingMatchRef.current = null;
    }
  }, [activeMatch, lineWindow.active, matches, scrollToIndex, sourceMode, lineWindow.start, lineWindow.end]);

  const stepMatch = useCallback(
    (dir: 1 | -1) =>
      setRequestedMatch((cur) => {
        if (matches.length === 0) return cur;
        return (Math.min(cur, matches.length - 1) + dir + matches.length) % matches.length;
      }),
    [matches.length],
  );

  const handleCopy = useCallback(async () => {
    const ok = await copyTextToClipboard(html).catch(() => false);
    if (!ok) return;
    setCopied(true);
    if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
    copyTimerRef.current = setTimeout(() => setCopied(false), 1500);
  }, [html]);

  const handleKeyDown = useCallback(
    (event: ReactKeyboardEvent<HTMLDivElement>) => {
      if (sourceMode && (event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "f") {
        event.preventDefault();
        event.stopPropagation();
        searchRef.current?.focus();
        searchRef.current?.select();
      }
    },
    [sourceMode],
  );

  const toggleLabel = sourceMode ? "Show rendered page" : "Show HTML source";

  return (
    <div
      className="flex h-full min-h-0 flex-col bg-card text-foreground"
      data-testid="file-preview-html"
      onKeyDown={handleKeyDown}
    >
      <div
        data-testid="file-preview-html-toolbar"
        className="flex h-9 shrink-0 items-center gap-2 border-b border-worktree-sidebar-border px-2"
      >
        {sourceMode ? (
          <div className="flex min-w-0 items-center gap-1">
            <label className="flex h-7 min-w-0 items-center gap-1.5 rounded-md bg-background px-2 focus-within:ring-1 focus-within:ring-ring">
              <Search aria-hidden className="size-3.5 shrink-0 text-muted-foreground" />
              <span className="sr-only">Search HTML source</span>
              <input
                ref={searchRef}
                type="search"
                data-testid="file-preview-html-search"
                value={query}
                onChange={(event) => setQuery(event.target.value)}
                onKeyDown={(event) => {
                  if (event.key === "Escape") {
                    event.preventDefault();
                    if (query) setQuery("");
                    else event.currentTarget.blur();
                    return;
                  }
                  if (event.key !== "Enter" || event.nativeEvent.isComposing) return;
                  event.preventDefault();
                  stepMatch(event.shiftKey ? -1 : 1);
                }}
                placeholder="Search HTML"
                className="h-6 w-32 min-w-0 bg-transparent text-[12px] text-foreground outline-none placeholder:text-muted-foreground"
              />
            </label>
            {query.trim().length > 0 ? (
              <>
                <span className="whitespace-nowrap text-[11px] tabular-nums text-muted-foreground">
                  {matches.length === 0 ? "No matches" : `${activeMatch + 1} of ${matches.length}`}
                </span>
                <button
                  type="button"
                  aria-label="Previous match"
                  disabled={matches.length === 0}
                  onClick={() => stepMatch(-1)}
                  className="inline-flex size-6 items-center justify-center rounded-md text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-40"
                >
                  <ChevronUp className="size-3.5" aria-hidden />
                </button>
                <button
                  type="button"
                  aria-label="Next match"
                  disabled={matches.length === 0}
                  onClick={() => stepMatch(1)}
                  className="inline-flex size-6 items-center justify-center rounded-md text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-40"
                >
                  <ChevronDown className="size-3.5" aria-hidden />
                </button>
              </>
            ) : null}
          </div>
        ) : (
          <span
            title="Sandboxed: this page cannot reach Ferryx."
            className="inline-flex items-center gap-1 rounded-full border border-border/70 bg-muted/40 px-2 py-0.5 text-[10px] font-medium text-muted-foreground"
          >
            <Shield className="size-3" aria-hidden />
            Sandboxed
          </span>
        )}
        <div className="ml-auto flex shrink-0 items-center gap-1.5">
          {sourceMode ? (
            <>
              <button
                type="button"
                aria-label="Toggle word wrap"
                aria-pressed={wordWrap}
                onClick={() => setWordWrap((v) => !v)}
                className={cn(
                  "inline-flex size-7 items-center justify-center rounded-md text-muted-foreground hover:bg-accent hover:text-foreground",
                  wordWrap && "bg-accent text-foreground",
                )}
              >
                <WrapText className="size-3.5" aria-hidden />
              </button>
              <button
                type="button"
                aria-label="Copy HTML source"
                onClick={() => void handleCopy()}
                className="inline-flex h-7 items-center gap-1 rounded-md px-2 text-[11px] text-muted-foreground hover:bg-accent hover:text-foreground"
              >
                <Copy className="size-3.5" aria-hidden />
                {copied ? "Copied" : "Copy"}
              </button>
            </>
          ) : null}
          <button
            type="button"
            aria-label={toggleLabel}
            aria-pressed={sourceMode}
            title={toggleLabel}
            data-testid="file-preview-html-source-toggle"
            onClick={() => onSourceModeChange(!sourceMode)}
            className={cn(
              "inline-flex h-7 shrink-0 items-center justify-center gap-1 rounded-md px-2 text-[11px] text-muted-foreground transition-colors",
              "hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
            )}
          >
            {sourceMode ? (
              <Eye aria-hidden className="size-3.5" />
            ) : (
              <Code2 aria-hidden className="size-3.5" />
            )}
            {sourceMode ? "Rendered" : "Source"}
          </button>
        </div>
      </div>

      {payload.text === null ? (
        <p data-testid="file-preview-html-missing" className="px-4 py-6 text-sm text-muted-foreground">
          This HTML file has no decoded source to render.
        </p>
      ) : sourceMode ? (
        <div
          ref={setSourceElement}
          data-testid="file-preview-html-source"
          data-windowed={lineWindow.active ? "true" : undefined}
          role="document"
          aria-readonly="true"
          aria-label={`${payload.displayName} source`}
          tabIndex={0}
          className="selectable min-h-0 flex-1 overflow-auto px-2 py-2 font-mono text-[12px] leading-5 focus-visible:outline-none"
        >
          <div ref={lineWindow.listRef}>
            {lineWindow.padTop > 0 ? (
              <div aria-hidden data-testid="file-preview-html-spacer-top" style={{ height: lineWindow.padTop }} />
            ) : null}
            {lines.slice(lineWindow.start, lineWindow.end).map((line, offset) => {
              const lineIndex = lineWindow.start + offset;
              const number = lineIndex + 1;
              const bucket = matchesByLine.get(lineIndex);
              const highlighted = highlightedLines?.[lineIndex];
              const contentClass = cn(
                "min-w-0 flex-1",
                wordWrap ? "whitespace-pre-wrap break-words" : "whitespace-pre",
              );
              return (
                <div
                  key={number}
                  {...{ [LINE_WINDOW_ROW_ATTRIBUTE]: "" }}
                  data-testid={`file-preview-html-line-${number}`}
                  className="flex items-start gap-3"
                >
                  <span
                    aria-hidden
                    className="w-10 shrink-0 select-none text-right text-muted-foreground/70 tabular-nums"
                  >
                    {number}
                  </span>
                  {bucket ? (
                    <span className={contentClass}>
                      {(() => {
                        const nodes = [];
                        let cursor = 0;
                        bucket.items.forEach((hit, idx) => {
                          if (hit.start > cursor) nodes.push(<span key={`t${cursor}`}>{line.slice(cursor, hit.start)}</span>);
                          const flat = bucket.firstIndex + idx;
                          nodes.push(
                            <mark
                              key={`m${flat}`}
                              data-testid={`file-preview-html-match-${flat}`}
                              className={cn(
                                "rounded-sm",
                                flat === activeMatch
                                  ? "bg-status-warning text-background"
                                  : "bg-status-warning/30 text-foreground",
                              )}
                            >
                              {line.slice(hit.start, hit.end)}
                            </mark>,
                          );
                          cursor = hit.end;
                        });
                        if (cursor < line.length) nodes.push(<span key={`t${cursor}`}>{line.slice(cursor)}</span>);
                        return nodes;
                      })()}
                    </span>
                  ) : highlighted ? (
                    <span
                      className={cn(contentClass, "hljs-line")}
                      dangerouslySetInnerHTML={{ __html: highlighted }}
                    />
                  ) : (
                    <span className={contentClass}>{line}</span>
                  )}
                </div>
              );
            })}
            {lineWindow.padBottom > 0 ? (
              <div aria-hidden data-testid="file-preview-html-spacer-bottom" style={{ height: lineWindow.padBottom }} />
            ) : null}
          </div>
        </div>
      ) : page === null ? (
        <p role="status" className="px-4 py-6 text-sm text-muted-foreground">Loading page assets…</p>
      ) : (
        <>
          {page.skipped.length > 0 ? (
            <details data-testid="file-preview-html-skipped" className="shrink-0 px-2 py-1 text-[11px] text-muted-foreground">
              <summary>{page.skipped.length} asset(s) not loaded</summary>
              <ul>
                {page.skipped.map((entry) => (
                  <li key={entry}>{entry}</li>
                ))}
              </ul>
            </details>
          ) : null}
          <iframe
            data-testid="file-preview-html-frame"
            sandbox={HTML_RENDER_SANDBOX}
            srcDoc={page.html}
            title={payload.displayName}
            referrerPolicy="no-referrer"
            className="min-h-0 w-full flex-1 border-0 bg-white"
          />
        </>
      )}
    </div>
  );
}
