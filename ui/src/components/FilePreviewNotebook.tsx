import { Check, ChevronDown, ChevronRight, Copy, Search } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { KeyboardEvent as ReactKeyboardEvent } from "react";
import type { Components } from "react-markdown";

import { openExternalUrl } from "../lib/browserTauri";
import { copyTextToClipboard } from "../lib/clipboard";
import { highlightLines } from "../lib/previewHighlight";
import { parseNotebook, type NotebookCell, type NotebookOutput } from "../lib/ipynbParse";
import { chatMarkdownUrlTransform } from "./markdown/chatComponents";
import { MarkdownDocument } from "./markdown/MarkdownDocument";

const LONG_OUTPUT_LINE_THRESHOLD = 20;

function isHttpUrl(value: string): boolean {
  try {
    const parsed = new URL(value);
    return parsed.protocol === "http:" || parsed.protocol === "https:";
  } catch {
    return false;
  }
}

/**
 * Strips script elements as defense-in-depth before wrapping notebook HTML output
 * inside an opaque-origin `sandbox=""` iframe (no scripts, no same-origin, never
 * mounted into the host DOM).
 */
function buildSandboxedOutputDoc(rawHtml: string): string {
  const inert = rawHtml.replace(/<script\b[\s\S]*?<\/script>/gi, "");
  return `<!doctype html><html><head><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; img-src data:;"><style>
    :root{color-scheme:light dark;}
    body{margin:0;padding:8px;font:12px/1.45 -apple-system,BlinkMacSystemFont,Segoe UI,sans-serif;color:CanvasText;background:transparent;}
    table{border-collapse:collapse;font-size:12px;width:auto;max-width:100%;}
    th,td{border:1px solid color-mix(in srgb, currentColor 25%, transparent);padding:4px 8px;text-align:left;}
    th{background:color-mix(in srgb, currentColor 10%, transparent);font-weight:600;}
  </style></head><body>${inert}</body></html>`;
}

const NOTEBOOK_MARKDOWN_COMPONENTS: Components = {
  a: ({ href, children }) => {
    const target = typeof href === "string" ? href : "";
    if (!isHttpUrl(target)) {
      return <span className="text-muted-foreground">{children}</span>;
    }
    return (
      <button
        type="button"
        data-testid="notebook-link"
        title={`Open ${target} in your browser`}
        className="inline text-primary underline underline-offset-2"
        onClick={() => {
          void openExternalUrl(target).catch(() => undefined);
        }}
      >
        {children}
      </button>
    );
  },
  img: ({ src, alt }) => {
    const source = typeof src === "string" ? src : "";
    const label = typeof alt === "string" ? alt : "";
    if (/^data:image\/(png|jpeg|gif|webp);base64,/i.test(source)) {
      return <img src={source} alt={label} className="max-w-full h-auto rounded" />;
    }
    return <span data-testid="notebook-image-blocked" className="text-muted-foreground">[image: {label || source}]</span>;
  },
  h1: ({ children }) => <h1 className="mb-3 mt-4 text-2xl font-semibold text-foreground">{children}</h1>,
  h2: ({ children }) => <h2 className="mb-2 mt-4 text-xl font-semibold text-foreground">{children}</h2>,
  h3: ({ children }) => <h3 className="mb-2 mt-3 text-lg font-semibold text-foreground">{children}</h3>,
  h4: ({ children }) => <h4 className="mb-1 mt-3 text-base font-semibold text-foreground">{children}</h4>,
  h5: ({ children }) => <h5 className="mb-1 mt-2 text-sm font-semibold text-foreground">{children}</h5>,
  h6: ({ children }) => <h6 className="mb-1 mt-2 text-sm font-semibold text-muted-foreground">{children}</h6>,
  p: ({ children }) => <p className="my-2">{children}</p>,
  ul: ({ children }) => <ul className="my-2 list-disc space-y-1 pl-6">{children}</ul>,
  ol: ({ children }) => <ol className="my-2 list-decimal space-y-1 pl-6">{children}</ol>,
};

