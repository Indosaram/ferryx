// The account supervisor lease in the panel: a computer that does not hold the lease is on
// standby. It says where the supervisor runs and offers "Move supervisor here" (a forced move
// shows its data-loss window and needs a second confirm), the pairing and host-mapping notices,
// and the open goals of its archived pre-lease supervisor with Adopt. It never starts a second
// supervisor. The lease warnings of a holder (hosts it cannot reach, ...) use `LeaseNotices`.
import { useState } from 'react';

import { cn } from '../../lib/cn';
import { leaseNotices, type SupervisorHubState } from '../../lib/supervisorModel';
import { forceMoveWarning, type SupervisorMoveResult } from '../../lib/unifiedSupervisor';

/** What an Adopt answers: the desktop IPC and the remote route both fit. */
export type LeaseAdoptResult = { readonly kind: 'ok' } | { readonly kind: 'error'; readonly message: string };

/** Local wall-clock time of the checkpoint a forced move would fall back to. */
function clockLabel(ms: number): string {
  const date = new Date(ms);
  return `${String(date.getHours()).padStart(2, '0')}:${String(date.getMinutes()).padStart(2, '0')}`;
}

const BUTTON =
  'inline-flex items-center justify-center rounded-md border border-input bg-secondary px-3 text-sm font-medium text-foreground transition-colors hover:bg-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50';

/** The lease buttons (Move here, Adopt, the force confirm) at desktop or touch size. */
export function leaseButton(touch?: boolean): string {
  return cn(BUTTON, touch ? 'min-h-11' : 'min-h-8');
}

/** Move here and Adopt of a standby, with their pending states, the force warning and the last error. */
export type StandbyLease = {
  readonly moving: boolean;
  /** A move the holder refused without force: the data-loss window the second confirm shows. */
  readonly forceWarning: string | null;
  readonly adopting: ReadonlySet<string>;
  readonly error: string | null;
  readonly move: (force: boolean) => Promise<void>;
  readonly cancelForce: () => void;
  readonly adopt: (goalId: string) => Promise<void>;
};

/** Runs `moveHere` and `adoptArchived` for a standby whose supervisor runs on `holder`. */
export function useStandbyLease(
  holder: string,
  moveHere?: (force: boolean) => Promise<SupervisorMoveResult>,
  adoptArchived?: (goalIds: readonly string[]) => Promise<LeaseAdoptResult>,
): StandbyLease {
  const [moving, setMoving] = useState(false);
  const [forceWarning, setForceWarning] = useState<string | null>(null);
  const [adopting, setAdopting] = useState<ReadonlySet<string>>(() => new Set());
  const [error, setError] = useState<string | null>(null);

  const move = async (force: boolean) => {
    if (!moveHere || moving) return;
    setMoving(true);
    setError(null);
    const result = await moveHere(force);
    setMoving(false);
    if (result.kind === 'force-required') {
      setForceWarning(forceMoveWarning(result, holder, clockLabel));
      return;
    }
    setForceWarning(null);
    if (result.kind === 'error') setError(`Could not move the supervisor: ${result.message}`);
  };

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

  return { moving, forceWarning, adopting, error, move, cancelForce: () => setForceWarning(null), adopt };
}

/** The second confirm of a forced move, shown while the lease holds a force warning. */
export function MoveForceConfirm({ lease, touch }: { lease: StandbyLease; touch?: boolean }) {
  if (lease.forceWarning === null) return null;
  const button = leaseButton(touch);
  return (
    <div
      data-testid="supervisor-move-force"
      role="alert"
      className="flex flex-col gap-2 rounded-md border border-status-warning-border bg-status-warning-container p-2 text-status-warning-on"
    >
      <span data-testid="supervisor-move-force-warning">{lease.forceWarning}</span>
      <div className="flex gap-2">
        <button type="button" data-testid="supervisor-move-force-confirm" disabled={lease.moving} onClick={() => void lease.move(true)} className={button}>
          Move anyway
        </button>
        <button type="button" data-testid="supervisor-move-force-cancel" disabled={lease.moving} onClick={lease.cancelForce} className={button}>
          Cancel
        </button>
      </div>
    </div>
  );
}

/** Lease warnings of one computer (`here` names it): unreachable hosts, dropped observations, a blocked takeover. */
export function LeaseNotices({ hub, here, touch }: { hub: SupervisorHubState; here: string; touch?: boolean }) {
  const notices = leaseNotices(hub, here);
  if (notices.length === 0) return null;
  return (
    <div className="flex flex-col gap-1">
      {notices.map((notice) => (
        <p
          key={notice.kind}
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

export type StandbyCardProps = {
  hub: SupervisorHubState;
  /** This computer's name in the text: "This computer" on the desktop, the machine label on the phone. */
  here: string;
  /** The holder's name when the hub does not report one (the account host the surface knows). */
  fallbackHolder?: string | null;
  /** Absent: no move is offered. */
  moveHere?: (force: boolean) => Promise<SupervisorMoveResult>;
  /** Absent: the archived goals are listed without Adopt. */
  adoptArchived?: (goalIds: readonly string[]) => Promise<LeaseAdoptResult>;
  touch?: boolean;
  /** Distinguishes several standby cards on one surface. */
  machineId?: string;
};

export function StandbyCard({ hub, here, fallbackHolder, moveHere, adoptArchived, touch, machineId }: StandbyCardProps) {
  const holder = hub.holderLabel || fallbackHolder || hub.holderMachineId || 'another computer';
  const lease = useStandbyLease(holder, moveHere, adoptArchived);
  const { moving, forceWarning, adopting, error, move, adopt } = lease;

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
        Supervisor runs on {holder}. {here} is on standby.
      </p>
      {moveHere && hub.available && forceWarning === null ? (
        <button
          type="button"
          data-testid="supervisor-move-here"
          aria-busy={moving || undefined}
          disabled={moving}
          onClick={() => void move(false)}
          className={cn(button, 'self-start')}
        >
          {moving ? 'Moving…' : 'Move supervisor here'}
        </button>
      ) : null}
      <MoveForceConfirm lease={lease} touch={touch} />
      {hub.holderPaired === false ? (
        <p data-testid="supervisor-standby-unpaired">
          {here} is not paired to {holder}, so its sessions are not supervised yet.
          {hub.holderPairingReason ? ` To fix: ${hub.holderPairingReason}.` : null}
        </p>
      ) : null}
      {unmapped.length > 0 ? (
        <p data-testid="supervisor-standby-unmapped">
          Some goals name a computer {here} does not know ({unmapped.join(', ')}). They stay held until it is paired.
        </p>
      ) : null}
      {adoptable.length > 0 ? (
        <ul data-testid="supervisor-adoptable" className="flex flex-col gap-1">
          {adoptable.map((goal) => (
            <li key={goal.goalId} data-testid="supervisor-adoptable-goal" data-goal-id={goal.goalId} className="flex min-w-0 items-center gap-2">
              <span className="min-w-0 flex-1">
                <span className="block truncate text-foreground">{goal.title}</span>
                <span className="block truncate">Adoptable from {goal.fromMachine || here}</span>
              </span>
              {adoptArchived ? (
                <button
                  type="button"
                  data-testid="supervisor-adopt-archived"
                  aria-label={`Adopt ${goal.title}`}
                  aria-busy={adopting.has(goal.goalId) || undefined}
                  disabled={adopting.has(goal.goalId)}
                  onClick={() => void adopt(goal.goalId)}
                  className={button}
                >
                  Adopt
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
