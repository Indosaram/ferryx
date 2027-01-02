// The panel's Pull requests section (todo 10): who waits on the owner first, each row's check
// state, and one action that hands a PR to an agent in the worktree already on its branch. The
// lane order is the hub's (`prLane.ts`); this component only draws rows and reports refusals.
// Failing checks (todo 37) are listed first, each with "Open check" (an https link only) and
// "Ask agent", which hands that one check to the agent through the same hand-off queue.
import { useCallback, useEffect, useState } from 'react';

import { cn } from '../../lib/cn';
import { openExternal } from '../../lib/externalLinks';
import type { PanelActionResult, PanelActions, PrWatchTarget } from '../../lib/supervisorPanel/actions';
import {
  handOffCheckPrompt,
  handOffPrompt,
  noWorktreeMessage,
  prWatchKey,
  resolvePrWatchState,
  safeDetailsUrl,
  singleLineCheckName,
  type PrCheck,
  type PrCheckItemState,
  type PrLaneStatus,
  type PrLaneView,
  type PrWatchState,
  type PullRequestRowView,
} from '../../lib/supervisorPanel/prLane';
import { ErrorNote } from '../ui/ErrorNote';
import type { TouchProps } from './types';

import { tr } from "../../mail/app/i18n/language";

/** Canonical localStorage key for UI-persisted PR auto-wake watch toggles. */
export const PR_WATCH_STORAGE_KEY = 'ferryx.prWatch.watched';

function readStoredWatchedPrs(): Record<string, PrWatchState> {
  if (typeof window === 'undefined') return {};
  try {
    const raw = window.localStorage.getItem(PR_WATCH_STORAGE_KEY);
    if (!raw) return {};
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== 'object') return {};
    const result: Record<string, PrWatchState> = {};
    for (const [key, value] of Object.entries(parsed as Record<string, unknown>)) {
      if (typeof value === 'boolean') {
        if (value) result[key] = { watched: true };
      } else if (value && typeof value === 'object' && (value as PrWatchState).watched === true) {
        const ctx = (value as PrWatchState).lastEventContext;
        result[key] = { watched: true, ...(typeof ctx === 'string' && ctx ? { lastEventContext: ctx } : {}) };
      }
    }
    return result;
  } catch {
    return {};
  }
}

function writeStoredWatchedPrs(state: Readonly<Record<string, PrWatchState>>): void {
  if (typeof window === 'undefined') return;
  try {
    window.localStorage.setItem(PR_WATCH_STORAGE_KEY, JSON.stringify(state));
  } catch {
    // Ignore storage quota or private-mode failures.
  }
}

/**
 * Manages PR auto-wake watch toggle state & badge metadata across rows, optionally persisted
 * under `ferryx.prWatch.watched` and backed by a remote `onToggle` handler.
 */
export function usePrWatchState(options: {
  readonly persist?: boolean;
  readonly initial?: Readonly<Record<string, boolean | PrWatchState>>;
  readonly onToggle?: (target: PrWatchTarget) => Promise<PanelActionResult> | void;
} = {}) {
  const persist = options.persist ?? false;
  const onToggle = options.onToggle;
  const [watchedPrs, setWatchedPrs] = useState<Record<string, PrWatchState>>(() => {
    const base: Record<string, PrWatchState> = persist ? readStoredWatchedPrs() : {};
    if (options.initial) {
      for (const [key, value] of Object.entries(options.initial)) {
        const normalized = typeof value === 'boolean' ? { watched: value } : value;
        if (normalized.watched) base[key] = normalized;
        else delete base[key];
      }
    }
    return base;
  });

  const toggleWatchPr = useCallback(
    async (target: PrWatchTarget): Promise<PanelActionResult> => {
      if (onToggle) {
        const result = await onToggle(target);
        if (result && !result.ok) return result;
      }
      const key = prWatchKey(target);
      setWatchedPrs((prev) => {
        const next = { ...prev };
        if (target.watched) {
          next[key] = { watched: true, lastEventContext: prev[key]?.lastEventContext ?? null };
        } else {
          delete next[key];
        }
        if (persist) writeStoredWatchedPrs(next);
        return next;
      });
      return { ok: true };
    },
    [onToggle, persist],
  );

  const recordWakeContext = useCallback(
    (pr: Pick<PullRequestRowView, 'repo' | 'number'>, context: string) => {
      const key = prWatchKey(pr);
      setWatchedPrs((prev) => {
        const next: Record<string, PrWatchState> = {
          ...prev,
          [key]: { watched: true, lastEventContext: context },
        };
        if (persist) writeStoredWatchedPrs(next);
        return next;
      });
    },
    [persist],
  );

  return { watchedPrs, toggleWatchPr, recordWakeContext } as const;
}

