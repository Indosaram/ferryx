import { ChevronDown } from 'lucide-react';
import { useEffect, useRef, type ReactNode } from 'react';

import { cn } from '../../lib/cn';
import { handleContextMenuKeyDown, type NativeMenuPoint } from '../../lib/contextMenu';
import { DESKTOP_CHAT_SEND_CHOICES, desktopChatSendMode, type DesktopChatSendChoice } from '../../lib/desktopChat';
import type { SendMode } from '../../lib/scopedContracts';
import type { RankBand } from '../../lib/supervisorPanel/holdOrder';
import { SESSION_TRIAGE_LABELS, type DeliveryPillView } from '../../lib/supervisorPanel/model';
import type { FleetSession } from '../../lib/supervisorPanel/contract';
import { useHeldRows, type SessionTriageApi } from '../../lib/supervisorPanel/usePanelAttention';
import { stoppedNotice, SUPERVISOR_COPY } from './copy';
import { OverflowMenu, StopControl, openSupervisorMenuItems, useGraceAction, type MenuItem } from './controls';
import { StatusGlyph } from './StatusGlyph';
import type { HandlingRowProps, SessionRowProps } from './types';

import { tr } from "../../mail/app/i18n/language";
const ROW_BASE =
  'flex min-w-0 flex-1 items-start gap-2.5 rounded-lg px-2 py-1.5 text-left text-[13px] transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring';

function RowText({ title, detail }: { title: string; detail: string }) {
  return (
    <span className="min-w-0 flex-1">
      <span className="block truncate font-medium text-foreground">{title}</span>
      <span className="block truncate text-xs text-muted-foreground">{detail}</span>
    </span>
  );
}

/** Session triage, named apart from the worktree-lane snooze. */
export interface SessionTriageControls {
  readonly onDone: () => void;
  readonly onSnooze1h: () => void;
  readonly onSnoozeUntil0900: () => void;
  /** A mark is on its way. */
  readonly pending?: boolean;
}

export interface HeldDraftControls {
  /** The held send's outcome is unknown (`HumanDraftUnknown`): only the owner can clear it. */
  readonly unknown: boolean;
  /** Absent when the host did not name the held send, so it cannot be cleared from here. */
  readonly onClear?: () => void;
}

/** Optional additions; every existing caller renders exactly as before without them. */
export interface SessionRowExtraProps {
  readonly triage?: SessionTriageControls | null;
  /** "Snoozed until 14:05" while the session is snoozed. */
  readonly snoozedLabel?: string | null;
  readonly delivery?: DeliveryPillView | null;
  readonly heldDraft?: HeldDraftControls | null;
  readonly trailing?: ReactNode;
  readonly testId?: string;
  readonly className?: string;
}

const PILL = 'inline-flex shrink-0 items-center rounded-full px-1.5 py-px text-xs font-medium';

const DELIVERY_TONE: Record<DeliveryPillView['tone'], string> = {
  sent: 'bg-secondary text-muted-foreground',
  queued: 'bg-primary/10 text-foreground',
  failed: 'bg-status-warning-container text-status-warning-on',
  unknown: 'bg-status-warning-container font-semibold text-status-warning-on',
};

/** The canonical delivery state: sent / queued(reason) / failed(reason) / unknown(held). */
export function DeliveryPill({ delivery }: { delivery: DeliveryPillView }) {
  return (
    <span data-testid="delivery-pill" data-tone={delivery.tone} data-resend={delivery.resendAllowed ? 'allowed' : 'blocked'} className={cn(PILL, DELIVERY_TONE[delivery.tone])}>
      {delivery.label}
    </span>
  );
}

export function SnoozedPill({ label }: { label: string }) {
  return (
    <span data-testid="snoozed-pill" className={cn(PILL, 'bg-secondary text-muted-foreground')}>
      {label}
    </span>
  );
}

/** "Held: draft active", with the explicit clear for a draft whose send outcome is unknown. */
export function HeldDraftIndicator({ heldDraft, touch }: { heldDraft: HeldDraftControls; touch?: boolean }) {
  return (
    <div data-testid="held-draft" className={cn('flex flex-wrap items-center gap-2 px-2 text-xs text-muted-foreground', touch && 'text-sm')}>
      <span className={cn(PILL, 'bg-primary/10 text-foreground')}>{tr("Held: draft active", "보류: 초안 작성 중")}</span>
      {heldDraft.unknown ? (
        <button
          type="button"
          disabled={!heldDraft.onClear}
          onClick={heldDraft.onClear}
          className={cn(
            'inline-flex items-center rounded-md bg-secondary font-semibold text-foreground hover:bg-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50',
            touch ? 'min-h-11 px-3.5 text-sm' : 'h-7 px-3 text-xs',
          )}
        >
          Clear unknown draft &amp; resume
        </button>
      ) : null}
    </div>
  );
}

