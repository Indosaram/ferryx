import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { JSDOM } from 'jsdom';
import { describe, expect, it } from 'vitest';

// Executes the real element picker (crates/ferryx-browser/src/browser/bridge/picker_arm.js) against a jsdom
// page. jsdom marks every dispatched event untrusted, so the picker gets the document through a
// wrapper that hands its listeners each event with `isTrusted` as the test dispatched it.
const PICKER_PATH = resolve(__dirname, '../../../crates/ferryx-browser/src/browser/bridge/picker_arm.js');

type Page = {
  document: Document;
  posts: Array<{ kind: string; token: string }>;
  world: { picker: { armed: boolean; pick: string | null } | null };
  arm: () => void;
  /** Dispatches a mouse event; `timeStamp` is when the OS made it (default: now). */
  dispatch: (target: Element, type: string, trusted?: boolean, timeStamp?: number) => void;
  /** Moves the page clock (`performance.now()`) to `at`. */
  setClock: (at: number) => void;
};

function pickerPage(body: string): Page {
  const dom = new JSDOM(`<!doctype html><html><body>${body}</body></html>`, { url: 'http://127.0.0.1:18777/a' });
  const { window } = dom;
  const posts: Page['posts'] = [];
  const world: Page['world'] & { post: (message: { kind: string; token: string }) => boolean } = {
    picker: null,
    post: (message) => {
      posts.push(message);
      return true;
    },
  };
  let trusted = true;
  let clock = 1000;
  let timeStamp = clock;
  const wrapped = new Map<EventListener, EventListener>();
  const asDispatched = (event: Event): Event => new Proxy(event, {
    get: (target, key) => {
      if (key === 'isTrusted') return trusted;
      if (key === 'timeStamp') return timeStamp;
      const value = Reflect.get(target, key);
      return typeof value === 'function' ? value.bind(target) : value;
    },
  });
  const document = {
    addEventListener: (type: string, listener: EventListener, capture: boolean) => {
      const forward: EventListener = (event) => listener(asDispatched(event));
      wrapped.set(listener, forward);
      window.document.addEventListener(type, forward, capture);
    },
    removeEventListener: (type: string, listener: EventListener, capture: boolean) => {
      const forward = wrapped.get(listener);
      if (forward) window.document.removeEventListener(type, forward, capture);
    },
  };
  const source = readFileSync(PICKER_PATH, 'utf8').replace('__FERRYX_PICK_TOKEN__', JSON.stringify('tok-1'));
  return {
    document: window.document,
    posts,
    world,
    arm: () => {
      new Function('globalThis', 'document', 'getComputedStyle', 'devicePixelRatio', 'performance', `return ${source}`)(
        { __ferryxWorld: world },
        document,
        window.getComputedStyle.bind(window),
        2,
        { now: () => clock },
      );
    },
    dispatch: (target, type, isTrusted = true, at = clock) => {
      trusted = isTrusted;
      timeStamp = at;
      target.dispatchEvent(new window.MouseEvent(type, { bubbles: true, cancelable: true, button: 0 }));
    },
    setClock: (at) => {
      clock = at;
    },
  };
}

describe('element picker', () => {
  it('ignores the click whose press began before it was armed (F3: an immediate html# pick)', () => {
    const page = pickerPage('<button id="bump">Bump</button>');
    const root = page.document.documentElement;
    page.dispatch(root, 'mousedown');

    page.arm();
    page.dispatch(root, 'mouseup');
    page.dispatch(root, 'click');

    expect(page.posts).toEqual([]);
    expect(page.world.picker).toMatchObject({ armed: true, pick: null });

    const bump = page.document.getElementById('bump')!;
    page.dispatch(bump, 'mousedown');
    page.dispatch(bump, 'mouseup');
    page.dispatch(bump, 'click');

    expect(page.posts).toEqual([{ v: 1, kind: 'pickReady', token: 'tok-1' }]);
    expect(page.world.picker?.armed).toBe(false);
    expect(JSON.parse(page.world.picker!.pick!).outerHTML).toBe('<button id="bump">Bump</button>');
  });

  it('ignores a press made before arming that the page receives only after it (F3 r2: html# on a dual-hosted tab)', () => {
    const page = pickerPage('<button id="bump">Bump</button>');
    const root = page.document.documentElement;
    page.setClock(5000);
    page.arm();

    page.dispatch(root, 'mousedown', true, 4200);
    page.dispatch(root, 'mouseup', true, 4300);
    page.dispatch(root, 'click', true, 4300);

    expect(page.posts).toEqual([]);
    expect(page.world.picker).toMatchObject({ armed: true, pick: null });

    page.setClock(5100);
    const bump = page.document.getElementById('bump')!;
    page.dispatch(bump, 'mousedown');
    page.dispatch(bump, 'mouseup');
    page.dispatch(bump, 'click');

    expect(page.posts).toEqual([{ v: 1, kind: 'pickReady', token: 'tok-1' }]);
    expect(JSON.parse(page.world.picker!.pick!).outerHTML).toBe('<button id="bump">Bump</button>');
  });

  it('picks nothing on a click with no press at all, nor on an untrusted press', () => {
    const page = pickerPage('<p id="text">text</p>');
    const text = page.document.getElementById('text')!;
    page.arm();

    page.dispatch(text, 'click');
    page.dispatch(text, 'mousedown', false);
    page.dispatch(text, 'click');

    expect(page.posts).toEqual([]);
    expect(page.world.picker?.armed).toBe(true);
  });

  it('outlines the element under a trusted hover and restores it when the pointer leaves', () => {
    const page = pickerPage('<p id="text" style="outline: 1px dotted red">text</p>');
    const text = page.document.getElementById('text') as HTMLElement;
    page.arm();

    page.dispatch(text, 'mouseover', false);
    expect(text.style.outline).toBe('1px dotted red');
    page.dispatch(text, 'mouseover');
    expect(text.style.outline).toBe('2px solid #4c8dff');
    page.dispatch(text, 'mouseout');
    expect(text.style.outline).toBe('1px dotted red');
  });
});