export interface PrSectionProps extends TouchProps {
  view: PrLaneView;
  actions: PanelActions;
  /** Each PR's checks on its last commit, keyed by PR number. */
  checks?: Readonly<Record<number, readonly PrCheck[]>>;
  /** Why the lane holds what it holds; anything but `ok` is drawn as its own state. */
  status?: PrLaneStatus;
  /** Watched PR states keyed by `owner/repo#number` (see `prWatchKey`) or PR number string. */
  watchedPrs?: Readonly<Record<string, boolean | PrWatchState>>;
  /** Optional watch toggle callback; falls back to `actions.toggleWatchPr`. */
  onToggleWatchPr?: (target: PrWatchTarget) => Promise<PanelActionResult> | void;
  /** Optional link router for PR check URLs (falls back to `openExternal`). */
  onOpenExternal?: (url: string, meta?: { readonly shiftKey?: boolean; readonly modifierKey?: boolean }) => void;
}

const CHECK_ORDER: readonly PrCheckItemState[] = ['failing', 'cancelled', 'pending', 'neutral', 'passing'];

const CHECK_STATE_LABEL: Record<PrCheckItemState, string> = {
  failing: 'failing',
  cancelled: 'cancelled',
  pending: 'running',
  neutral: 'neutral',
  passing: 'passing',
};

/** Checks with failing ones first; the order inside a state is GitHub's. */
export function orderChecks(checks: readonly PrCheck[]): PrCheck[] {
  return [...checks].sort((a, b) => CHECK_ORDER.indexOf(a.state) - CHECK_ORDER.indexOf(b.state));
}

/** The words for a lane that could not be read, or has no PR. `ok` has none. */
export function prLaneStatusText(status: PrLaneStatus): string | null {
  switch (status.kind) {
    case 'ok':
      return null;
    case 'no_pull_request':
      return 'No pull request is open for this branch.';
    case 'tool_missing':
      return "GitHub's command line tool (gh) is not installed here, so pull requests cannot be read.";
    case 'unauthenticated':
      return 'GitHub is not signed in on this computer, so pull requests cannot be read.';
    case 'query_error':
      return "Couldn't read GitHub right now. Try again in a moment.";
  }
}

function CheckBadge({ row, touch }: { row: PullRequestRowView; touch?: boolean }) {
  const tone =
    row.checks === 'failure'
      ? 'text-status-warning'
      : row.checks === 'success'
        ? 'text-status-success'
        : 'text-muted-foreground';
  return (
    <span data-testid={`pr-checks-${row.number}`} className={cn('shrink-0 tabular-nums', tone, touch ? 'text-sm' : 'text-xs')}>
      {row.checksLabel}
    </span>
  );
}

