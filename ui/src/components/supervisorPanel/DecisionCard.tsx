import { Check, ChevronRight, Copy } from "lucide-react";
import { useEffect, useRef, useState, type FormEvent, type KeyboardEvent, type ReactNode } from "react";
import { localized, tr } from "../../mail/app/i18n/language";

const DECISION_COPY = localized({
  en: {
    collapseCommand: "Collapse the command",
    showCommand: "Show the full command",
    commandCopied: "Command copied",
    copyCommand: "Copy the command",
    askedTimes: (count: number) => `Asked ${count} times`,
    replyTo: "Reply to",
    writeReply: "Write a reply",
    send: "Send",
    reply: "Reply",
    questionFrom: (name: string) => `Question from ${name}`,
    openTerminal: (name: string) => `Open ${name} terminal`,
    decisionFor: (name: string) => `Decision for ${name}`,
    noRecommendation: "No recommendation. ",
    recommended: (index: number) => `Recommended: ${index}. `,
    sendingIn: (index: number, label: string, seconds: number) => `Sending ${index}. ${label} in ${seconds}s`,
    sendNow: "Send now",
    recommendedKey: "⏎ recommended · ",
    pickHint: (last: number) => `1–${last} pick an option · Esc cancel`,
  },
  ko: {
    collapseCommand: "명령 접기",
    showCommand: "명령 전체 보기",
    commandCopied: "명령을 복사했습니다",
    copyCommand: "명령 복사",
    askedTimes: (count: number) => `${count}회 질문`,
    replyTo: "답장:",
    writeReply: "답장 쓰기",
    send: "보내기",
    reply: "답장",
    questionFrom: (name: string) => `${name}의 질문`,
    openTerminal: (name: string) => `${name} 터미널 열기`,
    decisionFor: (name: string) => `${name}의 결정`,
    noRecommendation: "추천 없음. ",
    recommended: (index: number) => `추천: ${index}. `,
    sendingIn: (index: number, label: string, seconds: number) => `${seconds}초 후 보냄: ${index}. ${label}`,
    sendNow: "지금 보내기",
    recommendedKey: "⏎ 추천 · ",
    pickHint: (last: number) => `1–${last} 선택 · Esc 취소`,
  },
});

import { cn } from "../../lib/cn";
import type { PromptOrigin } from "../../lib/supervisorPanel/contract";
import {
  decisionShortcutIndex,
  useDecisionCardChrome,
} from "../../remote/chat/DockedDecisionShelf";
import { ErrorNote } from "../ui/ErrorNote";
import { SUPERVISOR_COPY } from "./copy";
import { StatusGlyph } from "./StatusGlyph";
import type { DecisionCardProps } from "./types";

/** A phone option reads like a list row: body text from the left edge, however many lines it takes. */
const TOUCH_OPTION = "min-h-12 flex-1 items-baseline gap-2.5 rounded-xl px-3.5 py-3 text-left text-[15px] font-normal leading-[1.45]";
const POINTER_OPTION = "min-h-8 flex-1 items-center justify-center gap-1.5 rounded-lg px-3 text-[13px] font-semibold";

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
  // A command of several lines opens in full: one truncated line would hide most of it.
  const [expanded, setExpanded] = useState(() => command.includes("\n"));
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
        aria-label={expanded ? DECISION_COPY.collapseCommand : DECISION_COPY.showCommand}
        onClick={() => setExpanded((value) => !value)}
        className={cn(
          "min-w-0 flex-1 rounded-md px-2.5 py-1.5 text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          touch && "min-h-11",
          expanded ? "max-h-56 overflow-auto whitespace-pre-wrap break-all" : "truncate",
        )}
      >
        {command}
      </button>
      <button
        type="button"
        aria-label={copied ? DECISION_COPY.commandCopied : DECISION_COPY.copyCommand}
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

