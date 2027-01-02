// Todo 10: the panel's Pull requests section. The order comes from the hub's lane, the check
// state is shown in words, and "Hand to agent" reaches the worktree already on the PR's branch
// with the plan's exact prompt. A PR whose branch no worktree holds is refused and spawns nothing.
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import type { PanelActions, PrWatchTarget } from '../../lib/supervisorPanel/actions';
import type { PrLane, PullRequest } from '../../lib/supervisorPanel/contract';
import {
  buildPrLaneView,
  handOffCheckPrompt,
  handOffPrompt,
  noWorktreeMessage,
  prWatchKey,
  resolvePrWatchState,
  worktreeFor,
  type PrCheck,
} from '../../lib/supervisorPanel/prLane';
import { PR_WATCH_STORAGE_KEY, PrSection, usePrWatchState } from './PrSection';

const opener = vi.hoisted(() => ({ openExternal: vi.fn(async (_url: string) => true) }));
vi.mock('../../lib/externalLinks', () => opener);

afterEach(() => {
  cleanup();
  opener.openExternal.mockClear();
});

function pr(overrides: Partial<PullRequest> = {}): PullRequest {
  return {
    url: 'https://github.com/o/r/pull/1',
    title: 'Relay reconnect backoff',
    number: 1,
    repo: 'o/r',
    headRefName: 'fix/relay-backoff',
    isDraft: false,
    reviewDecision: null,
    checks: 'success',
    reviewRequested: false,
    updatedAt: '2026-11-12T00:00:00Z',
    lane: 'waits_on_owner',
    ...overrides,
  };
}

function lane(prs: PullRequest[], outage: string | null = null): PrLane {
  return { prs, outage, refreshedAtMs: 1 };
}

const WORKTREES = [
  { path: '/repo/wt/relay', branch: 'fix/relay-backoff' },
  { path: '/repo/wt/other', branch: 'feat/other' },
];

function actions(
  handOffPr?: PanelActions['handOffPr'],
  toggleWatchPr?: PanelActions['toggleWatchPr'],
): PanelActions {
  return {
    answer: vi.fn(),
    setPaused: vi.fn(),
    setLanePaused: vi.fn(),
    converse: vi.fn(),
    stop: vi.fn(),
    undo: vi.fn(),
    turnOn: vi.fn(),
    openSession: vi.fn(),
    handOffPr,
    toggleWatchPr,
  } as unknown as PanelActions;
}

describe('prLane view model', () => {
  it('puts waits_on_owner first, whatever order the lane arrives in', () => {
    const view = buildPrLaneView(
      lane([
        pr({ number: 3, lane: 'pending', url: 'u3' }),
        pr({ number: 2, lane: 'failing', url: 'u2' }),
        pr({ number: 1, lane: 'waits_on_owner', url: 'u1' }),
      ]),
    );
    expect(view.rows.map((row) => row.number)).toEqual([1, 2, 3]);
    expect(view.rows[0].laneLabel).toBe('Waits on you');
  });

  it('matches a worktree on the exact branch, never on a prefix', () => {
    expect(worktreeFor('fix/relay-backoff', WORKTREES)?.path).toBe('/repo/wt/relay');
    expect(worktreeFor('refs/heads/fix/relay-backoff', WORKTREES)?.path).toBe('/repo/wt/relay');
    expect(worktreeFor('fix/relay', WORKTREES)).toBeNull();
    expect(worktreeFor('fix/relay-backoff-2', WORKTREES)).toBeNull();
  });

  it('says which worktree a hand-off uses, and null when none holds the branch', () => {
    const view = buildPrLaneView(
      lane([
        pr({ number: 1, headRefName: 'fix/relay-backoff' }),
        pr({ number: 2, headRefName: 'feat/missing', url: 'u2' }),
      ]),
      WORKTREES,
    );
    expect(view.rows.find((row) => row.number === 1)?.worktreePath).toBe('/repo/wt/relay');
    expect(view.rows.find((row) => row.number === 2)?.worktreePath).toBeNull();
  });

  it('shows the outage cause instead of an empty lane', () => {
    const view = buildPrLaneView(lane([], 'gh_unauthenticated'));
    expect(view.rows).toHaveLength(0);
    expect(view.outageLabel).toBe('GitHub is not signed in on this computer.');
  });

  it('fixes the hand-off prompt and the no-worktree refusal wording', () => {
    expect(handOffPrompt({ number: 7 })).toBe('Address PR #7: review comments and failing checks');
    expect(noWorktreeMessage({ headRefName: 'feat/x', number: 7 })).toContain('No worktree is on feat/x');
  });
});

