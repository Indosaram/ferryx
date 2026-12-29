// A standby desktop showing the lease holder's supervisor: one banner says where the supervisor
// runs, and when the holder could not be read it says why, that the view is the last one read
// and read-only, how many chat messages wait in this machine's outbox, and offers a retry. The
// reason comes from a refusal code only, never its text. No surface moves the supervisor.
import { Laptop, RotateCw } from 'lucide-react';

import { cn } from '../../lib/cn';
import { isStandbyRole, type ArchivedGoal, type SupervisorHubState } from '../../lib/supervisorModel';
import { SUPERVISOR_COPY } from './copy';
import type { MenuItem } from './controls';
import { leaseButton, type StandbyLease } from './LeaseStatus';
import { localTimeLabel } from './PanelSurface';

import { tr } from "../../mail/app/i18n/language";
/** Why the holder's supervisor could not be read now. */
export type HolderFailure = { readonly code: string; readonly message: string };

/** The refusals that mean the holder itself is out of reach, so its last view stays read-only. */
const HOLDER_FAILURE_CODES: ReadonlySet<string> = new Set([
  'SUPERVISOR_UNAVAILABLE',
  'SUPERVISOR_HOLDER_OUTDATED',
  'SUPERVISOR_HOLDER_REPAIR_REQUIRED',
  'SUPERVISOR_HOLDER_UNREACHABLE',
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
      return `${holder} is unreachable. Messages you send are queued here and delivered when it returns or when this machine takes over.`;
  }
}

/** Why a bot held on another machine is read-only, in the backend's own words. */
export function awayBotText(bot: string, holder: string, failure: HolderFailure): string {
  // The standby's sentence says sends are queued here, and none are for another machine's bot.
  const outOfReach = failure.code === 'SUPERVISOR_UNAVAILABLE' || failure.code === 'SUPERVISOR_HOLDER_UNREACHABLE';
  const why = failure.message || (outOfReach ? `${holder} is unreachable.` : holderFailureText(failure.code, holder));
  return `${bot} on ${holder} is read-only: ${why}`;
}

/** One Adopt per archived goal, for the workspace's overflow menu. */
export function holderMenuItems(hub: SupervisorHubState, lease: StandbyLease): MenuItem[] {
  return (hub.adoptable ?? []).map(
    (goal): MenuItem => ({
      label: `Adopt ${goal.title}`,
      testId: 'supervisor-adopt-archived',
      disabled: lease.adopting.has(goal.goalId),
      onSelect: () => void lease.adopt(goal.goalId),
    }),
  );
}

/** How many messages the supervisor chat holds here for the holder, as the banner says it. */
export function heldCountText(count: number): string {
  return count === 1 ? '1 message is queued here.' : `${count} messages are queued here.`;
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
  /** `strip` sits under the workspace header; `card` sits in the sidebar with its own Adopt row. */
  readonly variant: 'strip' | 'card';
  /** The sidebar's Adopt row; the workspace puts it in its overflow menu instead. */
  readonly row?: { readonly adoptable: readonly ArchivedGoal[] };
  /** Messages the supervisor chat holds here for the holder. Shown while the holder is out of reach. */
  readonly heldCount?: number;
  /** Replaces the sentence an unreachable holder is told with. */
  readonly awayText?: string;
};

export function HolderBanner({ holder, failure, reachedAtMs, showingLast, onRetry, lease, variant, row, heldCount = 0, awayText }: HolderBannerProps) {
  const offline = failure !== null;
  const lastRead = showingLast && reachedAtMs !== null ? ` Showing what it reported at ${localTimeLabel(reachedAtMs)}, read-only.` : '';
  const button = leaseButton();
  return (
    <section
      aria-label={tr(`Supervisor on ${holder}`, `${holder}에서 실행 중인 수퍼바이저`)}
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
          {offline ? `${awayText ?? holderFailureText(failure.code, holder)}${lastRead}` : `Supervisor runs on ${holder}.`}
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
      {offline && heldCount > 0 ? (
        <p data-testid="supervisor-holder-held" data-count={heldCount}>
          {heldCountText(heldCount)}
        </p>
      ) : null}
      {row && row.adoptable.length > 0 ? (
        <div data-testid="supervisor-holder-actions" className="flex flex-wrap items-center gap-2">
          {row.adoptable.map((goal) => (
            <button
              key={goal.goalId}
              type="button"
              data-testid="supervisor-adopt-archived"
              data-goal-id={goal.goalId}
              aria-label={tr(`Adopt ${goal.title}`, `${goal.title} 넘겨받기`)}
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
      {lease.error ? (
        <p role="alert" data-testid="supervisor-standby-error" className="text-status-warning">
          {lease.error}
        </p>
      ) : null}
    </section>
  );
}
