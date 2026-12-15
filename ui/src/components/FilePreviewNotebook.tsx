import { useMemo } from "react";
import ReactMarkdown, { type Components } from "react-markdown";
import remarkGfm from "remark-gfm";

import { openExternalUrl } from "../lib/browserTauri";
import { parseNotebook, type NotebookCell, type NotebookOutput } from "../lib/ipynbParse";

function isHttpUrl(value: string): boolean {
  try {
    const parsed = new URL(value);
    return parsed.protocol === "http:" || parsed.protocol === "https:";
  } catch {
    return false;
  }
}

/**
 * Notebook Markdown is file content, not app chrome: links are buttons (never
 * `<a href>`, which middle click / drag could still navigate the webview with) that
 * hand http(s) targets to the system browser; anything else is inert text. Images
 * render only inline data URIs. No typography plugin is installed, so elements get
 * explicit Tailwind classes instead of relying on `prose`. Every color is a semantic
 * theme token so notebooks follow Light, Dark and custom themes like the rest of the app.
 */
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
  li: ({ children }) => <li className="pl-1">{children}</li>,
  pre: ({ children }) => (
    <pre className="my-2 overflow-x-auto rounded bg-muted p-2 font-mono text-xs text-foreground [&>code]:bg-transparent [&>code]:p-0">
      {children}
    </pre>
  ),
  code: ({ className, children }) => (
    <code className={`rounded bg-muted px-1 py-0.5 font-mono text-[0.85em] text-foreground${className ? ` ${className}` : ""}`}>
      {children}
    </code>
  ),
};

function OutputItem({ output }: { output: NotebookOutput }) {
  if (output.kind === "text") {
    return (
      <pre className="font-mono text-xs text-foreground bg-background p-2 rounded whitespace-pre-wrap overflow-x-auto">
        {output.text}
      </pre>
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
      <ReactMarkdown remarkPlugins={[remarkGfm]} skipHtml components={NOTEBOOK_MARKDOWN_COMPONENTS}>
        {cell.source}
      </ReactMarkdown>
    </div>
  );
}

function CodeCell({ cell }: { cell: NotebookCell }) {
  const executionLabel = cell.executionCount !== null ? `In [${cell.executionCount}]:` : "In [ ]:";

  return (
    <div
      data-testid="notebook-cell"
      data-kind="code"
      className="my-2 border border-border bg-card text-card-foreground rounded-md overflow-hidden"
    >
      <div className="flex items-start text-xs font-mono">
        <span className="w-16 flex-shrink-0 text-right pr-3 pt-2 text-muted-foreground select-none">
          {executionLabel}
        </span>
        <pre className="flex-1 font-mono text-xs text-foreground p-2 overflow-x-auto whitespace-pre">
          {cell.source}
        </pre>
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

export function FilePreviewNotebook({ text }: { text: string }) {
  const notebook = useMemo(() => parseNotebook(text), [text]);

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
      data-testid="file-preview-notebook"
      className="selectable w-full h-full overflow-y-auto p-4 space-y-3 bg-background text-foreground"
    >
      {notebook.cells.map((cell, idx) => {
        if (cell.kind === "markdown") {
          return <MarkdownCell key={idx} cell={cell} />;
        }
        if (cell.kind === "code") {
          return <CodeCell key={idx} cell={cell} />;
        }
        return <RawCell key={idx} cell={cell} />;
      })}
    </div>
  );
}
