// A standby desktop showing the lease holder's supervisor: one banner says where the supervisor
// runs, and when the holder could not be read it says why, that the view is the last one read
// and read-only, and offers a retry. The reason comes from a refusal code only, never its text.
import { Laptop, RotateCw } from 'lucide-react';

import { cn } from '../../lib/cn';
import { isStandbyRole, type ArchivedGoal, type SupervisorHubState } from '../../lib/supervisorModel';
import { SUPERVISOR_COPY } from './copy';
import type { MenuItem } from './controls';
import { leaseButton, MoveForceConfirm, type StandbyLease } from './LeaseStatus';
import { localTimeLabel } from './PanelSurface';

/** Why the holder's supervisor could not be read now. */
export type HolderFailure = { readonly code: string; readonly message: string };

/** The refusals that mean the holder itself is out of reach, so its last view stays read-only. */
const HOLDER_FAILURE_CODES: ReadonlySet<string> = new Set([
  'SUPERVISOR_UNAVAILABLE',
  'SUPERVISOR_HOLDER_OUTDATED',
  'SUPERVISOR_HOLDER_REPAIR_REQUIRED',
]);

/** The holder failure an IPC refusal carries, or null for any other error. */
export function holderFailureOf(error: unknown): HolderFailure | null {
  const raw = error && typeof error === 'object' ? (error as { code?: unknown; message?: unknown }) : null;
  if (typeof raw?.code !== 'string' || !HOLDER_FAILURE_CODES.has(raw.code)) return null;
  return { code: raw.code, message: typeof raw.message === 'string' ? raw.message : '' };
}

/**
 * A standby paired to the holder whose daemon reads the holder's supervisor. An unpaired
 * standby, or an older daemon that sends no `holderView`, keeps the standby card.
 */
export function showsHolderSupervisor(hub: SupervisorHubState): boolean {
  return isStandbyRole(hub.role) && hub.holderPairing === 'paired' && hub.holderView !== undefined;
}

export function holderName(hub: SupervisorHubState): string {
  return hub.holderLabel || hub.holderMachineId || 'another computer';
}

export function holderFailureText(code: string, holder: string): string {
  switch (code) {
    case 'SUPERVISOR_HOLDER_OUTDATED':
      return `${holder} runs an older Ferryx that cannot share its supervisor. Update Ferryx on ${holder}.`;
    case 'SUPERVISOR_HOLDER_REPAIR_REQUIRED':
      return `This computer has to be paired with ${holder} again. Re-pair it in Settings, Remote, then try again.`;
    default:
      return `Can't reach ${holder}.`;
  }
}

/** Move here and one Adopt per archived goal, for the workspace's overflow menu. */
export function holderMenuItems(hub: SupervisorHubState, lease: StandbyLease): MenuItem[] {
  const move: MenuItem[] =
    hub.available && lease.forceWarning === null
      ? [
          {
            label: lease.moving ? 'Moving…' : 'Move supervisor here',
            testId: 'supervisor-move-here',
            disabled: lease.moving,
            onSelect: () => void lease.move(false),
          },
        ]
      : [];
  const adopt = (hub.adoptable ?? []).map(
    (goal): MenuItem => ({
      label: `Adopt ${goal.title}`,
      testId: 'supervisor-adopt-archived',
      disabled: lease.adopting.has(goal.goalId),
      onSelect: () => void lease.adopt(goal.goalId),
    }),
  );
  return [...move, ...adopt];
}

export type HolderBannerProps = {
  readonly holder: string;
  readonly failure: HolderFailure | null;
  /** When the holder was last read; with `showingLast`, the age of what is on screen. */
  readonly reachedAtMs: number | null;
  /** A view read earlier is on screen. */
  readonly showingLast: boolean;
  readonly onRetry: () => void;
  readonly lease: StandbyLease;
  /** `strip` sits under the workspace header; `card` sits in the sidebar with its own Move/Adopt row. */
  readonly variant: 'strip' | 'card';
  /** The sidebar's Move/Adopt row; the workspace puts them in its overflow menu instead. */
  readonly row?: { readonly canMove: boolean; readonly adoptable: readonly ArchivedGoal[] };
};

export function HolderBanner({ holder, failure, reachedAtMs, showingLast, onRetry, lease, variant, row }: HolderBannerProps) {
  const offline = failure !== null;
  const lastRead = showingLast && reachedAtMs !== null ? ` Showing what it reported at ${localTimeLabel(reachedAtMs)}, read-only.` : '';
  const button = leaseButton();
  return (
    <section
      aria-label={`Supervisor on ${holder}`}
      data-testid="supervisor-holder-banner"
      data-state={offline ? 'offline' : 'live'}
      data-code={failure?.code}
      className={cn(
        'flex flex-col gap-2 text-xs leading-snug',
        variant === 'strip' ? 'shrink-0 border-b px-5 py-2' : 'rounded-md border px-2 py-1.5',
        offline
          ? 'border-status-warning-border bg-status-warning-container text-status-warning-on'
          : variant === 'strip'
            ? 'border-border text-muted-foreground'
            : 'border-border bg-card text-muted-foreground',
      )}
    >
      <div className="flex min-h-6 items-center gap-2">
        <Laptop aria-hidden className="size-3.5 shrink-0" />
        <p role="status" data-testid="supervisor-holder-text" className="min-w-0 flex-1">
          {offline ? `${holderFailureText(failure.code, holder)}${lastRead}` : `Supervisor runs on ${holder}.`}
        </p>
        {offline ? (
          <button
            type="button"
            data-testid="supervisor-holder-retry"
            onClick={onRetry}
            className="inline-flex h-6 shrink-0 items-center gap-1 rounded-md px-1.5 font-medium text-foreground hover:bg-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            <RotateCw aria-hidden className="size-3" />
            {SUPERVISOR_COPY.tryAgain}
          </button>
        ) : null}
      </div>
      {row && ((row.canMove && lease.forceWarning === null) || row.adoptable.length > 0) ? (
        <div data-testid="supervisor-holder-actions" className="flex flex-wrap items-center gap-2">
          {row.canMove && lease.forceWarning === null ? (
            <button
              type="button"
              data-testid="supervisor-move-here"
              aria-busy={lease.moving || undefined}
              disabled={lease.moving}
              onClick={() => void lease.move(false)}
              className={button}
            >
              {lease.moving ? 'Moving…' : 'Move supervisor here'}
            </button>
          ) : null}
          {row.adoptable.map((goal) => (
            <button
              key={goal.goalId}
              type="button"
              data-testid="supervisor-adopt-archived"
              data-goal-id={goal.goalId}
              aria-label={`Adopt ${goal.title}`}
              aria-busy={lease.adopting.has(goal.goalId) || undefined}
              disabled={lease.adopting.has(goal.goalId)}
              onClick={() => void lease.adopt(goal.goalId)}
              className={cn(button, 'max-w-full')}
            >
              <span className="truncate">Adopt {goal.title}</span>
            </button>
          ))}
        </div>
      ) : null}
      <MoveForceConfirm lease={lease} />
      {lease.error ? (
        <p role="alert" data-testid="supervisor-standby-error" className="text-status-warning">
          {lease.error}
        </p>
      ) : null}
    </section>
  );
}
