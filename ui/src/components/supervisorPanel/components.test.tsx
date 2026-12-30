import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import type { FleetSession, PanelSnapshot } from '../../lib/supervisorPanel/contract';
import { panelSnapshotFixture } from '../../lib/supervisorPanel/fixtures';
import type { RankBand } from '../../lib/supervisorPanel/holdOrder';
import { deliveryPill, deliveryStateOfRefusal, type MutationFailedEvent } from '../../lib/supervisorPanel/model';
import {
  TRIAGE_CONFLICT_NOTICE,
  useSessionTriage,
  useSnoozeWake,
  type AgentControlSendResult,
  type SessionTriagePort,
} from '../../lib/supervisorPanel/usePanelAttention';

import { PhoneSupervisorHome } from '../../remote/supervisorPanel/PhoneSupervisorHome';
import { ActionLog } from './ActionLog';
import { Composer } from './Composer';
import { localTimeLabel, PanelSurface } from './PanelSurface';
import { DecisionCard } from './DecisionCard';
import { HandlingRow, HeldRowList, ScheduledSendMenu, SessionRow } from './Rows';
import { SupervisorPanelShowcase } from './SupervisorPanelShowcase';
import type { ActionLogLine, DecisionCardProps, MentionOption } from './types';

const toastMock = vi.hoisted(() => Object.assign(vi.fn(), { error: vi.fn(), info: vi.fn() }));
vi.mock('sonner', async (importOriginal) => ({ ...(await importOriginal<typeof import('sonner')>()), toast: toastMock }));

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  toastMock.mockClear();
  toastMock.error.mockClear();
  toastMock.info.mockClear();
});

function cardProps(overrides: Partial<DecisionCardProps> = {}): DecisionCardProps {
  return {
    sessionName: 'Roblox build',
    computer: 'maho-win',
    question: 'What next?',
    command: null,
    options: ['Keep trying', 'Revert the physics change', 'Stop'],
    recommendation: { index: 1, reason: 'Reverting passed locally.' },
    onAnswer: vi.fn(),
    onOpenTerminal: vi.fn(),
    ...overrides,
  };
}