function OutputItem({ output }: { output: NotebookOutput }) {
  const [expanded, setExpanded] = useState(false);

  if (output.kind === "text") {
    const lines = output.text.split(/\r\n|\r|\n/);
    const isLong = lines.length > LONG_OUTPUT_LINE_THRESHOLD;
    const displayed = isLong && !expanded ? lines.slice(0, LONG_OUTPUT_LINE_THRESHOLD).join("\n") : output.text;
    return (
      <div>
        <pre className="font-mono text-xs text-foreground bg-background p-2 rounded whitespace-pre-wrap overflow-x-auto">
          {displayed}
        </pre>
        {isLong ? (
          <button
            type="button"
            data-testid="notebook-output-toggle"
            onClick={() => setExpanded((v) => !v)}
            className="mt-1 inline-flex items-center gap-1 text-[11px] text-muted-foreground hover:text-foreground"
          >
            {expanded ? <ChevronDown className="size-3" aria-hidden /> : <ChevronRight className="size-3" aria-hidden />}
            {expanded ? "Collapse output" : `Show all ${lines.length} lines`}
          </button>
        ) : null}
      </div>
    );
  }

  if (output.kind === "image") {
    return (
      <div className="py-1">
        <img
          src={`data:${output.mime};base64,${output.base64}`}
          alt="Cell output"
          className="max-w-full h-auto rounded"
        />
      </div>
    );
  }

  if (output.kind === "html") {
    return (
      <iframe
        data-testid="notebook-output-html"
        sandbox=""
        title="Notebook HTML output"
        srcDoc={buildSandboxedOutputDoc(output.html)}
        referrerPolicy="no-referrer"
        className="w-full min-h-[120px] max-h-[360px] rounded border border-border/60 bg-background"
      />
    );
  }

  if (output.kind === "error") {
    return (
      <div
        data-testid="notebook-output-error"
        className="bg-destructive/10 border border-destructive/40 text-foreground p-2.5 rounded font-mono text-xs whitespace-pre-wrap overflow-x-auto"
      >
        <div className="font-semibold text-destructive mb-1">{output.name}</div>
        <div>{output.message}</div>
      </div>
    );
  }

  return null;
}

function MarkdownCell({ cell }: { cell: NotebookCell }) {
  return (
    <div
      data-testid="notebook-cell"
      data-kind="markdown"
      className="max-w-none text-foreground leading-relaxed px-4 py-2"
    >
      <MarkdownDocument
        text={cell.source}
        components={NOTEBOOK_MARKDOWN_COMPONENTS}
        urlTransform={chatMarkdownUrlTransform}
      />
    </div>
  );
}

function CodeCell({ cell, language }: { cell: NotebookCell; language: string }) {
  const [copied, setCopied] = useState(false);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const executionLabel = cell.executionCount !== null ? `In [${cell.executionCount}]:` : "In [ ]:";
  const normalizedLang = useMemo(
    () => (language ? language.trim().toLowerCase().split(/\s+/)[0] || "python" : "python"),
    [language],
  );
  const highlighted = useMemo(
    () => highlightLines(cell.source, normalizedLang),
    [cell.source, normalizedLang],
  );

  useEffect(
    () => () => {
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
    },
    [],
  );

  const handleCopy = useCallback(() => {
    void copyTextToClipboard(cell.source).then((ok) => {
      if (!ok) return;
      setCopied(true);
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
      copyTimerRef.current = setTimeout(() => setCopied(false), 1500);
    });
  }, [cell.source]);

  return (
    <div
      data-testid="notebook-cell"
      data-kind="code"
      className="group my-2 border border-border bg-card text-card-foreground rounded-md overflow-hidden"
    >
      <div className="relative flex items-start text-xs font-mono">
        <span className="w-16 flex-shrink-0 text-right pr-3 pt-2 text-muted-foreground select-none">
          {executionLabel}
        </span>
        {highlighted ? (
          <pre
            className="flex-1 font-mono text-xs text-foreground p-2 pr-10 overflow-x-auto whitespace-pre hljs-line"
            dangerouslySetInnerHTML={{ __html: highlighted.join("\n") }}
          />
        ) : (
          <pre className="flex-1 font-mono text-xs text-foreground p-2 pr-10 overflow-x-auto whitespace-pre">
            {cell.source}
          </pre>
        )}
        <button
          type="button"
          data-testid="notebook-copy-cell"
          aria-label="Copy cell code"
          title="Copy cell code"
          onClick={handleCopy}
          className="absolute right-1.5 top-1.5 inline-flex size-6 items-center justify-center rounded border border-border/60 bg-background/80 text-muted-foreground opacity-0 transition-opacity group-hover:opacity-100 focus:opacity-100 hover:bg-accent hover:text-foreground"
        >
          {copied ? <Check className="size-3 text-status-success" aria-hidden /> : <Copy className="size-3" aria-hidden />}
        </button>
      </div>

      {cell.outputs.length > 0 && (
        <div className="border-t border-border bg-muted/40 p-3 space-y-2">
          {cell.outputs.map((output, idx) => (
            <OutputItem key={idx} output={output} />
          ))}
        </div>
      )}
    </div>
  );
}

