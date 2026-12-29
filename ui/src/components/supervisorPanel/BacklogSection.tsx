// The panel's Backlog section: queued work in the hub's start order, with priority, cancel,
// answering a question, pause and the limit.
import { useState } from "react";

import { cn } from "../../lib/cn";
import type {
  BacklogItemState,
  OrchestrationBacklog,
  OrchestrationBacklogItem,
} from "../../lib/unifiedSupervisor";
import { HEADING, NumberSetting, type Refusal, type Save } from "./orchestrationParts";
import { TwoStepConfirm } from "./TwoStepConfirm";
import { localized } from "../../mail/app/i18n/language";

const BACKLOG_COPY = localized({
  en: {
  backlog: "Backlog",
  backlogEmpty: "Nothing is waiting. To add work, tell the supervisor to do something later.",
  backlogLimit: "Backlog work at once",
  backlogPause: "Pause the backlog",
  backlogResume: "Resume the backlog",
  priority: "Priority",
  answer: "Your answer",
  send: "Send",
  cancel: "Cancel",
  cancelRunning: "This is running now. Cancelling also stops its work.",
  confirmCancel: "Stop and cancel",
  keep: "Keep it",
  /** By the hub's priority number: the lowest starts first. */
  priorities: ["Highest", "High", "Normal", "Low"],
  },
  ko: {
    backlog: "백로그",
    backlogEmpty: "기다리는 작업이 없습니다. 작업을 추가하려면 수퍼바이저에게 나중에 할 일을 말하세요.",
    backlogLimit: "한 번에 진행할 백로그 작업",
    backlogPause: "백로그 일시 중지",
    backlogResume: "백로그 다시 시작",
    priority: "우선순위",
    answer: "내 답",
    send: "보내기",
    cancel: "취소",
    cancelRunning: "지금 실행 중입니다. 취소하면 작업도 멈춥니다.",
    confirmCancel: "중지하고 취소",
    keep: "그대로 두기",
    priorities: ["가장 높음", "높음", "보통", "낮음"],
  },
});

const BACKLOG_STATE_LABELS = localized<Record<BacklogItemState, string>>({
  en: { queued: "Waiting to start", started: "In progress", question: "Needs your answer" },
  ko: { queued: "시작 대기", started: "진행 중", question: "답이 필요함" },
});

export function Backlog({
  backlog,
  refusal,
  save,
  pending,
  control,
  button,
}: {
  backlog: OrchestrationBacklog;
  refusal: Refusal | null;
  save: Save;
  pending: boolean;
  control: string;
  button: string;
}) {
  // A refusal whose item has left the list still has to be read.
  const loose = refusal && !backlog.items.some((item) => item.itemId === refusal.id) ? refusal.message : null;
  return (
    <section aria-label={BACKLOG_COPY.backlog} data-testid="orchestration-backlog" className="flex min-w-0 flex-col gap-2">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3 className={HEADING}>{BACKLOG_COPY.backlog}</h3>
        <button type="button" disabled={pending} onClick={() => save({ op: "setBacklogPaused", paused: !backlog.paused })} className={button}>
          {backlog.paused ? BACKLOG_COPY.backlogResume : BACKLOG_COPY.backlogPause}
        </button>
      </div>
      {backlog.blockedReason ? (
        <p role="status" data-testid="backlog-blocked" className="break-words text-status-warning">{backlog.blockedReason}</p>
      ) : null}
      {loose ? <p role="alert" className="break-words text-status-warning">{loose}</p> : null}
      {backlog.items.length === 0 ? (
        <p className="text-muted-foreground">{BACKLOG_COPY.backlogEmpty}</p>
      ) : (
        <ol className="flex flex-col gap-2">
          {backlog.items.map((item) => (
            <BacklogEntry
              key={item.itemId}
              item={item}
              refused={refusal?.id === item.itemId ? refusal.message : null}
              save={save}
              pending={pending}
              control={control}
              button={button}
            />
          ))}
        </ol>
      )}
      <NumberSetting
        required
        label={BACKLOG_COPY.backlogLimit}
        value={backlog.maxOpen}
        disabled={pending}
        control={control}
        button={button}
        onSave={(maxOpen) => {
          if (maxOpen !== null) save({ op: "setBacklogLimit", maxOpen });
        }}
      />
    </section>
  );
}

