import { ChevronRight } from "lucide-react";

import { cn } from "../../lib/cn";
import { StatusGlyph } from "./StatusGlyph";
import type { DecisionCardProps } from "./types";

export function DecisionCard({
  sessionName,
  computer,
  question,
  command,
  options,
  recommendation,
  onAnswer,
  onOpenTerminal,
  pending,
  error,
  touch,
  showShortcuts,
}: DecisionCardProps & { readonly showShortcuts?: boolean }) {
  if (
    !recommendation ||
    recommendation.reason.trim() === "" ||
    recommendation.index < 0 ||
    recommendation.index >= options.length
  ) {
    return null;
  }
  const order = [recommendation.index, ...options.map((_, i) => i).filter((i) => i !== recommendation.index)];

  return (
    <article
      data-testid="decision-card"
      aria-label={`Decision for ${sessionName}`}
      className={cn(
        "flex flex-col",
        touch
          ? "gap-3 rounded-[20px] bg-chat-surface-raised p-4"
          : "gap-2.5 rounded-xl border border-border bg-card p-3.5",
      )}
    >
      <button
        type="button"
        onClick={onOpenTerminal}
        aria-label={`Open ${sessionName} terminal`}
        className={cn(
          "flex w-full items-center gap-1.5 rounded-md text-left text-muted-foreground transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          touch ? "min-h-11 text-[15px]" : "text-xs",
        )}
      >
        <StatusGlyph state="needs" />
        <span className="truncate font-medium text-foreground">{sessionName}</span>
        {computer ? <span className="shrink-0">· {computer}</span> : null}
        <span className="flex-1" />
        <ChevronRight aria-hidden className="size-4 shrink-0 text-muted-foreground" />
      </button>
      <p
        className={cn(
          "font-semibold leading-snug text-foreground",
          touch ? "text-[20px] leading-[26px] tracking-[-0.01em]" : "text-[15px]",
        )}
      >
        {question}
      </p>
      {command ? (
        <p
          title={command}
          className="truncate rounded-md bg-muted px-2.5 py-1.5 font-mono text-xs text-muted-foreground"
        >
          {command}
        </p>
      ) : null}
      <p className={cn("leading-snug text-muted-foreground", touch ? "text-[15px]" : "text-xs")}>
        <span className="font-medium text-foreground">Recommended: </span>
        {recommendation.reason}
      </p>
      <div className="flex flex-wrap gap-2">
        {order.map((i, pos) => {
          const primary = i === recommendation.index;
          const shortcut = showShortcuts ? (pos === 0 ? "⏎" : pos === 1 ? "⌘⌫" : null) : null;
          return (
            <button
              key={i}
              type="button"
              data-primary={primary ? "true" : "false"}
              data-recommended={primary ? "true" : "false"}
              disabled={pending}
              onClick={() => onAnswer(i)}
              className={cn(
                "inline-flex items-center justify-center gap-1.5 font-semibold transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50",
                touch ? "min-h-12 flex-1 rounded-[13px] px-3.5 text-[16px]" : "min-h-8 flex-1 rounded-lg px-3 text-[13px]",
                primary
                  ? "bg-primary text-primary-foreground hover:bg-primary/90"
                  : "border border-input bg-secondary text-foreground hover:bg-accent",
              )}
            >
              <span>{options[i]}</span>
              {shortcut ? <kbd className="font-sans text-[11px] font-medium opacity-70">{shortcut}</kbd> : null}
            </button>
          );
        })}
      </div>
      {error ? (
        <p role="alert" data-testid="decision-card-error" className={cn("text-status-warning", touch ? "text-sm" : "text-xs")}>
          {error}
        </p>
      ) : null}
    </article>
  );
}
