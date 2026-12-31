// The account supervisor lease in the panel: a computer that does not hold the lease is on
// standby. Where the supervisor runs is not said; only the open goals of the standby's archived
// pre-lease supervisor are offered with Adopt. The connector problems of a hub use `LeaseNotices`.
import { useState } from 'react';

import { cn } from '../../lib/cn';
import { isOpaqueMachineId } from '../../lib/machineLabel';
import { leaseNotices, type SupervisorHubState } from '../../lib/supervisorModel';
import { isSupervisorConnectionFailure } from '../../lib/supervisorConnection';
import { errorDetail, userFacingError } from '../../lib/userFacingError';
import { ErrorNote } from '../ui/ErrorNote';

import { tr } from "../../mail/app/i18n/language";
/** What an Adopt answers: the desktop IPC and the remote route both fit. */
export type LeaseAdoptResult = { readonly kind: 'ok' } | { readonly kind: 'error'; readonly message: string; readonly code?: string };

const BUTTON =
  'inline-flex items-center justify-center rounded-md border border-input bg-secondary px-3 text-sm font-medium text-foreground transition-colors hover:bg-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50';

/** The lease buttons (Adopt) at desktop or touch size. */
export function leaseButton(touch?: boolean): string {
  return cn(BUTTON, touch ? 'min-h-11' : 'min-h-8');
}

/** Adopt of a standby, with its pending goals and the last error. */
export type StandbyLease = {
  readonly adopting: ReadonlySet<string>;
  readonly error: string | null;
  readonly errorDetail?: string | null;
  readonly adopt: (goalId: string) => Promise<void>;
};

/** Runs `adoptArchived` for a standby. */
export function useStandbyLease(adoptArchived?: (goalIds: readonly string[]) => Promise<LeaseAdoptResult>): StandbyLease {
  const [adopting, setAdopting] = useState<ReadonlySet<string>>(() => new Set());
  const [error, setError] = useState<string | null>(null);
  const [detail, setDetail] = useState<string | null>(null);

  const adopt = async (goalId: string) => {
    if (!adoptArchived || adopting.has(goalId)) return;
    setAdopting((prev) => new Set(prev).add(goalId));
    setError(null);
    setDetail(null);
    const result = await adoptArchived([goalId]);
    setAdopting((prev) => {
      const copy = new Set(prev);
      copy.delete(goalId);
      return copy;
    });
    // Out of touch: the surface's spinner says it, and the goal can be adopted again once it is back.
    if (result.kind === 'error' && !isSupervisorConnectionFailure(result)) {
      setError(userFacingError(result, { lead: tr("Couldn't adopt that goal.", '목표를 넘겨받지 못했습니다.') }));
      setDetail(errorDetail(result));
    }
  };

  return { adopting, error, errorDetail: detail, adopt };
}

/** The hub problems of one computer (`here` names it) that need the owner: chat tokens, Telegram, stopped jobs. */
export function LeaseNotices({ hub, here, touch }: { hub: SupervisorHubState; here: string; touch?: boolean }) {
  const notices = leaseNotices(hub, here);
  if (notices.length === 0) return null;
  return (
    <div className="flex flex-col gap-1">
      {notices.map((notice) => (
        <p
          key={`${notice.kind}:${notice.text}`}
          data-testid="supervisor-lease-notice"
          data-kind={notice.kind}
          role="status"
          className={cn(
            'rounded-md border border-status-warning-border bg-status-warning-container px-2 py-1.5 leading-snug text-status-warning-on',
            touch ? 'text-sm' : 'text-xs',
          )}
        >
          {notice.text}
        </p>
      ))}
    </div>
  );
}

export type AdoptableGoalsCardProps = {
  hub: SupervisorHubState;
  /** This computer's name in the text: "This computer" on the desktop, the machine label on the phone. */
  here: string;
  /** Absent: the archived goals are listed without Adopt. */
  adoptArchived?: (goalIds: readonly string[]) => Promise<LeaseAdoptResult>;
  touch?: boolean;
  /** Distinguishes the cards of several standbys on one surface. */
  machineId?: string;
};

/** The open goals of a standby's archived supervisor, with Adopt. Nothing while there are none. */
export function AdoptableGoalsCard({ hub, here, adoptArchived, touch, machineId }: AdoptableGoalsCardProps) {
  const { adopting, error, errorDetail: detail, adopt } = useStandbyLease(adoptArchived);

  const text = touch ? 'text-sm' : 'text-xs';
  const button = leaseButton(touch);
  const adoptable = hub.adoptable ?? [];
  if (adoptable.length === 0 && !error) return null;
  return (
    <section
      aria-label={tr('Archived goals', '보관된 목표')}
      data-testid="supervisor-standby"
      data-machine-id={machineId}
      className={cn('flex flex-col gap-2 rounded-xl border border-border bg-card p-3 leading-snug text-muted-foreground', text)}
    >
      {adoptable.length > 0 ? (
        <ul data-testid="supervisor-adoptable" className="flex flex-col gap-1">
          {adoptable.map((goal) => {
            const source = !goal.fromMachine
              ? here
              : isOpaqueMachineId(goal.fromMachine)
                ? tr('another computer', '다른 컴퓨터')
                : goal.fromMachine;
            return (
              <li key={goal.goalId} data-testid="supervisor-adoptable-goal" data-goal-id={goal.goalId} className="flex min-w-0 items-center gap-2">
                <span className="min-w-0 flex-1">
                  <span className="block truncate text-foreground">{goal.title}</span>
                  <span className="block truncate">
                    {/* A source named by a raw relay host id is only "another computer" to a person. */}
                    {tr(`Adoptable from ${source}`, `${source}에서 넘겨받을 수 있음`)}
                  </span>
                </span>
                {adoptArchived ? (
                  <button
                    type="button"
                    data-testid="supervisor-adopt-archived"
                    aria-label={tr(`Adopt ${goal.title}`, `${goal.title} 넘겨받기`)}
                    aria-busy={adopting.has(goal.goalId) || undefined}
                    disabled={adopting.has(goal.goalId)}
                    onClick={() => void adopt(goal.goalId)}
                    className={button}
                  >
                    {tr("Adopt", "넘겨받기")}
                  </button>
                ) : null}
              </li>
            );
          })}
        </ul>
      ) : null}
      {error ? (
        <ErrorNote
          error={{ text: error, detail: detail ?? null }}
          data-testid="supervisor-standby-error"
          className="text-status-warning"
        />
      ) : null}
    </section>
  );
}
