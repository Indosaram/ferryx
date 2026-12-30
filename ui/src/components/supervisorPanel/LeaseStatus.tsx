// The account supervisor lease in the panel: a computer that does not hold the lease is on
// standby. It says where the supervisor runs, the pairing and host-mapping notices, and the open
// goals of its archived pre-lease supervisor with Adopt. It never starts a second supervisor and
// never moves it: `ferryx hub move-here` on the machine that should take over is the manual path.
// The lease warnings of a holder (hosts it cannot reach, ...) use `LeaseNotices`.
import { useState } from 'react';

import { cn } from '../../lib/cn';
import { isOpaqueMachineId } from '../../lib/machineLabel';
import { leaseNotices, type SupervisorHubState } from '../../lib/supervisorModel';

import { tr } from "../../mail/app/i18n/language";
/** What an Adopt answers: the desktop IPC and the remote route both fit. */
export type LeaseAdoptResult = { readonly kind: 'ok' } | { readonly kind: 'error'; readonly message: string };

/** The one manual way to move the supervisor, named where a takeover is blocked. */
export const MOVE_HERE_HINT = 'Run "ferryx hub move-here" on the machine that should take over.';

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
  readonly adopt: (goalId: string) => Promise<void>;
};

/** Runs `adoptArchived` for a standby. */
export function useStandbyLease(adoptArchived?: (goalIds: readonly string[]) => Promise<LeaseAdoptResult>): StandbyLease {
  const [adopting, setAdopting] = useState<ReadonlySet<string>>(() => new Set());
  const [error, setError] = useState<string | null>(null);

  const adopt = async (goalId: string) => {
    if (!adoptArchived || adopting.has(goalId)) return;
    setAdopting((prev) => new Set(prev).add(goalId));
    setError(null);
    const result = await adoptArchived([goalId]);
    setAdopting((prev) => {
      const copy = new Set(prev);
      copy.delete(goalId);
      return copy;
    });
    if (result.kind === 'error') setError(`Could not adopt the goal: ${result.message}`);
  };

  return { adopting, error, adopt };
}

/** Lease warnings of one computer (`here` names it): unreachable hosts, a blocked takeover, connector problems. */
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
          {notice.kind === 'promotion-blocked' ? ` ${MOVE_HERE_HINT}` : null}
        </p>
      ))}
    </div>
  );
}

/**
 * The hosts goals name that this computer cannot map, as a person reads them. Most arrive as
 * `unmapped:<relay host url>` keys, which name nothing on screen: those are only counted.
 */
export function unmappedHostsText(unmapped: readonly string[]): string {
  const named = unmapped.filter((host) => !isOpaqueMachineId(host));
  const unnamed = unmapped.length - named.length;
  if (named.length === 0) return unnamed === 1 ? 'a computer' : `${unnamed} computers`;
  const others = unnamed === 0 ? [] : [unnamed === 1 ? '1 other' : `${unnamed} others`];
  return `${unmapped.length === 1 ? 'a computer' : 'computers'} (${[...named, ...others].join(', ')})`;
}

export type StandbyCardProps = {
  hub: SupervisorHubState;
  /** This computer's name in the text: "This computer" on the desktop, the machine label on the phone. */
  here: string;
  /** The holder's name when the hub does not report one (the account host the surface knows). */
  fallbackHolder?: string | null;
  /** Absent: the archived goals are listed without Adopt. */
  adoptArchived?: (goalIds: readonly string[]) => Promise<LeaseAdoptResult>;
  touch?: boolean;
  /** Distinguishes several standby cards on one surface. */
  machineId?: string;
};

export function StandbyCard({ hub, here, fallbackHolder, adoptArchived, touch, machineId }: StandbyCardProps) {
  const holder = hub.holderLabel || fallbackHolder || hub.holderMachineId || 'another computer';
  const { adopting, error, adopt } = useStandbyLease(adoptArchived);

  const text = touch ? 'text-sm' : 'text-xs';
  const button = leaseButton(touch);
  const adoptable = hub.adoptable ?? [];
  const unmapped = hub.unmappedHosts ?? [];
  return (
    <section
      aria-label={`${here} on standby`}
      data-testid="supervisor-standby"
      data-machine-id={machineId}
      className={cn('flex flex-col gap-2 rounded-xl border border-border bg-card p-3 leading-snug text-muted-foreground', text)}
    >
      <p data-testid="supervisor-standby-text" role="status" className="text-foreground">
        {`Supervisor runs on ${holder}.`}
      </p>
      {hub.holderPaired === false ? (
        <p data-testid="supervisor-standby-unpaired">
          {here} is not paired to {holder}, so its sessions are not supervised yet.
          {hub.holderPairingReason ? ` To fix: ${hub.holderPairingReason}.` : null}
        </p>
      ) : null}
      {unmapped.length > 0 ? (
        <p data-testid="supervisor-standby-unmapped">
          Some goals name {unmappedHostsText(unmapped)} {here} does not know. They stay held until it is paired.
        </p>
      ) : null}
      {adoptable.length > 0 ? (
        <ul data-testid="supervisor-adoptable" className="flex flex-col gap-1">
          {adoptable.map((goal) => (
            <li key={goal.goalId} data-testid="supervisor-adoptable-goal" data-goal-id={goal.goalId} className="flex min-w-0 items-center gap-2">
              <span className="min-w-0 flex-1">
                <span className="block truncate text-foreground">{goal.title}</span>
                <span className="block truncate">
                  {/* A source named by a raw relay host id is only "another computer" to a person. */}
                  Adoptable from{' '}
                  {!goal.fromMachine ? here : isOpaqueMachineId(goal.fromMachine) ? 'another computer' : goal.fromMachine}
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
          ))}
        </ul>
      ) : null}
      <LeaseNotices hub={hub} here={here} touch={touch} />
      {error ? (
        <p role="alert" data-testid="supervisor-standby-error" className="text-status-warning">
          {error}
        </p>
      ) : null}
    </section>
  );
}
