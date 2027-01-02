// One-line stop reason ("stopped because ..., waiting for ...") with the small action buttons
// that have a wired handler on this surface.
import { cn } from "../../lib/cn";
import {
  BLOCK_ACTION_LABELS,
  describeGoalBlock,
  type KnownBlockAction,
} from "../../lib/supervisorPanel/goalBlocks";
import type { GoalBlock } from "../../lib/unifiedSupervisor";
import { FOCUS } from "./orchestrationParts";

export type StopReasonActionHandlers = Partial<Record<KnownBlockAction, () => void>>;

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
      {wiredActions.length > 0 ? (
        <span className="flex flex-wrap items-center gap-1.5">
          {wiredActions.map((action) => (
            <button
              key={action}
              type="button"
              disabled={disabled}
              data-testid={`stop-reason-action-${action}`}
              onClick={handlers?.[action]}
              className={buttonClass}
            >
              {BLOCK_ACTION_LABELS[action]}
            </button>
          ))}
        </span>
      ) : null}
    </div>
  );
}
