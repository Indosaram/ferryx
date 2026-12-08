import { readFileSync } from 'node:fs';
import { JSDOM } from 'jsdom';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';

// Executes the real page-world bridge template from src-tauri/src/browser/guest.rs. The
// host only substitutes placeholders, so this test performs the same substitution for a
// non-popup tab (the window.close body is read from guest.rs as well) and runs the result
// as sloppy-mode script, as the engines do, against a fake window, location and console.
const GUEST_PATH = resolve(__dirname, '../../../src-tauri/src/browser/guest.rs');
const NOTIFICATION_SHIM_PATH = resolve(__dirname, '../../../crates/browser-engine-protocol/src/notification_shim.js');
const MEDIA_SESSION_PATH = resolve(__dirname, '../../../crates/browser-engine-protocol/src/media_session.js');

function between(source: string, start: string, end: string): string {
  const from = source.indexOf(start);
  expect(from).toBeGreaterThanOrEqual(0);
  const body = from + start.length;
  const to = source.indexOf(end, body);
  expect(to).toBeGreaterThan(body);
  return source.slice(body, to);
}

function nonPopupBridgeScript(nativeOpen = false): string {
  const source = readFileSync(GUEST_PATH, 'utf8');
  const template = between(source, 'const BRIDGE_SCRIPT_TEMPLATE: &str = r#"', '"#;');
  const closeBody = JSON.parse(between(source, 'const TAB_WINDOW_CLOSE_BODY: &str =\n    ', ';\n'));
  // guest.rs fills the notification placeholder with the protocol crate's shim, whose own
  // post placeholder gets the route expression passed to notification_shim().
  const notifyPost = JSON.parse(between(source, 'ferryx_browser_engine_protocol::notification_shim(\n        ', ',\n    )'));
  const notificationShim = readFileSync(NOTIFICATION_SHIM_PATH, 'utf8').replaceAll('__FERRYX_NOTIFY_POST__', notifyPost);
  // guest.rs fills this placeholder with the protocol crate's media-session function invoked with
  // the guest's own post callback; the reporter returns early on any non-top frame, so the fake
  // window only needs a throwaway callback here.
  const mediaReporter = `(${readFileSync(MEDIA_SESSION_PATH, 'utf8')})(() => {});`;
  return template
    .replaceAll(PLACEHOLDERS[0], JSON.stringify('test-nonce'))
    .replaceAll(PLACEHOLDERS[1], '')
    .replaceAll(PLACEHOLDERS[2], closeBody)
    .replaceAll(PLACEHOLDERS[3], 'false')
    .replaceAll(PLACEHOLDERS[4], String(nativeOpen))
    .replaceAll(PLACEHOLDERS[5], notificationShim)
    .replaceAll(PLACEHOLDERS[7], mediaReporter);
}

const PLACEHOLDERS = [
  '__FERRYX_BROWSER_BRIDGE_NONCE__',
  '__FERRYX_IS_POPUP_SURFACE__',
  '__FERRYX_WINDOW_CLOSE_BODY__',
  '__FERRYX_BROWSER_BRIDGE_HARD_RELOAD__',
  '__FERRYX_BROWSER_BRIDGE_NATIVE_OPEN__',
  '__FERRYX_NOTIFICATION_SHIM__',
  '__FERRYX_NOTIFY_POST__',
  '__FERRYX_MEDIA_REPORTER__',
];

// Every guest document starts with its dialog report hello for the broker (r5); the tests that
// record a page's intents leave it out.
function recordIntent(intents: unknown[], event: Event): void {
  const intent = JSON.parse(String((event as CustomEvent).detail));
  if (intent.op !== 'dialogHello') intents.push(intent);
}

type Ring = { level: string; text: string }[];
type FakeWindow = Record<string, unknown> & { __FERRYX_BROWSER_CONSOLE__?: Ring };

function runBridge(fakeWindow: FakeWindow): Ring {
  const script = nonPopupBridgeScript();
  for (const placeholder of PLACEHOLDERS) expect(script).not.toContain(placeholder);
  const fakeLocation = { href: 'https://example.com/', assign: () => {} };
  const fakeConsole = { log: () => {}, info: () => {}, warn: () => {}, error: () => {} };
  const doc = document.implementation.createHTMLDocument('guest');
  fakeWindow.open = () => null;
  // eslint-disable-next-line @typescript-eslint/no-implied-eval
  const run = new Function('window', 'location', 'document', 'console', script);
  run(fakeWindow, fakeLocation, doc, fakeConsole);
  return fakeWindow.__FERRYX_BROWSER_CONSOLE__ ?? [];
}

