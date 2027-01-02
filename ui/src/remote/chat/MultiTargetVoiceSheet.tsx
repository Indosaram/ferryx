import { BookA, Loader2, Mic, RotateCcw, Send } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";

import { ErrorNote } from "../../components/ui/ErrorNote";
import { cn } from "../../lib/cn";
import { DESKTOP_CHAT_SEND_CHOICES, desktopChatSendMode, type DesktopChatSendChoice } from "../../lib/desktopChat";
import { deliveryPill } from "../../lib/supervisorPanel/model";
import { MobileSheet } from "./MobileSheet";
import {
  DICTIONARY_HINT_MAX_LENGTH,
  DICTIONARY_HINT_MAP_ARROW,
  DICTIONARY_HINTS_MAX_ENTRIES,
  dispatchDictationToSessions,
  newDictationBatchId,
  retryDictationDispatch,
  useMultiDictation,
  type DictationDispatchResult,
  type DictationSubmit,
  type DictionaryHintStorage,
  type HostSttOption,
} from "./useMultiDictation";

import { tr } from "../../mail/app/i18n/language";
export interface VoiceTargetSession {
  readonly sessionId: string;
  readonly label: string;
}

export interface MultiTargetVoiceSheetProps {
  readonly open: boolean;
  readonly onOpenChange: (open: boolean) => void;
  /** Sessions the transcript can go to; the picker shows them as chips. */
  readonly sessions: readonly VoiceTargetSession[];
  /** Pre-selected targets: the swiped row, or the composer's own session. */
  readonly initialSessionIds: readonly string[];
  /** Posts one scheduled send to `referenceChatRoute(sessionId, "submit")`. */
  readonly submit: DictationSubmit;
  /** Start listening as soon as the sheet opens (swipe-to-dictate). */
  readonly autoStart?: boolean;
  readonly hostStt?: HostSttOption | null;
  readonly speechWindow?: object | null;
  readonly storage?: DictionaryHintStorage | null;
  readonly scheduledSendMinutes?: number;
  readonly now?: () => number;
  readonly newBatchId?: () => string;
}

const CHIP =
  "flex min-h-11 items-center rounded-full border px-3 text-sm transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50";
const ACTION =
  "flex h-11 shrink-0 items-center gap-1.5 rounded-full px-4 text-sm font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40";

function joinUtterance(base: string, addition: string): string {
  const next = addition.trim();
  if (!next) return base;
  if (!base) return next;
  return /\s$/.test(base) ? base + next : `${base} ${next}`;
}

export interface DictionaryHintsPanelProps {
  readonly hints: readonly string[];
  /** Returns false when the hints could not be saved. */
  readonly onSave: (next: readonly string[]) => boolean;
}

