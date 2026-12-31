// A standby desktop showing the lease holder's supervisor. Where it runs is not said; what is left
// here is adopting the goals of this computer's archived supervisor.
import { cn } from '../../lib/cn';
import { isStandbyRole, type ArchivedGoal, type SupervisorHubState } from '../../lib/supervisorModel';
import { ErrorNote } from '../ui/ErrorNote';
import type { MenuItem } from './controls';
import { leaseButton, type StandbyLease } from './LeaseStatus';

import { tr } from "../../mail/app/i18n/language";
/**
 * A standby paired to the holder whose daemon reads the holder's supervisor. An unpaired
 * standby, or an older daemon that sends no `holderView`, keeps the standby card.
 */
export function showsHolderSupervisor(hub: SupervisorHubState): boolean {
  return isStandbyRole(hub.role) && hub.holderPairing === 'paired' && hub.holderView !== undefined;
}

/** One Adopt per archived goal, for the workspace's overflow menu. */
export function holderMenuItems(hub: SupervisorHubState, lease: StandbyLease): MenuItem[] {
  return (hub.adoptable ?? []).map(
    (goal): MenuItem => ({
      label: tr(`Adopt ${goal.title}`, `${goal.title} 넘겨받기`),
      testId: 'supervisor-adopt-archived',
      disabled: lease.adopting.has(goal.goalId),
      onSelect: () => void lease.adopt(goal.goalId),
    }),
  );
}

export type HolderAdoptProps = {
  readonly lease: StandbyLease;
  /** The sidebar's Adopt row; the workspace puts it in its overflow menu instead. */
  readonly adoptable: readonly ArchivedGoal[];
};

export function HolderAdopt({ lease, adoptable }: HolderAdoptProps) {
  if (adoptable.length === 0 && !lease.error) return null;
  return (
    <section aria-label={tr('Archived goals', '보관된 목표')} data-testid="supervisor-holder-adopt" className="flex flex-col gap-2 px-2 py-1.5 text-xs leading-snug">
      {adoptable.length > 0 ? (
        <div data-testid="supervisor-holder-actions" className="flex flex-wrap items-center gap-2">
          {adoptable.map((goal) => (
            <button
              key={goal.goalId}
              type="button"
              data-testid="supervisor-adopt-archived"
              data-goal-id={goal.goalId}
              aria-label={tr(`Adopt ${goal.title}`, `${goal.title} 넘겨받기`)}
              aria-busy={lease.adopting.has(goal.goalId) || undefined}
              disabled={lease.adopting.has(goal.goalId)}
              onClick={() => void lease.adopt(goal.goalId)}
              className={cn(leaseButton(), 'max-w-full')}
            >
              <span className="truncate">{tr(`Adopt ${goal.title}`, `${goal.title} 넘겨받기`)}</span>
            </button>
          ))}
        </div>
      ) : null}
      {lease.error ? (
        <ErrorNote
          error={{ text: lease.error, detail: lease.errorDetail ?? null }}
          data-testid="supervisor-standby-error"
          className="text-status-warning"
        />
      ) : null}
    </section>
  );
}