const closeFailures = (ring: Ring) =>
  ring.filter((entry) => entry.text.startsWith('[ferryx] could not replace window.close'));

describe('guest bridge geolocation refusal', () => {
  it('posts a geolocationDenied intent on PERMISSION_DENIED and still calls the page error callback', () => {
    const deny = (_ok: unknown, onError: (error: { code: number }) => void) => onError({ code: 1 });
    const fail = (_ok: unknown, onError: (error: { code: number }) => void) => onError({ code: 2 });
    const geolocation = { getCurrentPosition: deny, watchPosition: fail };
    const script = nonPopupBridgeScript();
    const doc = document.implementation.createHTMLDocument('guest');
    const intents: unknown[] = [];
    doc.addEventListener('ferryx-intent', (event) => recordIntent(intents, event));
    const fakeWindow: FakeWindow = { close: () => {}, open: () => null };
    const fakeConsole = { log: () => {}, info: () => {}, warn: () => {}, error: () => {} };
    // eslint-disable-next-line @typescript-eslint/no-implied-eval
    new Function('window', 'location', 'document', 'console', 'navigator', script)(
      fakeWindow, { href: 'https://maps.example/', assign: () => {} }, doc, fakeConsole, { geolocation, platform: '', userAgent: '' },
    );
    const pageErrors: number[] = [];
    (geolocation.getCurrentPosition as typeof deny)(() => {}, (error) => pageErrors.push(error.code));
    (geolocation.watchPosition as typeof fail)(() => {}, (error) => pageErrors.push(error.code));
    expect(pageErrors).toEqual([1, 2]);
    expect(intents).toEqual([{ op: 'geolocationDenied' }]);
  });

  // r2 new 3: a watchPosition that keeps failing must not post one notice per update.
  it('reports a repeated PERMISSION_DENIED once per page load and still calls every page callback', () => {
    let onWatchError: ((error: { code: number }) => void) | null = null;
    const watch = (_ok: unknown, onError: (error: { code: number }) => void) => {
      onWatchError = onError;
      return 7;
    };
    const deny = (_ok: unknown, onError: (error: { code: number }) => void) => onError({ code: 1 });
    const geolocation = { getCurrentPosition: deny, watchPosition: watch };
    const doc = document.implementation.createHTMLDocument('guest');
    const intents: unknown[] = [];
    doc.addEventListener('ferryx-intent', (event) => recordIntent(intents, event));
    const fakeConsole = { log: () => {}, info: () => {}, warn: () => {}, error: () => {} };
    // eslint-disable-next-line @typescript-eslint/no-implied-eval
    new Function('window', 'location', 'document', 'console', 'navigator', nonPopupBridgeScript())(
      { close: () => {}, open: () => null }, { href: 'https://maps.example/', assign: () => {} }, doc, fakeConsole,
      { geolocation, platform: '', userAgent: '' },
    );
    const pageErrors: number[] = [];
    expect((geolocation.watchPosition as typeof watch)(() => {}, (error) => pageErrors.push(error.code))).toBe(7);
    for (let update = 0; update < 3; update += 1) onWatchError!({ code: 1 });
    (geolocation.getCurrentPosition as typeof deny)(() => {}, (error) => pageErrors.push(error.code));
    expect(pageErrors).toEqual([1, 1, 1, 1]);
    expect(intents).toEqual([{ op: 'geolocationDenied' }]);
  });
});

// F_links r5 N1: on Windows the shim also calls the engine's own window.open, and the host must
// know that native request is a scripted open (the only kind that gets a window.opener). The
// note has to be posted before the engine open runs, because the native request can arrive at
// once; elsewhere no engine open runs, so no note is posted.
describe('guest bridge window.open scripted-open note', () => {
  function openWith(nativeOpen: boolean): { order: string[]; intents: Record<string, unknown>[] } {
    const doc = document.implementation.createHTMLDocument('guest');
    const order: string[] = [];
    const intents: Record<string, unknown>[] = [];
    doc.addEventListener('ferryx-intent', (event) => {
      const intent = JSON.parse(String((event as CustomEvent).detail));
      if (intent.op === 'dialogHello') return;
      intents.push(intent);
      order.push(`intent:${intent.op}`);
    });
    const fakeWindow: FakeWindow = { close: () => {} };
    const fakeConsole = { log: () => {}, info: () => {}, warn: () => {}, error: () => {} };
    fakeWindow.open = (url: string) => { order.push(`engine-open:${url}`); return null; };
    // eslint-disable-next-line @typescript-eslint/no-implied-eval
    new Function('window', 'location', 'document', 'console', nonPopupBridgeScript(nativeOpen))(
      fakeWindow, { href: 'https://app.example/', assign: () => {} }, doc, fakeConsole,
    );
    (fakeWindow.open as (url: string) => unknown)('https://auth.example/authorize');
    return { order, intents };
  }

  it('posts the note before the engine open on Windows', () => {
    const { order, intents } = openWith(true);
    expect(order).toEqual(['intent:open', 'intent:scriptedOpen', 'engine-open:https://auth.example/authorize']);
    expect(intents[1]).toEqual({ op: 'scriptedOpen', url: 'https://auth.example/authorize' });
  });

  it('posts no note where the engine open never runs', () => {
    const { order } = openWith(false);
    expect(order).toEqual(['intent:open']);
  });
});

