// Every supervisor setup stage as a compact list, derived only from the SetupStatus: done,
// pending or blocked, and a spinner only on the stage the supervisor is working on right now.
// Transport-free, so the onboarding step, the desktop banner and the phone banner share it.
import { AlertCircle, Check, Circle, Loader2 } from "lucide-react";
import type { ReactNode } from "react";

import { cn } from "../../lib/cn";
import type { HarnessView } from "../../lib/supervisorChatTypes";
import { setupChecklist, type SetupChecklistRow, type SetupChecklistState, type SetupStatus } from "../../lib/supervisorSetupModel";

import { tr } from "../../mail/app/i18n/language";
export type SetupChecklistProps = {
  readonly status: SetupStatus;
  /** Shown at the end of the "Earlier jobs" row while jobs are waiting (the Adopt button). */
  readonly earlierJobsAction?: ReactNode;
  /** The registered harnesses; with none, a row asks for an agent CLI and its key. Omit when unknown. */
  readonly harnesses?: readonly HarnessView[] | null;
  readonly touch?: boolean;
  readonly className?: string;
};

const STATE_LABELS: Record<SetupChecklistState, string> = {
  get done() { return tr("Done", "완료"); },
  get pending() { return tr("Not yet", "아직 안 됨"); },
  get blocked() { return tr("Needs attention", "확인 필요"); },
  get active() { return tr("In progress", "진행 중"); },
};

function StateIcon({ state, touch }: { state: SetupChecklistState; touch: boolean }) {
  const size = touch ? "mt-0.5 size-4" : "mt-px size-3.5";
  switch (state) {
    case "done":
      return <Check aria-hidden="true" className={cn(size, "shrink-0 text-status-success")} />;
    case "blocked":
      return <AlertCircle aria-hidden="true" className={cn(size, "shrink-0 text-destructive")} />;
    case "active":
      return <Loader2 aria-hidden="true" className={cn(size, "shrink-0 animate-spin text-muted-foreground motion-reduce:animate-none")} />;
    case "pending":
      return <Circle aria-hidden="true" className={cn(size, "shrink-0 text-muted-foreground/60")} />;
  }
}

type ChecklistRow = Omit<SetupChecklistRow, "id"> & { readonly id: SetupChecklistRow["id"] | "harness" };

const HARNESS_ROW: ChecklistRow = {
  id: "harness",
  get label() { return tr("Agent CLI", "에이전트 CLI"); },
  state: "pending",
  get detail() { return tr("None registered; pick one and set its API key in this machine's shell", "등록된 항목이 없습니다. 하나를 고르고 이 컴퓨터의 셸에서 API 키를 설정하세요"); },
};

export function SetupChecklist({ status, earlierJobsAction, harnesses, touch = false, className }: SetupChecklistProps) {
  const noHarness = Array.isArray(harnesses) && !harnesses.some((harness) => harness.enabled);
  const rows: readonly ChecklistRow[] = noHarness ? [...setupChecklist(status), HARNESS_ROW] : setupChecklist(status);
  return (
    <ul role="list" aria-label={tr("Supervisor setup steps", "수퍼바이저 설정 단계")} data-testid="setup-checklist" className={cn("flex min-w-0 flex-col", className)}>
      {rows.map((row) => (
        <li
          key={row.id}
          data-testid={`setup-checklist-${row.id}`}
          data-state={row.state}
          className={cn("flex min-w-0 items-start gap-2 leading-snug", touch ? "py-1.5 text-[14px]" : "py-1 text-[12px]")}
        >
          <StateIcon state={row.state} touch={touch} />
          <span className="sr-only">{STATE_LABELS[row.state]}:</span>
          {/* Label and detail wrap rather than truncate, so a narrow phone still shows the whole detail. */}
          <span className="flex min-w-0 flex-1 flex-wrap items-baseline gap-x-2">
            <span className={cn(row.state === "done" ? "text-muted-foreground" : "font-medium text-foreground")}>{row.label}</span>
            <span
              data-testid={`setup-checklist-${row.id}-detail`}
              className={cn(
                "min-w-0 break-words",
                row.state === "blocked" ? "font-mono text-destructive" : "text-muted-foreground",
                row.id === "owner" && row.state === "done" ? "break-all font-mono" : null,
              )}
            >
              {row.detail}
            </span>
          </span>
          {row.id === "earlier_jobs" && row.state !== "done" && earlierJobsAction ? <span className="shrink-0">{earlierJobsAction}</span> : null}
        </li>
      ))}
    </ul>
  );
}