function BacklogEntry({
  item,
  refused,
  save,
  pending,
  control,
  button,
}: {
  item: OrchestrationBacklogItem;
  refused: string | null;
  save: Save;
  pending: boolean;
  control: string;
  button: string;
}) {
  const running = item.state === "started";
  const cancel = () => save({ op: "cancelBacklogItem", itemId: item.itemId });
  return (
    <li data-testid="backlog-item" className="flex min-w-0 flex-col gap-2 rounded-xl border border-border bg-card p-3">
      <div className="min-w-0">
        <p className="break-words font-semibold text-foreground">{item.title}</p>
        <p className="break-words text-muted-foreground">{[item.projectName, BACKLOG_STATE_LABELS[item.state]].filter(Boolean).join(" · ")}</p>
      </div>
      {/* A waiting item's reason is history (an earlier failure or the owner's own answer). */}
      {item.reason && item.state !== "queued" ? <p className="break-words text-status-warning">{item.reason}</p> : null}
      {item.state === "question" ? (
        <BacklogAnswer item={item} save={save} pending={pending} control={control} button={button} />
      ) : null}
      <TwoStepConfirm
        active={running}
        label={`${BACKLOG_COPY.cancel} ${item.title}`}
        warning={BACKLOG_COPY.cancelRunning}
        confirmText={BACKLOG_COPY.confirmCancel}
        keepText={BACKLOG_COPY.keep}
        pending={pending}
        button={button}
        onConfirm={cancel}
      >
        {(trigger) => (
          <div className="flex flex-wrap items-center justify-between gap-2">
            <label className="flex items-center gap-2 text-foreground">
              <span>{BACKLOG_COPY.priority}</span>
              <select
                aria-label={`${BACKLOG_COPY.priority} of ${item.title}`}
                className={control}
                disabled={pending}
                value={item.priority}
                onChange={(event) => save({ op: "setBacklogPriority", itemId: item.itemId, priority: Number(event.target.value) })}
              >
                {BACKLOG_COPY.priorities.map((name, priority) => (
                  <option key={name} value={priority}>
                    {name}
                  </option>
                ))}
              </select>
            </label>
            <button {...trigger} type="button" aria-label={`${BACKLOG_COPY.cancel} ${item.title}`} disabled={pending} className={button}>
              {BACKLOG_COPY.cancel}
            </button>
          </div>
        )}
      </TwoStepConfirm>
      {refused ? <p role="alert" className="break-words text-status-warning">{refused}</p> : null}
    </li>
  );
}

/** Mounted only while the item asks, so the typed answer outlives refreshes and ends with the question. */
function BacklogAnswer({
  item,
  save,
  pending,
  control,
  button,
}: {
  item: OrchestrationBacklogItem;
  save: Save;
  pending: boolean;
  control: string;
  button: string;
}) {
  const [draft, setDraft] = useState("");
  const answer = draft.trim();
  return (
    <form
      className="flex flex-wrap items-center gap-2"
      onSubmit={(event) => {
        event.preventDefault();
        if (answer && !pending) save({ op: "answerBacklogItem", itemId: item.itemId, text: answer });
      }}
    >
      <input
        aria-label={`${BACKLOG_COPY.answer} for ${item.title}`}
        placeholder={BACKLOG_COPY.answer}
        className={cn(control, "min-w-0 flex-1")}
        value={draft}
        onChange={(event) => setDraft(event.target.value)}
      />
      <button type="submit" aria-label={`${BACKLOG_COPY.send} answer for ${item.title}`} disabled={pending || !answer} className={button}>
        {BACKLOG_COPY.send}
      </button>
    </form>
  );
}