type DialogEntry = { type: string; handled: boolean; action: string; result: string | null };
type DialogWindow = Record<string, unknown> & {
  alert: (message: string) => void;
  confirm: (message: string) => boolean;
  prompt: (message: string, defaultValue?: string) => string | null;
  __FERRYX_BROWSER_DIALOGS__?: DialogEntry[];
  __FERRYX_DIALOG_STATE__?: { policy: string };
};

// A window whose own dialogs answer like a person who clicks OK and types "typed".
function personWindow(seen: string[]): DialogWindow {
  return {
    close: () => {},
    open: () => null,
    alert: (message: string) => { seen.push(`alert:${message}`); },
    confirm: (message: string) => { seen.push(`confirm:${message}`); return true; },
    prompt: (message: string) => { seen.push(`prompt:${message}`); return 'typed'; },
  };
}

// Both engines' capture: the system webview guest bridge and the Chromium DIALOG_CAPTURE_SCRIPT.
const dialogCaptures: [string, (win: DialogWindow) => void][] = [
  ['system webview guest bridge', (win) => {
    const fakeConsole = { log: () => {}, info: () => {}, warn: () => {}, error: () => {} };
    // eslint-disable-next-line @typescript-eslint/no-implied-eval
    new Function('window', 'location', 'document', 'console', nonPopupBridgeScript())(
      win, { href: 'https://example.com/', assign: () => {} }, document.implementation.createHTMLDocument('guest'), fakeConsole,
    );
  }],
  ['Chromium dialog capture', (win) => {
    const source = readFileSync(resolve(__dirname, '../../../src-tauri/src/browser/agent/cef_backend.rs'), 'utf8');
    const script = between(source, 'const DIALOG_CAPTURE_SCRIPT: &str = r#"', '"#;');
    // eslint-disable-next-line @typescript-eslint/no-implied-eval
    new Function('window', script)(win);
  }],
];

