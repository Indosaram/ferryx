// Behaviour every supervisor surface shares: menus that close on outside press and Escape, the
// grace window before an answer or a stop is sent, the pause and setup calls, and the one-line
// feedback that says what an action did.
import { useCallback, useEffect, useRef, useState, type ReactNode, type RefObject } from 'react';

import { cn } from '../../lib/cn';
import { useOverlayHistory } from '../../remote/home/usePhoneNavigation';
import type { PanelActionResult, PanelActions } from '../../lib/supervisorPanel/actions';
import { stoppedNotice, SUPERVISOR_COPY } from './copy';

/** How long an answer or a stop waits before it is sent, so a slip can be taken back. */
export const ACTION_GRACE_MS = 3000;

/** Closes an open menu on a press outside `ref` or on Escape. */
export function useDismissableMenu<T extends HTMLElement>(open: boolean, close: () => void): RefObject<T> {
  const ref = useRef<T>(null);
  const closeRef = useRef(close);
  closeRef.current = close;
  useEffect(() => {
    if (!open) return;
    const onEvent = (event: Event) => {
      if (event instanceof KeyboardEvent ? event.key === 'Escape' : !ref.current?.contains(event.target as Node)) {
        closeRef.current();
      }
    };
    document.addEventListener('pointerdown', onEvent);
    document.addEventListener('keydown', onEvent);
    return () => {
      document.removeEventListener('pointerdown', onEvent);
      document.removeEventListener('keydown', onEvent);
    };
  }, [open]);
  return ref;
}

export interface MenuItem {
  readonly label: string;
  readonly icon?: ReactNode;
  readonly onSelect: () => void;
  readonly disabled?: boolean;
  readonly testId?: string;
}

/**
 * A small menu rendered in place (no portal), so nothing floats above the native terminal
 * surfaces. The trigger is whatever `trigger` draws inside a button named `label`.
 */
export function OverflowMenu({
  label,
  items,
  trigger,
  touch,
  triggerClassName,
  triggerTestId,
}: {
  label: string;
  items: readonly MenuItem[];
  trigger: ReactNode;
  touch?: boolean;
  triggerClassName?: string;
  triggerTestId?: string;
}) {
  const [open, setOpen] = useState(false);
  const ref = useDismissableMenu<HTMLDivElement>(open, () => setOpen(false));
  useOverlayHistory(open && touch === true, () => setOpen(false));
  if (items.length === 0) return null;
  return (
    <div ref={ref} className="relative shrink-0">
      <button
        type="button"
        aria-label={label}
        aria-haspopup="menu"
        aria-expanded={open}
        data-testid={triggerTestId}
        onClick={() => setOpen((value) => !value)}
        className={cn(
          'grid place-items-center text-muted-foreground transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring',
          triggerClassName ?? (touch ? 'size-11 rounded-full' : 'size-7 rounded-md hover:bg-accent'),
        )}
      >
        {trigger}
      </button>
      {open ? (
        <div
          role="menu"
          aria-label={label}
          className={cn(
            'absolute right-0 top-full z-30 mt-1 overflow-hidden border p-1 shadow-elevation-4',
            touch
              ? 'min-w-[250px] rounded-xl border-chat-border bg-chat-surface-raised [&_svg]:text-chat-foreground-secondary'
              : 'min-w-[180px] rounded-lg border-border bg-popover',
          )}
        >
          {items.map((item) => (
            <button
              key={item.label}
              type="button"
              role="menuitem"
              data-testid={item.testId}
              disabled={item.disabled}
              onClick={() => {
                setOpen(false);
                item.onSelect();
              }}
              className={cn(
                'flex w-full items-center justify-between gap-3 rounded-md text-left text-foreground hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50',
                touch ? 'min-h-11 px-3 text-sm' : 'h-8 px-2.5 text-xs',
              )}
            >
              <span>{item.label}</span>
              {item.icon}
            </button>
          ))}
        </div>
      ) : null}
    </div>
  );
}

export interface ActionFeedback {
  readonly notice: string | null;
  readonly error: string | null;
  /** Shows the refusal, or `okNotice` when the call was accepted. True when accepted. */
  readonly report: (call: Promise<PanelActionResult>, okNotice?: string) => Promise<boolean>;
  readonly clear: () => void;
}

/** What the last action did, in one line: a passing notice or a refusal that stays. */
export function useActionFeedback(noticeMs = 4000): ActionFeedback {
  const [notice, setNotice] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const timer = useRef<number | null>(null);
  useEffect(() => () => {
    if (timer.current !== null) window.clearTimeout(timer.current);
  }, []);
  const report = useCallback(
    async (call: Promise<PanelActionResult>, okNotice?: string) => {
      const result = await call;
      if (timer.current !== null) window.clearTimeout(timer.current);
      if (!result.ok) {
        setNotice(null);
        setError(result.message);
        return false;
      }
      setError(null);
      setNotice(okNotice ?? null);
      if (okNotice) timer.current = window.setTimeout(() => setNotice(null), noticeMs);
      return true;
    },
    [noticeMs],
  );
  const clear = useCallback(() => {
    setNotice(null);
    setError(null);
  }, []);
  return { notice, error, report, clear };
}