describe('PrSection', () => {
  it('renders the lane in order with each check state in words', () => {
    render(
      <PrSection
        view={buildPrLaneView(
          lane([
            pr({ number: 2, lane: 'failing', checks: 'failure', url: 'u2', title: 'Second' }),
            pr({ number: 1, lane: 'waits_on_owner', checks: 'success', url: 'u1', title: 'First' }),
          ]),
          WORKTREES,
        )}
        actions={actions(vi.fn())}
      />,
    );
    const rows = screen.getAllByTestId(/^pr-row-/);
    expect(rows.map((row) => row.getAttribute('data-testid'))).toEqual(['pr-row-1', 'pr-row-2']);
    expect(screen.getByTestId('pr-checks-1')).toHaveTextContent('Checks passing');
    expect(screen.getByTestId('pr-checks-1')).toHaveClass('text-status-success');
    expect(screen.getByTestId('pr-checks-2')).toHaveTextContent('Checks failing');
    expect(screen.getByTestId('pr-checks-2')).toHaveClass('text-status-warning');
  });

  it('distinguishes passing, pending, and failing check badges by tone', () => {
    render(
      <PrSection
        view={buildPrLaneView(
          lane([
            pr({ number: 1, lane: 'waits_on_owner', checks: 'success', url: 'u1', title: 'Passing' }),
            pr({ number: 2, lane: 'pending', checks: 'pending', url: 'u2', title: 'Pending' }),
            pr({ number: 3, lane: 'failing', checks: 'failure', url: 'u3', title: 'Failing' }),
          ]),
          WORKTREES,
        )}
        actions={actions(vi.fn())}
      />,
    );
    expect(screen.getByTestId('pr-checks-1')).toHaveClass('text-status-success');
    expect(screen.getByTestId('pr-checks-2')).toHaveClass('text-muted-foreground');
    expect(screen.getByTestId('pr-checks-3')).toHaveClass('text-status-warning');
  });

  it('hands a PR to an agent in the worktree on its branch, with the exact prompt', async () => {
    const handOffPr = vi.fn(async () => ({ ok: true as const }));
    render(
      <PrSection view={buildPrLaneView(lane([pr({ number: 1 })]), WORKTREES)} actions={actions(handOffPr)} />,
    );
    fireEvent.click(screen.getByRole('button', { name: 'Hand to agent' }));
    await waitFor(() => expect(handOffPr).toHaveBeenCalledTimes(1));
    expect(handOffPr).toHaveBeenCalledWith({
      number: 1,
      headRefName: 'fix/relay-backoff',
      worktreePath: '/repo/wt/relay',
      prompt: 'Address PR #1: review comments and failing checks',
    });
  });

  it('refuses a PR with no matching worktree and spawns nothing', async () => {
    const handOffPr = vi.fn(async () => ({ ok: true as const }));
    render(
      <PrSection
        view={buildPrLaneView(lane([pr({ number: 9, headRefName: 'feat/missing' })]), WORKTREES)}
        actions={actions(handOffPr)}
      />,
    );
    fireEvent.click(screen.getByRole('button', { name: 'Hand to agent' }));
    expect(await screen.findByTestId('pr-error-9')).toHaveTextContent('No worktree is on feat/missing');
    expect(handOffPr).not.toHaveBeenCalled();
  });

  it('shows a refused hand-off where the owner acted', async () => {
    const handOffPr = vi.fn(async () => ({ ok: false as const, stale: false, message: 'Unknown agent' }));
    render(<PrSection view={buildPrLaneView(lane([pr({ number: 1 })]), WORKTREES)} actions={actions(handOffPr)} />);
    fireEvent.click(screen.getByRole('button', { name: 'Hand to agent' }));
    expect(await screen.findByTestId('pr-error-1')).toHaveTextContent('Unknown agent');
  });

  it('draws the outage row and no rows when gh failed', () => {
    render(<PrSection view={buildPrLaneView(lane([], 'gh_missing'))} actions={actions(vi.fn())} />);
    expect(screen.getByTestId('supervisor-prs-outage')).toHaveTextContent('not installed');
    expect(screen.queryAllByTestId(/^pr-row-/)).toHaveLength(0);
  });

  it('renders nothing at all when there are no PRs and no outage', () => {
    const { container } = render(<PrSection view={buildPrLaneView(lane([]))} actions={actions(vi.fn())} />);
    expect(container).toBeEmptyDOMElement();
  });

  it('offers no action when the surface cannot spawn', () => {
    render(<PrSection view={buildPrLaneView(lane([pr({ number: 1 })]), WORKTREES)} actions={actions(undefined)} />);
    expect(screen.queryByRole('button', { name: 'Hand to agent' })).toBeNull();
  });
});

