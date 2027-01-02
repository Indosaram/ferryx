import { describe, expect, test } from 'bun:test';

import {
  assertOwnDirectory,
  desktopDifferences,
  documentTabs,
  lastPromptLine,
  lostWork,
  phoneDifferences,
  promptLineDifference,
  sessionsWithSeveralLeaves,
} from './compare.mjs';

const leaf = (leafId, backendSessionId, extra = {}) => ({ type: 'leaf', leafId, backendSessionId, ...extra });
const layout = {
  tabs: [
    { id: 't1', kind: 'terminal', label: 'Terminal', customLabel: 'build', paneTree: { type: 'split', first: leaf('l1', 's1'), second: leaf('l2', 's2') } },
    { id: 't2', kind: 'browser', label: 'Docs', paneTree: leaf('l3', '', { url: 'http://127.0.0.1/' }) },
    { id: 't3', kind: 'terminal', label: 'main (2)', paneTree: leaf('l4', 's3') },
  ],
};
const expected = documentTabs(layout);
const desktop = [{ id: 't1', label: 'build' }, { id: 't2', label: 'Docs' }, { id: 't3', label: 'main' }];
const phone = [{ sessionId: 's1', label: 'build' }, { sessionId: 's2', label: 'build (2)' }, { sessionId: 's3', label: 'main (3)' }];

describe('comparison with the owner document', () => {
  test('equal lists have no differences', () => {
    expect(desktopDifferences(expected, desktop)).toEqual([]);
    expect(phoneDifferences(expected, phone)).toEqual([]);
  });
  test.each([
    ['a missing tab', desktop.slice(1)],
    ['an extra tab', [...desktop, { id: 't4', label: 'x' }]],
    ['another order', desktop.toReversed()],
    ['an old name', [{ id: 't1', label: 'Terminal' }, ...desktop.slice(1)]],
    ['a title of its own', [...desktop.slice(0, 2), { id: 't3', label: 'bash · project' }]],
    ['an empty strip', []],
  ])('a desktop with %s differs', (_, shown) => {
    expect(desktopDifferences(expected, shown)).toHaveLength(1);
  });
  test.each([
    ['a missing pane', phone.slice(1)],
    ['an extra session', [...phone, { sessionId: 's9', label: 'x' }]],
    ['another order', phone.toReversed()],
    ['an old name', [phone[0], { sessionId: 's2', label: 'Terminal' }, phone[2]]],
    ['a title of its own', [...phone.slice(0, 2), { sessionId: 's3', label: 'bash · project' }]],
    ['a second pane without its number', [phone[0], { sessionId: 's2', label: 'build' }, phone[2]]],
    ['a wrong number', [phone[0], { sessionId: 's2', label: 'build (3)' }, phone[2]]],
  ])('a phone with %s differs', (_, shown) => {
    expect(phoneDifferences(expected, shown)).toHaveLength(1);
  });
  test('a tab or session that is gone is lost unless the run closed it', () => {
    const seen = { tab: new Set(), session: new Set() };
    const running = ['s1', 's2', 's3'];
    expect(lostWork(seen, new Set(), [layout], running)).toEqual([]);
    expect(lostWork(seen, new Set(), [layout], ['s1', 's3'])).toEqual(['session s2 does not run any more']);
    const without = [{ tabs: layout.tabs.slice(0, 2) }];
    expect(lostWork(seen, new Set(), without, running)).toEqual(['tab t3 is in no document any more', 'session s3 is in no document any more']);
    expect(lostWork(seen, new Set(['t3', 's3']), without, running)).toEqual([]);
  });
  test('a session in two leaves is named', () => {
    expect(sessionsWithSeveralLeaves([layout])).toEqual([]);
    expect(sessionsWithSeveralLeaves([layout, { tabs: [{ id: 't4', kind: 'terminal', label: '', paneTree: leaf('l9', 's2') }] }])).toEqual(['s2']);
  });
});

describe('directories of the run', () => {
  const options = { platform: 'linux', home: '/home/qa', uid: 1000, xdgDataHome: null };
  test.each([
    '/tmp/ferryx-1000', '/tmp/ferryx-1000/qa', '/tmp/ferryx-1000-dev/a', '/tmp', '/home/qa',
    '/home/qa/.ferryx/run', '/home/qa/.local/share/ferryx/run', '/home/qa/.local/share',
  ])('%s is refused', (directory) => {
    expect(() => assertOwnDirectory('runtime', directory, options)).toThrow('collides');
  });
  test.each(['/tmp/ads', '/home/qa/.cache/all-device-sync', '/tmp/ferryx-10001'])('%s is accepted', (directory) => {
    expect(assertOwnDirectory('runtime', directory, options)).toBe(directory);
  });
});

describe('last prompt line comparison', () => {
  const prompt = 'root@host:~/project/.ferryx-worktrees/project/fifth#';
  test('extracts the last non-empty line ignoring trailing spaces and blank rows', () => {
    expect(lastPromptLine(`shown-1-everywhere\n\n\n${prompt}   \n\n`)).toBe(prompt);
    expect(lastPromptLine('\n  \n')).toBe('');
  });
  test('accepts matching last prompt lines across desktop A and paired desktop B', () => {
    const owner = `shown-1-everywhere\n\n${prompt} \n`;
    const paired = `shown-1-everywhere\n\n${prompt}   \n\n`;
    expect(promptLineDifference(owner, paired)).toBeNull();
  });
  test('reports a doubled prompt line on paired desktop B', () => {
    const owner = `shown-1-everywhere\n\n${prompt} `;
    const doubled = `shown-1-everywhere\n\nroot@host:~/project/.ferryx-worktrees/project/f${prompt} `;
    expect(promptLineDifference(owner, doubled)).toContain(prompt);
    expect(promptLineDifference(owner, doubled)).toContain(`f${prompt}`);
  });
});
