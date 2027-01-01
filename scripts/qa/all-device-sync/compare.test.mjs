import { describe, expect, test } from 'bun:test';

import {
  assertOwnDirectory,
  desktopDifferences,
  documentTabs,
  phoneDifferences,
  sessionsWithSeveralLeaves,
} from './compare.mjs';

const leaf = (leafId, backendSessionId, extra = {}) => ({ type: 'leaf', leafId, backendSessionId, ...extra });
const layout = {
  tabs: [
    { id: 't1', kind: 'terminal', label: 'Terminal', customLabel: 'build', paneTree: { type: 'split', first: leaf('l1', 's1'), second: leaf('l2', 's2') } },
    { id: 't2', kind: 'browser', label: 'Docs', paneTree: leaf('l3', '', { url: 'http://127.0.0.1/' }) },
  ],
};
const expected = documentTabs(layout);
const desktop = [{ id: 't1', label: 'build' }, { id: 't2', label: 'Docs' }];
const phone = [{ sessionId: 's1', label: 'build' }, { sessionId: 's2', label: 'build (2)' }];

describe('comparison with the owner document', () => {
  test('equal lists have no differences', () => {
    expect(desktopDifferences(expected, desktop)).toEqual([]);
    expect(phoneDifferences(expected, phone)).toEqual([]);
  });
  test.each([
    ['a missing tab', desktop.slice(1)],
    ['an extra tab', [...desktop, { id: 't3', label: 'x' }]],
    ['another order', desktop.toReversed()],
    ['an old name', [{ id: 't1', label: 'Terminal' }, desktop[1]]],
    ['an empty strip', []],
  ])('a desktop with %s differs', (_, shown) => {
    expect(desktopDifferences(expected, shown)).toHaveLength(1);
  });
  test.each([
    ['a missing pane', phone.slice(1)],
    ['an extra session', [...phone, { sessionId: 's9', label: 'x' }]],
    ['another order', phone.toReversed()],
    ['an old name', [phone[0], { sessionId: 's2', label: 'Terminal' }]],
    ['a second pane without its number', [phone[0], { sessionId: 's2', label: 'build' }]],
    ['a wrong number', [phone[0], { sessionId: 's2', label: 'build (3)' }]],
  ])('a phone with %s differs', (_, shown) => {
    expect(phoneDifferences(expected, shown)).toHaveLength(1);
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