describe('PrSection per-check triage', () => {
  const failing = (name: string, detailsUrl: string | null): PrCheck => ({ name, state: 'failing', detailsUrl, truncatedHint: false });
  const passing = (name: string): PrCheck => ({ name, state: 'passing', detailsUrl: 'https://ci.example/ok', truncatedHint: false });

  function renderWithChecks(checks: readonly PrCheck[], handOffPr?: PanelActions['handOffPr'], number = 1, headRefName = 'fix/relay-backoff') {
    return render(
      <PrSection
        view={buildPrLaneView(lane([pr({ number, headRefName, checks: 'failure', lane: 'failing' })]), WORKTREES)}
        actions={actions(handOffPr)}
        checks={{ [number]: checks }}
      />,
    );
  }

  it('lists failing checks first and summarizes the rest', () => {
    renderWithChecks([passing('lint'), failing('test', 'https://ci.example/test'), passing('build')], vi.fn());
    const items = screen.getAllByTestId(/^pr-check-1-/);
    expect(items).toHaveLength(1);
    expect(items[0]).toHaveTextContent('test');
    expect(items[0].getAttribute('data-state')).toBe('failing');
    expect(screen.getByTestId('pr-check-list-1')).toHaveTextContent('2 passing');
  });

  it('opens an https check link through the opener and offers no link otherwise', () => {
    renderWithChecks([failing('test', 'https://ci.example/test'), failing('deploy', 'javascript:alert(1)')], vi.fn());
    const [withLink, withoutLink] = screen.getAllByTestId(/^pr-check-1-/);
    fireEvent.click(within(withLink).getByRole('button', { name: 'Open check' }));
    expect(opener.openExternal).toHaveBeenCalledWith('https://ci.example/test');
    expect(within(withoutLink).queryByRole('button', { name: 'Open check' })).toBeNull();
  });

  it('hands one failing check to the agent with the check prompt', async () => {
    const handOffPr = vi.fn(async () => ({ ok: true as const }));
    const check = failing('test\nrm -rf /', 'https://ci.example/test');
    renderWithChecks([check], handOffPr);
    fireEvent.click(within(screen.getByTestId('pr-check-1-0')).getByRole('button', { name: 'Ask agent' }));
    await waitFor(() => expect(handOffPr).toHaveBeenCalledTimes(1));
    expect(handOffPr).toHaveBeenCalledWith({
      number: 1,
      headRefName: 'fix/relay-backoff',
      worktreePath: '/repo/wt/relay',
      prompt: handOffCheckPrompt(1, check),
    });
  });

  it('refuses to ask about a check when no worktree holds the branch', async () => {
    const handOffPr = vi.fn(async () => ({ ok: true as const }));
    renderWithChecks([failing('test', null)], handOffPr, 9, 'feat/missing');
    fireEvent.click(within(screen.getByTestId('pr-check-9-0')).getByRole('button', { name: 'Ask agent' }));
    expect(await screen.findByTestId('pr-check-error-9-0')).toHaveTextContent('No worktree is on feat/missing');
    expect(handOffPr).not.toHaveBeenCalled();
  });
});

