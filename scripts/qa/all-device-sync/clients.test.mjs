import { describe, expect, test } from 'bun:test';

import { Desktop, Phone, takeOvers } from './clients.mjs';

const ELEMENT = 'element-6066-11e4-a52e-4f735466cecf';
const WORKTREE = { workspaceId: 'machine-a', slug: 'main', path: '/repo' };

function fakePhone(initial = {}) {
  const state = {
    screen: 'home',
    sheetOpen: false,
    toastBlocking: false,
    backResting: true,
    onWorktreesRead: null,
    onBackClick: null,
    escapes: 0,
    toastClears: 0,
    backClicks: 0,
    restChecks: 0,
    ...initial,
  };

  const call = async (method, route, body) => {
    if (method === 'POST' && route === '/execute/sync') {
      const { script, args = [] } = body;
      if (script === 'return document.querySelectorAll(arguments[0]).length') {
        const [selector] = args;
        if (selector === '[data-testid="mobile-session-switcher-sheet"]') return state.sheetOpen ? 1 : 0;
        if (selector === '[data-testid="mobile-session-back"]') return state.screen === 'session' ? 1 : 0;
        return 0;
      }
      if (script.includes('getClientRects')) {
        const [selector] = args;
        if (selector === '[data-testid="mobile-session-back"]') {
          return state.screen === 'session' ? { [ELEMENT]: 'back-btn' } : null;
        }
        if (selector === '[data-testid="toast-clear-all"]') {
          return state.toastBlocking ? { [ELEMENT]: 'toast-clear' } : null;
        }
        return null;
      }
      if (script.includes('scrollIntoView')) {
        state.restChecks += 1;
        const resting = state.backResting;
        if (!resting) state.backResting = true;
        return resting;
      }
      if (script.includes('remote-sidebar-row')) {
        const rows = state.screen === 'home' ? [WORKTREE] : [];
        state.onWorktreesRead?.(state);
        return rows;
      }
      throw new Error(`unexpected execute/sync script: ${script}`);
    }
    if (method === 'POST' && route === '/actions') {
      state.escapes += 1;
      state.sheetOpen = false;
      return null;
    }
    if (method === 'POST' && route === '/element/toast-clear/click') {
      state.toastClears += 1;
      state.toastBlocking = false;
      return null;
    }
    if (method === 'POST' && route === '/element/back-btn/click') {
      if (state.toastBlocking) throw new Error('phone-2 POST /element/back-btn/click: element click intercepted');
      state.backClicks += 1;
      if (state.onBackClick) {
        state.onBackClick(state);
      } else {
        state.screen = 'home';
      }
      return null;
    }
    throw new Error(`unexpected WebDriver call: ${method} ${route}`);
  };

  return { phone: new Phone('phone-2', 'session-1', call, '/tmp'), state };
}

describe('Phone.home', () => {
  test('presses Back when the session screen opens after the first poll', async () => {
    const { phone, state } = fakePhone({
      screen: 'loading',
      onWorktreesRead: (s) => {
        if (s.screen === 'loading') s.screen = 'session';
      },
    });

    await phone.home(2_000);

    expect(state.backClicks).toBe(1);
    expect(state.screen).toBe('home');
  });

  test('closes an open Sessions sheet, clears an intercepting toast, and presses Back', async () => {
    const { phone, state } = fakePhone({
      screen: 'session',
      sheetOpen: true,
      toastBlocking: true,
    });

    await phone.home(2_000);

    expect(state.escapes).toBe(1);
    expect(state.toastClears).toBe(1);
    expect(state.backClicks).toBe(1);
    expect(state.screen).toBe('home');
  });

  test('waits for the Back button to rest before clicking it', async () => {
    const { phone, state } = fakePhone({
      screen: 'session',
      backResting: false,
    });

    await phone.home(2_000);

    expect(state.restChecks).toBe(2);
    expect(state.backClicks).toBe(1);
    expect(state.screen).toBe('home');
  });

  test('fails at the deadline when the session screen never leaves', async () => {
    const { phone, state } = fakePhone({
      screen: 'session',
      onBackClick: () => {},
    });

    await expect(phone.home(120)).rejects.toThrow('deadline 120ms: phone-2: home');
    expect(state.backClicks).toBeGreaterThanOrEqual(1);
    expect(state.screen).toBe('session');
  });
});

describe('Desktop.dragTab', () => {
  test('presses on the tab, moves past the drag threshold and lets go on the target', async () => {
    const calls = [];
    const desktop = new Desktop('desktop-a', 'session-1', async (method, route, body) => {
      calls.push({ route, body });
      return route === '/execute/sync' ? { from: { x: 10, y: 5 }, to: { x: 200, y: 90 } } : null;
    }, '/tmp');

    await desktop.dragTab('t1', '[data-testid="pane-leaf"]', 0.93);

    expect(calls[0].body.args).toEqual(['[role="tab"][data-tab-dnd-id="t1"]', '[data-testid="pane-leaf"]', 0.93]);
    const [{ actions }] = calls[1].body.actions;
    expect(actions.map(({ type, x, y }) => (type === 'pointerMove' ? [x, y] : type))).toEqual([[10, 5], 'pointerDown', [34, 5], [200, 90], [201, 90], 'pointerUp']);
    expect(desktop.tappedAt).toBeGreaterThan(0);
  });
});

describe('takeOvers', () => {
  test('presses once for each refusal, not again while the same card stands', async () => {
    const cards = [false, true, true, false, true, false];
    let shown = false;
    const again = [];
    const taking = takeOvers({ offersTakeOver: async () => shown, takeOver: async () => shown }, 'leaf', (count) => again.push(count));
    for (const card of cards) {
      shown = card;
      await taking.react();
    }
    expect(taking.presses.length).toBe(2);
    expect(again).toEqual([0, 1]);
  });
});