/** One session's Done / Snooze controls bound to the panel's triage. */
export function triageControlsFor(triage: SessionTriageApi, session: FleetSession): SessionTriageControls {
  return {
    onDone: () => void triage.mark(session, 'done'),
    onSnooze1h: () => void triage.mark(session, 'snooze1h'),
    onSnoozeUntil0900: () => void triage.mark(session, 'snoozeUntil0900'),
    pending: triage.pending.has(session.sessionRef),
  };
}

export function triageMenuItems(triage: SessionTriageControls): MenuItem[] {
  return [
    { label: SESSION_TRIAGE_LABELS.done, disabled: triage.pending, onSelect: triage.onDone, testId: 'session-triage-done' },
    { label: SESSION_TRIAGE_LABELS.snooze1h, disabled: triage.pending, onSelect: triage.onSnooze1h, testId: 'session-triage-snooze-1h' },
    {
      label: SESSION_TRIAGE_LABELS.snoozeUntil0900,
      disabled: triage.pending,
      onSelect: triage.onSnoozeUntil0900,
      testId: 'session-triage-snooze-0900',
    },
  ];
}

export function SessionRow({
  title,
  detail,
  computer,
  state,
  selected,
  touch,
  onOpen,
  goal,
  triage,
  snoozedLabel,
  delivery,
  heldDraft,
  trailing,
  testId,
  className,
}: SessionRowProps & SessionRowExtraProps) {
  const menuAbortRef = useRef<AbortController | null>(null);
  useEffect(() => () => menuAbortRef.current?.abort(), []);
  const items: MenuItem[] = [
    ...(triage ? triageMenuItems(triage) : []),
    ...(goal
      ? [{ label: goal.paused ? SUPERVISOR_COPY.resume : SUPERVISOR_COPY.pause, disabled: goal.pending, onSelect: goal.onTogglePaused }]
      : []),
  ];
  const openRowMenu = (position: NativeMenuPoint) => {
    if (items.length === 0) return;
    menuAbortRef.current?.abort();
    const controller = new AbortController();
    menuAbortRef.current = controller;
    void openSupervisorMenuItems(items, position, `Actions for ${title}`, controller.signal).catch(() => undefined);
  };
  const pills = snoozedLabel || delivery ? (
    <span className="mt-0.5 flex flex-wrap gap-1">
      {snoozedLabel ? <SnoozedPill label={snoozedLabel} /> : null}
      {delivery ? <DeliveryPill delivery={delivery} /> : null}
    </span>
  ) : null;
  const button = (
    <button
      type="button"
      onClick={onOpen}
      onKeyDown={items.length > 0 ? (event) => { handleContextMenuKeyDown(event, openRowMenu); } : undefined}
      onContextMenu={
        items.length > 0
          ? (event) => {
              event.preventDefault();
              event.stopPropagation();
              openRowMenu({ x: event.clientX, y: event.clientY });
            }
          : undefined
      }
      data-testid={testId ? undefined : 'session-row'}
      data-state={state}
      aria-current={selected ? 'true' : undefined}
      className={cn(ROW_BASE, 'w-full', touch && 'min-h-11 py-2 text-sm', selected && 'bg-worktree-sidebar-accent')}
    >
      <StatusGlyph state={state} className="mt-0.5" />
      <span className="min-w-0 flex-1">
        <span className="block truncate font-medium text-foreground">{title}</span>
        <span className="block truncate text-xs text-muted-foreground">{detail}</span>
        {goal ? (
          <span data-testid="session-goal" data-paused={goal.paused ? 'true' : 'false'} className="block truncate text-xs text-muted-foreground">
            {goal.paused ? 'Supervisor paused: ' : 'Supervisor: '}
            {goal.text}
          </span>
        ) : null}
        {pills}
      </span>
      <span className="mt-0.5 shrink-0 text-xs text-muted-foreground">{computer}</span>
    </button>
  );
  if (items.length === 0 && !heldDraft && !trailing && !testId && !className) return button;
  const row = (
    <div className="flex items-start gap-1">
      {button}
      {trailing}
      {items.length > 0 ? (
        <OverflowMenu
          label={tr(`Actions for ${title}`, `${title} 메뉴`)}
          touch={touch}
          trigger={<span aria-hidden="true">⋯</span>}
          triggerClassName={cn('rounded-md px-2', touch ? 'min-h-11 min-w-11 text-base' : 'min-h-8 min-w-8 text-sm')}
          items={items}
        />
      ) : null}
    </div>
  );
  if (!heldDraft && !testId && !className) return row;
  return (
    <div data-testid={testId} data-state={testId ? state : undefined} className={cn('flex flex-col gap-1', className)}>
      {row}
      {heldDraft ? <HeldDraftIndicator heldDraft={heldDraft} touch={touch} /> : null}
    </div>
  );
}

/**
 * The send button's chevron menu: Interrupt now, After this turn, Next wake, In N min. A send whose
 * last outcome is unknown is held, so the menu is disabled with the reason said.
 */