// r4 L: the native dialog blocks page script, so the guest tells the host before calling it and
// again once it returns; an agent call that times out in between can name the dialog.
describe('guest bridge passthrough dialog report', () => {
  it('posts the open report before the native dialog and the closed one after it', () => {
    const order: string[] = [];
    const doc = document.implementation.createHTMLDocument('guest');
    doc.addEventListener('ferryx-intent', (event) => {
      const intent = JSON.parse(String((event as CustomEvent).detail));
      if (intent.op === 'dialog') order.push(intent.open ? `open:${intent.type}:${intent.message}` : 'closed');
    });
    const win = personWindow(order);
    const fakeConsole = { log: () => {}, info: () => {}, warn: () => {}, error: () => {} };
    // eslint-disable-next-line @typescript-eslint/no-implied-eval
    new Function('window', 'location', 'document', 'console', nonPopupBridgeScript())(
      win, { href: 'https://example.com/', assign: () => {} }, doc, fakeConsole,
    );
    expect(win.confirm('Delete?')).toBe(true);
    expect(order).toEqual(['open:confirm:Delete?', 'confirm:Delete?', 'closed']);
  });

  // r5: the guest and the isolated-world broker run at document start in either order; either
  // way the broker relays the guest's real reports and drops one page script forges.
  it.each([['guest first', true], ['broker first', false]])('relays only real reports with the %s', (_order, guestFirst) => {
    // One real window and document, so an intent the guest dispatches on the document reaches
    // the broker's window capture listener as it does in the engines.
    const dom = new JSDOM('<!doctype html><html><body></body></html>');
    const doc = dom.window.document;
    const posts: { kind: string; message?: string; open: boolean }[] = [];
    const brokerSource = readFileSync(resolve(__dirname, '../../../src-tauri/src/browser/bridge/broker.js'), 'utf8')
      .replace('const hooks = null;', 'const hooks = __hooks;');
    const runBroker = () =>
      // eslint-disable-next-line @typescript-eslint/no-implied-eval
      new Function('globalThis', 'window', 'document', '__hooks', 'CustomEvent', brokerSource)({}, dom.window, doc, {
        channel: () => (body: string) => posts.push(JSON.parse(body)),
        isTrusted: () => true,
      }, dom.window.CustomEvent);
    const win = personWindow([]);
    const fakeConsole = { log: () => {}, info: () => {}, warn: () => {}, error: () => {} };
    const runGuest = () =>
      // eslint-disable-next-line @typescript-eslint/no-implied-eval
      new Function('window', 'location', 'document', 'console', 'CustomEvent', nonPopupBridgeScript())(
        win, { href: 'https://example.com/', assign: () => {} }, doc, fakeConsole, dom.window.CustomEvent,
      );
    if (guestFirst) { runGuest(); runBroker(); } else { runBroker(); runGuest(); }
    // Page script runs now: it forges a report and a second hello, then shows a real dialog.
    const intent = (body: Record<string, unknown>) =>
      doc.dispatchEvent(new dom.window.CustomEvent('ferryx-intent', { detail: JSON.stringify(body) }));
    doc.dispatchEvent(new dom.window.CustomEvent('ferryx-dialog-hello-request'));
    intent({ op: 'dialogHello', tokens: ['forged'] });
    intent({ op: 'dialog', token: 'forged', open: true, type: 'alert', message: 'forged' });
    win.alert('real');
    expect(posts.filter(({ kind }) => kind === 'dialog').map(({ open, message }) => (open ? `open:${message}` : 'closed'))).toEqual(['open:real', 'closed']);
  });
});

// r4 M / r5: the policy script runs in a fresh document before or after the capture (at
// document start, after the guest bridge, on the system webview), and either way the capture
// answers by that policy, including a dialog the page opens while it is still loading.
describe.each(dialogCaptures)('%s dialog policy in a new document', (_name, install) => {
  const policyScript = (() => {
    const source = readFileSync(GUEST_PATH, 'utf8');
    const body = between(source, 'pub fn build_dialog_policy_script(policy: &str) -> String {', '\n}\n');
    // The Rust format! template, with its escaped braces and the policy placeholder filled.
    const template = between(body, 'r#"', '"#');
    return (policy: string) => template.replaceAll('{{', '{').replaceAll('}}', '}').replace('{policy_json}', JSON.stringify(policy));
  })();

  it.each([['before', true], ['after', false]])('answers by a policy that ran %s the capture', (_order, first) => {
    const seen: string[] = [];
    const win = personWindow(seen);
    const applyPolicy = () => new Function('window', `return ${policyScript('auto-dismiss')}`)(win);
    if (first) applyPolicy();
    install(win);
    if (!first) applyPolicy();
    expect(win.confirm('Delete?')).toBe(false);
    expect(seen).toEqual([]);
  });
});

describe.each(dialogCaptures)('%s dialog capture', (_name, install) => {
  // r3 B: arming capture must not change what a person sees until an agent sets a policy.
  it('passes dialogs through to the person by default and records what they chose', () => {
    const seen: string[] = [];
    const win = personWindow(seen);
    install(win);
    expect(win.confirm('Delete?')).toBe(true);
    expect(win.prompt('Name?', 'x')).toBe('typed');
    win.alert('Saved');
    expect(seen).toEqual(['confirm:Delete?', 'prompt:Name?', 'alert:Saved']);
    expect(win.__FERRYX_BROWSER_DIALOGS__!.map(({ type, handled, action, result }) => ({ type, handled, action, result }))).toEqual([
      { type: 'confirm', handled: false, action: 'native', result: 'true' },
      { type: 'prompt', handled: false, action: 'native', result: 'typed' },
      { type: 'alert', handled: false, action: 'native', result: null },
    ]);
  });

  it('answers dialogs itself once an agent sets a policy', () => {
    const seen: string[] = [];
    const win = personWindow(seen);
    install(win);
    win.__FERRYX_DIALOG_STATE__!.policy = 'auto-dismiss';
    expect(win.confirm('Delete?')).toBe(false);
    win.__FERRYX_DIALOG_STATE__!.policy = 'auto-accept';
    expect(win.confirm('Delete?')).toBe(true);
    expect(seen).toEqual([]);
    expect(win.__FERRYX_BROWSER_DIALOGS__!.map(({ handled, action }) => ({ handled, action }))).toEqual([
      { handled: true, action: 'dismiss' },
      { handled: true, action: 'accept' },
    ]);
  });
});

