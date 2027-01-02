import { memo } from "react";
import {
  AlertTriangle,
  CheckCircle2,
  FileText,
  GitBranch,
  Info,
  Loader2,
  PauseCircle,
  Table2,
  X,
  XCircle,
} from "lucide-react";

import { cn } from "../lib/cn";
import { MermaidCodeBlock } from "../remote/chat/messages/mermaidBlock";
import { MarkdownDocument } from "./markdown/MarkdownDocument";

export type RichProgressStatus = "running" | "done" | "error" | "paused";
export type RichCardStatus = "info" | "success" | "warning" | "error" | "running";

export type RichStatusField = {
  readonly label: string;
  readonly value: string;
};

type RichBlockBase = {
  readonly id: string;
  readonly title?: string | null;
  readonly updatedSeq?: number;
};

export type TerminalRichBlock =
  | (RichBlockBase & {
      readonly kind: "markdown";
      readonly body: string;
    })
  | (RichBlockBase & {
      readonly kind: "mermaid";
      readonly diagram: string;
    })
  | (RichBlockBase & {
      readonly kind: "table";
      readonly columns: readonly string[];
      readonly rows: readonly (readonly string[])[];
    })
  | (RichBlockBase & {
      readonly kind: "progress";
      readonly value?: number | null;
      readonly label?: string | null;
      readonly status?: RichProgressStatus;
    })
  | (RichBlockBase & {
      readonly kind: "status_card";
      readonly status?: RichCardStatus;
      readonly summary?: string | null;
      readonly fields?: readonly RichStatusField[];
    });

export type TerminalRichBlockCardProps = {
  readonly block: TerminalRichBlock;
  readonly onDismiss?: (id: string) => void;
  readonly className?: string;
};

// Defense-in-depth mirrors `crates/ferryx-terminal/src/rich_blocks.rs` so even blocks constructed
// directly in TypeScript never render bidi overrides, control chars, `<script>` tags, or `javascript:` URLs.
// eslint-disable-next-line no-control-regex
const SINGLE_LINE_CONTROL_RE = /[\u0000-\u001f\u007f-\u009f]/g;
// eslint-disable-next-line no-control-regex
const MULTILINE_CONTROL_RE = /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f-\u009f]/g;
const BIDI_AND_FORMAT_RE =
  /[\u00ad\u0600-\u0605\u061c\u06dd\u070f\u0890\u0891\u08e2\u180e\u200b-\u200f\u202a-\u202e\u2060-\u2064\u2066-\u206f\ufeff\ufff9-\ufffb]|\u{e0001}|[\u{e0020}-\u{e007f}]/gu;
const DANGEROUS_PAIRED_HTML_RE = /<\s*(script|style|iframe|object|noscript)\b[^>]*>[\s\S]*?(?:<\s*\/\s*\1\s*>|$)/gi;
const DANGEROUS_STRAY_HTML_RE = /<\s*\/?\s*(script|style|iframe|object|noscript|embed|applet|base|meta|link|form)\b[^>]*>/gi;
const DANGEROUS_URL_SCHEME_RE =
  /(?:j\s*a\s*v\s*a\s*s\s*c\s*r\s*i\s*p\s*t\s*:|v\s*b\s*s\s*c\s*r\s*i\s*p\s*t\s*:|d\s*a\s*t\s*a\s*:\s*t\s*e\s*x\s*t\s*\/\s*h\s*t\s*m\s*l)/gi;

function stripDangerousPatterns(input: string): string {
  let current = input;
  // First collapse paired dangerous elements to a fixed point so nested evasions like
  // `<scr<script></script>ipt>evil</script>` strip the outer script body too.
  for (let pass = 0; pass < 4; pass += 1) {
    const next = current.replace(DANGEROUS_PAIRED_HTML_RE, "");
    if (next === current) break;
    current = next;
  }
  for (let pass = 0; pass < 4; pass += 1) {
    const next = current
      .replace(DANGEROUS_STRAY_HTML_RE, "")
      .replace(DANGEROUS_URL_SCHEME_RE, "");
    if (next === current) break;
    current = next;
  }
  return current;
}

export function sanitizeRichBlockText(text: string): string {
  return stripDangerousPatterns(
    text.replace(SINGLE_LINE_CONTROL_RE, "").replace(BIDI_AND_FORMAT_RE, ""),
  ).trim();
}