function RawCell({ cell }: { cell: NotebookCell }) {
  return (
    <div
      data-testid="notebook-cell"
      data-kind="raw"
      className="my-2 p-3 bg-muted/40 border border-border rounded-md"
    >
      <pre className="font-mono text-xs text-muted-foreground whitespace-pre-wrap overflow-x-auto">
        {cell.source}
      </pre>
    </div>
  );
}

function cellMatchesQuery(cell: NotebookCell, lowered: string): boolean {
  if (cell.source.toLowerCase().includes(lowered)) return true;
  return cell.outputs.some((out) => {
    if (out.kind === "text") return out.text.toLowerCase().includes(lowered);
    if (out.kind === "error") {
      return out.name.toLowerCase().includes(lowered) || out.message.toLowerCase().includes(lowered);
    }
    if (out.kind === "html") return out.html.toLowerCase().includes(lowered);
    return false;
  });
}

export function FilePreviewNotebook({ text }: { text: string }) {
  const notebook = useMemo(() => parseNotebook(text), [text]);
  const [query, setQuery] = useState("");
  const searchRef = useRef<HTMLInputElement | null>(null);

  const visibleCells = useMemo(() => {
    if (!notebook) return [];
    const indexed = notebook.cells.map((cell, originalIndex) => ({ cell, originalIndex }));
    const trimmed = query.trim().toLowerCase();
    if (!trimmed) return indexed;
    return indexed.filter(({ cell }) => cellMatchesQuery(cell, trimmed));
  }, [notebook, query]);

  const handleKeyDown = useCallback((event: ReactKeyboardEvent<HTMLDivElement>) => {
    if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "f") {
      event.preventDefault();
      event.stopPropagation();
      searchRef.current?.focus();
      searchRef.current?.select();
    }
  }, []);

  if (!notebook) {
    return (
      <div className="p-4 text-center">
        <p data-testid="file-preview-notebook-invalid" className="text-sm text-destructive font-medium">
          Invalid or unreadable Jupyter notebook.
        </p>
      </div>
    );
  }

  return (
    <div
      className="flex h-full min-h-0 w-full flex-col bg-background text-foreground"
      onKeyDown={handleKeyDown}
    >
      <div className="flex h-9 shrink-0 items-center gap-2 border-b border-border bg-card px-2.5">
        <label className="flex h-7 min-w-0 items-center gap-1.5 rounded-md bg-background px-2 focus-within:ring-1 focus-within:ring-ring">
          <Search aria-hidden className="size-3.5 shrink-0 text-muted-foreground" />
          <span className="sr-only">Search notebook cells</span>
          <input
            ref={searchRef}
            type="search"
            data-testid="file-preview-notebook-search"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Escape") {
                event.preventDefault();
                if (query) setQuery("");
                else event.currentTarget.blur();
              }
            }}
            placeholder="Filter cells"
            className="h-6 w-32 min-w-0 bg-transparent text-[12px] text-foreground outline-none placeholder:text-muted-foreground"
          />
        </label>
        <span className="font-mono text-[11px] text-muted-foreground">
          {query.trim()
            ? `${visibleCells.length} / ${notebook.cells.length} cells`
            : `${notebook.cells.length} cells`}
          {notebook.language ? ` · ${notebook.language}` : ""}
        </span>
      </div>
      <div
        data-testid="file-preview-notebook"
        className="selectable min-h-0 w-full flex-1 overflow-y-auto p-4 space-y-3 bg-background text-foreground"
      >
        {visibleCells.map(({ cell, originalIndex }) => {
          if (cell.kind === "markdown") {
            return <MarkdownCell key={originalIndex} cell={cell} />;
          }
          if (cell.kind === "code") {
            return <CodeCell key={originalIndex} cell={cell} language={notebook.language} />;
          }
          return <RawCell key={originalIndex} cell={cell} />;
        })}
      </div>
    </div>
  );
}
