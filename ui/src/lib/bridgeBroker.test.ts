import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { JSDOM } from 'jsdom';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// Executes the real isolated-world broker (src-tauri/src/browser/bridge/broker.js) under
// jsdom. The only rewrite is the inert `const hooks = null;` declaration, pointed at a
// per-test stub controlling the channel and event.isTrusted. Each test runs the broker
// against its own document, window event target and global object, so no state leaks.
// The broker hears intents in the window capture phase; the fake window is not on the
// document's event path, so a test posts an intent at the window directly.
const BROKER_PATH = resolve(__dirname, '../../../src-tauri/src/browser/bridge/broker.js');
const HOOK_DECL = 'const hooks = null;';

type Hooks = {
  channel: () => ((body: string) => void) | null;
  isTrusted: (event: Event) => boolean;
};

let posts: string[];
let channelPresent: boolean;
let trusted: boolean;
let doc: Document;
let fakeWindow: EventTarget & { top?: unknown };
let fakeGlobal: { __ferryxWorld?: unknown };

function loadBroker(): void {
  const source = readFileSync(BROKER_PATH, 'utf8');
  expect(source.split(HOOK_DECL)).toHaveLength(2);
  const instrumented = source.replace(HOOK_DECL, 'const hooks = __hooks;');
  const hooks: Hooks = {
    channel: () => (channelPresent ? (body: string) => posts.push(body) : null),
    isTrusted: () => trusted,
  };
  // eslint-disable-next-line @typescript-eslint/no-implied-eval
  const run = new Function('globalThis', 'window', 'document', '__hooks', instrumented);
  run(fakeGlobal, fakeWindow, doc, hooks);
}

// A document click bubbles on to its window. The per-test document has no window of its
// own, so the finished event is dispatched again on the fake window, which is the bubble
// phase at window where the broker decides.
function clickLink(
  attrs: Record<string, string>,
  pageHandler?: (event: MouseEvent) => void,
  init: { type?: 'click' | 'auxclick'; button?: number; metaKey?: boolean; ctrlKey?: boolean } = {},
): MouseEvent {
  const { type = 'click', ...mouse } = init;
  const anchor = doc.createElement('a');
  for (const [name, value] of Object.entries(attrs)) anchor.setAttribute(name, value);
  anchor.textContent = 'link';
  doc.body.appendChild(anchor);
  if (pageHandler) doc.addEventListener(type, pageHandler as EventListener);
  const event = new MouseEvent(type, { bubbles: true, cancelable: true, ...mouse });
  anchor.dispatchEvent(event);
  fakeWindow.dispatchEvent(event);
  return event;
}

