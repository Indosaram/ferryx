// The panel's Pull requests section (todo 10): who waits on the owner first, each row's check
// state, and one action that hands a PR to an agent in the worktree already on its branch. The
// lane order is the hub's (`prLane.ts`); this component only draws rows and reports refusals.
// Failing checks (todo 37) are listed first, each with "Open check" (an https link only) and
// "Ask agent", which hands that one check to the agent through the same hand-off queue.
import { useState } from 'react';

import { cn } from '../../lib/cn';
import { openExternal } from '../../lib/externalLinks';
import type { PanelActions } from '../../lib/supervisorPanel/actions';
import {
  handOffCheckPrompt,
  handOffPrompt,
  noWorktreeMessage,
  safeDetailsUrl,
  singleLineCheckName,
  type PrCheck,
  type PrCheckItemState,
  type PrLaneStatus,
  type PrLaneView,
  type PullRequestRowView,
} from '../../lib/supervisorPanel/prLane';
import { ErrorNote } from '../ui/ErrorNote';
import type { TouchProps } from './types';

import { localized, tr } from "../../mail/app/i18n/language";
export interface PrSectionProps extends TouchProps {
  view: PrLaneView;
  actions: PanelActions;
  /** Each PR's checks on its last commit, keyed by PR number. */
  checks?: Readonly<Record<number, readonly PrCheck[]>>;
  /** Why the lane holds what it holds; anything but `ok` is drawn as its own state. */
  status?: PrLaneStatus;
}

const CHECK_ORDER: readonly PrCheckItemState[] = ['failing', 'cancelled', 'pending', 'neutral', 'passing'];

const CHECK_STATE_LABEL: Record<PrCheckItemState, string> = localized({
  en: {
    failing: 'failing',
    cancelled: 'cancelled',
    pending: 'running',
    neutral: 'neutral',
    passing: 'passing',
  },
  ko: {
    failing: '실패',
    cancelled: '취소됨',
    pending: '실행 중',
    neutral: '중립',
    passing: '통과',
  },
});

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
      return tr('No pull request is open for this branch.', '이 브랜치에 열려 있는 풀 리퀘스트가 없습니다.');
    case 'tool_missing':
      return tr(
        "GitHub's command line tool (gh) is not installed here, so pull requests cannot be read.",
        '이 컴퓨터에 GitHub CLI(gh)가 설치되어 있지 않아 풀 리퀘스트를 읽을 수 없습니다.',
      );
    case 'unauthenticated':
      return tr(
        'GitHub is not signed in on this computer, so pull requests cannot be read.',
        '이 컴퓨터에서 GitHub에 로그인되어 있지 않아 풀 리퀘스트를 읽을 수 없습니다.',
      );
    case 'query_error':
      return tr(
        "Couldn't read GitHub right now. Try again in a moment.",
        '지금은 GitHub를 읽지 못했습니다. 잠시 후 다시 시도하세요.',
      );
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
  touch,
}: { row: PullRequestRowView; check: PrCheck; index: number; actions: PanelActions } & TouchProps) {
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
          <button type="button" className={button} onClick={() => void openExternal(url)}>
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

function PrChecks({ row, checks, actions, touch }: { row: PullRequestRowView; checks: readonly PrCheck[]; actions: PanelActions } & TouchProps) {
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
            <FailingCheck key={`${check.name}:${index}`} row={row} check={check} index={index} actions={actions} touch={touch} />
          ))}
        </ul>
      ) : null}
      {counts.length > 0 || truncated ? (
        <span className={cn('text-muted-foreground', touch ? 'text-sm' : 'text-xs')}>
          {counts.join(' · ')}
          {truncated ? `${counts.length > 0 ? ' · ' : ''}${tr('more checks on GitHub', 'GitHub에 추가 검사 있음')}` : ''}
        </span>
      ) : null}
    </div>
  );
}

function PrRow({ row, actions, touch, checks }: { row: PullRequestRowView; actions: PanelActions; checks?: readonly PrCheck[] } & TouchProps) {
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const handOff = actions.handOffPr;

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

  return (
    <li data-testid={`pr-row-${row.number}`} className="flex flex-col gap-1 rounded-lg px-2 py-1.5">
      <div className="flex min-w-0 items-start gap-2.5">
        <span className="min-w-0 flex-1">
          <span className="block truncate font-medium text-foreground">{row.title}</span>
          <span className="block truncate text-xs text-muted-foreground">
            {row.label} · {row.laneLabel}
            {row.draft ? tr(' · Draft', ' · 초안') : ''}
            {row.reviewRequested ? tr(' · Review asked', ' · 리뷰 요청됨') : ''}
          </span>
        </span>
        <CheckBadge row={row} touch={touch} />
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
      {checks && checks.length > 0 ? <PrChecks row={row} checks={checks} actions={actions} touch={touch} /> : null}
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
export function PrSection({ view, actions, touch, checks, status }: PrSectionProps) {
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
            <PrRow key={row.url} row={row} actions={actions} touch={touch} checks={checks?.[row.number]} />
          ))}
        </ul>
      ) : null}
    </section>
  );
}
