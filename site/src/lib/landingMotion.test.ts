import { afterEach, beforeAll, describe, expect, test } from 'bun:test';
import { getLocale } from './locale';

// The landing page's moving scenes start by themselves, so each needs a control that holds.
type JSDOMConstructor = typeof import('../../../ui/node_modules/jsdom/lib/api.js').JSDOM;

const locale = getLocale('en', '/');

let JSDOM: JSDOMConstructor;
let react: typeof import('react');
let reactDomClient: typeof import('react-dom/client');
let filmModule: typeof import('../components/landing/ProductFilm');
let cleanup: (() => Promise<void>) | null = null;

beforeAll(async () => {
  const [jsdomModule, reactModule, clientModule, film] = await Promise.all([
    import('../../../ui/node_modules/jsdom/lib/api.js'),
    import('react'),
    import('react-dom/client'),
    import('../components/landing/ProductFilm'),
  ]);
  JSDOM = jsdomModule.JSDOM;
  react = reactModule;
  reactDomClient = clientModule;
  filmModule = film;
}, 180_000);

afterEach(async () => {
  await cleanup?.();
  cleanup = null;
});

async function mount(element: () => import('react').ReactElement, { reducedMotion = false } = {}) {
  const dom = new JSDOM('<!doctype html><html><body><div id="island"></div></body></html>', {
    url: 'https://ferryx.dev/',
    pretendToBeVisual: true,
  });
  const win = dom.window;
  Object.defineProperty(win, 'matchMedia', {
    configurable: true,
    value: (query: string) => ({ matches: reducedMotion && query === '(prefers-reduced-motion: reduce)', media: query }),
  });

  // jsdom plays no media: keep the state a real element would report and fire its events.
  let paused = true;
  const media = win.HTMLMediaElement.prototype;
  Object.defineProperty(media, 'paused', { configurable: true, get: () => paused });
  media.play = async function (this: HTMLMediaElement) {
    paused = false;
    this.dispatchEvent(new win.Event('play'));
  };
  media.pause = function (this: HTMLMediaElement) {
    if (paused) return;
    paused = true;
    this.dispatchEvent(new win.Event('pause'));
  };

  let notify: ((entries: { isIntersecting: boolean }[]) => void) | undefined;
  Object.defineProperty(win, 'IntersectionObserver', {
    configurable: true,
    value: class {
      constructor(callback: typeof notify) {
        notify = callback;
      }
      observe() {}
      disconnect() {}
    },
  });

  const globals = globalThis as unknown as Record<string, unknown>;
  const saved = new Map<string, unknown>();
  for (const key of ['window', 'document', 'navigator', 'HTMLElement', 'Node', 'Event', 'IntersectionObserver']) {
    saved.set(key, globals[key]);
    globals[key] = (win as unknown as Record<string, unknown>)[key];
  }
  globals.IS_REACT_ACT_ENVIRONMENT = true;

  const { act } = react;
  const root = reactDomClient.createRoot(win.document.getElementById('island')!);
  await act(async () => root.render(element()));

  cleanup = async () => {
    await act(async () => root.unmount());
    for (const [key, value] of saved) globals[key] = value;
    delete globals.IS_REACT_ACT_ENVIRONMENT;
    win.close();
  };

  const button = win.document.querySelector('button')!;
  return {
    button,
    isPaused: () => paused,
    scrollIntoView: (visible: boolean) => act(async () => notify?.([{ isIntersecting: visible }])),
    click: () => act(async () => { button.dispatchEvent(new win.MouseEvent('click', { bubbles: true })); }),
  };
}

describe('product film', () => {
  const film = () => react.createElement(filmModule.ProductFilm, { basePath: '/', locale });

  test('stays paused after the visitor pauses it and scrolls away and back', async () => {
    const { isPaused, scrollIntoView, click } = await mount(film);
    await scrollIntoView(true);
    expect(isPaused()).toBe(false);
    await click();
    expect(isPaused()).toBe(true);
    await scrollIntoView(false);
    await scrollIntoView(true);
    expect(isPaused()).toBe(true);
  });

  test('resumes on return when only scrolling stopped it, also after the visitor restarted it', async () => {
    const { isPaused, scrollIntoView, click } = await mount(film);
    await scrollIntoView(true);
    await click();
    await click();
    expect(isPaused()).toBe(false);
    await scrollIntoView(false);
    expect(isPaused()).toBe(true);
    await scrollIntoView(true);
    expect(isPaused()).toBe(false);
  });
});