export function FeedbackLine({ feedback, touch, className }: { feedback: ActionFeedback; touch?: boolean; className?: string }) {
  if (feedback.error) {
    return (
      <p role="alert" data-testid="supervisor-panel-error" className={cn('text-status-warning', touch ? 'px-1 text-sm' : 'text-xs', className)}>
        {feedback.error}
      </p>
    );
  }
  return (
    <p role="status" data-testid="supervisor-panel-notice" className={cn('text-muted-foreground', touch ? 'px-1 text-sm' : 'text-xs', !feedback.notice && 'sr-only', className)}>
      {feedback.notice ?? ''}
    </p>
  );
}

/** Pause/resume and setup, with their pending flags, reported through one feedback line. */
export function useSupervisorControls(actions: PanelActions, paused: boolean) {
  const feedback = useActionFeedback();
  const [pausing, setPausing] = useState(false);
  const [setupPending, setSetupPending] = useState(false);
  const [setupError, setSetupError] = useState<string | null>(null);
  const togglePause = async () => {
    if (pausing) return;
    setPausing(true);
    await feedback.report(actions.setPaused(!paused), paused ? SUPERVISOR_COPY.resumedNotice : SUPERVISOR_COPY.pausedNotice);
    setPausing(false);
  };
  const turnOn = async () => {
    if (setupPending) return;
    setSetupPending(true);
    setSetupError(null);
    const result = await actions.turnOn();
    setSetupPending(false);
    if (!result.ok) setSetupError(result.message);
  };
  return { feedback, pausing, togglePause, setupPending, setupError, turnOn };
}

/**
 * A call held for `graceMs` before it runs: `queue` starts the countdown, `cancel` drops it,
 * `flush` runs it now. Only one call is held at a time; a new one replaces the old.
 */
export function useGraceAction<T>(graceMs: number = ACTION_GRACE_MS) {
  const [queued, setQueued] = useState<{ value: T; deadline: number } | null>(null);
  const [now, setNow] = useState(() => Date.now());
  const runRef = useRef<((value: T) => void) | null>(null);
  useEffect(() => {
    if (!queued) return;
    const fire = () => {
      const run = runRef.current;
      runRef.current = null;
      setQueued(null);
      run?.(queued.value);
    };
    const remaining = queued.deadline - Date.now();
    if (remaining <= 0) {
      fire();
      return;
    }
    const tick = window.setInterval(() => setNow(Date.now()), 250);
    const done = window.setTimeout(fire, remaining);
    return () => {
      window.clearInterval(tick);
      window.clearTimeout(done);
    };
  }, [queued]);
  const queue = useCallback(
    (value: T, run: (value: T) => void) => {
      runRef.current = run;
      // One clock read: a millisecond between two reads would show a 3 s grace as "4s".
      const startedAt = Date.now();
      setNow(startedAt);
      setQueued({ value, deadline: startedAt + graceMs });
    },
    [graceMs],
  );
  const cancel = useCallback(() => {
    runRef.current = null;
    setQueued(null);
  }, []);
  const flush = useCallback(() => {
    setQueued((current) => (current ? { ...current, deadline: 0 } : current));
  }, []);
  const secondsLeft = queued ? Math.max(1, Math.ceil((queued.deadline - now) / 1000)) : 0;
  return { queued: queued?.value ?? null, secondsLeft, queue, cancel, flush };
}

const STOP_BUTTON =
  'inline-flex shrink-0 items-center justify-center rounded-md font-semibold transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50';

/**
 * The one Stop control: a held stop with a visible countdown and Cancel, then the result in the
 * shared feedback line. Same look on every surface; `touch` only changes its size.
 */
export function StopControl({
  title,
  onStop,
  feedback,
  touch,
}: {
  title: string;
  onStop: () => Promise<PanelActionResult>;
  feedback?: ActionFeedback;
  touch?: boolean;
}) {
  const grace = useGraceAction<true>();
  const size = touch ? 'min-h-11 px-3.5 text-sm' : 'h-7 px-3 text-xs';
  if (grace.queued) {
    return (
      <span className="flex shrink-0 items-center gap-1" data-testid="stop-countdown">
        <span role="status" className={cn('tabular-nums text-muted-foreground', touch ? 'text-sm' : 'text-xs')}>
          {`${SUPERVISOR_COPY.stopping} in ${grace.secondsLeft}s`}
        </span>
        <button type="button" aria-label={`Cancel stopping ${title}`} onClick={grace.cancel} className={cn(STOP_BUTTON, size, 'bg-secondary text-foreground hover:bg-accent')}>
          {SUPERVISOR_COPY.cancel}
        </button>
        <button type="button" aria-label={`Stop ${title} now`} onClick={grace.flush} className={cn(STOP_BUTTON, size, 'bg-status-warning-container text-status-warning-on')}>
          Now
        </button>
      </span>
    );
  }
  return (
    <button
      type="button"
      aria-label={`Stop ${title}`}
      onClick={() =>
        grace.queue(true, () => {
          const call = onStop();
          if (feedback) void feedback.report(call, stoppedNotice(title));
        })
      }
      className={cn(STOP_BUTTON, size, 'bg-status-warning-container text-status-warning-on hover:opacity-90')}
    >
      {SUPERVISOR_COPY.stop}
    </button>
  );
}