export function ScheduledSendMenu({
  onSelect,
  minutes = 10,
  disabled,
  disabledReason,
  touch,
  now = Date.now,
}: {
  onSelect: (mode: SendMode, choice: DesktopChatSendChoice) => void;
  minutes?: number;
  disabled?: boolean;
  disabledReason?: string;
  touch?: boolean;
  now?: () => number;
}) {
  const items: MenuItem[] = DESKTOP_CHAT_SEND_CHOICES.map((choice) => ({
    label: choice.id === 'inMinutes' ? `In ${minutes} min` : choice.label,
    disabled,
    testId: `send-mode-${choice.id}`,
    onSelect: () => onSelect(desktopChatSendMode(choice.id, now(), minutes), choice.id),
  }));
  return (
    <OverflowMenu
      label={disabled && disabledReason ? `Send options: ${disabledReason}` : 'Send options'}
      touch={touch}
      triggerTestId="send-mode-menu"
      trigger={<ChevronDown aria-hidden className="size-4" />}
      items={items}
    />
  );
}

/**
 * A session list held in place under the pointer (desktop hover) or a finger (phone touch and
 * scroll): rows neither move nor vanish while held, new blocking arrivals are counted in a pinned
 * banner that takes no row space, and `revealKey` (a deep-link target) is scrolled into view.
 */
export function HeldRowList<T>({
  rows,
  keyOf,
  bandOf,
  renderRow,
  revealKey,
  onRevealed,
  label,
  className,
}: {
  rows: readonly T[];
  keyOf: (row: T) => string;
  bandOf: (row: T) => RankBand;
  renderRow: (row: T, index: number) => ReactNode;
  revealKey?: string | null;
  onRevealed?: () => void;
  label?: string;
  className?: string;
}) {
  const held = useHeldRows(rows, keyOf, bandOf, { revealKey });
  const listRef = useRef<HTMLDivElement>(null);
  const onRevealedRef = useRef(onRevealed);
  onRevealedRef.current = onRevealed;
  const shownReveal = held.revealKey;
  useEffect(() => {
    if (shownReveal === null) return;
    const target = [...(listRef.current?.querySelectorAll<HTMLElement>('[data-hold-key]') ?? [])].find(
      (element) => element.dataset.holdKey === shownReveal,
    );
    target?.scrollIntoView?.({ block: 'nearest' });
    onRevealedRef.current?.();
  }, [shownReveal]);
  return (
    <div
      ref={listRef}
      role="list"
      aria-label={label}
      data-testid="held-row-list"
      data-held={held.held ? 'true' : 'false'}
      className={cn('relative', className)}
      {...held.holdHandlers}
    >
      {held.pendingUrgentCount > 0 ? (
        <div className="pointer-events-none absolute inset-x-0 top-0 z-10 flex justify-center">
          <span role="status" data-testid="pending-urgent" className="rounded-full bg-primary px-2.5 py-0.5 text-xs font-semibold text-primary-foreground shadow-sm">
            {`${held.pendingUrgentCount} new ${held.pendingUrgentCount === 1 ? 'needs' : 'need'} you`}
          </span>
        </div>
      ) : null}
      {held.rows.map((row, index) => (
        <div key={keyOf(row)} role="listitem" data-hold-key={keyOf(row)}>
          {renderRow(row, index)}
        </div>
      ))}
    </div>
  );
}

export function HandlingRow({ title, detail, computer, touch, onOpen, onStop, feedback }: HandlingRowProps) {
  const menuAbortRef = useRef<AbortController | null>(null);
  const stopGrace = useGraceAction<true>();
  useEffect(() => () => menuAbortRef.current?.abort(), []);
  const openMenu = (position: NativeMenuPoint) => {
    const items: MenuItem[] = [
      { label: 'Open Session', onSelect: onOpen },
      ...(onStop
        ? [{
            label: `Stop ${title}`,
            destructive: true,
            disabled: stopGrace.queued !== null,
            onSelect: () => {
              stopGrace.queue(true, () => {
                const call = onStop();
                if (feedback) void feedback.report(call, stoppedNotice(title));
              });
            },
          }]
        : []),
    ];
    menuAbortRef.current?.abort();
    const controller = new AbortController();
    menuAbortRef.current = controller;
    void openSupervisorMenuItems(items, position, `Actions for ${title}`, controller.signal).catch(() => undefined);
  };
  return (
    <div
      className="flex items-start gap-1"
      data-testid="handling-row"
      onContextMenu={(event) => {
        event.preventDefault();
        event.stopPropagation();
        openMenu({ x: event.clientX, y: event.clientY });
      }}
    >
      <button
        type="button"
        onClick={onOpen}
        onKeyDown={(event) => { handleContextMenuKeyDown(event, openMenu); }}
        className={cn(ROW_BASE, touch && 'min-h-11 py-2 text-sm')}
      >
        <StatusGlyph state="working" className="mt-0.5" />
        <RowText title={title} detail={detail} />
        {computer ? <span className="mt-0.5 shrink-0 text-xs text-muted-foreground">{computer}</span> : null}
      </button>
      {onStop ? <StopControl title={title} onStop={onStop} feedback={feedback} touch={touch} grace={stopGrace} /> : null}
    </div>
  );
}