describe('DecisionCard', () => {
  it("keeps the prompt's own order and numbers, and marks the recommended option primary", () => {
    const onAnswer = vi.fn();
    render(<DecisionCard {...cardProps({ onAnswer })} />);

    const buttons = screen.getAllByRole('button').filter((b) => b.hasAttribute('data-primary'));
    expect(buttons.map((b) => b.textContent)).toEqual(['1Keep trying', '2Revert the physics change', '3Stop']);
    expect(buttons.map((b) => b.getAttribute('data-primary'))).toEqual(['false', 'true', 'false']);
    // The number is decoration: the accessible name is the option itself.
    expect(screen.getByRole('button', { name: 'Revert the physics change' })).toBe(buttons[1]);
    expect(screen.getByText(/Recommended: 2\./)).toBeInTheDocument();

    fireEvent.click(buttons[1]);
    expect(onAnswer).toHaveBeenCalledWith(1);
  });

  it('says it recommends nothing and answers nothing on Enter when no option is recommended', () => {
    const onAnswer = vi.fn();
    render(<DecisionCard {...cardProps({ onAnswer, recommendation: { index: null, reason: 'It offers to buy credits.' } })} />);
    expect(screen.getByText(/No recommendation\./)).toBeInTheDocument();
    const card = screen.getByRole('article', { name: 'Decision for Roblox build' });
    card.focus();
    fireEvent.keyDown(card, { key: 'Enter' });
    expect(onAnswer).not.toHaveBeenCalled();
    expect(card.querySelectorAll('[data-recommended="true"]')).toHaveLength(0);
  });

  it('answers from the keyboard only while the card itself has focus', () => {
    const onAnswer = vi.fn();
    render(<DecisionCard {...cardProps({ onAnswer })} />);
    fireEvent.keyDown(window, { key: 'Enter' });
    fireEvent.keyDown(document.body, { key: '3' });
    expect(onAnswer).not.toHaveBeenCalled();

    const card = screen.getByRole('article', { name: 'Decision for Roblox build' });
    card.focus();
    fireEvent.keyDown(card, { key: 'Enter' });
    expect(onAnswer).toHaveBeenLastCalledWith(1);
    fireEvent.keyDown(card, { key: '3' });
    expect(onAnswer).toHaveBeenLastCalledWith(2);
    fireEvent.keyDown(card, { key: 'Backspace', metaKey: true });
    fireEvent.keyDown(card, { key: '9' });
    expect(onAnswer).toHaveBeenCalledTimes(2);
  });

  it('shows a held answer with Cancel and Send now, and Escape cancels it', () => {
    const onCancelQueued = vi.fn();
    const onSendQueuedNow = vi.fn();
    render(
      <DecisionCard
        {...cardProps({ queued: { index: 1, label: 'Revert the physics change', secondsLeft: 3 }, onCancelQueued, onSendQueuedNow })}
      />,
    );
    expect(screen.getByTestId('decision-queued')).toHaveTextContent('Sending 2. Revert the physics change in 3s');
    expect(screen.queryAllByRole('button').filter((b) => b.hasAttribute('data-primary'))).toHaveLength(0);
    fireEvent.click(screen.getByRole('button', { name: 'Send now' }));
    expect(onSendQueuedNow).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(screen.getByRole('article'), { key: 'Escape' });
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(onCancelQueued).toHaveBeenCalledTimes(2);
  });

  it('shows the whole command on press, for touch screens without tooltips', () => {
    const command = 'git push --force-with-lease origin feature/a-very-long-branch-name-that-will-not-fit';
    render(<DecisionCard {...cardProps({ command, touch: true })} />);
    const toggle = screen.getByRole('button', { name: 'Show the full command' });
    expect(toggle).toHaveClass('truncate');
    fireEvent.click(toggle);
    const expanded = screen.getByRole('button', { name: 'Collapse the command' });
    expect(expanded).toHaveAttribute('aria-expanded', 'true');
    expect(expanded).toHaveClass('whitespace-pre-wrap');
    expect(expanded).toHaveTextContent(command);
    expect(screen.getByRole('button', { name: 'Copy the command' })).toBeInTheDocument();
  });

  it('is not rendered without a recommendation', () => {
    const { container } = render(<DecisionCard {...cardProps({ recommendation: null })} />);
    expect(container).toBeEmptyDOMElement();
  });

  it('is not rendered when the recommendation has no reason or points outside the options', () => {
    const { container, rerender } = render(
      <DecisionCard {...cardProps({ recommendation: { index: 0, reason: '  ' } })} />,
    );
    expect(container).toBeEmptyDOMElement();
    rerender(<DecisionCard {...cardProps({ recommendation: { index: 9, reason: 'x' } })} />);
    expect(container).toBeEmptyDOMElement();
  });

  it('gives every button an accessible name', () => {
    render(<DecisionCard {...cardProps({ touch: true })} />);
    for (const button of screen.getAllByRole('button')) {
      expect(button).toHaveAccessibleName();
    }
    expect(screen.getByRole('button', { name: 'Revert the physics change' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Open Roblox build terminal' })).toBeInTheDocument();
  });
});

describe('HandlingRow', () => {
  it('names its Stop button and holds the stop with Cancel before calling the handler', async () => {
    const onStop = vi.fn(async () => ({ ok: true }) as const);
    render(<HandlingRow title="Windows tests" detail="Proxy 502" onOpen={vi.fn()} onStop={onStop} />);
    fireEvent.click(screen.getByRole('button', { name: 'Stop Windows tests' }));
    expect(onStop).not.toHaveBeenCalled();
    expect(screen.getByTestId('stop-countdown')).toHaveTextContent('Stopping in 3s');
    fireEvent.click(screen.getByRole('button', { name: 'Cancel stopping Windows tests' }));
    expect(onStop).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'Stop Windows tests' }));
    fireEvent.click(screen.getByRole('button', { name: 'Stop Windows tests now' }));
    await waitFor(() => expect(onStop).toHaveBeenCalledTimes(1));
  });

  it('runs the held stop by itself when the countdown ends', () => {
    vi.useFakeTimers();
    try {
      const onStop = vi.fn(async () => ({ ok: true }) as const);
      render(<HandlingRow title="Windows tests" detail="Proxy 502" onOpen={vi.fn()} onStop={onStop} />);
      fireEvent.click(screen.getByRole('button', { name: 'Stop Windows tests' }));
      act(() => {
        vi.advanceTimersByTime(3100);
      });
      expect(onStop).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });
});

describe('ActionLog', () => {
  const line = (id: number, undoable: boolean): ActionLogLine => ({
    id,
    kind: id === 1 ? 'finished' : 'answered',
    summary: `Did thing ${id}`,
    timeLabel: '14:04',
    ageLabel: '3 min ago',
    basis: `Because ${id}`,
    undoable,
  });

  it('calls the undo handler with the line id', () => {
    const onUndo = vi.fn();
    render(<ActionLog entries={[line(4, true), line(3, false)]} onUndo={onUndo} />);
    fireEvent.click(screen.getByRole('button', { name: 'Undo: Did thing 4' }));
    expect(onUndo).toHaveBeenCalledWith(4);
    expect(screen.queryByRole('button', { name: 'Undo: Did thing 3' })).toBeNull();
  });

  it('shows two lines until All N, and the basis behind Why', () => {
    render(<ActionLog entries={[line(1, false), line(2, false), line(3, false)]} onUndo={vi.fn()} />);
    expect(screen.getAllByTestId('action-log-line')).toHaveLength(2);
    fireEvent.click(screen.getByRole('button', { name: 'All 3' }));
    expect(screen.getAllByTestId('action-log-line')).toHaveLength(3);

    expect(screen.queryByText('Because 1')).toBeNull();
    const why = screen.getByRole('button', { name: 'Why: Did thing 1' });
    expect(why).toHaveAttribute('aria-expanded', 'false');
    fireEvent.click(why);
    expect(why).toHaveAttribute('aria-expanded', 'true');
    expect(screen.getByText('Because 1')).toBeInTheDocument();
  });

  it('marks each line with its kind icon, its age and its wall-clock time', () => {
    render(<ActionLog entries={[line(1, false), line(2, false)]} onUndo={vi.fn()} />);
    const [finished, answered] = screen.getAllByTestId('action-log-line');
    expect(finished).toHaveAttribute('data-kind', 'finished');
    expect(within(finished).getByRole('img', { name: 'Finished' })).toBeInTheDocument();
    expect(within(answered).getByRole('img', { name: 'Answered' })).toBeInTheDocument();
    expect(within(finished).getByText('3 min ago')).toHaveAttribute('title', '14:04');
    expect(within(finished).getByText('14:04')).toBeInTheDocument();
  });
});

describe('DecisionCard answer state', () => {
  it('disables every option while pending and shows the error', () => {
    render(<DecisionCard {...cardProps({ pending: true, error: 'This question changed. Look again.' })} />);
    for (const button of screen.getAllByRole('button').filter((b) => b.hasAttribute('data-primary'))) {
      expect(button).toBeDisabled();
    }
    expect(screen.getByRole('alert')).toHaveTextContent('This question changed.');
  });
});

describe('HandlingRow without a session', () => {
  it('has no Stop when there is nothing to stop', () => {
    render(<HandlingRow title="Proxy" detail="502" onOpen={vi.fn()} />);
    expect(screen.queryByRole('button', { name: /Stop/ })).toBeNull();
  });
});

describe('Composer', () => {
  const sessions: MentionOption[] = [
    { sessionRef: 'mac:a', title: 'Build', computer: 'This Mac' },
    { sessionRef: 'win:b', title: 'Build', computer: 'maho-win' },
    { sessionRef: 'win:roblox', title: 'Roblox build', computer: 'maho-win' },
  ];
  const input = () => screen.getByRole('textbox', { name: 'Tell the supervisor anything' });
  const type = (value: string) => fireEvent.change(input(), { target: { value, selectionStart: value.length } });

  it('sends the sessions named by free-typed text, with a unique prefix resolving', async () => {
    const onSend = vi.fn();
    render(<Composer sessions={sessions} onSend={onSend} />);
    type('@roblox stop it');
    fireEvent.keyDown(input(), { key: 'Escape' });
    fireEvent.keyDown(input(), { key: 'Enter' });
    await waitFor(() => expect(onSend).toHaveBeenCalledWith('@roblox stop it', ['win:roblox']));
  });

  it('shows the reply with an Unverified chip when it carries no delivery evidence', async () => {
    const onSend = vi.fn(async () => ({ ok: true as const, reply: { text: 'I sent it.', unverified: true } }));
    render(<Composer sessions={sessions} onSend={onSend} />);
    type('tell build to go on');
    fireEvent.keyDown(input(), { key: 'Enter' });
    const reply = await screen.findByTestId('supervisor-reply');
    expect(reply).toHaveTextContent('I sent it.');
    expect(within(reply).getByText('Unverified')).toBeInTheDocument();
  });

  it('shows no Unverified chip on a reply that carries delivery evidence', async () => {
    const onSend = vi.fn(async () => ({ ok: true as const, reply: { text: 'Done.', unverified: false } }));
    render(<Composer sessions={sessions} onSend={onSend} />);
    type('go');
    fireEvent.keyDown(input(), { key: 'Enter' });
    const reply = await screen.findByTestId('supervisor-reply');
    expect(within(reply).queryByText('Unverified')).toBeNull();
  });

  it('refuses an ambiguous prefix and keeps the text', async () => {
    const onSend = vi.fn();
    render(<Composer sessions={sessions} onSend={onSend} />);
    type('@build go on');
    fireEvent.keyDown(input(), { key: 'Escape' });
    fireEvent.keyDown(input(), { key: 'Enter' });
    expect(await screen.findByTestId('supervisor-composer-error')).toHaveTextContent('@build fits 2 sessions');
    expect(onSend).not.toHaveBeenCalled();
    expect(input()).toHaveValue('@build go on');
  });

  it('a full "Title · computer" name picks one of two same-titled sessions', async () => {
    const onSend = vi.fn();
    render(<Composer sessions={sessions} onSend={onSend} />);
    type('@Build · maho-win go on');
    fireEvent.keyDown(input(), { key: 'Escape' });
    fireEvent.keyDown(input(), { key: 'Enter' });
    await waitFor(() => expect(onSend).toHaveBeenCalledWith('@Build · maho-win go on', ['win:b']));
  });

  it('does not send or pick on Enter while an IME is composing', () => {
    const onSend = vi.fn();
    render(<Composer sessions={sessions} onSend={onSend} />);
    type('@roblox');
    fireEvent.keyDown(input(), { key: 'Enter', isComposing: true });
    fireEvent.keyDown(input(), { key: 'Enter', keyCode: 229 });
    expect(onSend).not.toHaveBeenCalled();
    expect(input()).toHaveValue('@roblox');
  });

  it('captures Tab only while the mention list is showing', () => {
    render(<Composer sessions={sessions} onSend={vi.fn()} />);
    type('plain text');
    const free = fireEvent.keyDown(input(), { key: 'Tab' });
    expect(free).toBe(true); // not prevented: focus moves on

    type('@roblox');
    const open = fireEvent.keyDown(input(), { key: 'Tab' });
    expect(open).toBe(false); // prevented: it picked the highlighted session
    expect(input()).toHaveValue('@Roblox build · maho-win ');
  });

  it('points aria-activedescendant at the highlighted option and follows the arrows', () => {
    render(<Composer sessions={sessions} onSend={vi.fn()} />);
    expect(input()).not.toHaveAttribute('role', 'combobox');
    expect(input()).not.toHaveAttribute('aria-haspopup');
    expect(input()).not.toHaveAttribute('aria-expanded');
    expect(input()).not.toHaveAttribute('aria-activedescendant');
    type('@build');
    const options = screen.getAllByRole('option');
    expect(options).toHaveLength(3);
    expect(input()).toHaveAttribute('aria-haspopup', 'listbox');
    expect(input()).toHaveAttribute('aria-expanded', 'true');
    expect(input()).toHaveAttribute('aria-activedescendant', options[0].id);
    fireEvent.keyDown(input(), { key: 'ArrowDown' });
    expect(input()).toHaveAttribute('aria-activedescendant', screen.getAllByRole('option')[1].id);
    expect(screen.getAllByRole('option')[1]).toHaveAttribute('aria-selected', 'true');
  });

  it('auto-grows for multi-line input and caps height at 8 lines', () => {
    render(<Composer sessions={sessions} onSend={vi.fn()} />);
    const textarea = input() as HTMLTextAreaElement;
    expect(textarea).toHaveClass('max-h-48', 'overflow-y-auto');

    let height = 84;
    Object.defineProperty(textarea, 'scrollHeight', { configurable: true, get: () => height });

    type('line 1\nline 2\nline 3');
    expect(textarea.style.height).toBe('84px');

    height = 280;
    type('1\n2\n3\n4\n5\n6\n7\n8\n9');
    expect(textarea.style.height).toBe('192px');

    height = 360;
    type('1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12');
    expect(textarea.style.height).toBe('192px');
  });

  it('keeps the text and shows the reason when the send is refused', async () => {
    const onSend = vi.fn(async () => ({ ok: false, message: 'Offline' }) as const);
    render(<Composer sessions={sessions} onSend={onSend} />);
    type('hello');
    fireEvent.keyDown(input(), { key: 'Enter' });
    expect(await screen.findByTestId('supervisor-composer-error')).toHaveTextContent('Offline');
    expect(input()).toHaveValue('hello');
  });
});

describe('PanelSurface', () => {
  const NOW = Date.UTC(2026, 10, 2, 14, 17, 0);
  const inert = {
    answer: vi.fn(),
    setPaused: vi.fn(),
    converse: vi.fn(),
    stop: vi.fn(),
    undo: vi.fn(),
    turnOn: vi.fn(),
    openSession: vi.fn(),
  } as never;

  it('shows the Failed glyph only for a failed health report', () => {
    const snapshot = { ...panelSnapshotFixture, decisions: [], handling: [] };
    const health = new Map([
      ['mac:wtlist', { sessionRef: 'mac:wtlist', kind: { type: 'failed' as const, reason: 'x' }, observedAtMs: NOW }],
    ]);
    const { rerender } = render(<PanelSurface snapshot={snapshot} actions={inert} nowMs={NOW} health={health} />);
    expect(screen.getAllByTestId('session-row').find((r) => r.textContent?.includes('Worktree list refresh'))).toHaveAttribute('data-state', 'failed');
    rerender(<PanelSurface snapshot={snapshot} actions={inert} nowMs={NOW} />);
    expect(screen.getAllByTestId('session-row').find((r) => r.textContent?.includes('Worktree list refresh'))).toHaveAttribute('data-state', 'idle');
  });

  it('never shows an idle session as finished', () => {
    render(<PanelSurface snapshot={panelSnapshotFixture} actions={inert} nowMs={NOW} />);
    expect(document.querySelectorAll('[data-testid="session-row"] [data-glyph="done"]')).toHaveLength(0);
  });

  it('summarises only silent sessions on top (Needs you already lists the rest) and opens one from its line', () => {
    const openSession = vi.fn();
    const actions = { ...(inert as object), openSession } as never;
    // Without its live handling the Windows run is a plain working row whose screen went silent.
    render(<PanelSurface snapshot={{ ...panelSnapshotFixture, decisions: [], handling: [] }} actions={actions} nowMs={NOW} />);
    const lines = within(screen.getByTestId('supervisor-blockers')).getAllByTestId('blocker-line');
    expect(lines.length).toBeGreaterThan(0);
    expect(lines.every((line) => line.getAttribute('data-kind') === 'stalled')).toBe(true);
    fireEvent.click(lines[0]);
    expect(openSession).toHaveBeenCalledTimes(1);
  });

  it('puts a waiting session under Needs you, so the headline count matches the rows there', () => {
    // Without cards the two blocked sessions are still the owner's work.
    render(<PanelSurface snapshot={{ ...panelSnapshotFixture, decisions: [] }} actions={inert} nowMs={NOW} />);
    const needsYou = screen.getByRole('region', { name: 'Needs you' });
    expect(within(needsYou).getByRole('heading', { name: /Needs you/ })).toHaveTextContent('2');
    const waiting = within(needsYou).getAllByTestId('session-row').map((row) => row.getAttribute('data-state'));
    expect(waiting).toEqual(['needs', 'needs']);
    const sessions = screen.getByRole('region', { name: 'Sessions' });
    expect(within(sessions).queryAllByTestId('session-row').filter((row) => row.getAttribute('data-state') === 'needs')).toHaveLength(0);
  });

  it('carries a legacy goal on its session row, with pause and resume as the row menu item', async () => {
    const setLanePaused = vi.fn(async () => ({ ok: true }) as const);
    const actions = { ...(inert as object), setLanePaused } as never;
    const goal = { laneKey: 'ledger', text: 'Get tests green', paused: false };
    const { rerender } = render(
      <PanelSurface snapshot={panelSnapshotFixture} actions={actions} nowMs={NOW} goals={new Map([['mac:wtlist', goal]])} />,
    );
    // One goal, one session row: no lanes list, no goal card.
    expect(screen.getAllByTestId('session-goal')).toHaveLength(1);
    expect(screen.getByTestId('session-goal')).toHaveTextContent('Get tests green');
    fireEvent.click(screen.getByRole('button', { name: 'Actions for Worktree list refresh' }));
    expect(screen.getAllByRole('menuitem')).toHaveLength(1);
    fireEvent.click(screen.getByRole('menuitem', { name: 'Pause supervisor' }));
    await waitFor(() => expect(setLanePaused).toHaveBeenCalledWith('ledger', true));
    rerender(
      <PanelSurface snapshot={panelSnapshotFixture} actions={actions} nowMs={NOW} goals={new Map([['mac:wtlist', { ...goal, paused: true }]])} />,
    );
    fireEvent.click(screen.getByRole('button', { name: 'Actions for Worktree list refresh' }));
    fireEvent.click(screen.getByRole('menuitem', { name: 'Resume supervisor' }));
    await waitFor(() => expect(setLanePaused).toHaveBeenLastCalledWith('ledger', false));
  });

  it('shows a refused lane pause where the owner acted', async () => {
    const setLanePaused = vi.fn(async () => ({ ok: false, stale: false, message: 'Hub is offline' }) as const);
    const actions = { ...(inert as object), setLanePaused } as never;
    render(
      <PanelSurface snapshot={panelSnapshotFixture} actions={actions} nowMs={NOW} goals={new Map([['mac:wtlist', { laneKey: 'ledger', text: 'g', paused: false }]])} />,
    );
    fireEvent.click(screen.getByRole('button', { name: 'Actions for Worktree list refresh' }));
    fireEvent.click(screen.getByRole('menuitem', { name: 'Pause supervisor' }));
    expect(await screen.findByTestId('supervisor-panel-error')).toHaveTextContent('Hub is offline');
  });

  it('replaces sections 2-6 with the setup card when no hub is running', () => {
    const noHub = { ...panelSnapshotFixture, setupRequired: true };
    render(<PanelSurface snapshot={noHub} actions={inert} nowMs={NOW} computerLabel="maho-win" />);
    expect(screen.getByRole('heading', { name: 'Turn on the supervisor on maho-win' })).toBeInTheDocument();
    for (const section of ['Needs you', 'Handling', 'Sessions']) expect(screen.queryByRole('region', { name: section })).toBeNull();
    expect(screen.queryByTestId('session-row')).toBeNull();
    expect(screen.queryByTestId('decision-card')).toBeNull();
  });

  it('marks Unverified only on claim kinds without evidence', () => {
    const base = panelSnapshotFixture.log[0];
    const snapshot = {
      ...panelSnapshotFixture,
      log: [
        { ...base, id: 11, kind: 'answered' as const, evidence: [], summary: 'Claim' },
        { ...base, id: 12, kind: 'escalated' as const, evidence: [], summary: 'Not a claim' },
      ],
    };
    render(<PanelSurface snapshot={snapshot} actions={inert} nowMs={NOW} />);
    const lines = screen.getAllByTestId('action-log-line');
    expect(within(lines.find((l) => l.textContent?.includes('Claim'))!).getByText('Unverified')).toBeInTheDocument();
    expect(within(lines.find((l) => l.textContent?.includes('Not a claim'))!).queryByText('Unverified')).toBeNull();
  });

  it('labels log times in local time, not UTC', () => {
    const ms = new Date(2026, 10, 2, 9, 5).getTime();
    // The owner's own locale and hour cycle decide the shape; the local hour is what counts.
    expect(localTimeLabel(ms)).toBe(new Intl.DateTimeFormat(undefined, { hour: 'numeric', minute: '2-digit' }).format(new Date(ms)));
    expect(localTimeLabel(ms)).toMatch(/9.*05/);
  });
});

describe('SupervisorPanelShowcase', () => {
  it('renders the fixture decisions with recommended first', () => {
    render(<SupervisorPanelShowcase />);
    expect(screen.getAllByTestId('decision-card').length).toBeGreaterThan(0);
    expect(screen.getAllByTestId('setup-card')).toHaveLength(1);
  });
});

describe('inbox ask and guard cards', () => {
  it('renders a blocking inbox ask without a recommendation and answers it exactly once', () => {
    const onAnswer = vi.fn();
    render(<DecisionCard {...cardProps({ onAnswer, recommendation: null })} origin="inboxAsk" repeatCount={3} />);
    expect(screen.getByTestId('decision-card')).toHaveAttribute('data-origin', 'inboxAsk');
    expect(screen.getByTestId('decision-repeat')).toHaveTextContent('×3');
    fireEvent.click(screen.getByRole('button', { name: 'Stop' }));
    fireEvent.click(screen.getByRole('button', { name: 'Keep trying' }));
    expect(onAnswer).toHaveBeenCalledTimes(1);
    expect(onAnswer).toHaveBeenCalledWith(2);
    expect(screen.getByRole('button', { name: 'Keep trying' })).toBeDisabled();
  });

  it('takes a free-text reply when the ask allows one, and no repeat badge for a first ask', () => {
    const onReply = vi.fn();
    render(<DecisionCard {...cardProps({ recommendation: null, options: [] })} origin="inboxAsk" repeatCount={1} allowFreeText onReply={onReply} />);
    expect(screen.queryByTestId('decision-repeat')).toBeNull();
    fireEvent.change(screen.getByRole('textbox', { name: 'Reply to Roblox build' }), { target: { value: ' use postgres ' } });
    fireEvent.click(screen.getByRole('button', { name: 'Reply' }));
    fireEvent.click(screen.getByRole('button', { name: 'Reply' }));
    expect(onReply).toHaveBeenCalledTimes(1);
    expect(onReply).toHaveBeenCalledWith('use postgres');
  });

  it('hands an inbox secret to the secret request slot', () => {
    render(<DecisionCard {...cardProps()} origin="inboxSecret" renderSecretRequest={() => <div data-testid="secret-slot" />} />);
    expect(screen.getByTestId('secret-slot')).toBeInTheDocument();
    expect(screen.queryByTestId('decision-card')).toBeNull();
  });

  it('mounts the secret request card for an inbox secret on the phone when triage is wired', () => {
    const secret = {
      ...panelSnapshotFixture.decisions[0],
      prompt: {
        promptId: 'secret-1',
        kind: 'question' as const,
        question: 'Share GITHUB_TOKEN?',
        command: null,
        options: ['Share'],
        screenRevision: null,
        origin: 'inboxSecret' as const,
        blocking: true,
        secretMeta: { name: 'GITHUB_TOKEN', ephemeralPubkeyB64: 'eph', machineAttachPubkeyB64: 'attach' },
      },
    };
    render(
      <PhoneSupervisorHome
        state={{ kind: 'ready', snapshot: { ...panelSnapshotFixture, decisions: [secret] } }}
        now={secret.createdAtMs}
        actions={{ openSession: vi.fn() } as never}
        onRefresh={vi.fn()}
        triage={{ send: vi.fn(async () => ({ ok: true }) as const) }}
        machineId="mach-1"
      />,
    );
    expect(screen.getByTestId('secret-request-name')).toHaveTextContent('GITHUB_TOKEN');
    expect(screen.queryByTestId('decision-card')).toBeNull();
  });

  it('disables every answer behind a blocking guard and only warns for a warning guard', () => {
    const onAnswer = vi.fn();
    const { rerender } = render(<DecisionCard {...cardProps({ onAnswer })} guard={{ kind: 'blocked', message: 'rm -rf outside the repo' }} />);
    expect(screen.getByTestId('decision-guard')).toHaveTextContent('rm -rf outside the repo');
    for (const button of screen.getAllByRole('button').filter((b) => b.hasAttribute('data-primary'))) expect(button).toBeDisabled();
    const card = screen.getByRole('article', { name: 'Decision for Roblox build' });
    card.focus();
    fireEvent.keyDown(card, { key: 'Enter' });
    expect(onAnswer).not.toHaveBeenCalled();
    rerender(<DecisionCard {...cardProps({ onAnswer })} guard={{ kind: 'warning', message: 'touches CI' }} />);
    fireEvent.click(screen.getByRole('button', { name: 'Stop' }));
    expect(onAnswer).toHaveBeenCalledWith(2);
  });
});

describe('session row triage', () => {
  it('names session triage apart from lane snooze and shows delivery, snooze and held-draft state', () => {
    const onDone = vi.fn();
    const onSnooze1h = vi.fn();
    const onSnoozeUntil0900 = vi.fn();
    const onClear = vi.fn();
    render(
      <SessionRow
        title="One"
        detail="finished"
        computer="mac"
        state="done"
        onOpen={vi.fn()}
        triage={{ onDone, onSnooze1h, onSnoozeUntil0900 }}
        snoozedLabel="Snoozed until 9:00 AM"
        delivery={deliveryPill(deliveryStateOfRefusal('OPERATION_OUTCOME_UNKNOWN', 'timeout'))}
        heldDraft={{ unknown: true, onClear }}
      />,
    );
    const pill = screen.getByTestId('delivery-pill');
    expect(pill).toHaveTextContent('unknown(held) — do not resend');
    expect(pill).toHaveAttribute('data-resend', 'blocked');
    expect(screen.getByTestId('snoozed-pill')).toHaveTextContent('Snoozed until 9:00 AM');
    expect(screen.getByTestId('held-draft')).toHaveTextContent('Held: draft active');
    fireEvent.click(screen.getByRole('button', { name: 'Clear unknown draft & resume' }));
    expect(onClear).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole('button', { name: 'Actions for One' }));
    expect(screen.getAllByRole('menuitem').map((item) => item.textContent)).toEqual([
      'Mark session done',
      'Snooze session 1 h',
      'Snooze until 09:00',
    ]);
    fireEvent.click(screen.getByRole('menuitem', { name: 'Snooze until 09:00' }));
    expect(onSnoozeUntil0900).toHaveBeenCalledTimes(1);
    expect(onDone).not.toHaveBeenCalled();
  });

  it('reads offline as queued, never failed', () => {
    render(<SessionRow title="One" detail="" computer="mac" state="idle" onOpen={vi.fn()} delivery={deliveryPill(deliveryStateOfRefusal('OFFLINE', ''))} />);
    expect(screen.getByTestId('delivery-pill')).toHaveTextContent('queued(offline)');
    expect(screen.getByTestId('delivery-pill')).toHaveAttribute('data-tone', 'queued');
  });

  it('offers the four scheduled-send modes and locks them while an unknown outcome is held', () => {
    const onSelect = vi.fn();
    const { rerender } = render(<ScheduledSendMenu onSelect={onSelect} minutes={15} now={() => 1_000} />);
    fireEvent.click(screen.getByRole('button', { name: 'Send options' }));
    expect(screen.getAllByRole('menuitem').map((item) => item.textContent)).toEqual([
      'Interrupt now',
      'After this turn',
      'Next wake',
      'In 15 min',
    ]);
    fireEvent.click(screen.getByRole('menuitem', { name: 'In 15 min' }));
    expect(onSelect).toHaveBeenCalledWith({ atMs: 1_000 + 15 * 60_000 }, 'inMinutes');

    rerender(<ScheduledSendMenu onSelect={onSelect} disabled disabledReason="unknown(held)" />);
    fireEvent.click(screen.getByRole('button', { name: 'Send options: unknown(held)' }));
    for (const item of screen.getAllByRole('menuitem')) expect(item).toBeDisabled();
  });
});

