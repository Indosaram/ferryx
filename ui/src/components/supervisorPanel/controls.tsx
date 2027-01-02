// Behaviour every supervisor surface shares: menus that close on outside press and Escape, the
// grace window before an answer or a stop is sent, the pause and setup calls, and the one-line
// feedback that says what an action did.
import { useCallback, useEffect, useLayoutEffect, useRef, useState, type ReactNode, type RefObject } from 'react';

import { cn } from '../../lib/cn';
import { openContextMenu, type NativeMenuEntry, type NativeMenuPoint } from '../../lib/contextMenu';
import { useOverlayHistory } from '../../remote/home/usePhoneNavigation';
import type { PanelActionResult, PanelActions } from '../../lib/supervisorPanel/actions';
import type { LegacyGoal } from '../../lib/supervisorPanel/legacyGoals';
import { isSupervisorConnectionFailure } from '../../lib/supervisorConnection';
import { ErrorNote } from '../ui/ErrorNote';
import { stoppedNotice, SUPERVISOR_COPY } from './copy';

import { tr } from "../../mail/app/i18n/language";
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
  readonly destructive?: boolean;
  readonly testId?: string;
}

/** Opens a `MenuItem[]` list through the unified context menu adapter (native on desktop, clamped DOM on web). */
export function openSupervisorMenuItems(
  items: readonly MenuItem[],
  position: NativeMenuPoint,
  ariaLabel: string,
  signal?: AbortSignal,
): Promise<() => void> {
  const entries: NativeMenuEntry[] = items.map((item, index) => ({
    kind: 'item',
    id: String(index),
    label: item.label,
    enabled: !item.disabled,
    ...(item.destructive ? { destructive: true } : {}),
  }));
  return openContextMenu(
    'cmd_native_popup_menu',
    entries,
    position,
    (id) => {
      const idx = Number.parseInt(id, 10);
      if (Number.isFinite(idx)) items[idx]?.onSelect();
    },
    { signal, ariaLabel },
  );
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
  const [openUpward, setOpenUpward] = useState(false);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const close = useCallback(() => setOpen(false), []);
  const ref = useDismissableMenu<HTMLDivElement>(open, close);
  useOverlayHistory(open && touch === true, close);

  useLayoutEffect(() => {
    if (!open) return;
    const rect = triggerRef.current?.getBoundingClientRect();
    if (!rect || typeof window === 'undefined') {
      setOpenUpward(false);
      return;
    }
    const spaceBelow = window.innerHeight - rect.bottom;
    const estimatedHeight = items.length * (touch ? 44 : 32) + 16;
    setOpenUpward(spaceBelow < estimatedHeight && rect.top > spaceBelow);
  }, [open, items.length, touch]);

  useEffect(() => {
    if (!open) return;
    menuRef.current?.querySelector<HTMLButtonElement>('[role="menuitem"]:not(:disabled)')?.focus();
  }, [open]);
  if (items.length === 0) return null;
  return (
    <div ref={ref} className="relative shrink-0">
      <button
        ref={triggerRef}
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
          ref={menuRef}
          role="menu"
          aria-label={label}
          onKeyDown={(event) => {
            if (event.key === 'Escape') {
              event.preventDefault();
              event.stopPropagation();
              setOpen(false);
              triggerRef.current?.focus();
              return;
            }
            const menuItems = Array.from(
              menuRef.current?.querySelectorAll<HTMLButtonElement>('[role="menuitem"]:not(:disabled)') ?? [],
            );
            if (menuItems.length === 0) return;
            const current = menuItems.indexOf(document.activeElement as HTMLButtonElement);
            let next = -1;
            if (event.key === 'ArrowDown') next = current < 0 ? 0 : (current + 1) % menuItems.length;
            else if (event.key === 'ArrowUp') next = current < 0 ? menuItems.length - 1 : (current - 1 + menuItems.length) % menuItems.length;
            else if (event.key === 'Home') next = 0;
            else if (event.key === 'End') next = menuItems.length - 1;
            if (next >= 0) {
              event.preventDefault();
              menuItems[next]?.focus();
            }
          }}
          className={cn(
            'absolute right-0 z-30 overflow-hidden border p-1 shadow-elevation-4',
            openUpward ? 'bottom-full mb-1' : 'top-full mt-1',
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
        // The surface's spinner says it is reconnecting; what was asked for is still there to ask again.
        setError(isSupervisorConnectionFailure(result) ? null : result.message);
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
      <ErrorNote
        error={feedback.error}
        data-testid="supervisor-panel-error"
        className={cn('text-status-warning', touch ? 'px-1 text-sm' : 'text-xs', className)}
      />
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
    if (!result.ok && !isSupervisorConnectionFailure(result)) setSetupError(result.message);
  };
  return { feedback, pausing, togglePause, setupPending, setupError, turnOn };
}

/** Pausing and resuming one session's goal, with the lanes whose change is on its way. */
export function useLanePause(actions: PanelActions, feedback: ActionFeedback) {
  const [pausingLanes, setPausingLanes] = useState<ReadonlySet<string>>(() => new Set());
  const toggleLane = async (goal: LegacyGoal) => {
    if (pausingLanes.has(goal.laneKey)) return;
    setPausingLanes((current) => new Set(current).add(goal.laneKey));
    await feedback.report(actions.setLanePaused(goal.laneKey, !goal.paused));
    setPausingLanes((current) => {
      const next = new Set(current);
      next.delete(goal.laneKey);
      return next;
    });
  };
  return { pausingLanes, toggleLane };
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
  grace: externalGrace,
}: {
  title: string;
  onStop: () => Promise<PanelActionResult>;
  feedback?: ActionFeedback;
  touch?: boolean;
  grace?: ReturnType<typeof useGraceAction<true>>;
}) {
  const internalGrace = useGraceAction<true>();
  const grace = externalGrace ?? internalGrace;
  const size = touch ? 'min-h-11 px-3.5 text-sm' : 'h-7 px-3 text-xs';
  if (grace.queued) {
    return (
      <span className="flex shrink-0 items-center gap-1" data-testid="stop-countdown">
        <span role="status" className={cn('tabular-nums text-muted-foreground', touch ? 'text-sm' : 'text-xs')}>
          {tr(`${SUPERVISOR_COPY.stopping} in ${grace.secondsLeft}s`, `${grace.secondsLeft}초 후 중지`)}
        </span>
        <button type="button" aria-label={tr(`Cancel stopping ${title}`, `${title} 중지 취소`)} onClick={grace.cancel} className={cn(STOP_BUTTON, size, 'bg-secondary text-foreground hover:bg-accent')}>
          {SUPERVISOR_COPY.cancel}
        </button>
        <button type="button" aria-label={tr(`Stop ${title} now`, `지금 ${title} 중지`)} onClick={grace.flush} className={cn(STOP_BUTTON, size, 'bg-status-warning-container text-status-warning-on')}>
          {tr("Now", "지금")}
        </button>
      </span>
    );
  }
  return (
    <button
      type="button"
      aria-label={tr(`Stop ${title}`, `${title} 중지`)}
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