describe('PrSection lane status', () => {
  const rowsView = () => buildPrLaneView(lane([pr({ number: 1, checks: 'success' })]), WORKTREES);

  it.each([
    [{ kind: 'tool_missing' } as const, 'not installed'],
    [{ kind: 'unauthenticated' } as const, 'not signed in'],
    [{ kind: 'query_error', code: 'graphql_error' } as const, "Couldn't read GitHub right now"],
  ])('draws %o as its own state, never as "No PR" or "Checks passing"', (status, words) => {
    render(<PrSection view={rowsView()} actions={actions(vi.fn())} status={status} />);
    const notice = screen.getByTestId('supervisor-prs-status');
    expect(notice.getAttribute('data-status')).toBe(status.kind);
    expect(notice).toHaveTextContent(words);
    expect(screen.getByTestId('supervisor-prs')).not.toHaveTextContent('No pull request');
    expect(screen.getByTestId('supervisor-prs')).not.toHaveTextContent('Checks passing');
    expect(screen.queryAllByTestId(/^pr-row-/)).toHaveLength(0);
  });

  it('says plainly when the branch has no pull request', () => {
    render(<PrSection view={buildPrLaneView(lane([]))} actions={actions(vi.fn())} status={{ kind: 'no_pull_request' }} />);
    const notice = screen.getByTestId('supervisor-prs-status');
    expect(notice.getAttribute('data-status')).toBe('no_pull_request');
    expect(notice).toHaveTextContent('No pull request is open for this branch.');
  });

  it('renders the rows as before when the lane status is ok', () => {
    render(<PrSection view={rowsView()} actions={actions(vi.fn())} status={{ kind: 'ok' }} />);
    expect(screen.queryByTestId('supervisor-prs-status')).toBeNull();
    expect(screen.getByTestId('pr-checks-1')).toHaveTextContent('Checks passing');
  });
});