/** One hint per line; `heard => Canonical` maps a misheard word. */
export function DictionaryHintsPanel({ hints, onSave }: DictionaryHintsPanelProps) {
  const [draft, setDraft] = useState(() => hints.join("\n"));
  const [notice, setNotice] = useState<string | null>(null);
  const lines = draft.split("\n").map((line) => line.trim()).filter((line) => line.length > 0);
  const overLong = lines.filter((line) => line.length > DICTIONARY_HINT_MAX_LENGTH).length;
  const save = () => {
    const saved = onSave(lines);
    setNotice(saved ? tr("Saved.", "저장했습니다.") : tr("Could not save the dictionary on this device. It applies until you close the page.", "이 기기에 사전을 저장하지 못했습니다. 페이지를 닫을 때까지 적용됩니다."));
  };
  return (
    <div data-testid="dictionary-hints-panel" className="flex flex-col gap-2">
      <label htmlFor="dictionary-hints-input" className="text-sm font-medium text-chat-foreground">
        {tr("Dictionary", "사전")}
      </label>
      <p className="text-xs text-chat-foreground-secondary">
        One word or name per line, or <code>heard {DICTIONARY_HINT_MAP_ARROW} Correct</code>. Up to{" "}
        {DICTIONARY_HINTS_MAX_ENTRIES} entries of {DICTIONARY_HINT_MAX_LENGTH} characters.
      </p>
      <textarea
        id="dictionary-hints-input"
        data-testid="dictionary-hints-input"
        value={draft}
        rows={5}
        onChange={(event) => {
          setDraft(event.currentTarget.value);
          setNotice(null);
        }}
        className="min-h-24 w-full rounded-lg border border-chat-border bg-chat-screen px-3 py-2 text-base text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
      />
      <div className="flex items-center justify-between gap-2">
        <span data-testid="dictionary-hints-count" className="text-xs text-chat-foreground-secondary">
          {Math.min(lines.length, DICTIONARY_HINTS_MAX_ENTRIES)}/{DICTIONARY_HINTS_MAX_ENTRIES}
          {overLong > 0 ? ` \u00b7 ${overLong} too long, skipped` : ""}
          {lines.length > DICTIONARY_HINTS_MAX_ENTRIES ? " \u00b7 extra entries skipped" : ""}
        </span>
        <button
          type="button"
          data-testid="dictionary-hints-save"
          onClick={save}
          className={cn(ACTION, "bg-chat-primary text-chat-primary-foreground hover:bg-chat-primary/90")}
        >
          {tr("Save", "저장")}
        </button>
      </div>
      {notice ? <p role="status" className="text-xs text-chat-foreground-secondary">{notice}</p> : null}
    </div>
  );
}