describe('isolated-world broker', () => {
  beforeEach(() => {
    posts = [];
    channelPresent = true;
    trusted = true;
    doc = document.implementation.createHTMLDocument('broker');
    // A top-level document: window.top is the window itself.
    fakeWindow = new EventTarget();
    fakeWindow.top = fakeWindow;
    fakeGlobal = {};
  });

  it('leaves a link click to native navigation when the channel is missing', () => {
    channelPresent = false;
    loadBroker();
    const event = clickLink({ href: 'https://example.com/next' });
    expect(event.defaultPrevented).toBe(false);
    expect(posts).toEqual([]);
  });

  it('leaves a download click to the native download when the channel is missing', () => {
    channelPresent = false;
    loadBroker();
    const event = clickLink({ href: 'https://example.com/file.zip', download: '' });
    expect(event.defaultPrevented).toBe(false);
    expect(posts).toEqual([]);
  });

  it('intercepts a trusted link click and posts exactly one envelope when the channel exists', () => {
    loadBroker();
    const event = clickLink({ href: 'https://example.com/next', target: '_blank' });
    expect(event.defaultPrevented).toBe(true);
    expect(posts).toHaveLength(1);
    expect(JSON.parse(posts[0])).toEqual({
      v: 1,
      kind: 'link',
      url: 'https://example.com/next',
      modifier: false,
      blank: true,
      background: false,
    });
  });

  it('posts a modifier click as modifier:true, blank:false', () => {
    loadBroker();
    const isMac = /Mac|iPhone|iPod|iPad/.test(navigator.platform || '') || /Macintosh/.test(navigator.userAgent || '');
    clickLink({ href: 'https://example.com/next' }, undefined, isMac ? { metaKey: true } : { ctrlKey: true });
    expect(posts.map((body) => JSON.parse(body))).toEqual([
      { v: 1, kind: 'link', url: 'https://example.com/next', modifier: true, blank: false, background: false },
    ]);
  });

  it('posts a middle-click on a link as a background tab and cancels the native default', () => {
    loadBroker();
    const event = clickLink({ href: 'https://example.com/next' }, undefined, { type: 'auxclick', button: 1 });
    expect(event.defaultPrevented).toBe(true);
    expect(posts.map((body) => JSON.parse(body))).toEqual([
      { v: 1, kind: 'link', url: 'https://example.com/next', modifier: true, blank: false, background: true },
    ]);
  });

  it('ignores a right-button auxclick, an untrusted middle-click and one the page cancelled', () => {
    loadBroker();
    const right = clickLink({ href: 'https://example.com/a' }, undefined, { type: 'auxclick', button: 2 });
    expect(right.defaultPrevented).toBe(false);
    trusted = false;
    const untrusted = clickLink({ href: 'https://example.com/c' }, undefined, { type: 'auxclick', button: 1 });
    expect(untrusted.defaultPrevented).toBe(false);
    trusted = true;
    clickLink({ href: 'https://example.com/b' }, (pageEvent) => pageEvent.preventDefault(), { type: 'auxclick', button: 1 });
    expect(posts).toEqual([]);
  });

  it('leaves a middle-click outside any link native', () => {
    loadBroker();
    const event = new MouseEvent('auxclick', { bubbles: true, cancelable: true, button: 1 });
    doc.body.dispatchEvent(event);
    fakeWindow.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(false);
    expect(posts).toEqual([]);
  });

  it('offers a trusted mailto click to the host as an external scheme', () => {
    loadBroker();
    const event = clickLink({ href: 'mailto:a@example.com' });
    expect(event.defaultPrevented).toBe(true);
    expect(posts.map((body) => JSON.parse(body))).toEqual([
      { v: 1, kind: 'externalScheme', url: 'mailto:a@example.com' },
    ]);
  });

  it('never offers drive paths or Windows shell handlers as external schemes', () => {
    loadBroker();
    for (const href of ['c:/Windows/System32/calc.exe', 'C:\\x.exe', 'shell:startup', 'ms-msdt:/id', 'search-ms:query=x', 'search:query=x', 'ms-officecmd:{}', 'edge://settings', 'ms-appinstaller:?source=https://e.com/x.appx', 'microsoft-edge:https://e.com/', 'ms-word:ofe|u|https://e.com/a.docx', 'ms-excel:ofe|u|https://e.com/a.xlsx', 'ms-powerpoint:ofe|u|https://e.com/a.pptx', 'hcp://system/x', 'ms-its:c:/x.chm::/a.htm', 'its:c:/x.chm::/a.htm', 'mk:@MSITStore:c:/x.chm::/a.htm', 'ms-cxh://x', 'ms-cxh-full://x', 'ms-settings:privacy', 'ms-visio:ofe|u|https://e.com/a.vsdx', 'ms-access:ofe|u|https://e.com/a.accdb', 'ms-project:ofe|u|https://e.com/a.mpp', 'ms-publisher:ofe|u|https://e.com/a.pub', 'ms-spd:ofe|u|https://e.com/', 'ms-infopath:ofe|u|https://e.com/a.xsn', 'onenote:https://e.com/a.one']) {
      clickLink({ href });
    }
    expect(posts.map((body) => JSON.parse(body)).filter((body) => body.kind === 'externalScheme')).toEqual([]);
  });

  it('leaves javascript: and data: links native and posts nothing', () => {
    loadBroker();
    for (const href of ['javascript:void(0)', 'data:text/html,x']) {
      const event = clickLink({ href });
      expect(event.defaultPrevented).toBe(false);
    }
    expect(posts).toEqual([]);
  });

  it('never intercepts an untrusted click', () => {
    trusted = false;
    loadBroker();
    const event = clickLink({ href: 'https://example.com/next' });
    expect(event.defaultPrevented).toBe(false);
    expect(posts).toEqual([]);
  });

  // A client-side router checks `!event.defaultPrevented` and then cancels the click
  // itself; the broker must neither cancel first nor ask the host to navigate as well.
  it('lets the page see an uncancelled link click and keep it when the page cancels it', () => {
    loadBroker();
    const seenByPage: boolean[] = [];
    const event = clickLink({ href: 'https://example.com/next' }, (pageEvent) => {
      seenByPage.push(pageEvent.defaultPrevented);
      pageEvent.preventDefault();
    });
    expect(seenByPage).toEqual([false]);
    expect(event.defaultPrevented).toBe(true);
    expect(posts).toEqual([]);
  });

  it('does not post a download the page cancelled', () => {
    loadBroker();
    clickLink({ href: 'https://example.com/file.zip', download: '' }, (pageEvent) => pageEvent.preventDefault());
    expect(posts).toEqual([]);
  });

  it('intercepts a download click the page left alone', () => {
    loadBroker();
    const event = clickLink({ href: 'https://example.com/file.zip', download: '' });
    expect(event.defaultPrevented).toBe(true);
    expect(posts.map((body) => JSON.parse(body))).toEqual([
      { v: 1, kind: 'download', url: 'https://example.com/file.zip' },
    ]);
  });

  it('leaves a same-document fragment link to the native in-page jump', () => {
    loadBroker();
    // The per-test document is about:blank, so the fragment link is written against the
    // page location the broker compares with (an http URL under vitest's jsdom).
    const event = clickLink({ href: `${location.href.split('#')[0]}#section` });
    expect(event.defaultPrevented).toBe(false);
    expect(posts).toEqual([]);
  });

  it('admits one popup per user activation', () => {
    loadBroker();
    fakeWindow.dispatchEvent(new MouseEvent('click'));
    const open = (handle: string) =>
      fakeWindow.dispatchEvent(
        new CustomEvent('ferryx-intent', {
          detail: JSON.stringify({ op: 'open', url: 'https://example.com/' + handle, handle }),
        }),
      );
    open('a');
    open('b');
    expect(posts.map((body) => JSON.parse(body).handle)).toEqual(['a']);
  });

  // One physical mouse click delivers pointerup and then click. A page that opens a popup
  // from each handler must still get only one popup for that one click.
  it('admits one popup for a pointerup and the click that follows it', () => {
    loadBroker();
    const open = (handle: string) =>
      fakeWindow.dispatchEvent(
        new CustomEvent('ferryx-intent', {
          detail: JSON.stringify({ op: 'open', url: 'https://example.com/' + handle, handle }),
        }),
      );
    fakeWindow.dispatchEvent(new MouseEvent('pointerup'));
    open('a');
    fakeWindow.dispatchEvent(new MouseEvent('click'));
    open('b');
    expect(posts.map((body) => JSON.parse(body).handle)).toEqual(['a']);
  });

  it('still admits one popup per separate physical click', () => {
    loadBroker();
    const open = (handle: string) =>
      fakeWindow.dispatchEvent(
        new CustomEvent('ferryx-intent', {
          detail: JSON.stringify({ op: 'open', url: 'https://example.com/' + handle, handle }),
        }),
      );
    fakeWindow.dispatchEvent(new MouseEvent('pointerup'));
    open('a');
    fakeWindow.dispatchEvent(new MouseEvent('click'));
    fakeWindow.dispatchEvent(new MouseEvent('pointerup'));
    fakeWindow.dispatchEvent(new MouseEvent('click'));
    open('b');
    expect(posts.map((body) => JSON.parse(body).handle)).toEqual(['a', 'b']);
  });

  const openIntent = (handle: string) =>
    fakeWindow.dispatchEvent(
      new CustomEvent('ferryx-intent', {
        detail: JSON.stringify({ op: 'open', url: 'https://example.com/' + handle, handle }),
      }),
    );
  const handles = () => posts.map((body) => JSON.parse(body).handle);

  // F_links r5 N1: the scripted-open note needs no activation (the open intent just before it
  // spent that) and carries only a web URL the broker resolved itself.
  // F_links r6 D1: page script can dispatch a scriptedOpen intent itself, so the broker relays one
  // only for the URL of the popupOpen it just admitted, once.
  it('relays a scriptedOpen note only for the open it just admitted', () => {
    loadBroker();
    const note = (url: string) =>
      fakeWindow.dispatchEvent(new CustomEvent('ferryx-intent', { detail: JSON.stringify({ op: 'scriptedOpen', url }) }));
    const open = (url: string) =>
      fakeWindow.dispatchEvent(new CustomEvent('ferryx-intent', { detail: JSON.stringify({ op: 'open', url, handle: 'h1' }) }));
    // Forged: no admitted open.
    note('https://auth.example/authorize');
    expect(posts).toEqual([]);
    fakeWindow.dispatchEvent(new MouseEvent('click'));
    open('https://auth.example/authorize');
    // A different URL spends the admission without relaying.
    note('https://evil.example/');
    note('https://auth.example/authorize');
    fakeWindow.dispatchEvent(new MouseEvent('click'));
    open('https://auth.example/authorize');
    note('javascript:alert(1)');
    fakeWindow.dispatchEvent(new MouseEvent('click'));
    open('https://auth.example/authorize');
    note('https://auth.example/authorize');
    note('https://auth.example/authorize');
    expect(posts.map((body) => JSON.parse(body).kind)).toEqual(['popupOpen', 'popupOpen', 'popupOpen', 'scriptedOpen']);
    expect(JSON.parse(posts[3])).toEqual({ v: 1, kind: 'scriptedOpen', url: 'https://auth.example/authorize' });
  });

  it('relays a geolocationDenied intent with this frame\'s own origin, never one the page names', () => {
    loadBroker();
    fakeWindow.dispatchEvent(
      new CustomEvent('ferryx-intent', { detail: JSON.stringify({ op: 'geolocationDenied', origin: 'https://evil.test' }) }),
    );
    expect(posts.map((body) => JSON.parse(body))).toEqual([{ v: 1, kind: 'geolocationDenied', origin: location.origin }]);
  });

  // r4 L: the guest bridge's open/closed dialog report reaches the host as a bounded envelope.
  it('relays a dialog report with only its type and bounded text', () => {
    loadBroker();
    const intent = (body: Record<string, unknown>) =>
      fakeWindow.dispatchEvent(new CustomEvent('ferryx-intent', { detail: JSON.stringify(body) }));
    intent({ op: 'dialogHello', tokens: ['t1', 't2'] });
    const report = (body: Record<string, unknown>) => intent({ op: 'dialog', ...body });
    report({ token: 't1', open: true, type: 'confirm', message: 'x'.repeat(2000), extra: 'dropped' });
    report({ token: 't2', open: false, type: 'alert' });
    const [opened, closed] = posts.map((body) => JSON.parse(body));
    expect(opened).toEqual({ v: 1, kind: 'dialog', open: true, type: 'confirm', message: 'x'.repeat(1024) });
    expect(closed).toEqual({ v: 1, kind: 'dialog', open: false });
  });

  // r5: page script sees every intent's text, so a dialog report counts only when it spends one
  // of the tokens the guest bridge handed over at document start.
  it('drops a dialog report that does not spend a guest token', () => {
    const bound: string[] = [];
    const requested: string[] = [];
    doc.addEventListener('ferryx-dialog-bound', () => bound.push('bound'));
    doc.addEventListener('ferryx-dialog-hello-request', () => requested.push('request'));
    loadBroker();
    // A broker installed after the guest asks for the hello it missed.
    expect(requested).toEqual(['request']);
    const intent = (body: Record<string, unknown>) =>
      fakeWindow.dispatchEvent(new CustomEvent('ferryx-intent', { detail: JSON.stringify(body) }));
    const report = { op: 'dialog', open: true, type: 'alert', message: 'forged' };
    intent({ ...report, token: 'guess' });
    intent({ op: 'dialogHello', tokens: ['real'] });
    expect(bound).toEqual(['bound']);
    // A second hello is page script: it binds nothing.
    intent({ op: 'dialogHello', tokens: ['page'] });
    expect(bound).toEqual(['bound']);
    intent({ ...report, token: 'page' });
    intent(report);
    intent({ ...report, token: 'real', message: 'genuine' });
    // A spent token is not accepted again.
    intent({ ...report, token: 'real', message: 'replayed' });
    expect(posts.map((body) => JSON.parse(body).message)).toEqual(['genuine']);
  });

  // r6 A: an intent is dispatched on the document, so its path starts at window in the capture
  // phase. The broker listens there from document start, so a page capture listener added
  // later runs after it: it can neither stop a real report nor see a token that is still unspent.
  it('relays a dialog report before a page window capture listener can stop it or reuse its token', () => {
    const dom = new JSDOM('<!doctype html><html><body></body></html>');
    const realPosts: string[] = [];
    const source = readFileSync(BROKER_PATH, 'utf8').replace(HOOK_DECL, 'const hooks = __hooks;');
    // eslint-disable-next-line @typescript-eslint/no-implied-eval
    new Function('globalThis', 'window', 'document', '__hooks', 'CustomEvent', source)(
      {}, dom.window, dom.window.document,
      { channel: () => (body: string) => realPosts.push(body), isTrusted: () => true },
      dom.window.CustomEvent,
    );
    const intent = (body: Record<string, unknown>) =>
      dom.window.document.dispatchEvent(new dom.window.CustomEvent('ferryx-intent', { detail: JSON.stringify(body) }));
    intent({ op: 'dialogHello', tokens: ['t1'] });
    // Page script, after document start: a window capture listener that swallows every intent.
    const seen: string[] = [];
    dom.window.addEventListener('ferryx-intent', (event) => {
      event.stopImmediatePropagation();
      const body = JSON.parse(String((event as CustomEvent).detail));
      if (typeof body.token === 'string') seen.push(body.token);
    }, true);
    intent({ op: 'dialog', token: 't1', open: true, type: 'alert', message: 'real' });
    // The page saw the token only after the broker spent it, so reusing it does nothing.
    expect(seen).toEqual(['t1']);
    intent({ op: 'dialog', token: 't1', open: true, type: 'alert', message: 'stolen' });
    expect(realPosts.map((body) => JSON.parse(body).message)).toEqual(['real']);
  });

  // Holding a key fires auto-repeat keydowns about 30 times a second; they must not keep
  // re-arming popup activation after a popup spent it.
  it('does not re-arm activation from an auto-repeat keydown', () => {
    loadBroker();
    fakeWindow.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter' }));
    openIntent('a');
    fakeWindow.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', repeat: true }));
    openIntent('b');
    expect(handles()).toEqual(['a']);
  });

  it('re-arms activation from a fresh non-repeat keydown', () => {
    loadBroker();
    fakeWindow.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter' }));
    openIntent('a');
    fakeWindow.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', repeat: true }));
    fakeWindow.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter' }));
    openIntent('b');
    expect(handles()).toEqual(['a', 'b']);
  });

  it('admits one popup for a pointerup and the auxclick that follows it', () => {
    loadBroker();
    fakeWindow.dispatchEvent(new MouseEvent('pointerup'));
    openIntent('a');
    fakeWindow.dispatchEvent(new MouseEvent('auxclick'));
    openIntent('b');
    expect(handles()).toEqual(['a']);
  });

  // A trusted keydown between the spending pointerup and a later click clears the spent
  // gesture, so that click is a fresh activation. No popup is admitted after the keydown,
  // and the clock moves past the keydown's own 1000 ms window, so only the keydown's clear
  // of the spent gesture can let the click stamp and admit 'c'.
  it('clears the spent pointer gesture on a keydown', () => {
    let nowMs = 0;
    const now = vi.spyOn(performance, 'now').mockImplementation(() => nowMs);
    try {
      loadBroker();
      fakeWindow.dispatchEvent(new MouseEvent('pointerup'));
      openIntent('a');
      nowMs = 10;
      fakeWindow.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter' }));
      nowMs = 1500;
      openIntent('b');
      fakeWindow.dispatchEvent(new MouseEvent('click'));
      openIntent('c');
      expect(handles()).toEqual(['a', 'c']);
    } finally {
      now.mockRestore();
    }
  });

  it('does not stamp activation from an untrusted click', () => {
    loadBroker();
    trusted = false;
    fakeWindow.dispatchEvent(new MouseEvent('click'));
    openIntent('a');
    expect(handles()).toEqual([]);
  });

  // An untrusted click neither stamps nor clears the spent gesture: the trusted click that
  // completes the spending pointerup is still swallowed.
  it('leaves the spent pointer gesture intact on an untrusted click', () => {
    loadBroker();
    fakeWindow.dispatchEvent(new MouseEvent('pointerup'));
    openIntent('a');
    trusted = false;
    fakeWindow.dispatchEvent(new MouseEvent('click'));
    trusted = true;
    fakeWindow.dispatchEvent(new MouseEvent('click'));
    openIntent('b');
    expect(handles()).toEqual(['a']);
  });

  // WebView2 injects the broker (a CDP new-document script) into every frame, and the
  // binding is visible in every frame's ferryx-bridge world, but the host accepts posts only
  // from the main frame. A subframe broker must stay inert so in-frame clicks stay native.
  describe('in a subframe (window.top !== window)', () => {
    beforeEach(() => {
      fakeWindow.top = new EventTarget();
    });

    it('leaves a trusted link click to native navigation and posts nothing', () => {
      loadBroker();
      const event = clickLink({ href: 'https://example.com/next' });
      expect(event.defaultPrevented).toBe(false);
      expect(posts).toEqual([]);
    });

    it('leaves a trusted download click to the native download and posts nothing', () => {
      loadBroker();
      const event = clickLink({ href: 'https://example.com/file.zip', download: '' });
      expect(event.defaultPrevented).toBe(false);
      expect(posts).toEqual([]);
    });

    it('ignores ferryx-intent and installs no world api for the picker', () => {
      loadBroker();
      fakeWindow.dispatchEvent(new MouseEvent('click'));
      fakeWindow.dispatchEvent(
        new CustomEvent('ferryx-intent', {
          detail: JSON.stringify({ op: 'open', url: 'https://example.com/a', handle: 'a' }),
        }),
      );
      fakeWindow.dispatchEvent(new CustomEvent('ferryx-intent', { detail: JSON.stringify({ op: 'selfClose' }) }));
      expect(posts).toEqual([]);
      expect(fakeGlobal.__ferryxWorld).toBeUndefined();
    });

    it('stays inert when reading window.top throws', () => {
      Object.defineProperty(fakeWindow, 'top', {
        get() {
          throw new Error('SecurityError');
        },
      });
      loadBroker();
      const event = clickLink({ href: 'https://example.com/next' });
      expect(event.defaultPrevented).toBe(false);
      expect(posts).toEqual([]);
    });
  });

  it('still intercepts a trusted link click in the top frame and installs the world api', () => {
    loadBroker();
    const event = clickLink({ href: 'https://example.com/next' });
    expect(event.defaultPrevented).toBe(true);
    expect(posts.map((body) => JSON.parse(body))).toEqual([
      { v: 1, kind: 'link', url: 'https://example.com/next', modifier: false, blank: false, background: false },
    ]);
    expect(fakeGlobal.__ferryxWorld).toBeDefined();
  });
});