/** A guard stopped or flagged what this card would do. */
export interface DecisionGuard {
  readonly kind: "blocked" | "warning";
  readonly message: string;
}

/** Optional additions; every existing caller compiles and renders exactly as before without them. */
export interface DecisionCardExtraProps {
  readonly showShortcuts?: boolean;
  /** `inboxAsk` draws an agent's inbox question; `inboxSecret` delegates to `renderSecretRequest`. */
  readonly origin?: PromptOrigin;
  /** How many times the agent asked the same thing; a badge shows when above one. */
  readonly repeatCount?: number;
  /** The card takes a typed answer besides its options. */
  readonly allowFreeText?: boolean;
  readonly onReply?: (text: string) => void;
  /** What a typed answer does on this prompt, e.g. "Deny with feedback". */
  readonly replyLabel?: string;
  /** A blocked guard disables every answer; a warning only says why to look twice. */
  readonly guard?: DecisionGuard | null;
  /** The secret request card (Todo 23's `SecretRequestCard`) for an `inboxSecret` prompt. */
  readonly renderSecretRequest?: () => ReactNode;
}

function GuardBanner({ guard, touch }: { guard: DecisionGuard; touch?: boolean }) {
  return (
    <p
      role={guard.kind === "blocked" ? "alert" : "note"}
      data-testid="decision-guard"
      data-guard={guard.kind}
      className={cn(
        "rounded-lg bg-status-warning-container text-status-warning-on",
        touch ? "px-3.5 py-2.5 text-phone-body" : "px-3 py-2 text-xs",
      )}
    >
      <span className="font-semibold">
        {guard.kind === "blocked" ? "Blocked by a guard: " : "Check first: "}
      </span>
      {guard.message}
    </p>
  );
}

function RepeatBadge({ count, touch }: { count: number; touch?: boolean }) {
  return (
    <span
      data-testid="decision-repeat"
      aria-label={DECISION_COPY.askedTimes(count)}
      className={cn(
        "shrink-0 rounded-full px-1.5 tabular-nums",
        touch ? "bg-chat-border/45 text-phone-label text-chat-foreground-secondary" : "bg-secondary text-xs text-muted-foreground",
      )}
    >
      {`×${count}`}
    </span>
  );
}

/** The typed answer of a card that takes one. `label` names what sending does, when it is not a plain reply. */
function ReplyForm({
  sessionName,
  label,
  touch,
  locked,
  value,
  onChange,
  onSubmit,
}: {
  sessionName: string;
  label?: string;
  touch?: boolean;
  locked: boolean;
  value: string;
  onChange: (value: string) => void;
  onSubmit: (event: FormEvent) => void;
}) {
  return (
    <form onSubmit={onSubmit} className="flex items-center gap-2">
      <textarea
        rows={2}
        aria-label={`${label ?? DECISION_COPY.replyTo} ${sessionName}`}
        value={value}
        disabled={locked}
        onChange={(event) => onChange(event.target.value)}
        onKeyDown={(event) => {
          // Enter sends as in the chat's message box; Shift+Enter and an IME's own Enter stay text.
          if (event.key !== "Enter" || event.shiftKey || event.nativeEvent.isComposing) return;
          event.preventDefault();
          event.currentTarget.form?.requestSubmit();
        }}
        placeholder={label ?? DECISION_COPY.writeReply}
        className={cn(
          "min-w-0 flex-1 resize-none rounded-lg border border-input bg-background px-3 py-1.5 text-foreground placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50",
          touch ? "min-h-11 text-phone-input" : "min-h-8 text-[13px]",
        )}
      />
      <button
        type="submit"
        disabled={locked || value.trim() === ""}
        className={cn(
          "inline-flex items-center rounded-md bg-primary font-semibold text-primary-foreground hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50",
          touch ? "min-h-11 px-3.5 text-sm" : "h-8 px-3 text-xs",
        )}
      >
        {label ? DECISION_COPY.send : DECISION_COPY.reply}
      </button>
    </form>
  );
}