type HoldRow = { key: string; band: RankBand; label: string };

function heldList(rows: HoldRow[], options: { revealKey?: string | null; onRevealed?: () => void } = {}) {
  return (
    <HeldRowList
      rows={rows}
      keyOf={(row) => row.key}
      bandOf={(row) => row.band}
      revealKey={options.revealKey}
      onRevealed={options.onRevealed}
      renderRow={(row) => <span data-testid="held-row">{row.label}</span>}
    />
  );
}

const shownLabels = () => screen.getAllByTestId('held-row').map((row) => row.textContent);

describe('HeldRowList', () => {
  const first: HoldRow[] = [
    { key: 'a', band: 'blocking', label: 'A' },
    { key: 'b', band: 'working', label: 'B' },
  ];
  const next: HoldRow[] = [
    { key: 'c', band: 'blocking', label: 'C' },
    { key: 'b', band: 'working', label: 'B updated' },
  ];

  it('keeps order and membership under a hovering pointer and counts the new blocking arrival', () => {
    const { rerender } = render(heldList(first));
    const list = screen.getByTestId('held-row-list');
    fireEvent.pointerEnter(list);
    expect(list).toHaveAttribute('data-held', 'true');
    rerender(heldList(next));
    expect(shownLabels()).toEqual(['A', 'B updated']);
    expect(screen.getByTestId('pending-urgent')).toHaveTextContent('1 new needs you');
    fireEvent.pointerLeave(list);
    expect(shownLabels()).toEqual(['C', 'B updated']);
    expect(screen.queryByTestId('pending-urgent')).toBeNull();
  });

  it('holds the list while a finger touches or scrolls it', () => {
    const { rerender } = render(heldList(first));
    const list = screen.getByTestId('held-row-list');
    fireEvent.touchStart(list);
    rerender(heldList(next));
    expect(shownLabels()).toEqual(['A', 'B updated']);
    fireEvent.touchEnd(list);
    expect(shownLabels()).toEqual(['C', 'B updated']);
  });

  it('never reorders inside a band when only activity changed', () => {
    const working: HoldRow[] = [
      { key: 'x', band: 'working', label: 'X' },
      { key: 'y', band: 'working', label: 'Y' },
    ];
    const { rerender } = render(heldList(working));
    rerender(heldList([{ ...working[1], label: 'Y newer' }, working[0]]));
    expect(shownLabels()).toEqual(['X', 'Y newer']);
  });

  it('reveals a deep-link target through the hold', () => {
    const onRevealed = vi.fn();
    const { rerender } = render(heldList(first));
    fireEvent.touchStart(screen.getByTestId('held-row-list'));
    rerender(heldList([{ key: 'alert', band: 'blocking', label: 'Alert' }, ...first], { revealKey: 'alert', onRevealed }));
    expect(shownLabels()).toEqual(['A', 'B', 'Alert']);
    expect(onRevealed).toHaveBeenCalledTimes(1);
    expect(screen.queryByTestId('pending-urgent')).toBeNull();
  });
});

