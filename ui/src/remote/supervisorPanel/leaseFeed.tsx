// The supervisor lease on the phone, as chat messages: what the owner has to decide or fix
// (archived goals to adopt, chat tokens, stopped jobs). Where the supervisor runs, or that it is
// out of touch, is never a message: the chat's spinner covers it.
import type { ReactNode } from "react";

import { useStandbyLease, type LeaseAdoptResult } from "../../components/supervisorPanel/LeaseStatus";
import { ErrorNote } from "../../components/ui/ErrorNote";
import { isStandbyRole, leaseNotices, type ArchivedGoal } from "../../lib/supervisorModel";
import type { PhoneSupervisor } from "../home/usePhoneSupervisor";

import { tr } from "../../mail/app/i18n/language";
/** One thing the supervisor screen tells the owner, drawn as a supervisor message. */
export type SupervisorNotice = {
  readonly key: string;
  readonly tone?: "warning";
  readonly body: ReactNode;
};

const TEXT = "text-phone-body text-chat-foreground";

function AdoptableGoals({ goals, adopt }: { goals: readonly ArchivedGoal[]; adopt: (goalIds: readonly string[]) => Promise<LeaseAdoptResult> }) {
  const lease = useStandbyLease(adopt);
  return (
    <div data-testid="supervisor-adoptable" className="flex flex-col gap-2">
      <p className={TEXT}>
        {goals.length === 1
          ? tr(
              "A goal from an earlier supervisor is still open. Adopt it you want me to carry on.",
              "이전 수퍼바이저의 목표가 아직 열려 있습니다. 계속 진행하려면 넘겨받으세요.",
            )
          : tr(
              `${goals.length} goals from an earlier supervisor are still open. Adopt the ones you want me to carry on.`,
              `이전 수퍼바이저의 목표 ${goals.length}개가 아직 열려 있습니다. 계속 진행할 목표를 넘겨받으세요.`,
            )}
      </p>
      <ul className="flex flex-col">
        {goals.map((goal) => (
          <li key={goal.goalId} data-testid="supervisor-adoptable-goal" data-goal-id={goal.goalId} className="flex min-w-0 items-center gap-2">
            <span className={`min-w-0 flex-1 truncate ${TEXT}`}>{goal.title}</span>
            <button
              type="button"
              data-testid="supervisor-adopt-archived"
              aria-label={tr(`Adopt ${goal.title}`, `${goal.title} 넘겨받기`)}
              aria-busy={lease.adopting.has(goal.goalId) || undefined}
              disabled={lease.adopting.has(goal.goalId)}
              onClick={() => void lease.adopt(goal.goalId)}
              className="group inline-flex min-h-11 shrink-0 items-center focus-visible:outline-none disabled:opacity-50"
            >
              <span className="inline-flex h-8 items-center rounded-full bg-chat-surface-raised px-3.5 text-[13px] font-medium text-chat-foreground transition-colors group-hover:bg-chat-surface-hover group-focus-visible:ring-1 group-focus-visible:ring-ring">
                {tr("Adopt", "넘겨받기")}
              </span>
            </button>
          </li>
        ))}
      </ul>
      {lease.error ? (
        <ErrorNote
          error={{ text: lease.error, detail: lease.errorDetail ?? null }}
          data-testid="supervisor-standby-error"
          className="text-phone-body text-status-warning"
        />
      ) : null}
    </div>
  );
}

/** The lease news of every computer, deduplicated: the same warning from two computers is one message. */
export function supervisorLeaseNotices(supervisor: Pick<PhoneSupervisor, "machines" | "adoptArchived">): SupervisorNotice[] {
  const notices: SupervisorNotice[] = [];
  const seen = new Set<string>();
  const text = (key: string, line: string) => {
    if (seen.has(line)) return;
    seen.add(line);
    notices.push({ key, tone: "warning", body: <p data-testid="supervisor-lease-notice" data-kind={key.split(":")[0]} className={TEXT}>{line}</p> });
  };
  const adoptGoals = new Set<string>();
  for (const machine of supervisor.machines) {
    const hub = machine.snapshot?.hub;
    if (!hub) continue;
    if (isStandbyRole(hub.role)) {
      const goals = (hub.adoptable ?? []).filter((goal) => !adoptGoals.has(goal.goalId));
      goals.forEach((goal) => adoptGoals.add(goal.goalId));
      if (goals.length > 0) {
        notices.push({
          key: `adoptable:${machine.machineId}`,
          body: (
            <AdoptableGoals
              goals={goals}
              adopt={(goalIds) => supervisor.adoptArchived(machine.machineId, goalIds)}
            />
          ),
        });
      }
    }
    for (const notice of leaseNotices(hub, machine.label)) {
      text(`${notice.kind}:${machine.machineId}`, notice.text);
    }
  }
  return notices;
}
