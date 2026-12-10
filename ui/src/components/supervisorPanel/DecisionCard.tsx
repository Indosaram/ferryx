import { Check, ChevronRight, Copy } from "lucide-react";
import { useState, type KeyboardEvent } from "react";

import { cn } from "../../lib/cn";
import { SUPERVISOR_COPY } from "./copy";
import { StatusGlyph } from "./StatusGlyph";
import type { DecisionCardProps } from "./types";

/** Copies `text`; true when the clipboard took it. */
async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard?.writeText(text);
    return Boolean(navigator.clipboard);
  } catch {
    return false;
  }
}

/**
 * The command a decision would run, readable in full on every surface: one truncated line that
 * expands on press (touch has no tooltip), with a copy button.
 */
function CommandBlock({ command, touch }: { command: string; touch?: boolean }) {
  const [expanded, setExpanded] = useState(false);
  const [copied, setCopied] = useState(false);
  return (
    <div
      data-testid="decision-command"
      className={cn(
        "flex items-start gap-1 rounded-md font-mono text-xs",
        touch ? "bg-chat-screen text-chat-foreground-secondary" : "bg-muted text-muted-foreground",
      )}
    >
      <button
        type="button"
        aria-expanded={expanded}
        aria-label={expanded ? "Collapse the command" : "Show the full command"}
        onClick={() => setExpanded((value) => !value)}
        className={cn(
          "min-w-0 flex-1 rounded-md px-2.5 py-1.5 text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          touch && "min-h-11",
          expanded ? "whitespace-pre-wrap break-all" : "truncate",
        )}
      >
        {command}
      </button>
      <button
        type="button"
        aria-label={copied ? "Command copied" : "Copy the command"}
        onClick={() => {
          void copyText(command).then((ok) => {
            setCopied(ok);
            if (ok) window.setTimeout(() => setCopied(false), 1500);
          });
        }}
        className={cn(
          "grid shrink-0 place-items-center rounded-md hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          touch ? "size-11" : "size-7",
        )}
      >
        {copied ? <Check aria-hidden className="size-3.5" /> : <Copy aria-hidden className="size-3.5" />}
      </button>
    </div>
  );
}