export function sanitizeRichBlockMultiline(text: string): string {
  return stripDangerousPatterns(
    text
      .replace(/\r\n?/g, "\n")
      .replace(MULTILINE_CONTROL_RE, "")
      .replace(BIDI_AND_FORMAT_RE, ""),
  );
}

function clampPercent(value: number | null | undefined): number | null {
  if (typeof value !== "number" || !Number.isFinite(value)) return null;
  return Math.max(0, Math.min(100, Math.round(value)));
}

function kindMeta(kind: TerminalRichBlock["kind"]) {
  switch (kind) {
    case "markdown":
      return { label: "Markdown", Icon: FileText };
    case "mermaid":
      return { label: "Diagram", Icon: GitBranch };
    case "table":
      return { label: "Table", Icon: Table2 };
    case "progress":
      return { label: "Progress", Icon: Loader2 };
    case "status_card":
      return { label: "Status", Icon: Info };
  }
}

function progressTone(status: RichProgressStatus) {
  switch (status) {
    case "done":
      return { bar: "bg-emerald-500", badge: "text-emerald-600 dark:text-emerald-400", label: "Done", Icon: CheckCircle2 };
    case "error":
      return { bar: "bg-destructive", badge: "text-destructive", label: "Error", Icon: XCircle };
    case "paused":
      return { bar: "bg-amber-500", badge: "text-amber-600 dark:text-amber-400", label: "Paused", Icon: PauseCircle };
    case "running":
      return { bar: "bg-primary", badge: "text-primary", label: "Running", Icon: Loader2 };
  }
}

function statusCardTone(status: RichCardStatus) {
  switch (status) {
    case "success":
      return {
        border: "border-emerald-500/35",
        badge: "bg-emerald-500/15 text-emerald-700 dark:text-emerald-300",
        label: "Success",
        Icon: CheckCircle2,
      };
    case "warning":
      return {
        border: "border-amber-500/35",
        badge: "bg-amber-500/15 text-amber-700 dark:text-amber-300",
        label: "Warning",
        Icon: AlertTriangle,
      };
    case "error":
      return {
        border: "border-destructive/40",
        badge: "bg-destructive/15 text-destructive",
        label: "Error",
        Icon: XCircle,
      };
    case "running":
      return {
        border: "border-primary/40",
        badge: "bg-primary/15 text-primary",
        label: "Running",
        Icon: Loader2,
      };
    case "info":
      return {
        border: "border-border",
        badge: "bg-muted text-muted-foreground",
        label: "Info",
        Icon: Info,
      };
  }
}

/**
 * Pure React renderer for one OSC 7502 declarative rich block (`markdown`, `mermaid`, `table`,
 * `progress`, `status_card`). Reuses Ferryx's safe Markdown and Mermaid components and never
 * mounts raw author HTML or executable URLs.
 */