// The production channel() detection, with no hooks: the WebView2 binding is the free
// global `__ferryxTrusted`, and the host disarms a downgraded document by deleting it and
// setting `__ferryxBridgeDisabled` in the world (Runtime.removeBinding alone leaves the
// function in place, so detection must not trust its mere presence).
describe('isolated-world broker channel detection (no hooks)', () => {
  type World = { __ferryxWorld?: { channel: () => unknown; post: (e: unknown) => boolean }; __ferryxBridgeDisabled?: boolean };
  const realGlobal = globalThis as unknown as { __ferryxTrusted?: unknown };
  let calls: string[];

  function loadRealBroker(world: World): NonNullable<World['__ferryxWorld']> {
    const source = readFileSync(BROKER_PATH, 'utf8');
    // eslint-disable-next-line @typescript-eslint/no-implied-eval
    const run = new Function('globalThis', 'window', 'document', source);
    const topWindow = new EventTarget() as EventTarget & { top?: unknown };
    topWindow.top = topWindow;
    run(world, topWindow, document.implementation.createHTMLDocument('broker'));
    const api = world.__ferryxWorld;
    if (!api) throw new Error('broker did not install');
    return api;
  }

  beforeEach(() => {
    calls = [];
    realGlobal.__ferryxTrusted = (body: string) => calls.push(body);
  });

  afterEach(() => {
    delete realGlobal.__ferryxTrusted;
  });

  it('finds the binding while it is a function', () => {
    const api = loadRealBroker({});
    expect(api.channel()).toBeTypeOf('function');
    expect(api.post({ v: 1, kind: 'popupSelfClose' })).toBe(true);
    expect(calls).toHaveLength(1);
  });

  it('reports no channel once the binding global is deleted', () => {
    const api = loadRealBroker({});
    delete realGlobal.__ferryxTrusted;
    expect(api.channel()).toBeNull();
    expect(api.post({ v: 1, kind: 'popupSelfClose' })).toBe(false);
  });

  it('reports no channel in a disarmed world even though the binding function survives', () => {
    const world: World = {};
    const api = loadRealBroker(world);
    world.__ferryxBridgeDisabled = true;
    expect(typeof realGlobal.__ferryxTrusted).toBe('function');
    expect(api.channel()).toBeNull();
    expect(api.post({ v: 1, kind: 'popupSelfClose' })).toBe(false);
    expect(calls).toEqual([]);
  });
});