/**
 * One decision. Options keep the prompt's own order and number, so "2" here is "2" in the
 * terminal; the recommended one is marked by colour, never moved. On desktop the card takes
 * focus: Enter sends the recommended option and 1..9 the numbered one, only while the card
 * (not the page) has focus. Every answer is held for a few seconds with Cancel before it is sent.
 */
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
  queued,
  onCancelQueued,
  onSendQueuedNow,
}: DecisionCardProps & { readonly showShortcuts?: boolean }) {
  if (
    !recommendation ||
    recommendation.reason.trim() === "" ||
    recommendation.index < 0 ||
    recommendation.index >= options.length
  ) {
    return null;
  }
  const locked = pending || queued != null;

  const onKeyDown = (event: KeyboardEvent<HTMLElement>) => {
    if (touch || event.defaultPrevented || event.nativeEvent.isComposing) return;
    if (event.metaKey || event.ctrlKey || event.altKey) return;
    if (event.key === "Escape" && queued && onCancelQueued) {
      event.preventDefault();
      onCancelQueued();
      return;
    }
    if (locked) return;
    // A focused button handles its own Enter; the card's Enter means the recommended option.
    const onButton = event.target instanceof HTMLElement && event.target.tagName === "BUTTON";
    if (event.key === "Enter" && !event.shiftKey && !onButton) {
      event.preventDefault();
      onAnswer(recommendation.index);
      return;
    }
    if (/^[1-9]$/.test(event.key)) {
      const index = Number(event.key) - 1;
      if (index < options.length) {
        event.preventDefault();
        onAnswer(index);
      }
    }
  };

  return (
    <article
      data-testid="decision-card"
      aria-label={`Decision for ${sessionName}`}
      aria-keyshortcuts={touch ? undefined : "Enter 1 2 3 4 5 6 7 8 9"}
      tabIndex={touch ? undefined : 0}
      onKeyDown={onKeyDown}
      className={cn(
        "group flex flex-col outline-none",
        touch
          ? "gap-3 rounded-[20px] bg-chat-surface-raised p-[18px]"
          : "gap-2.5 rounded-xl border border-border bg-card p-3.5 focus-within:border-ring focus-within:ring-1 focus-within:ring-ring",
      )}
    >
      <button
        type="button"
        onClick={onOpenTerminal}
        aria-label={`Open ${sessionName} terminal`}
        className={cn(
          "flex w-full items-center gap-1.5 rounded-md text-left text-muted-foreground transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          touch ? "-mx-1.5 -my-2 min-h-11 px-1.5 text-[15px] text-chat-foreground-secondary" : "text-xs",
        )}
      >
        <StatusGlyph state="needs" />
        <span className={cn("truncate", touch ? "text-chat-foreground-secondary" : "font-medium text-foreground")}>{sessionName}</span>
        {computer ? <span className="shrink-0">· {computer}</span> : null}
        <span className="flex-1" />
        <ChevronRight aria-hidden className="size-4 shrink-0 text-chat-foreground-tertiary" />
      </button>
      <p
        className={cn(
          "leading-snug text-foreground",
          touch ? "text-[21px] font-bold leading-[27px] tracking-[-0.01em] text-chat-foreground" : "text-[15px] font-semibold",
        )}
      >
        {question}
      </p>
      {command ? <CommandBlock command={command} touch={touch} /> : null}
      <p className={cn("leading-snug", touch ? "text-[15px] leading-[20px] text-chat-foreground-secondary" : "text-xs text-muted-foreground")}>
        <span className={cn("font-medium", touch ? "text-chat-foreground" : "text-foreground")}>
          {`Recommended: ${recommendation.index + 1}. `}
        </span>
        {recommendation.reason}
      </p>
      {queued ? (
        <div
          data-testid="decision-queued"
          className={cn(
            "flex flex-wrap items-center gap-2 rounded-lg bg-primary/10",
            touch ? "px-3.5 py-2.5 text-[15px] text-chat-foreground" : "px-3 py-2 text-xs text-foreground",
          )}
        >
          <span role="status" className="min-w-0 flex-1">
            {`Sending ${queued.index + 1}. ${queued.label} in ${queued.secondsLeft}s`}
          </span>
          <button
            type="button"
            onClick={onCancelQueued}
            className={cn(
              "inline-flex items-center rounded-md bg-secondary font-semibold text-foreground hover:bg-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              touch ? "min-h-11 px-3.5 text-sm" : "h-7 px-3 text-xs",
            )}
          >
            {SUPERVISOR_COPY.cancel}
          </button>
          <button
            type="button"
            onClick={onSendQueuedNow}
            className={cn(
              "inline-flex items-center rounded-md bg-primary font-semibold text-primary-foreground hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              touch ? "min-h-11 px-3.5 text-sm" : "h-7 px-3 text-xs",
            )}
          >
            Send now
          </button>
        </div>
      ) : (
        <div className="flex flex-wrap gap-2 pt-0.5">
          {options.map((label, i) => {
            const primary = i === recommendation.index;
            return (
              <button
                key={i}
                type="button"
                data-primary={primary ? "true" : "false"}
                data-recommended={primary ? "true" : "false"}
                data-option-number={i + 1}
                disabled={locked}
                onClick={() => onAnswer(i)}
                className={cn(
                  "inline-flex items-center justify-center gap-1.5 font-semibold transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50",
                  touch ? "min-h-12 flex-1 rounded-[13px] px-3.5 text-[17px]" : "min-h-8 flex-1 rounded-lg px-3 text-[13px]",
                  primary
                    ? touch
                      ? "bg-chat-primary text-chat-primary-foreground hover:bg-chat-primary/90"
                      : "bg-primary text-primary-foreground hover:bg-primary/90"
                    : touch
                      ? "bg-chat-border/45 text-chat-foreground hover:bg-chat-border/60"
                      : "border border-input bg-secondary text-foreground hover:bg-accent",
                )}
              >
                <span aria-hidden className="tabular-nums opacity-60">{`${i + 1}`}</span>
                <span>{label}</span>
                {showShortcuts && !touch && primary ? (
                  <kbd aria-hidden className="hidden font-sans text-[11px] font-medium opacity-70 group-focus-within:inline">⏎</kbd>
                ) : null}
              </button>
            );
          })}
        </div>
      )}
      {showShortcuts && !touch && !queued ? (
        <p aria-hidden className="hidden text-[11px] text-muted-foreground group-focus-within:block">
          ⏎ recommended · 1–{Math.min(options.length, 9)} pick an option · Esc cancel
        </p>
      ) : null}
      {error ? (
        <p role="alert" data-testid="decision-card-error" className={cn("text-status-warning", touch ? "text-sm" : "text-xs")}>
          {error}
        </p>
      ) : null}
    </article>
  );
}