describe('PrSection Watch PR toggle & badge hook', () => {
  afterEach(() => {
    window.localStorage.removeItem(PR_WATCH_STORAGE_KEY);
  });

  it('toggles Watch PR via actions.toggleWatchPr and displays the Watching badge', async () => {
    const toggleWatchPr = vi.fn(async (_target: PrWatchTarget) => ({ ok: true as const }));
    render(
      <PrSection
        view={buildPrLaneView(lane([pr({ number: 42, repo: 'acme/ferryx', headRefName: 'feat/watch' })]), WORKTREES)}
        actions={actions(vi.fn(), toggleWatchPr)}
      />,
    );

    const toggle = screen.getByTestId('pr-watch-toggle-42');
    expect(toggle).toHaveAttribute('aria-pressed', 'false');
    expect(toggle).toHaveTextContent('Watch PR');
    expect(screen.queryByTestId('pr-watch-badge-42')).toBeNull();

    fireEvent.click(toggle);
    await waitFor(() => expect(toggleWatchPr).toHaveBeenCalledTimes(1));
    expect(toggleWatchPr).toHaveBeenCalledWith({
      repo: 'acme/ferryx',
      number: 42,
      headRefName: 'feat/watch',
      watched: true,
    });
    expect(toggle).toHaveAttribute('aria-pressed', 'true');
    expect(toggle).toHaveTextContent('Unwatch PR');
    expect(screen.getByTestId('pr-watch-badge-42')).toHaveTextContent('Watching');

    // Clicking again unsubscribes and removes the badge.
    fireEvent.click(toggle);
    await waitFor(() => expect(toggleWatchPr).toHaveBeenCalledTimes(2));
    expect(toggleWatchPr).toHaveBeenLastCalledWith({
      repo: 'acme/ferryx',
      number: 42,
      headRefName: 'feat/watch',
      watched: false,
    });
    expect(toggle).toHaveAttribute('aria-pressed', 'false');
    expect(screen.queryByTestId('pr-watch-badge-42')).toBeNull();
  });

  it('keeps watched state unchanged and shows ErrorNote when watch toggle is refused', async () => {
    const toggleWatchPr = vi.fn(async () => ({
      ok: false as const,
      stale: false,
      message: 'Hub offline',
    }));
    render(
      <PrSection
        view={buildPrLaneView(lane([pr({ number: 7, repo: 'acme/ferryx' })]), WORKTREES)}
        actions={actions(vi.fn(), toggleWatchPr)}
      />,
    );

    fireEvent.click(screen.getByTestId('pr-watch-toggle-7'));
    expect(await screen.findByTestId('pr-error-7')).toHaveTextContent('Hub offline');
    expect(screen.getByTestId('pr-watch-toggle-7')).toHaveAttribute('aria-pressed', 'false');
    expect(screen.queryByTestId('pr-watch-badge-7')).toBeNull();
  });

  it('renders controlled Watching badge with wake context even without toggle action', () => {
    const rowPr = pr({ number: 42, repo: 'acme/ferryx' });
    const watchedMap = {
      [prWatchKey(rowPr)]: {
        watched: true,
        lastEventContext: 'PR #42 merged — ready to settle/clean up',
      },
    };
    expect(resolvePrWatchState(rowPr, watchedMap)?.watched).toBe(true);
    render(
      <PrSection
        view={buildPrLaneView(lane([rowPr]), WORKTREES)}
        actions={actions(undefined, undefined)}
        watchedPrs={watchedMap}
      />,
    );
    const badge = screen.getByTestId('pr-watch-badge-42');
    expect(badge).toHaveTextContent('Watching');
    expect(badge).toHaveAttribute('title', 'PR #42 merged — ready to settle/clean up');
    expect(screen.queryByTestId('pr-watch-toggle-42')).toBeNull();
  });

  it('usePrWatchState persists toggled PR watches under ferryx.prWatch.watched', async () => {
    function Harness() {
      const { watchedPrs, toggleWatchPr, recordWakeContext } = usePrWatchState({ persist: true });
      return (
        <div>
          <PrSection
            view={buildPrLaneView(lane([pr({ number: 12, repo: 'acme/ferryx' })]), WORKTREES)}
            actions={actions(vi.fn())}
            watchedPrs={watchedPrs}
            onToggleWatchPr={toggleWatchPr}
          />
          <button
            type="button"
            onClick={() => recordWakeContext({ repo: 'acme/ferryx', number: 12 }, 'PR #12 CI check failed on abc1234')}
          >
            Record wake
          </button>
        </div>
      );
    }

    render(<Harness />);
    fireEvent.click(screen.getByTestId('pr-watch-toggle-12'));
    expect(await screen.findByTestId('pr-watch-badge-12')).toHaveTextContent('Watching');
    const stored = JSON.parse(window.localStorage.getItem(PR_WATCH_STORAGE_KEY) ?? '{}');
    expect(stored['acme/ferryx#12']).toEqual({ watched: true, lastEventContext: null });

    fireEvent.click(screen.getByRole('button', { name: 'Record wake' }));
    expect(screen.getByTestId('pr-watch-badge-12')).toHaveAttribute(
      'title',
      'PR #12 CI check failed on abc1234',
    );
  });
});