// tauri-plugin-dialog 2.7.2 src/init-iife.js, verbatim (Cargo.lock pins this version).
const PLUGIN_DIALOG_INIT_2_7_2 = "!function(){\"use strict\";async function n(n,i={},o){return window.__TAURI_INTERNALS__.invoke(n,i,o)}\"function\"==typeof SuppressedError&&SuppressedError,window.alert=function(i){n(\"plugin:dialog|message\",{message:i.toString()})},window.confirm=async function(i){return await n(\"plugin:dialog|confirm\",{message:i.toString()})}}();";

describe('guest bridge under the Tauri dialog plugin', () => {
  // tauri-plugin-dialog's init script runs in every webview before the guest bridge and replaces
  // alert and confirm with `plugin:dialog` IPC calls a guest page may not make. Passthrough must
  // reach the engine's own dialog, taken from a fresh frame, or the page shows and blocks nothing.
  it('passes dialogs through to the engine, not to the plugin stubs', () => {
    const dom = new JSDOM('<!doctype html><html><body></body></html>', { runScripts: 'outside-only' });
    const win = dom.window as unknown as DialogWindow & typeof globalThis;
    const seen: string[] = [];
    const ipc: string[] = [];
    const { HTMLIFrameElement } = dom.window;
    const frameWindow = Object.getOwnPropertyDescriptor(HTMLIFrameElement.prototype, 'contentWindow')!;
    // jsdom frames have no dialogs; give each fresh frame the engine's own, as WebKit does.
    Object.defineProperty(HTMLIFrameElement.prototype, 'contentWindow', {
      configurable: true,
      get() {
        const element = this as HTMLIFrameElement;
        const frame = frameWindow.get!.call(element);
        if (!frame) return frame;
        // The engine's own dialog: it shows only for the page window, while its frame is still
        // in the document (a detached frame's dialog may do nothing).
        const engine = personWindow(seen);
        for (const name of ['alert', 'confirm', 'prompt'] as const) {
          frame[name] = function (this: unknown, ...args: [string]) {
            if (this !== win || !element.isConnected) { seen.push(`wrong:${name}`); return undefined; }
            return (engine[name] as (...a: [string]) => unknown)(...args);
          };
        }
        return frame;
      },
    });
    (win as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {
      invoke: (cmd: string) => { ipc.push(cmd); return Promise.resolve(true); },
    };
    dom.window.eval(PLUGIN_DIALOG_INIT_2_7_2);
    expect(String(win.alert)).toContain('plugin:dialog|');
    const fakeConsole = { log: () => {}, info: () => {}, warn: () => {}, error: () => {} };
    // eslint-disable-next-line @typescript-eslint/no-implied-eval
    new Function('window', 'location', 'document', 'console', 'CustomEvent', nonPopupBridgeScript())(
      win, { href: 'https://example.com/', assign: () => {} }, dom.window.document, fakeConsole, dom.window.CustomEvent,
    );
    win.alert('Saved');
    expect(win.confirm('Delete?')).toBe(true);
    expect(seen).toEqual(['alert:Saved', 'confirm:Delete?']);
    expect(ipc).toEqual([]);
  });

  // On Windows Tauri adds init scripts to subframes too, so the fresh frame can hold the plugin
  // stub as well: the bridge must not call it (nor its own wrapper) as if it were the engine's.
  it('never calls a plugin stub it finds in the fresh frame', () => {
    const dom = new JSDOM('<!doctype html><html><body></body></html>', { runScripts: 'outside-only' });
    const win = dom.window as unknown as DialogWindow & typeof globalThis;
    const ipc: string[] = [];
    (win as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {
      invoke: (cmd: string) => { ipc.push(cmd); return Promise.resolve(true); },
    };
    const { HTMLIFrameElement } = dom.window;
    const frameWindow = Object.getOwnPropertyDescriptor(HTMLIFrameElement.prototype, 'contentWindow')!;
    Object.defineProperty(HTMLIFrameElement.prototype, 'contentWindow', {
      configurable: true,
      get() {
        const frame = frameWindow.get!.call(this);
        if (frame) {
          (frame as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = (win as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
          frame.eval(PLUGIN_DIALOG_INIT_2_7_2);
        }
        return frame;
      },
    });
    dom.window.eval(PLUGIN_DIALOG_INIT_2_7_2);
    const fakeConsole = { log: () => {}, info: () => {}, warn: () => {}, error: () => {} };
    // eslint-disable-next-line @typescript-eslint/no-implied-eval
    new Function('window', 'location', 'document', 'console', 'CustomEvent', nonPopupBridgeScript())(
      win, { href: 'https://example.com/', assign: () => {} }, dom.window.document, fakeConsole, dom.window.CustomEvent,
    );
    win.alert('Saved');
    expect(win.confirm('Delete?')).toBe(false);
    expect(ipc).toEqual([]);
    // Nobody saw these dialogs, so the record says so rather than claiming a native answer.
    expect(win.__FERRYX_BROWSER_DIALOGS__!.map(({ handled, action }) => ({ handled, action }))).toEqual([
      { handled: true, action: 'unavailable' },
      { handled: true, action: 'unavailable' },
    ]);
    expect(dom.window.document.querySelectorAll('iframe')).toHaveLength(0);
  });

  // A fresh frame that runs this bridge too holds the bridge's own wrapper: calling it as the
  // engine's dialog would open a fresh frame inside a fresh frame without end.
  it('never calls its own wrapper it finds in the fresh frame', () => {
    const dom = new JSDOM('<!doctype html><html><body></body></html>', { runScripts: 'outside-only' });
    const win = dom.window as unknown as DialogWindow & typeof globalThis;
    const fakeConsole = { log: () => {}, info: () => {}, warn: () => {}, error: () => {} };
    const runBridgeIn = (target: Window) =>
      // eslint-disable-next-line @typescript-eslint/no-implied-eval
      new Function('window', 'location', 'document', 'console', 'CustomEvent', nonPopupBridgeScript())(
        target, { href: 'https://example.com/', assign: () => {} }, target.document, fakeConsole, dom.window.CustomEvent,
      );
    const { HTMLIFrameElement } = dom.window;
    const frameWindow = Object.getOwnPropertyDescriptor(HTMLIFrameElement.prototype, 'contentWindow')!;
    let frames = 0;
    Object.defineProperty(HTMLIFrameElement.prototype, 'contentWindow', {
      configurable: true,
      get() {
        const frame = frameWindow.get!.call(this);
        if (frame && !(frame as unknown as Record<string, unknown>).__bridged) {
          (frame as unknown as Record<string, unknown>).__bridged = true;
          frames += 1;
          if (frames > 5) throw new Error('fresh frame inside a fresh frame');
          (frame as unknown as Record<string, unknown>).alert = () => {};
          runBridgeIn(frame as unknown as Window);
        }
        return frame;
      },
    });
    (win as unknown as Record<string, unknown>).alert = undefined;
    runBridgeIn(win as unknown as Window);
    win.alert('Saved');
    expect(frames).toBe(1);
    expect(win.__FERRYX_BROWSER_DIALOGS__!.at(-1)).toMatchObject({ type: 'alert', action: 'unavailable' });
  });
});

describe('guest bridge window.close replacement', () => {
  it('installs its own close and reports nothing when the page left close alone', () => {
    const fakeWindow: FakeWindow = { close: () => {} };
    const ring = runBridge(fakeWindow);
    expect(Object.getOwnPropertyDescriptor(fakeWindow, 'close')?.configurable).toBe(false);
    expect(String(fakeWindow.close)).toContain('function close()');
    expect(closeFailures(ring)).toEqual([]);
  });

  // Late install through webview.eval: page script already locked close down, so
  // defineProperty throws and the sloppy-mode fallback assignment silently does nothing.
  it('reports a failure when the fallback assignment silently leaves the page close in place', () => {
    const pageClose = () => 'page';
    const fakeWindow: FakeWindow = {};
    Object.defineProperty(fakeWindow, 'close', { value: pageClose, writable: false, configurable: false });
    const ring = runBridge(fakeWindow);
    expect(fakeWindow.close).toBe(pageClose);
    expect(closeFailures(ring)).toHaveLength(1);
  });

  it('reports a failure when the fallback assignment throws', () => {
    const fakeWindow: FakeWindow = {};
    Object.defineProperty(fakeWindow, 'close', {
      get: () => () => 'page',
      set: () => {
        throw new Error('refused');
      },
      configurable: false,
    });
    const ring = runBridge(fakeWindow);
    expect(closeFailures(ring)).toHaveLength(1);
  });
});