const TRIAGE_NOW = new Date(2026, 10, 2, 14, 0).getTime();

function triageSession(overrides: Partial<FleetSession> = {}): FleetSession {
  return { ...panelSnapshotFixture.sessions[0], sessionRef: 'mac:one', title: 'One', episodeId: 'ep-1', triageRevision: 1, ...overrides };
}

function TriageHarness({ port, snapshot }: { port: SessionTriagePort; snapshot: PanelSnapshot }) {
  const triage = useSessionTriage(port, snapshot.sessions);
  const shown = triage.apply(snapshot).sessions[0];
  return (
    <div>
      <span data-testid="triage-state">{`${shown.episodeId}|${shown.settledAtMs ?? 'open'}|${shown.snoozeUntilMs ?? 'awake'}`}</span>
      <span data-testid="triage-pending">{[...triage.pending].join(',')}</span>
      <button type="button" onClick={() => void triage.mark(snapshot.sessions[0], 'done')}>done</button>
      <button type="button" onClick={() => void triage.mark(snapshot.sessions[0], 'snooze1h')}>snooze</button>
    </div>
  );
}

/** Drains pending promise continuations; no clock is involved. */
async function flushMicrotasks() {
  for (let turn = 0; turn < 20; turn += 1) await Promise.resolve();
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

describe('session triage round trip', () => {
  function portWith(send: SessionTriagePort['send'], extra: Partial<SessionTriagePort> = {}): SessionTriagePort {
    let id = 0;
    return { send, newRequestId: () => `req-${++id}`, now: () => new Date(TRIAGE_NOW), ...extra };
  }
  const snapshotWith = (session: FleetSession): PanelSnapshot => ({ ...panelSnapshotFixture, sessions: [session] });
  const state = () => screen.getByTestId('triage-state').textContent;

  it('marks done optimistically, offers Undo, and a stale Undo keeps the newer episode', async () => {
    const undoReply = deferred<AgentControlSendResult>();
    const send = vi
      .fn<SessionTriagePort['send']>()
      .mockResolvedValueOnce({
        ok: true,
        undo: {
          kind: 'sessionTriage',
          payload: { sessionId: 'one', expectedEpisode: 'ep-1', expectedRevision: 2, previousSettledAtMs: null, previousSnoozeUntilMs: null },
        },
      })
      .mockReturnValueOnce(undoReply.promise);
    const port = portWith(send);
    const { rerender } = render(<TriageHarness port={port} snapshot={snapshotWith(triageSession())} />);

    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'done' }));
      await flushMicrotasks();
    });
    expect(state()).toBe(`ep-1|${TRIAGE_NOW}|awake`);
    expect(send.mock.calls[0][0].body).toEqual({ requestId: 'req-1', sessionId: 'one', state: 'done', expectedEpisode: 'ep-1', expectedRevision: 1 });
    expect(toastMock).toHaveBeenCalledWith('Mark session done: One', { action: { label: 'Undo', onClick: expect.any(Function) } });

    rerender(<TriageHarness port={port} snapshot={snapshotWith(triageSession({ triageRevision: 2, settledAtMs: TRIAGE_NOW }))} />);
    const [, toastOptions] = toastMock.mock.calls[0] as [string, { action: { onClick: () => void } }];
    act(() => toastOptions.action.onClick());
    expect(state()).toBe('ep-1|open|awake');
    expect(send.mock.calls[1][0].body).toEqual({ requestId: 'req-2', sessionId: 'one', state: 'open', expectedEpisode: 'ep-1', expectedRevision: 2 });

    // A new episode arrived (snoozed on another device) before the Undo was answered.
    rerender(<TriageHarness port={port} snapshot={snapshotWith(triageSession({ episodeId: 'ep-2', triageRevision: 3, snoozeUntilMs: TRIAGE_NOW + 5 }))} />);
    await act(async () => {
      undoReply.resolve({ ok: false, code: 'REQUEST_CONFLICT', message: 'episode moved' });
      await flushMicrotasks();
    });
    expect(state()).toBe(`ep-2|open|${TRIAGE_NOW + 5}`);
    expect(toastMock.info).toHaveBeenCalledWith(TRIAGE_CONFLICT_NOTICE);
    expect(toastMock.error).not.toHaveBeenCalled();
  });

  it('rolls an optimistic snooze back on mutation.failed', async () => {
    const events: { failed?: (event: MutationFailedEvent) => void } = {};
    const unsubscribe = vi.fn();
    const port = portWith(vi.fn<SessionTriagePort['send']>().mockResolvedValue({ ok: true }), {
      subscribeMutationFailed: (handler) => {
        events.failed = handler;
        return unsubscribe;
      },
    });
    const { unmount } = render(<TriageHarness port={port} snapshot={snapshotWith(triageSession())} />);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'snooze' }));
      await flushMicrotasks();
    });
    expect(state()).toBe(`ep-1|open|${TRIAGE_NOW + 3_600_000}`);
    expect(toastMock).toHaveBeenCalledWith('Snooze session 1 h: One');

    act(() => events.failed!({ type: 'mutation.failed', requestId: 'req-1', kind: 'triage', code: 'SESSION_EXITED', message: 'gone' }));
    expect(state()).toBe('ep-1|open|awake');
    expect(toastMock.error).toHaveBeenCalledTimes(1);
    unmount();
    expect(unsubscribe).toHaveBeenCalled();
  });

  it('clears a confirmed mark made without a revision so another device can reopen the row', async () => {
    const reply = deferred<AgentControlSendResult>();
    const port = portWith(vi.fn<SessionTriagePort['send']>().mockReturnValueOnce(reply.promise));
    const unrevised = triageSession({ triageRevision: undefined });
    const { rerender } = render(<TriageHarness port={port} snapshot={snapshotWith(unrevised)} />);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'done' }));
      await flushMicrotasks();
    });
    expect(state()).toBe(`ep-1|${TRIAGE_NOW}|awake`);
    expect(screen.getByTestId('triage-pending')).toHaveTextContent('mac:one');

    await act(async () => {
      reply.resolve({ ok: true });
      await flushMicrotasks();
    });
    expect(screen.getByTestId('triage-pending')).toBeEmptyDOMElement();
    rerender(<TriageHarness port={port} snapshot={snapshotWith({ ...unrevised, settledAtMs: TRIAGE_NOW })} />);
    expect(state()).toBe(`ep-1|${TRIAGE_NOW}|awake`);
    // Reopened on another device: the daemon's open row shows, not the old mark.
    rerender(<TriageHarness port={port} snapshot={snapshotWith(unrevised)} />);
    expect(state()).toBe('ep-1|open|awake');
  });

  it('yields a mark made without a revision once the daemon reports one', async () => {
    const port = portWith(vi.fn<SessionTriagePort['send']>().mockReturnValueOnce(new Promise<AgentControlSendResult>(() => {})));
    const unrevised = triageSession({ triageRevision: undefined });
    const { rerender } = render(<TriageHarness port={port} snapshot={snapshotWith(unrevised)} />);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'snooze' }));
      await flushMicrotasks();
    });
    expect(state()).toBe(`ep-1|open|${TRIAGE_NOW + 3_600_000}`);
    rerender(<TriageHarness port={port} snapshot={snapshotWith(triageSession({ triageRevision: 1 }))} />);
    expect(state()).toBe('ep-1|open|awake');
  });
});