function FailingCheck({
  row,
  check,
  index,
  actions,
  onOpenExternal,
  touch,
}: { row: PullRequestRowView; check: PrCheck; index: number; actions: PanelActions; onOpenExternal?: PrSectionProps['onOpenExternal'] } & TouchProps) {
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const handOff = actions.handOffPr;
  const url = safeDetailsUrl(check.detailsUrl);
  const name = singleLineCheckName(check.name);
  const button = cn(
    'shrink-0 rounded-md border border-border px-2 text-foreground transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50',
    touch ? 'min-h-11 text-sm' : 'min-h-7 text-xs',
  );

  const ask = async () => {
    if (pending || !handOff) return;
    if (!row.worktreePath) {
      setError(noWorktreeMessage({ headRefName: row.headRefName, number: row.number }));
      return;
    }
    setPending(true);
    setError(null);
    const result = await handOff({
      number: row.number,
      headRefName: row.headRefName,
      worktreePath: row.worktreePath,
      prompt: handOffCheckPrompt(row.number, check),
    });
    setPending(false);
    if (!result.ok) setError(result.message);
  };

  return (
    <li data-testid={`pr-check-${row.number}-${index}`} data-state={check.state} className="flex flex-col gap-1">
      <div className="flex min-w-0 items-center gap-2">
        <span className={cn('min-w-0 flex-1 truncate text-foreground', touch ? 'text-sm' : 'text-xs')} title={name}>
          {name}
          <span className="text-status-warning"> · {CHECK_STATE_LABEL[check.state]}</span>
        </span>
        {url ? (
          <button
            type="button"
            className={button}
            onClick={(event) => {
              if (onOpenExternal) {
                if (event.shiftKey || event.metaKey || event.ctrlKey) {
                  onOpenExternal(url, {
                    shiftKey: event.shiftKey,
                    modifierKey: event.metaKey || event.ctrlKey,
                  });
                } else {
                  onOpenExternal(url);
                }
              } else {
                void openExternal(url);
              }
            }}
          >
            {tr("Open check", "검사 열기")}
          </button>
        ) : null}
        {handOff ? (
          <button type="button" className={button} disabled={pending} onClick={() => void ask()}>
            {tr("Ask agent", "에이전트에게 요청")}
          </button>
        ) : null}
      </div>
      {error ? (
        <ErrorNote
          error={error}
          data-testid={`pr-check-error-${row.number}-${index}`}
          className={cn('text-status-warning', touch ? 'text-sm' : 'text-xs')}
        />
      ) : null}
    </li>
  );
}

function PrChecks({ row, checks, actions, onOpenExternal, touch }: { row: PullRequestRowView; checks: readonly PrCheck[]; actions: PanelActions; onOpenExternal?: PrSectionProps['onOpenExternal'] } & TouchProps) {
  const ordered = orderChecks(checks);
  const failing = ordered.filter((check) => check.state === 'failing');
  const rest = ordered.filter((check) => check.state !== 'failing');
  const counts = CHECK_ORDER.filter((state) => state !== 'failing')
    .map((state) => [state, rest.filter((check) => check.state === state).length] as const)
    .filter(([, count]) => count > 0)
    .map(([state, count]) => `${count} ${CHECK_STATE_LABEL[state]}`);
  const truncated = checks.some((check) => check.truncatedHint);
  return (
    <div data-testid={`pr-check-list-${row.number}`} className="flex flex-col gap-1 pl-1">
      {failing.length > 0 ? (
        <ul className="flex flex-col gap-1">
          {failing.map((check, index) => (
            <FailingCheck key={`${check.name}:${index}`} row={row} check={check} index={index} actions={actions} onOpenExternal={onOpenExternal} touch={touch} />
          ))}
        </ul>
      ) : null}
      {counts.length > 0 || truncated ? (
        <span className={cn('text-muted-foreground', touch ? 'text-sm' : 'text-xs')}>
          {counts.join(' · ')}
          {truncated ? `${counts.length > 0 ? ' · ' : ''}more checks on GitHub` : ''}
        </span>
      ) : null}
    </div>
  );
}

function WatchBadge({
  row,
  watchState,
  touch,
}: {
  row: PullRequestRowView;
  watchState: PrWatchState;
  touch?: boolean;
}) {
  if (!watchState.watched) return null;
  const detail = watchState.lastEventContext?.trim();
  return (
    <span
      data-testid={`pr-watch-badge-${row.number}`}
      title={detail || tr('Auto-wake enabled for this PR', '이 PR의 자동 깨우기 활성화됨')}
      className={cn(
        'inline-flex shrink-0 items-center rounded-full border border-border bg-accent/40 px-1.5 py-0.5 font-medium text-foreground',
        touch ? 'text-xs' : 'text-[11px]',
      )}
    >
      {tr('Watching', '감시 중')}
    </span>
  );
}

