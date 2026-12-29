import { Code2, Eye } from "lucide-react";
import { useCallback, useEffect, useMemo, useState } from "react";

import { cn } from "../lib/cn";
import type { FilePreviewHtmlProps } from "../lib/filePreviewTypes";
import { assetFailureReason } from "../lib/previewAssets";
import { hasLocalHtmlAssets, inlineHtmlAssets, type InlinedHtml } from "../lib/previewHtmlAssets";
import { useAssetLoader } from "./preview/documentAssets";
import { splitPreviewLines } from "../lib/previewMarkdown";
import { useLineWindow, LINE_WINDOW_ROW_ATTRIBUTE } from "../lib/useLineWindow";
import { HTML_RENDER_SANDBOX } from "../remote/chat/messages/htmlRenderFrame";

/**
 * Source views with more lines than this are windowed, matching the text
 * renderer: a generated page with tens of thousands of lines must not mount
 * every row just because it happens to be HTML.
 */
const SOURCE_WINDOW_THRESHOLD = 2000;
/** Pitch of one unwrapped source line: `text-[12px] leading-5` is a 20px line box. */
const SOURCE_LINE_HEIGHT = 20;

/**
 * Read-only HTML renderer for the file preview (remote and local alike).
 *
 * The page is rendered from the decoded file body inside the same sandbox the
 * chat's visual replies use: `sandbox="allow-scripts"` with no
 * `allow-same-origin`, so the document runs in an opaque origin that cannot
 * reach this window, its IPC bridge or its session data. Nothing here navigates
 * the app: links inside the frame cannot move the preview, and the only escapes
 * are the pane's existing Open externally / Open with actions.
 *
 * The body is a string on `payload.text`, read through the same capped text read
 * as every other text kind, so a file past the 2 MiB ceiling is refused by the
 * backend instead of being streamed through the frame.
 */
export function FilePreviewHtml({ payload, sourceMode, onSourceModeChange, readAsset }: FilePreviewHtmlProps) {
  const html = payload.text ?? "";
  const needsAssets = useMemo(() => Boolean(readAsset) && hasLocalHtmlAssets(html), [readAsset, html]);
  const loader = useAssetLoader(needsAssets && !sourceMode ? (readAsset ?? null) : null);
  const [inlined, setInlined] = useState<(InlinedHtml & { readonly source: string }) | null>(null);
  useEffect(() => {
    if (!loader) return;
    let alive = true;
    inlineHtmlAssets(html, loader).then(
      (result) => alive && setInlined({ ...result, source: html }),
      (error: unknown) => alive && setInlined({ source: html, html, skipped: [assetFailureReason(error)] }),
    );
    return () => {
      alive = false;
    };
  }, [html, loader]);
  // The page is mounted once, with its assets, so its scripts do not run twice.
  const page = !needsAssets ? { html, skipped: [] } : inlined?.source === html ? inlined : null;
  const lines = useMemo(() => splitPreviewLines(html), [html]);

  const lineWindow = useLineWindow({
    count: lines.length,
    enabled: sourceMode && lines.length > SOURCE_WINDOW_THRESHOLD,
    estimatedRowHeight: SOURCE_LINE_HEIGHT,
    contentKey: html,
  });
  const { scrollRef: setWindowScroller } = lineWindow;
  const setSourceElement = useCallback(
    (element: HTMLDivElement | null) => {
      setWindowScroller(element);
    },
    [setWindowScroller],
  );

  const toggleLabel = sourceMode ? "Show rendered page" : "Show HTML source";

  return (
    <div className="flex h-full min-h-0 flex-col bg-card text-foreground" data-testid="file-preview-html">
      <div
        data-testid="file-preview-html-toolbar"
        className="flex h-9 shrink-0 items-center gap-2 border-b border-worktree-sidebar-border px-2"
      >
        <span className="truncate text-[11px] text-muted-foreground">
          {sourceMode ? "HTML Source" : "Rendered HTML"}
        </span>
        <div className="ml-auto flex items-center gap-2">
          <span className="whitespace-nowrap text-[11px] text-muted-foreground">
            Sandboxed: this page cannot reach Ferryx.
          </span>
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
              const number = lineWindow.start + offset + 1;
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
                  <span className="min-w-0 flex-1 whitespace-pre-wrap break-words">{line}</span>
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
          // Scripts may run inside the page, but never with this window's origin:
          // no `allow-same-origin`, so the frame has an opaque origin and no path
          // to the app's session data or IPC bridge.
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