function WakeHarness({ sessions, now, onWake }: { sessions: Pick<FleetSession, 'snoozeUntilMs'>[]; now: number; onWake: () => void }) {
  return <span data-testid="judged-now">{useSnoozeWake(sessions, now, onWake)}</span>;
}

describe('snooze wake', () => {
  it('arms one timer for the earliest snooze end and re-judges when it fires', () => {
    vi.useFakeTimers();
    vi.setSystemTime(TRIAGE_NOW);
    const onWake = vi.fn();
    render(<WakeHarness sessions={[{ snoozeUntilMs: TRIAGE_NOW + 5_000 }, { snoozeUntilMs: TRIAGE_NOW + 1_000 }, {}]} now={TRIAGE_NOW} onWake={onWake} />);
    expect(vi.getTimerCount()).toBe(1);
    act(() => vi.advanceTimersByTime(999));
    expect(onWake).not.toHaveBeenCalled();
    act(() => vi.advanceTimersByTime(1));
    expect(onWake).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId('judged-now')).toHaveTextContent(String(TRIAGE_NOW + 1_000));
    expect(vi.getTimerCount()).toBe(1);
  });

  it('re-arms a snooze further out than setTimeout can reach instead of waking early', () => {
    vi.useFakeTimers();
    vi.setSystemTime(TRIAGE_NOW);
    const maxTimeout = 2_147_483_647;
    const wakeAt = TRIAGE_NOW + maxTimeout + 60_000;
    const onWake = vi.fn();
    render(<WakeHarness sessions={[{ snoozeUntilMs: wakeAt }]} now={TRIAGE_NOW} onWake={onWake} />);
    expect(vi.getTimerCount()).toBe(1);
    act(() => vi.advanceTimersByTime(maxTimeout));
    expect(onWake).not.toHaveBeenCalled();
    expect(vi.getTimerCount()).toBe(1);
    act(() => vi.advanceTimersByTime(60_000));
    expect(onWake).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId('judged-now')).toHaveTextContent(String(wakeAt));
  });
});
