import { useState } from "react";

import type {
  PromptAction,
  PromptActionError,
  PromptActionOutcome,
  RespondPromptAction,
} from "../../lib/attentionTypes";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { ErrorNote } from "../ui/ErrorNote";

export type PromptActionRespondResult =
  | { readonly ok: true; readonly outcome?: PromptActionOutcome }
  | { readonly ok: false; readonly error: PromptActionError | { readonly reason: string; readonly message?: string } };

function isEpisodeSettledError(error: unknown): boolean {
  if (!error) return false;
  if (typeof error === "object" && "reason" in error && (error as { reason?: unknown }).reason === "episodeSettled") {
    return true;
  }
  const text = error instanceof Error ? error.message : String(error);
  return /episode.?settled|already.?settled/i.test(text);
}

export interface PromptActionControlsProps {
  action: PromptAction;
  episodeId: string;
  sessionId?: string | null;
  onRespond?: (
    request: RespondPromptAction,
    context: { sessionId: string | null },
  ) => Promise<PromptActionRespondResult> | PromptActionRespondResult;
  onReviewPlan?: (planTitle: string) => void;
  /** Opens the pane that asked, for a prompt that can only be answered in its terminal. */
  readonly onOpenPane?: () => void;
  onSettled?: (episodeId: string, sessionId: string | null) => void;
  className?: string;
}

/**
 * Structured interactive controls for `PromptAction` variants.
 * Dispatches `RespondPromptAction` and handles already-settled episodes with
 * non-crashing inline feedback that notifies the parent to reconcile shelf state.
 */
export function PromptActionControls({
  action,
  episodeId,
  sessionId = null,
  onRespond,
  onReviewPlan,
  onOpenPane,
  onSettled,
  className,
}: PromptActionControlsProps) {
  const [busyChoice, setBusyChoice] = useState<string | null>(null);
  const [settledNotice, setSettledNotice] = useState<string | null>(null);
  const [feedbackError, setFeedbackError] = useState<PlainError | string | null>(null);
  const [resolvedChoice, setResolvedChoice] = useState<string | null>(null);

  const dispatch = async (actionChoice: string) => {
    if (busyChoice !== null || resolvedChoice !== null) return;
    if (!onRespond) {
      setResolvedChoice(actionChoice);
      return;
    }
    setBusyChoice(actionChoice);
    setFeedbackError(null);
    setSettledNotice(null);
    try {
      const result = await onRespond({ episodeId, actionChoice }, { sessionId });
      if (result.ok) {
        setResolvedChoice(actionChoice);
      } else if (isEpisodeSettledError(result.error)) {
        setSettledNotice("This episode was already settled. Refreshing shelf state.");
        onSettled?.(episodeId, sessionId);
      } else if (result.error.reason === "invalidChoice") {
        setFeedbackError(
          tr("That choice is not valid for this prompt.", "이 프롬프트에서는 선택할 수 없는 항목입니다."),
        );
      } else {
        setFeedbackError(
          plainError(result.error, tr("Couldn't send your response.", "응답을 보내지 못했습니다.")),
        );
      }
    } catch (caught) {
      if (isEpisodeSettledError(caught)) {
        setSettledNotice("This episode was already settled. Refreshing shelf state.");
        onSettled?.(episodeId, sessionId);
      } else {
        setFeedbackError(
          plainError(caught, tr("Couldn't send your response.", "응답을 보내지 못했습니다.")),
        );
      }
    } finally {
      setBusyChoice(null);
    }
  };

  const disabled = busyChoice !== null || settledNotice !== null || resolvedChoice !== null;

  return (
    <div
      data-testid={`prompt-action-${action.type}`}
      className={className ?? "mt-1.5 flex flex-col gap-1.5 rounded-md border border-border bg-card px-2 py-1.5"}
    >
      {action.type === "toolApproval" ? (
        <>
          <div className="flex min-w-0 items-center gap-1.5 text-[11px]">
            <span className="shrink-0 font-semibold text-status-warning">{action.toolName}</span>
            <span className="min-w-0 truncate text-muted-foreground">{action.summary}</span>
          </div>
          <div className="flex items-center gap-2">
            <p className="text-[11px] text-muted-foreground">Look at the terminal to answer.</p>
            {onOpenPane ? (
              <button type="button" onClick={onOpenPane} className="text-[11px] font-semibold text-foreground underline">
                Open pane
              </button>
            ) : null}
          </div>
        </>
      ) : null}

      {action.type === "permissionOverlay" ? (
        <>
          <div className="text-[11px] text-muted-foreground">
            Permission scope: <span className="font-medium text-foreground">{action.scope}</span>
          </div>
          <div className="flex items-center gap-2">
            <p className="text-[11px] text-muted-foreground">Look at the terminal to answer.</p>
            {onOpenPane ? (
              <button type="button" onClick={onOpenPane} className="text-[11px] font-semibold text-foreground underline">
                Open pane
              </button>
            ) : null}
          </div>
        </>
      ) : null}

      {action.type === "askOverlay" ? (
        <>
          <p className="text-[11px] font-medium text-foreground">{action.question}</p>
          <div className="flex flex-wrap gap-1" role="group" aria-label={action.question}>
            {action.options.map((option) => (
              <button
                key={option}
                type="button"
                disabled={disabled}
                onClick={() => void dispatch(option)}
                className="rounded-full border border-border bg-muted px-2.5 py-0.5 text-[11px] font-medium text-foreground transition-colors hover:bg-accent disabled:opacity-40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                {option}
              </button>
            ))}
          </div>
        </>
      ) : null}

      {action.type === "questions" ? (
        <p className="text-[11px] text-status-warning">
          {action.count} question{action.count === 1 ? "" : "s"} waiting for input
        </p>
      ) : null}

      {action.type === "planReview" ? (
        <div className="flex items-center justify-between gap-2">
          <span className="min-w-0 truncate text-[11px] font-medium text-foreground">
            {action.planTitle}
          </span>
          <button
            type="button"
            disabled={disabled}
            onClick={() => {
              onReviewPlan?.(action.planTitle);
              void dispatch("review");
            }}
            className="shrink-0 rounded border border-border bg-muted px-2 py-0.5 text-[11px] font-medium text-status-warning transition-colors hover:bg-accent disabled:opacity-40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            Review plan
          </button>
        </div>
      ) : null}

      {settledNotice ? (
        <p role="status" data-testid="prompt-action-settled" className="text-[11px] text-status-warning">
          {settledNotice}
        </p>
      ) : null}

      {feedbackError ? (
        <ErrorNote error={feedbackError} data-testid="prompt-action-error" className="text-[11px]" />
      ) : null}

      {resolvedChoice && !settledNotice ? (
        <p role="status" data-testid="prompt-action-resolved" className="text-[11px] text-status-success">
          Sent: {resolvedChoice}
        </p>
      ) : null}
    </div>
  );
}
