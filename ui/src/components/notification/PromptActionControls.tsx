import { useState } from "react";

import type {
  PromptAction,
  PromptActionError,
  PromptActionOutcome,
  RespondPromptAction,
} from "../../lib/attentionTypes";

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
  onSettled,
  className,
}: PromptActionControlsProps) {
  const [busyChoice, setBusyChoice] = useState<string | null>(null);
  const [settledNotice, setSettledNotice] = useState<string | null>(null);
  const [feedbackError, setFeedbackError] = useState<string | null>(null);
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
        setFeedbackError("That choice is not valid for this prompt.");
      } else {
        setFeedbackError(
          "message" in result.error && result.error.message
            ? result.error.message
            : "Could not submit action.",
        );
      }
    } catch (caught) {
      if (isEpisodeSettledError(caught)) {
        setSettledNotice("This episode was already settled. Refreshing shelf state.");
        onSettled?.(episodeId, sessionId);
      } else {
        setFeedbackError(caught instanceof Error ? caught.message : String(caught));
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
          <div className="flex items-center gap-1.5">
            <button
              type="button"
              disabled={disabled}
              onClick={() => void dispatch("approve")}
              className="rounded border border-border bg-muted px-2 py-0.5 text-[11px] font-medium text-status-success transition-colors hover:bg-accent disabled:opacity-40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              Approve
            </button>
            <button
              type="button"
              disabled={disabled}
              onClick={() => void dispatch("deny")}
              className="rounded border border-border bg-muted px-2 py-0.5 text-[11px] font-medium text-destructive transition-colors hover:bg-accent disabled:opacity-40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              Deny
            </button>
          </div>
        </>
      ) : null}

      {action.type === "permissionOverlay" ? (
        <>
          <div className="text-[11px] text-muted-foreground">
            Permission scope: <span className="font-medium text-foreground">{action.scope}</span>
          </div>
          <div className="flex items-center gap-1.5">
            <button
              type="button"
              disabled={disabled}
              onClick={() => void dispatch("approve")}
              className="rounded border border-border bg-muted px-2 py-0.5 text-[11px] font-medium text-status-success transition-colors hover:bg-accent disabled:opacity-40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              Approve
            </button>
            <button
              type="button"
              disabled={disabled}
              onClick={() => void dispatch("deny")}
              className="rounded border border-border bg-muted px-2 py-0.5 text-[11px] font-medium text-destructive transition-colors hover:bg-accent disabled:opacity-40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              Deny
            </button>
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
        <p role="alert" data-testid="prompt-action-error" className="text-[11px] text-destructive">
          {feedbackError}
        </p>
      ) : null}

      {resolvedChoice && !settledNotice ? (
        <p role="status" data-testid="prompt-action-resolved" className="text-[11px] text-status-success">
          Sent: {resolvedChoice}
        </p>
      ) : null}
    </div>
  );
}
