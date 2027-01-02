// One-line stop reason ("stopped because ..., waiting for ...") with the small action buttons
// that have a wired handler on this surface.
import { useState } from "react";

import { tr } from "../../mail/app/i18n/language";
import { cn } from "../../lib/cn";
import {
  BLOCK_ACTION_LABELS,
  describeGoalBlock,
  type KnownBlockAction,
} from "../../lib/supervisorPanel/goalBlocks";
import {
  goalEnvelope,
  type GoalAction,
  type GoalBlock,
  type SupervisorSurface,
  type UnifiedGoal,
  type UnifiedSupervisorClient,
} from "../../lib/unifiedSupervisor";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { FOCUS } from "./orchestrationParts";
import { TwoStepConfirm } from "./TwoStepConfirm";

export type StopReasonActionHandlers = Partial<Record<KnownBlockAction, () => void>>;

/**
 * The goal commands behind a stop line's buttons. A goal the snapshot does not list gets none:
 * every command compares the revision the snapshot reports.
 */
export function useStopReasonActions(
  client: UnifiedSupervisorClient | null | undefined,
  surface: SupervisorSurface,
  goals: readonly UnifiedGoal[] | undefined,
) {
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);
  const handlersFor = (goalId: string): StopReasonActionHandlers | undefined => {
    const goal = goals?.find((item) => item.goalId === goalId);
    if (!client || !goal) return undefined;
    const send = (action: GoalAction, payload?: Record<string, unknown>) => () => {
      setPending(true);
      setError(null);
      void client.request(goalEnvelope(surface, goal, action, payload)).then((result) => {
        setPending(false);
        if (result.kind === "error") setError(plainError(result, "Couldn't update that goal."));
        client.refresh();
      });
    };
    return {
      approve: send("approve"),
      resume: send("resume"),
      retry: send("retry"),
      resend: send("resolve_delivery", { outcome: "not_delivered" }),
      delivered: send("resolve_delivery", { outcome: "delivered" }),
      cancel: send("cancel"),
    };
  };
  return { handlersFor, pending, error };
}

export function StopReasonLine({
  blocks,
  handlers,
  disabled = false,
  touch = false,
  className,
}: {
  readonly blocks?: readonly GoalBlock[] | null;
  readonly handlers?: StopReasonActionHandlers;
  readonly disabled?: boolean;
  readonly touch?: boolean;
  readonly className?: string;
}) {
  const summary = describeGoalBlock(blocks);
  if (!summary) return null;

  const wiredActions = summary.actions.filter(
    (action): action is KnownBlockAction => typeof handlers?.[action] === "function",
  );

  const buttonClass = cn(
    "shrink-0 rounded-md border border-border bg-card px-2 font-semibold text-foreground hover:bg-accent disabled:opacity-50",
    FOCUS,
    touch ? "min-h-11 text-sm" : "h-7 text-xs",
  );

  return (
    <div
      data-testid="stop-reason-line"
      data-block-kind={summary.kind}
      className={cn("flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1", className)}
    >
      <span className="min-w-0 break-words text-muted-foreground">{summary.line}</span>
      {summary.detail ? <span className="min-w-0 basis-full break-words text-muted-foreground">{summary.detail}</span> : null}
      {wiredActions.length > 0 ? (
        <span className="flex flex-wrap items-center gap-1.5">
          {wiredActions.map((action) => (
            <TwoStepConfirm
              key={action}
              active={action === "cancel"}
              label={BLOCK_ACTION_LABELS[action]}
              warning={tr("Cancel this goal? It cannot be undone.", "이 작업을 취소할까요? 되돌릴 수 없습니다.")}
              confirmText={tr("Cancel goal", "작업 취소")}
              keepText={tr("Keep it", "유지")}
              pending={disabled}
              button={buttonClass}
              onConfirm={() => handlers?.[action]?.()}
            >
              {(trigger) => (
                <button
                  {...trigger}
                  type="button"
                  disabled={disabled}
                  data-testid={`stop-reason-action-${action}`}
                  className={buttonClass}
                >
                  {BLOCK_ACTION_LABELS[action]}
                </button>
              )}
            </TwoStepConfirm>
          ))}
        </span>
      ) : null}
    </div>
  );
}