function PrRow({
  row,
  actions,
  touch,
  checks,
  watchState,
  onToggleWatchPr,
  onOpenExternal,
}: {
  row: PullRequestRowView;
  actions: PanelActions;
  checks?: readonly PrCheck[];
  watchState?: PrWatchState | null;
  onToggleWatchPr?: (target: PrWatchTarget) => Promise<PanelActionResult> | void;
  onOpenExternal?: PrSectionProps['onOpenExternal'];
} & TouchProps) {
  const [pending, setPending] = useState(false);
  const [watchPending, setWatchPending] = useState(false);
  const [localWatched, setLocalWatched] = useState<boolean>(Boolean(watchState?.watched));
  const [error, setError] = useState<string | null>(null);
  const handOff = actions.handOffPr;
  const toggleWatch = onToggleWatchPr ?? actions.toggleWatchPr;

  useEffect(() => {
    if (watchState !== undefined) {
      setLocalWatched(Boolean(watchState?.watched));
    }
  }, [watchState]);

  const effectiveWatchState: PrWatchState = {
    watched: watchState !== undefined && watchState !== null ? watchState.watched : localWatched,
    lastEventContext: watchState?.lastEventContext ?? null,
  };

  const hand = async () => {
    if (pending || !handOff) return;
    // No worktree on the head branch: say so and spawn nothing. Never create one here.
    if (!row.worktreePath) {
      setError(noWorktreeMessage({ headRefName: row.headRefName, number: row.number }));
      return;
    }
    setPending(true);
    setError(null);
    const result = await handOff({
      number: row.number,
      headRefName: row.headRefName,
      worktreePath: row.worktreePath,
      prompt: handOffPrompt({ number: row.number }),
    });
    setPending(false);
    if (!result.ok) setError(result.message);
  };

  const toggle = async () => {
    if (watchPending || !toggleWatch) return;
    const nextWatched = !effectiveWatchState.watched;
    setWatchPending(true);
    setError(null);
    const result = await toggleWatch({
      repo: row.repo,
      number: row.number,
      headRefName: row.headRefName,
      watched: nextWatched,
    });
    setWatchPending(false);
    if (result && !result.ok) {
      setError(result.message);
      return;
    }
    setLocalWatched(nextWatched);
  };

  return (
    <li data-testid={`pr-row-${row.number}`} className="flex flex-col gap-1 rounded-lg px-2 py-1.5">
      <div className="flex min-w-0 items-start gap-2.5">
        <span className="min-w-0 flex-1">
          <span className="flex min-w-0 items-center gap-1.5">
            <span className="min-w-0 truncate font-medium text-foreground">{row.title}</span>
            <WatchBadge row={row} watchState={effectiveWatchState} touch={touch} />
          </span>
          <span className="block truncate text-xs text-muted-foreground">
            {row.label} · {row.laneLabel}
            {row.draft ? ' · Draft' : ''}
            {row.reviewRequested ? ' · Review asked' : ''}
          </span>
        </span>
        <CheckBadge row={row} touch={touch} />
        {toggleWatch ? (
          <button
            type="button"
            disabled={watchPending}
            aria-pressed={effectiveWatchState.watched}
            data-testid={`pr-watch-toggle-${row.number}`}
            onClick={() => void toggle()}
            className={cn(
              'shrink-0 rounded-md border px-2 transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50',
              effectiveWatchState.watched
                ? 'border-foreground/30 bg-accent/50 text-foreground hover:bg-accent/70'
                : 'border-border text-foreground hover:bg-chat-row-hover',
              touch ? 'min-h-11 text-sm' : 'min-h-8 text-xs',
            )}
          >
            {effectiveWatchState.watched
              ? tr('Unwatch PR', 'PR 감시 해제')
              : tr('Watch PR', 'PR 감시')}
          </button>
        ) : null}
        {handOff ? (
          <button
            type="button"
            disabled={pending}
            onClick={() => void hand()}
            className={cn(
              'shrink-0 rounded-md border border-border px-2 text-foreground transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50',
              touch ? 'min-h-11 text-sm' : 'min-h-8 text-xs',
            )}
          >
            {tr("Hand to agent", "에이전트에게 맡기기")}
          </button>
        ) : null}
      </div>
      {checks && checks.length > 0 ? <PrChecks row={row} checks={checks} actions={actions} onOpenExternal={onOpenExternal} touch={touch} /> : null}
      {error ? (
        <ErrorNote
          error={error}
          data-testid={`pr-error-${row.number}`}
          className={cn('text-status-warning', touch ? 'text-sm' : 'text-xs')}
        />
      ) : null}
    </li>
  );
}