/**
 * An agent's inbox question. It needs no recommendation; it is answered exactly once, by an
 * option or (when allowed) a free-text reply, and every control locks after the first answer.
 */
function InboxAskCard({
  sessionName,
  computer,
  question,
  options,
  onAnswer,
  onOpenTerminal,
  pending,
  error,
  touch,
  repeatCount,
  allowFreeText,
  onReply,
  guard,
}: DecisionCardProps & DecisionCardExtraProps) {
  const shelfChrome = useDecisionCardChrome();
  const inShelf = shelfChrome !== null;
  const cardRef = useRef<HTMLElement | null>(null);
  const [answered, setAnswered] = useState(false);
  const [reply, setReply] = useState("");
  const locked = answered || pending === true || guard?.kind === "blocked";

  useEffect(() => {
    if (locked || options.length === 0) return;
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      const idx = decisionShortcutIndex(event, cardRef.current);
      if (idx === null || idx >= options.length) return;
      event.preventDefault();
      setAnswered(true);
      onAnswer(idx);
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [locked, onAnswer, options.length]);

  const submitReply = (event: FormEvent) => {
    event.preventDefault();
    const text = reply.trim();
    if (locked || !text || !onReply) return;
    setAnswered(true);
    onReply(text);
  };
  return (
    <article
      ref={cardRef}
      data-testid="decision-card"
      data-origin="inboxAsk"
      aria-label={DECISION_COPY.questionFrom(sessionName)}
      className={cn(
        "flex flex-col",
        touch ? "gap-3 rounded-[20px] bg-chat-surface-raised p-[18px]" : "gap-2.5 rounded-xl border border-border bg-card p-3.5",
        shelfChrome,
      )}
    >
      <button
        type="button"
        onClick={onOpenTerminal}
        aria-label={DECISION_COPY.openTerminal(sessionName)}
        className={cn(
          "flex w-full items-center gap-1.5 rounded-md text-left transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          touch
            ? "-mx-1.5 -my-2 min-h-11 px-1.5 text-phone-body text-chat-foreground-secondary hover:text-chat-foreground"
            : inShelf
              ? "text-xs text-chat-foreground-secondary hover:text-chat-foreground"
              : "text-xs text-muted-foreground hover:text-foreground",
        )}
      >
        <StatusGlyph state="needs" />
        <span className={cn("truncate", touch ? "text-chat-foreground-secondary" : inShelf ? "font-medium text-chat-foreground" : "font-medium text-foreground")}>{sessionName}</span>
        {computer ? <span className="shrink-0">· {computer}</span> : null}
        {repeatCount !== undefined && repeatCount > 1 ? <RepeatBadge count={repeatCount} touch={touch} /> : null}
        <span className="flex-1" />
        <ChevronRight aria-hidden className="size-4 shrink-0 text-chat-foreground-tertiary" />
      </button>
      <p
        className={cn(
          "leading-snug",
          touch ? "break-keep text-phone-title font-semibold text-chat-foreground [overflow-wrap:anywhere]" : inShelf ? "text-[15px] font-semibold text-chat-foreground" : "text-[15px] font-semibold text-foreground",
        )}
      >
        {question}
      </p>
      {guard ? <GuardBanner guard={guard} touch={touch} /> : null}
      {options.length > 0 ? (
        <div className={cn("flex gap-2 pt-0.5", touch && options.length > 2 ? "flex-col" : "flex-wrap")}>
          {options.map((label, i) => (
            <button
              key={i}
              type="button"
              data-option-number={i + 1}
              disabled={locked}
              onClick={() => {
                if (locked) return;
                setAnswered(true);
                onAnswer(i);
              }}
              className={cn(
                "inline-flex transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50",
                touch
                  ? cn(TOUCH_OPTION, "bg-chat-border/45 text-chat-foreground hover:bg-chat-border/60")
                  : cn(POINTER_OPTION, "border border-input bg-secondary text-foreground hover:bg-accent"),
              )}
            >
              <span aria-hidden className="tabular-nums opacity-60">{`${i + 1}`}</span>
              <span className={touch ? "min-w-0 break-keep [overflow-wrap:anywhere]" : undefined}>{label}</span>
            </button>
          ))}
        </div>
      ) : null}
      {allowFreeText && onReply ? (
        <ReplyForm
          sessionName={sessionName}
          touch={touch}
          locked={locked}
          value={reply}
          onChange={setReply}
          onSubmit={submitReply}
        />
      ) : null}
      {answered ? (
        <p role="status" className={cn(touch ? "text-sm text-chat-foreground-secondary" : "text-xs text-muted-foreground")}>
          {tr("Answer sent.", "답변을 보냈습니다.")}
        </p>
      ) : null}
      {error ? (
        <ErrorNote
          error={error}
          data-testid="decision-card-error"
          className={cn("text-status-warning", touch ? "text-sm" : "text-xs")}
        />
      ) : null}
    </article>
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
  ...extra
}: DecisionCardProps & DecisionCardExtraProps) {
  const shelfChrome = useDecisionCardChrome();
  const inShelf = shelfChrome !== null;
  const { origin, guard, repeatCount, renderSecretRequest, allowFreeText, onReply, replyLabel } = extra;
  const [reply, setReply] = useState("");
  if (origin === "inboxSecret") return renderSecretRequest ? <>{renderSecretRequest()}</> : null;
  if (origin === "inboxAsk") {
    return (
      <InboxAskCard
        {...extra}
        {...{ sessionName, computer, question, command, options, recommendation, onAnswer, onOpenTerminal, pending, error, touch }}
      />
    );
  }
  if (
    !recommendation ||
    recommendation.reason.trim() === "" ||
    (recommendation.index !== null && (recommendation.index < 0 || recommendation.index >= options.length))
  ) {
    return null;
  }
  const locked = pending || queued != null || guard?.kind === "blocked";

  const onKeyDown = (event: KeyboardEvent<HTMLElement>) => {
    if (touch || event.defaultPrevented || event.nativeEvent.isComposing) return;
    if (event.metaKey || event.ctrlKey || event.altKey) return;
    // Digits and Enter typed into the reply field are text, not a choice.
    if (event.target instanceof HTMLTextAreaElement) return;
    if (event.key === "Escape" && queued && onCancelQueued) {
      event.preventDefault();
      onCancelQueued();
      return;
    }
    if (locked) return;
    // A focused button handles its own Enter; the card's Enter means the recommended option.
    const onButton = event.target instanceof HTMLElement && event.target.tagName === "BUTTON";
    if (event.key === "Enter" && !event.shiftKey && !onButton && recommendation.index !== null) {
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
      aria-label={DECISION_COPY.decisionFor(sessionName)}
      aria-keyshortcuts={touch ? undefined : "Enter 1 2 3 4 5 6 7 8 9"}
      tabIndex={touch ? undefined : 0}
      onKeyDown={onKeyDown}
      className={cn(
        "group flex flex-col outline-none",
        touch
          ? "gap-3 rounded-[20px] bg-chat-surface-raised p-[18px]"
          : "gap-2.5 rounded-xl border border-border bg-card p-3.5 focus-within:border-ring focus-within:ring-1 focus-within:ring-ring",
        shelfChrome,
      )}
    >
      <button
        type="button"
        onClick={onOpenTerminal}
        aria-label={DECISION_COPY.openTerminal(sessionName)}
        className={cn(
          "flex w-full items-center gap-1.5 rounded-md text-left transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          touch
            ? "-mx-1.5 -my-2 min-h-11 px-1.5 text-phone-body text-chat-foreground-secondary hover:text-chat-foreground"
            : inShelf
              ? "text-xs text-chat-foreground-secondary hover:text-chat-foreground"
              : "text-xs text-muted-foreground hover:text-foreground",
        )}
      >
        <StatusGlyph state="needs" />
        <span className={cn("truncate", touch ? "text-chat-foreground-secondary" : inShelf ? "font-medium text-chat-foreground" : "font-medium text-foreground")}>{sessionName}</span>
        {computer ? <span className="shrink-0">· {computer}</span> : null}
        {repeatCount !== undefined && repeatCount > 1 ? <RepeatBadge count={repeatCount} touch={touch} /> : null}
        <span className="flex-1" />
        <ChevronRight aria-hidden className="size-4 shrink-0 text-chat-foreground-tertiary" />
      </button>
      <p
        className={cn(
          "leading-snug",
          touch ? "break-keep text-phone-title font-semibold text-chat-foreground [overflow-wrap:anywhere]" : inShelf ? "text-[15px] font-semibold text-chat-foreground" : "text-[15px] font-semibold text-foreground",
        )}
      >
        {question}
      </p>
      {command ? <CommandBlock command={command} touch={touch} /> : null}
      {guard ? <GuardBanner guard={guard} touch={touch} /> : null}
      <p className={cn("leading-snug", touch ? "text-phone-body text-chat-foreground-secondary" : inShelf ? "text-xs text-chat-foreground-secondary" : "text-xs text-muted-foreground")}>
        <span className={cn("font-medium", touch || inShelf ? "text-chat-foreground" : "text-foreground")}>
          {recommendation.index === null ? DECISION_COPY.noRecommendation : DECISION_COPY.recommended(recommendation.index + 1)}
        </span>
        {recommendation.reason}
      </p>
      {queued ? (
        <div
          data-testid="decision-queued"
          className={cn(
            "flex flex-wrap items-center gap-2 rounded-lg bg-primary/10",
            touch ? "px-3.5 py-2.5 text-phone-body text-chat-foreground" : "px-3 py-2 text-xs text-foreground",
          )}
        >
          <span role="status" className="min-w-0 flex-1">
            {DECISION_COPY.sendingIn(queued.index + 1, queued.label, queued.secondsLeft)}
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
            {DECISION_COPY.sendNow}
          </button>
        </div>
      ) : (
        <div className={cn("flex gap-2 pt-0.5", touch && options.length > 2 ? "flex-col" : "flex-wrap")}>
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
                  "inline-flex transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50",
                  touch ? TOUCH_OPTION : POINTER_OPTION,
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
                <span className={touch ? "min-w-0 break-keep [overflow-wrap:anywhere]" : undefined}>{label}</span>
                {showShortcuts && !touch && primary ? (
                  <kbd aria-hidden className="hidden font-sans text-xs font-medium opacity-70 group-focus-within:inline">⏎</kbd>
                ) : null}
              </button>
            );
          })}
        </div>
      )}
      {allowFreeText && onReply && !queued ? (
        <ReplyForm
          sessionName={sessionName}
          label={replyLabel}
          touch={touch}
          locked={locked}
          value={reply}
          onChange={setReply}
          onSubmit={(event) => {
            event.preventDefault();
            const text = reply.trim();
            if (!locked && text) onReply(text);
          }}
        />
      ) : null}
      {showShortcuts && !touch && !queued ? (
        // Always takes its line: a hint that appeared on focus moved the buttons out from under the pointer mid-click.
        <p aria-hidden className="invisible text-xs text-muted-foreground group-focus-within:visible">
          {recommendation.index !== null ? DECISION_COPY.recommendedKey : ""}{DECISION_COPY.pickHint(Math.min(options.length, 9))}
        </p>
      ) : null}
      {error ? (
        <ErrorNote
          error={error}
          data-testid="decision-card-error"
          className={cn("text-status-warning", touch ? "text-sm" : "text-xs")}
        />
      ) : null}
    </article>
  );
}
