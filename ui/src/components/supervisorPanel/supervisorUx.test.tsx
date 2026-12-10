import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { readFileSync } from 'node:fs';
import { afterEach, describe, expect, it, vi } from 'vitest';

import type { PanelActionResult } from '../../lib/supervisorPanel/actions';
import type { StandingRule } from '../../lib/supervisorPanel/contract';
import { panelSnapshotFixture } from '../../lib/supervisorPanel/fixtures';
import { buildPanelView, needsYouCount } from '../../lib/supervisorPanel/model';
import { elapsedLabel, elapsedSince } from '../../lib/supervisorPanel/timeFormat';
import { supervisorSummary } from './copy';
import { SetupCard } from './SetupCard';
import { StatusGlyph } from './StatusGlyph';
import { SupervisorMark } from './StatusLine';
import { SupervisorRulesList } from './SupervisorRulesList';

afterEach(cleanup);

const NOW = Date.UTC(2026, 10, 2, 14, 17, 0);
const scope = { repo: null, hostId: null, agent: null };

function rule(id: number, kind: StandingRule['kind'], params: StandingRule['params']): StandingRule {
  return { id, scope, kind, params, createdFromMessageId: null, createdAtMs: id } as StandingRule;
}

describe('one "needs you" number', () => {
  it('counts decision cards plus waiting sessions no card covers, and every summary says the same', () => {
    const view = buildPanelView(panelSnapshotFixture, { nowMs: NOW });
    expect(needsYouCount(view)).toBe(view.decisions.length + view.waitingCount);
    const withoutCards = buildPanelView({ ...panelSnapshotFixture, decisions: [] }, { nowMs: NOW });
    expect(needsYouCount(withoutCards)).toBe(withoutCards.waitingCount);
    expect(supervisorSummary(view, 5)).toBe(`${needsYouCount(view)} need you · watching 5 sessions`);
    expect(supervisorSummary({ ...view, decisions: view.decisions.slice(0, 1), waitingCount: 0 }, 1)).toBe('1 needs you · watching 1 session');
    expect(supervisorSummary({ ...view, paused: true }, 5)).toBe('Paused · watching 5 sessions');
    expect(supervisorSummary(null, 0)).toBe('Loading supervisor…');
  });
});

describe('times', () => {
  it('says how long in one shape everywhere', () => {
    expect(elapsedLabel(30_000)).toBe('1 min');
    expect(elapsedLabel(23 * 60_000)).toBe('23 min');
    expect(elapsedLabel(3 * 60 * 60_000)).toBe('3 h');
    expect(elapsedSince(null, NOW)).toBeNull();
    expect(elapsedSince(NOW - 5 * 60_000, NOW)).toBe('5 min');
  });
});

describe('SupervisorRulesList', () => {
  const rules = [
    rule(1, 'upstreamRetry', { backoffSecs: [60, 120, 300, 600], thenEverySecs: 600 }),
    rule(2, 'stallRestart', { thresholdSecs: 900, maxRestarts: 1 }),
  ];

  it('moves a switch at once and puts it back with the reason when the change is refused', async () => {
    let finish!: (result: PanelActionResult) => void;
    const onChangeRule = vi.fn(() => new Promise<PanelActionResult>((resolve) => { finish = resolve; }));
    render(<SupervisorRulesList rules={rules} onChangeRule={onChangeRule} />);
    const toggle = screen.getByRole('switch', { name: 'Resume after usage limits' });
    expect(toggle).toHaveAttribute('aria-checked', 'false');
    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute('aria-checked', 'true');
    await act(async () => finish({ ok: false, stale: false, message: 'Hub is offline' }));
    expect(toggle).toHaveAttribute('aria-checked', 'false');
    expect(screen.getByRole('alert')).toHaveTextContent('Hub is offline');
  });

  it("turns a silent-session restart back on with the owner's own threshold, not five minutes", async () => {
    const onChangeRule = vi.fn(async () => ({ ok: true }) as const);
    const off = [rules[0], rule(3, 'stallRestart', { thresholdSecs: 900, enabled: false })];
    render(<SupervisorRulesList rules={off} onChangeRule={onChangeRule} />);
    await act(async () => fireEvent.click(screen.getByRole('switch', { name: 'Restart silent sessions' })));
    expect(onChangeRule).toHaveBeenCalledWith('Enable restarting silent sessions after 15 min');
  });

  it('changes a rule value in place', async () => {
    const onChangeRule = vi.fn(async () => ({ ok: true }) as const);
    render(<SupervisorRulesList rules={rules} onChangeRule={onChangeRule} touch />);
    fireEvent.click(screen.getByRole('button', { name: 'Change: Restart silent sessions, After 15 min with no output' }));
    const input = screen.getByRole('spinbutton', { name: 'Restart after (minutes)' });
    expect(input).toHaveValue(15);
    fireEvent.change(input, { target: { value: '' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    expect(screen.getByRole('alert')).toHaveTextContent('from 1 to 1440');
    expect(onChangeRule).not.toHaveBeenCalled();
    fireEvent.change(input, { target: { value: '20' } });
    await act(async () => fireEvent.click(screen.getByRole('button', { name: 'Save' })));
    expect(onChangeRule).toHaveBeenCalledWith('Restart silent sessions after 20 min with no output');
    expect(screen.queryByRole('spinbutton')).toBeNull();
  });

  it('offers the same groups and your own rules on the desktop as on the phone', () => {
    render(<SupervisorRulesList rules={rules} onChangeRule={vi.fn()} />);
    for (const name of ['When something goes wrong', 'Always ask me', 'Your own rules']) {
      expect(screen.getByRole('region', { name })).toBeInTheDocument();
    }
    expect(within(screen.getByRole('region', { name: 'Your own rules' })).getByRole('button', { name: 'Add a rule in your own words' })).toBeInTheDocument();
  });

  it('colours its switches with theme tokens, never fixed hex values', () => {
    const source = readFileSync('src/components/supervisorPanel/SupervisorRulesList.tsx', 'utf8');
    expect(source).not.toMatch(/#[0-9a-fA-F]{3,6}\b/);
    expect(source).toContain('bg-status-success');
  });
});

describe('the supervisor mark, glyphs and setup', () => {
  it('draws the same robot mark the phone tab uses', () => {
    const { container } = render(<SupervisorMark />);
    expect(container.querySelector('svg.lucide-bot')).not.toBeNull();
    expect(container.textContent).toBe('');
  });

  it('turns the working glyph slowly, and only when motion is welcome', () => {
    const { container } = render(<StatusGlyph state="working" />);
    expect(container.querySelector('circle')?.getAttribute('class')).toContain('motion-safe:animate-[spin_3s_linear_infinite]');
  });

  it('says what the supervisor never does on its own before it is turned on', () => {
    render(<SetupCard computer="this computer" onTurnOn={vi.fn()} />);
    expect(screen.getByTestId('setup-card')).toHaveTextContent('never does anything irreversible on its own');
  });
});