export const TerminalRichBlockCard = memo(function TerminalRichBlockCard({
  block,
  onDismiss,
  className,
}: TerminalRichBlockCardProps) {
  const safeTitle = block.title ? sanitizeRichBlockText(block.title) : "";
  const { label: kindLabel, Icon: KindIcon } = kindMeta(block.kind);
  const cardBorder =
    block.kind === "status_card" ? statusCardTone(block.status ?? "info").border : "border-border";

  return (
    <section
      data-testid="terminal-rich-block-card"
      data-block-id={block.id}
      data-block-kind={block.kind}
      aria-label={safeTitle || `${kindLabel} block`}
      className={cn(
        "overflow-hidden rounded-lg border bg-card text-card-foreground shadow-sm",
        cardBorder,
        className,
      )}
    >
      <header className="flex items-center justify-between gap-2 border-b border-border/70 bg-muted/35 px-3 py-1.5 text-xs">
        <div className="flex min-w-0 items-center gap-1.5">
          <KindIcon aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
          <span className="truncate font-medium text-foreground">{safeTitle || kindLabel}</span>
          {safeTitle ? (
            <span className="shrink-0 rounded bg-muted px-1.5 py-0.5 text-[10px] font-medium uppercase tracking-wide text-muted-foreground">
              {kindLabel}
            </span>
          ) : null}
        </div>
        {onDismiss ? (
          <button
            type="button"
            data-testid="terminal-rich-block-dismiss"
            aria-label={`Dismiss ${safeTitle || kindLabel}`}
            onClick={() => onDismiss(block.id)}
            className="rounded p-0.5 text-muted-foreground hover:bg-accent hover:text-foreground"
          >
            <X aria-hidden="true" className="size-3.5" />
          </button>
        ) : null}
      </header>

      <div className="selectable p-3 text-xs">
        {block.kind === "markdown" ? (
          <MarkdownDocument
            text={sanitizeRichBlockMultiline(block.body)}
            variant="document"
            className="leading-relaxed"
          />
        ) : null}

        {block.kind === "mermaid" ? (
          <MermaidCodeBlock code={sanitizeRichBlockMultiline(block.diagram)} />
        ) : null}

        {block.kind === "table" ? (
          <div className="overflow-x-auto rounded-md border border-border/70">
            <table className="w-full border-collapse text-left text-xs">
              <thead>
                <tr className="border-b border-border bg-muted/50">
                  {block.columns.map((column, colIdx) => (
                    <th key={`col-${colIdx}`} className="px-2.5 py-1.5 font-medium text-foreground">
                      {sanitizeRichBlockText(column)}
                    </th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {block.rows.length === 0 ? (
                  <tr>
                    <td
                      colSpan={Math.max(1, block.columns.length)}
                      className="px-2.5 py-2 text-center text-muted-foreground"
                    >
                      No rows
                    </td>
                  </tr>
                ) : (
                  block.rows.map((row, rowIdx) => (
                    <tr key={`row-${rowIdx}`} className="border-b border-border/50 last:border-b-0">
                      {block.columns.map((_, colIdx) => (
                        <td key={`cell-${rowIdx}-${colIdx}`} className="px-2.5 py-1.5 align-top">
                          {sanitizeRichBlockText(row[colIdx] ?? "")}
                        </td>
                      ))}
                    </tr>
                  ))
                )}
              </tbody>
            </table>
          </div>
        ) : null}

        {block.kind === "progress" ? (() => {
          const percent = clampPercent(block.value);
          const status = block.status ?? "running";
          const tone = progressTone(status);
          const StatusIcon = tone.Icon;
          const safeLabel = block.label ? sanitizeRichBlockText(block.label) : "";
          return (
            <div className="space-y-2" data-testid="rich-block-progress">
              <div className="flex items-center justify-between gap-2">
                <span className="inline-flex min-w-0 items-center gap-1.5 text-foreground">
                  <StatusIcon
                    aria-hidden="true"
                    className={cn("size-3.5 shrink-0", tone.badge, status === "running" && "animate-spin")}
                  />
                  <span className="truncate">{safeLabel || tone.label}</span>
                </span>
                <span className={cn("shrink-0 font-mono text-[11px] font-medium", tone.badge)}>
                  {percent !== null ? `${percent}%` : tone.label}
                </span>
              </div>
              <div
                role="progressbar"
                aria-label={safeTitle || safeLabel || "Progress"}
                aria-valuemin={0}
                aria-valuemax={100}
                aria-valuenow={percent ?? undefined}
                className="h-2 w-full overflow-hidden rounded-full bg-muted"
              >
                <div
                  className={cn(
                    "h-full rounded-full transition-all",
                    tone.bar,
                    percent === null && "w-1/3 animate-pulse",
                  )}
                  style={percent !== null ? { width: `${percent}%` } : undefined}
                />
              </div>
            </div>
          );
        })() : null}

        {block.kind === "status_card" ? (() => {
          const status = block.status ?? "info";
          const tone = statusCardTone(status);
          const StatusIcon = tone.Icon;
          const safeSummary = block.summary ? sanitizeRichBlockText(block.summary) : "";
          const fields = block.fields ?? [];
          return (
            <div className="space-y-2.5" data-testid="rich-block-status-card" data-status={status}>
              <div className="flex items-center gap-2">
                <span
                  className={cn(
                    "inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-medium",
                    tone.badge,
                  )}
                >
                  <StatusIcon
                    aria-hidden="true"
                    className={cn("size-3", status === "running" && "animate-spin")}
                  />
                  {tone.label}
                </span>
                {safeSummary ? <span className="text-foreground">{safeSummary}</span> : null}
              </div>
              {fields.length > 0 ? (
                <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1 rounded-md border border-border/60 bg-muted/25 px-2.5 py-2">
                  {fields.map((field, idx) => (
                    <div key={`field-${idx}`} className="contents">
                      <dt className="font-medium text-muted-foreground">
                        {sanitizeRichBlockText(field.label)}
                      </dt>
                      <dd className="break-words font-mono text-foreground">
                        {sanitizeRichBlockText(field.value)}
                      </dd>
                    </div>
                  ))}
                </dl>
              ) : null}
            </div>
          );
        })() : null}
      </div>
    </section>
  );
});