function VoiceSheetBody({
  sessions,
  initialSessionIds,
  submit,
  autoStart = false,
  hostStt = null,
  speechWindow,
  storage,
  scheduledSendMinutes = 10,
  now = Date.now,
  newBatchId = newDictationBatchId,
}: Omit<MultiTargetVoiceSheetProps, "open" | "onOpenChange">) {
  const [targets, setTargets] = useState<readonly string[]>(() =>
    initialSessionIds.filter((id) => sessions.some((session) => session.sessionId === id)),
  );
  const [text, setText] = useState("");
  const committedRef = useRef("");
  const [choice, setChoice] = useState<DesktopChatSendChoice>("afterTurn");
  const [result, setResult] = useState<DictationDispatchResult | null>(null);
  const [sending, setSending] = useState(false);
  const [hintsOpen, setHintsOpen] = useState(false);

  const dictation = useMultiDictation({
    fence: "multi-target-voice",
    hostStt,
    ...(speechWindow !== undefined ? { speechWindow } : {}),
    ...(storage !== undefined ? { storage } : {}),
    onPartial: (partial) => setText(joinUtterance(committedRef.current, partial)),
    onFinal: (final) => {
      committedRef.current = joinUtterance(committedRef.current, final);
      setText(committedRef.current);
    },
  });

  const startRef = useRef(dictation.start);
  startRef.current = dictation.start;
  useEffect(() => {
    if (autoStart) startRef.current();
  }, [autoStart]);

  const toggleTarget = (sessionId: string) =>
    setTargets((current) =>
      current.includes(sessionId) ? current.filter((id) => id !== sessionId) : [...current, sessionId],
    );

  // Once a batch has outcomes, Send stays locked: a new batch id would re-deliver to targets that
  // are already `sent` or held `unknown`. Only failed targets may be retried, under their original
  // request ids, until the user explicitly starts a new message.
  const resultLocked = result !== null && result.outcomes.length > 0;

  const startNewMessage = useCallback(() => {
    setResult(null);
    committedRef.current = "";
    setText("");
  }, []);

  const toggleDictation = () => {
    if (!dictation.dictating && resultLocked) startNewMessage();
    dictation.toggle();
  };

  const send = useCallback(async () => {
    if (sending || resultLocked || targets.length === 0 || !text.trim()) return;
    dictation.stop();
    setSending(true);
    try {
      const next = await dispatchDictationToSessions({
        batchId: newBatchId(),
        text,
        sessionIds: targets,
        mode: desktopChatSendMode(choice, now(), scheduledSendMinutes),
        submit,
      });
      setResult(next);
      if (next.outcomes.every((outcome) => outcome.state.state !== "failed")) {
        committedRef.current = "";
        setText("");
      }
    } finally {
      setSending(false);
    }
  }, [choice, dictation, newBatchId, now, resultLocked, scheduledSendMinutes, sending, submit, targets, text]);

  const retry = useCallback(async () => {
    if (sending || !result || result.retryableSessionIds.length === 0) return;
    setSending(true);
    try {
      setResult(await retryDictationDispatch(result, submit));
    } finally {
      setSending(false);
    }
  }, [result, sending, submit]);

  const labelOf = (sessionId: string) =>
    sessions.find((session) => session.sessionId === sessionId)?.label ?? "Session";

  return (
    <div className="flex flex-col gap-4">
      <div role="group" aria-label={tr("Target sessions", "대상 세션")} className="flex flex-wrap gap-2">
        {sessions.map((session) => {
          const selected = targets.includes(session.sessionId);
          return (
            <button
              key={session.sessionId}
              type="button"
              data-testid={`voice-target-${session.sessionId}`}
              aria-pressed={selected}
              onClick={() => toggleTarget(session.sessionId)}
              className={cn(
                CHIP,
                selected
                  ? "border-chat-primary bg-chat-primary/10 text-chat-foreground"
                  : "border-chat-border text-chat-foreground-secondary hover:bg-chat-surface-hover",
              )}
            >
              <span className="max-w-48 truncate">{session.label}</span>
            </button>
          );
        })}
      </div>

      <div className="flex items-start gap-2">
        <textarea
          data-testid="voice-sheet-transcript"
          aria-label={tr("Transcript", "받아쓴 내용")}
          value={text}
          rows={3}
          placeholder={dictation.available ? tr("Tap the microphone and speak…", "마이크를 탭하고 말하세요…") : tr("Type the message…", "메시지 입력…")}
          onChange={(event) => {
            committedRef.current = event.currentTarget.value;
            setText(event.currentTarget.value);
          }}
          className="min-h-20 min-w-0 flex-1 rounded-lg border border-chat-border bg-chat-screen px-3 py-2 text-base text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        />
        <button
          type="button"
          data-testid="voice-sheet-mic"
          aria-label={dictation.dictating ? tr("Stop dictation", "받아쓰기 중지") : tr("Start dictation", "받아쓰기 시작")}
          aria-pressed={dictation.dictating}
          onClick={toggleDictation}
          className={cn(
            "flex size-11 shrink-0 items-center justify-center rounded-full transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
            dictation.dictating
              ? "bg-chat-primary text-chat-primary-foreground"
              : "text-chat-foreground-secondary hover:text-chat-foreground active:bg-chat-surface-raised",
          )}
        >
          <Mic aria-hidden="true" className="size-5" />
        </button>
      </div>
      {dictation.error ? (
        <div data-error-code={dictation.error.code}>
          <ErrorNote
            error={{ text: dictation.error.message, detail: dictation.error.detail ?? null }}
            data-testid="voice-sheet-error"
            className="text-xs text-chat-danger"
          />
        </div>
      ) : null}

      <div role="radiogroup" aria-label={tr("When to send", "보낼 시점")} className="flex flex-wrap gap-2">
        {DESKTOP_CHAT_SEND_CHOICES.map((option) => (
          <button
            key={option.id}
            type="button"
            role="radio"
            aria-checked={choice === option.id}
            data-testid={`voice-send-mode-${option.id}`}
            onClick={() => setChoice(option.id)}
            className={cn(
              CHIP,
              choice === option.id
                ? "border-chat-primary bg-chat-primary/10 text-chat-foreground"
                : "border-chat-border text-chat-foreground-secondary hover:bg-chat-surface-hover",
            )}
          >
            {option.id === "inMinutes" ? `In ${scheduledSendMinutes} min` : option.label}
          </button>
        ))}
      </div>

      {result && result.outcomes.length > 0 ? (
        <ul data-testid="voice-sheet-outcomes" className="flex flex-col gap-1">
          {result.outcomes.map((outcome) => (
            <li
              key={outcome.sessionId}
              data-testid={`voice-outcome-${outcome.sessionId}`}
              data-state={outcome.state.state}
              className="flex items-center justify-between gap-2 text-sm text-chat-foreground"
            >
              <span className="min-w-0 truncate">{labelOf(outcome.sessionId)}</span>
              <span className="shrink-0 text-xs text-chat-foreground-secondary">{deliveryPill(outcome.state).label}</span>
            </li>
          ))}
        </ul>
      ) : null}

      <div className="flex flex-wrap items-center justify-between gap-2">
        <button
          type="button"
          data-testid="voice-sheet-hints-toggle"
          aria-expanded={hintsOpen}
          onClick={() => setHintsOpen((open) => !open)}
          className={cn(ACTION, "px-3 text-chat-foreground-secondary hover:bg-chat-surface-hover hover:text-chat-foreground")}
        >
          <BookA aria-hidden="true" className="size-4" />
          {tr("Dictionary", "사전")}
        </button>
        <div className="flex items-center gap-2">
          {result && result.retryableSessionIds.length > 0 ? (
            <button
              type="button"
              data-testid="voice-sheet-retry"
              disabled={sending}
              onClick={() => void retry()}
              className={cn(ACTION, "border border-chat-border text-chat-foreground hover:bg-chat-surface-hover")}
            >
              <RotateCcw aria-hidden="true" className="size-4" />
              Retry failed ({result.retryableSessionIds.length})
            </button>
          ) : null}
          {resultLocked ? (
            <button
              type="button"
              data-testid="voice-sheet-new"
              aria-label={tr("New message (clear results)", "새 메시지 (결과 지우기)")}
              disabled={sending}
              onClick={startNewMessage}
              className={cn(ACTION, "border border-chat-border text-chat-foreground hover:bg-chat-surface-hover")}
            >
              {tr("New message", "새 메시지")}
            </button>
          ) : null}
          <button
            type="button"
            data-testid="voice-sheet-send"
            disabled={sending || resultLocked || targets.length === 0 || !text.trim()}
            onClick={() => void send()}
            className={cn(ACTION, "bg-chat-primary text-chat-primary-foreground hover:bg-chat-primary/90")}
          >
            {sending ? (
              <Loader2 aria-hidden="true" className="size-4 animate-spin motion-reduce:animate-none" />
            ) : (
              <Send aria-hidden="true" className="size-4" />
            )}
            {targets.length > 1 ? `Send to ${targets.length} sessions` : "Send"}
          </button>
        </div>
      </div>
      {hintsOpen ? <DictionaryHintsPanel hints={dictation.hints} onSave={dictation.setHints} /> : null}
    </div>
  );
}

/**
 * Dictate once and send the transcript to one or more sessions. Each target is submitted through
 * the reference-chat route with the chosen scheduled-send mode; only targets that failed before
 * anything was written can be retried.
 */
export function MultiTargetVoiceSheet({ open, onOpenChange, ...body }: MultiTargetVoiceSheetProps) {
  return (
    <MobileSheet
      open={open}
      onOpenChange={onOpenChange}
      title={tr("Dictate to sessions", "세션에 받아쓰기")}
      ariaLabel="Dictate to sessions"
      closeAriaLabel="Close dictation"
      testId="multi-target-voice-sheet"
    >
      {open ? <VoiceSheetBody {...body} /> : null}
    </MobileSheet>
  );
}
