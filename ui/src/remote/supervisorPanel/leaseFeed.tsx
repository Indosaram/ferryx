// The supervisor lease on the phone, as chat messages: what the owner has to know or decide about
// the account's computers (a standby that is not paired to the holder, archived goals to adopt,
// hosts the supervisor cannot reach, goals held on a computer it does not know). A standby that
// is simply on standby says nothing: that is the normal state, not news.
import type { ReactNode } from "react";

import { MOVE_HERE_HINT, useStandbyLease, type LeaseAdoptResult } from "../../components/supervisorPanel/LeaseStatus";
import { isOpaqueMachineId, relayHostMachineId } from "../../lib/machineLabel";
import { computersText, isStandbyRole, leaseNotices, type ArchivedGoal, type HostNamer } from "../../lib/supervisorModel";
import type { PhoneSupervisor } from "../home/usePhoneSupervisor";

import { tr } from "../../mail/app/i18n/language";
/** One thing the supervisor screen tells the owner, drawn as a supervisor message. */
export type SupervisorNotice = {
  readonly key: string;
  readonly tone?: "warning";
  readonly body: ReactNode;
};

const TEXT = "text-phone-body text-chat-foreground";

/** Names a host the way the phone knows it: a relay host URL by the account machine it names. */
export function accountHostNamer(machines: readonly { readonly machineId: string; readonly label: string }[]): HostNamer {
  return (host) => {
    const machineId = relayHostMachineId(host);
    const label = machineId ? machines.find((machine) => machine.machineId === machineId)?.label : isOpaqueMachineId(host) ? null : host;
    return label && !isOpaqueMachineId(label) ? label : null;
  };
}

function AdoptableGoals({ goals, adopt }: { goals: readonly ArchivedGoal[]; adopt: (goalIds: readonly string[]) => Promise<LeaseAdoptResult> }) {
  const lease = useStandbyLease(adopt);
  return (
    <div data-testid="supervisor-adoptable" className="flex flex-col gap-2">
      <p className={TEXT}>
        {goals.length === 1 ? "A goal from an earlier supervisor is still open." : `${goals.length} goals from an earlier supervisor are still open.`} Adopt
        {goals.length === 1 ? " it" : " the ones"} you want me to carry on.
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
        <p role="alert" data-testid="supervisor-standby-error" className="text-phone-body text-status-warning">
          {lease.error}
        </p>
      ) : null}
    </div>
  );
}

/** The lease news of every computer, deduplicated: the same warning from two computers is one message. */
export function supervisorLeaseNotices(supervisor: Pick<PhoneSupervisor, "machines" | "host" | "adoptArchived">): SupervisorNotice[] {
  const nameHost = accountHostNamer(supervisor.machines);
  const notices: SupervisorNotice[] = [];
  const seen = new Set<string>();
  const text = (key: string, line: string) => {
    if (seen.has(line)) return;
    seen.add(line);
    notices.push({ key, tone: "warning", body: <p data-testid="supervisor-lease-notice" data-kind={key.split(":")[0]} className={TEXT}>{line}</p> });
  };
  const adoptGoals = new Set<string>();
  const host = supervisor.host;
  const holderState = host ? supervisor.machines.find((machine) => machine.machineId === host.machineId)?.state : undefined;
  if (host && (holderState === "offline" || holderState === "error")) {
    text(
      `holder-unreachable:${host.machineId}`,
      holderState === "offline"
        ? `I run on ${host.label}, and it is offline right now. I'll pick up again when it's back.`
        : `I run on ${host.label}, but it isn't answering right now. I'll pick up again when it does.`,
    );
  }
  for (const machine of supervisor.machines) {
    const hub = machine.snapshot?.hub;
    if (!hub) continue;
    if (isStandbyRole(hub.role)) {
      const holder = hub.holderLabel || supervisor.host?.label || "the supervisor's computer";
      if (hub.holderPaired === false) {
        // A second Ferryx on the holder's own computer (a test or dev daemon) carries its name.
        const here = machine.label === holder ? `Another Ferryx on ${machine.label}` : machine.label;
        text(
          `unpaired:${machine.machineId}`,
          `${here} is not paired to ${holder}, so I can't supervise its sessions.${hub.holderPairingReason ? ` To fix: ${hub.holderPairingReason}.` : ""}`,
        );
      }
      const goals = (hub.adoptable ?? []).filter((goal) => !adoptGoals.has(goal.goalId));
      goals.forEach((goal) => adoptGoals.add(goal.goalId));
      if (goals.length > 0) {
        notices.push({
          key: `adoptable:${machine.machineId}`,
          body: (
            <AdoptableGoals
              goals={goals}
              adopt={async (goalIds) => {
                const result = await supervisor.adoptArchived(machine.machineId, goalIds);
                return result.kind === "ok" ? { kind: "ok" } : { kind: "error", message: result.message };
              }}
            />
          ),
        });
      }
    } else if ((hub.unmappedHosts ?? []).length > 0) {
      // Only the computer that runs the supervisor holds goals; a standby's archive runs nothing.
      const unmapped = hub.unmappedHosts ?? [];
      text(
        `unmapped:${machine.machineId}`,
        `Some goals run on ${computersText(unmapped, nameHost)} not paired to ${machine.label}. I'm holding those goals until ${unmapped.length === 1 ? "it is" : "they are"} paired.`,
      );
    }
    for (const notice of leaseNotices(hub, machine.label, nameHost)) {
      text(`${notice.kind}:${machine.machineId}`, notice.kind === "promotion-blocked" ? `${notice.text} ${MOVE_HERE_HINT}` : notice.text);
    }
  }
  return notices;
}
