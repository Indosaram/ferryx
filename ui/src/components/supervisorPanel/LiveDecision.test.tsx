import { act, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { STALE_DECISION_MESSAGE, type PanelActions } from '../../lib/supervisorPanel/actions';
import type { DecisionView } from '../../lib/supervisorPanel/model';
import { LiveDecision } from './LiveDecision';

const approval: DecisionView = {
  sessionRef: 'mac:s1',
  sessionTitle: 'Release notes',
  hostLabel: 'Mac',
  promptId: 'p-1',
  screenRevision: 'r-1',
  question: 'Permission required: bash',
  command: 'Command: $ git push origin main',
  customOptionIndex: 3,
  reason: 'It only reads.',
  options: [
    { index: 0, label: 'Allow once', recommended: true },
    { index: 1, label: 'Allow always', recommended: false },
    { index: 2, label: 'Deny', recommended: false },
    { index: 3, label: 'Deny with feedback', recommended: false },
  ],
  createdAtMs: 1,
};

function actions(overrides: Partial<PanelActions> = {}) {
  return {
    answer: vi.fn(async () => ({ ok: true }) as const),
    reply: vi.fn(async () => ({ ok: true }) as const),
    openSession: vi.fn(),
    ...overrides,
  } as unknown as PanelActions;
}

const target = { sessionRef: 'mac:s1', promptId: 'p-1', screenRevision: 'r-1' };

async function sendQueuedNow() {
  await act(async () => {
    fireEvent.click(screen.getByRole('button', { name: 'Send now' }));
  });
}

describe('LiveDecision', () => {
  afterEach(() => vi.clearAllMocks());

  it('shows what is being approved and answers with the chosen option', async () => {
    const panel = actions();
    render(<LiveDecision decision={approval} actions={panel} />);
    expect(screen.getByTestId('decision-command')).toHaveTextContent('git push origin main');
    expect(screen.queryByRole('button', { name: 'Deny with feedback' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Deny' }));
    await sendQueuedNow();
    expect(panel.answer).toHaveBeenCalledWith(target, 2);
  });

  it('sends typed text as the reply the prompt names, and says when the prompt changed', async () => {
    const panel = actions({ reply: vi.fn(async () => ({ ok: false, stale: true, message: 'conflict' }) as const) });
    render(<LiveDecision decision={approval} actions={panel} />);
    const field = screen.getByRole('textbox', { name: 'Deny with feedback Release notes' });
    fireEvent.change(field, { target: { value: '  use a branch 2  ' } });
    fireEvent.keyDown(field, { key: '2' });
    fireEvent.submit(field.closest('form')!);
    await sendQueuedNow();
    expect(panel.reply).toHaveBeenCalledWith(target, 'use a branch 2');
    expect(panel.answer).not.toHaveBeenCalled();
    expect(screen.getByTestId('decision-card-error')).toHaveTextContent(STALE_DECISION_MESSAGE);
  });

  it('takes a reply of several lines and shows a command of several lines in full', async () => {
    const panel = actions();
    const command = 'Command: $ git fetch\ngit push --force origin main';
    render(<LiveDecision decision={{ ...approval, command }} actions={panel} />);
    expect(screen.getByRole('button', { name: 'Collapse the command' }).textContent).toBe(command);
    const field = screen.getByRole('textbox', { name: 'Deny with feedback Release notes' });
    expect(field.tagName).toBe('TEXTAREA');
    fireEvent.change(field, { target: { value: 'not main\nuse a branch' } });
    fireEvent.keyDown(field, { key: 'Enter', shiftKey: true });
    expect(panel.reply).not.toHaveBeenCalled();
    fireEvent.keyDown(field, { key: 'Enter' });
    await sendQueuedNow();
    expect(panel.reply).toHaveBeenCalledWith(target, 'not main\nuse a branch');
  });

  it('offers no reply field where the surface cannot send text', () => {
    render(<LiveDecision decision={approval} actions={actions({ reply: undefined })} />);
    expect(screen.queryByRole('textbox')).toBeNull();
  });
});