/**
 * The lane, or the reason it is empty. An outage is never shown as "no pull requests wait on
 * you": `gh` failing and nothing waiting look the same only if the reason is dropped. A lane that
 * could not be read (`tool_missing`, `unauthenticated`, `query_error`) draws its reason and no
 * rows, so it never reads as "No PR" or "Checks passing".
 */
export function PrSection({
  view,
  actions,
  touch,
  checks,
  status,
  watchedPrs,
  onToggleWatchPr,
  onOpenExternal,
}: PrSectionProps) {
  const statusText = status ? prLaneStatusText(status) : null;
  if (statusText && status) {
    return (
      <section aria-label={tr("Pull requests", "풀 리퀘스트")} className="flex flex-col gap-2" data-testid="supervisor-prs">
        <h2 className={cn('font-medium text-muted-foreground', touch ? 'text-sm' : 'text-xs')}>{tr("Pull requests", "풀 리퀘스트")}</h2>
        {status.kind === 'query_error' ? (
          <div data-testid="supervisor-prs-status" data-status={status.kind}>
            <ErrorNote
              error={{ text: statusText, detail: status.code }}
              className={cn('text-status-warning', touch ? 'text-sm' : 'text-xs')}
            />
          </div>
        ) : (
          <p
            role={status.kind === 'no_pull_request' ? 'status' : 'alert'}
            data-testid="supervisor-prs-status"
            data-status={status.kind}
            className={cn(status.kind === 'no_pull_request' ? 'text-muted-foreground' : 'text-status-warning', touch ? 'text-sm' : 'text-xs')}
          >
            {statusText}
          </p>
        )}
      </section>
    );
  }
  if (view.rows.length === 0 && !view.outageLabel) return null;
  return (
    <section aria-label={tr("Pull requests", "풀 리퀘스트")} className="flex flex-col gap-2" data-testid="supervisor-prs">
      <h2 className={cn('flex items-baseline gap-1.5 font-medium text-muted-foreground', touch ? 'text-sm' : 'text-xs')}>
        <span className="flex-1">{tr("Pull requests", "풀 리퀘스트")}</span>
        <span className="tabular-nums">{view.rows.length}</span>
      </h2>
      {view.outageLabel ? (
        <p data-testid="supervisor-prs-outage" className={cn('text-muted-foreground', touch ? 'text-sm' : 'text-xs')}>
          {view.outageLabel}
        </p>
      ) : null}
      {view.rows.length > 0 ? (
        <ul className="flex flex-col gap-1">
          {view.rows.map((row) => (
            <PrRow
              key={row.url}
              row={row}
              actions={actions}
              touch={touch}
              checks={checks?.[row.number]}
              watchState={watchedPrs ? (resolvePrWatchState(row, watchedPrs) ?? { watched: false }) : undefined}
              onToggleWatchPr={onToggleWatchPr}
              onOpenExternal={onOpenExternal}
            />
          ))}
        </ul>
      ) : null}
    </section>
  );
}
