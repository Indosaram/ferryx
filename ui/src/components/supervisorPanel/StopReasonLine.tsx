// One-line stop reason ("stopped because ..., waiting for ...") with the small action buttons
// that have a wired handler on this surface. One it cannot run says where to do it.
import { useState } from "react";

import { tr } from "../../mail/app/i18n/language";
import { cn } from "../../lib/cn";
import {
  BLOCK_ACTION_LABELS,
  describeGoalBlock,
  plainDetail,
  questionCode,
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
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { ErrorNote } from "../ui/ErrorNote";
import { FOCUS } from "./orchestrationParts";
import { TextReplyForm } from "./TextReplyForm";
import { TwoStepConfirm } from "./TwoStepConfirm";

type TextAction = "answer" | "correct";

export type StopReasonActionHandlers = Partial<
  Record<Exclude<KnownBlockAction, TextAction>, () => void>
> & {
  readonly answer?: (code: string, text: string) => void;
  readonly correct?: (text: string) => void;
};

/**
 * The goal commands behind a stop line's buttons. A goal the snapshot does not list gets none:
 * every command compares the revision the snapshot reports.
 */
export function useStopReasonActions(
  client: UnifiedSupervisorClient | null | undefined,
  surface: SupervisorSurface,
  goals: readonly UnifiedGoal[] | undefined,
  converse?: PanelActions["converse"],
) {
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);
  const [reply, setReply] = useState<string | null>(null);
  const handlersFor = (goalId: string): StopReasonActionHandlers | undefined => {
    const goal = goals?.find((item) => item.goalId === goalId);
    if (!client || !goal) return undefined;
    const begin = () => {
      setPending(true);
      setError(null);
      setReply(null);
    };
    const send = (action: GoalAction, payload?: Record<string, unknown>) => () => {
      begin();
      void client.request(goalEnvelope(surface, goal, action, payload)).then((result) => {
        setPending(false);
        if (result.kind === "error") setError(plainError(result, "Couldn't update that goal."));
        client.refresh();
      });
    };
    // A worker's question is answered by the owner's `answer` command in the supervisor chat.
    const answer =
      converse &&
      ((code: string, text: string) => {
        begin();
        void converse(`answer ${code} ${text}`, []).then((result) => {
          setPending(false);
          if (result.ok) setReply(result.reply?.text ?? null);
          else setError(plainError(result, "Couldn't send that answer."));
          client.refresh();
        });
      });
    return {
      ...(answer ? { answer } : {}),
      correct: (text: string) => send("correct", { text })(),
      approve: send("approve"),
      resume: send("resume"),
      retry: send("retry"),
      resend: send("resolve_delivery", { outcome: "not_delivered" }),
      delivered: send("resolve_delivery", { outcome: "delivered" }),
      cancel: send("cancel"),
    };
  };
  return { handlersFor, pending, error, reply };
}

/** What the last stop-line command said: why it was refused, or the supervisor's answer. */
export function StopFeedback({
  actions,
  className,
}: {
  readonly actions: Pick<ReturnType<typeof useStopReasonActions>, "error" | "reply">;
  readonly className?: string;
}) {
  if (actions.error) {
    return <ErrorNote error={actions.error} className={cn("text-status-warning", className)} />;
  }
  if (!actions.reply) return null;
  return (
    <p role="status" className={cn("break-words text-muted-foreground", className)}>
      {actions.reply}
    </p>
  );
}

/** Where to do an action this line has no button for; null when nothing needs saying. */
function elsewhere(
  action: KnownBlockAction,
  handlers: StopReasonActionHandlers | undefined,
  code: string | null,
): string | null {
  if (action === "map_host" && !handlers?.map_host) {
    return tr(
      "To map the host, pair that computer with the one running the supervisor (Settings > Remote > Machines), then restart Ferryx there.",
      "호스트를 연결하려면 수퍼바이저가 실행 중인 컴퓨터에서 해당 컴퓨터를 페어링(설정 > 원격 > 컴퓨터)한 뒤 Ferryx를 다시 시작하세요.",
    );
  }
  if (action !== "answer") return null;
  if (!code) {
    return tr("Answer it in the worker's session.", "워커의 세션에서 답변하세요.");
  }
  if (handlers?.answer) return null;
  return tr(
    `Answer in the supervisor chat: "answer ${code} 1" allows once, "answer ${code} 2" refuses.`,
    `수퍼바이저 채팅에서 답변하세요: "답 ${code} 1"은 한 번 허용, "답 ${code} 2"는 거절입니다.`,
  );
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
  const [writing, setWriting] = useState<TextAction | null>(null);
  const summary = describeGoalBlock(blocks);
  if (!summary) return null;

  const code = questionCode(summary.detail);
  const detail = plainDetail(summary.detail);
  const wiredActions = summary.actions.filter(
    (action) => typeof handlers?.[action] === "function" && (action !== "answer" || code !== null),
  );
  const hints = summary.actions.flatMap((action) => elsewhere(action, handlers, code) ?? []);
  const open = writing && wiredActions.includes(writing) ? writing : null;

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
      {detail ? <span className="min-w-0 basis-full break-words text-muted-foreground">{detail}</span> : null}
      {hints.map((hint) => (
        <span key={hint} className="min-w-0 basis-full break-words text-muted-foreground">
          {hint}
        </span>
      ))}
      {wiredActions.length > 0 ? (
        <span className="flex flex-wrap items-center gap-1.5">
          {wiredActions.map((action) =>
            action === "answer" || action === "correct" ? (
              <button
                key={action}
                type="button"
                disabled={disabled}
                aria-expanded={open === action}
                data-testid={`stop-reason-action-${action}`}
                className={buttonClass}
                onClick={() => setWriting(open === action ? null : action)}
              >
                {BLOCK_ACTION_LABELS[action]}
              </button>
            ) : (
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
            ),
          )}
        </span>
      ) : null}
      {open ? (
        <TextReplyForm
          key={open}
          label={BLOCK_ACTION_LABELS[open]}
          placeholder={
            open === "answer"
              ? tr("1 to allow once, 2 to refuse", "1은 한 번 허용, 2는 거절")
              : tr("What should change?", "무엇을 바꿔야 하나요?")
          }
          sendLabel={tr(
            `Send ${BLOCK_ACTION_LABELS[open].toLowerCase()}`,
            `${BLOCK_ACTION_LABELS[open]} 보내기`,
          )}
          sendText={tr("Send", "보내기")}
          pending={disabled}
          control={cn(
            "rounded-md border border-border bg-card px-2 text-foreground disabled:opacity-50",
            FOCUS,
            touch ? "min-h-11 text-sm" : "h-7 text-xs",
          )}
          button={buttonClass}
          onSend={(text) => {
            setWriting(null);
            if (open === "correct") handlers?.correct?.(text);
            else if (code) handlers?.answer?.(code, text);
          }}
        />
      ) : null}
    </div>
  );
}
