// Local HTTP fixture servers for the browser-vault-everywhere two-machine QA harness.
//
// Uses Bun.serve exclusively (never node/http). Binds ephemeral free loopback ports so concurrent
// runs never collide and production services are never disturbed.
//
// Five isolated fixture origins:
//   1. `siteA` (standard cookie-login + form + tall scroll page + SSE event stream)
//   2. `siteB` (second unrelated domain cookie fixture to prove single-site login handoff isolation)
//   3. `deviceBound` (cookie-rejecting device-bound site that redirects target reloads to `/login`
//      with a password field so `login_handoff` returns `outcome: "refused"`, `offerLiveView: true`,
//      `offerVaultSignIn: true`)
//   4. `localDev` (`localhost` / `127.0.0.1` / `[::1]` dev server for IS-7 `originMachineId` tests)
//   5. `vaultHttp` (auth-checked + secret-echoing fixture for IS-11 vault exec/http verification)
//
// Waiting is strictly event-driven via SSE (`subscribeFixtureEvents`), never blind sleeps.

import { randomBytes } from 'node:crypto';

const ENCODER = new TextEncoder();

function escapeHtml(value) {
  return String(value ?? '').replace(/[&<>"']/g, (ch) => ({
    '&': '&amp;',
    '<': '&lt;',
    '>': '&gt;',
    '"': '&quot;',
    "'": '&#39;',
  })[ch]);
}

function parseCookies(cookieHeader) {
  const out = new Map();
  for (const part of String(cookieHeader ?? '').split(';')) {
    const idx = part.indexOf('=');
    if (idx <= 0) continue;
    const key = part.slice(0, idx).trim();
    const val = part.slice(idx + 1).trim();
    if (key) out.set(key, val);
  }
  return out;
}

function jsonResponse(value, status = 200, extraHeaders = {}) {
  return new Response(JSON.stringify(value), {
    status,
    headers: {
      'content-type': 'application/json; charset=utf-8',
      'cache-control': 'no-store',
      ...extraHeaders,
    },
  });
}

function htmlResponse(title, body, { status = 200, headers = {} } = {}) {
  return new Response(
    `<!doctype html><html lang="en"><head><meta charset="utf-8"><title>${escapeHtml(title)}</title></head><body>${body}</body></html>`,
    {
      status,
      headers: {
        'content-type': 'text/html; charset=utf-8',
        'cache-control': 'no-store',
        ...headers,
      },
    },
  );
}

function sseFrame(event, data) {
  return ENCODER.encode(`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`);
}

function openSse(req, streams, firstFrame) {
  let entry = null;
  const stream = new ReadableStream({
    start(controller) {
      entry = { controller };
      streams.add(entry);
      if (firstFrame) controller.enqueue(firstFrame());
      req.signal.addEventListener(
        'abort',
        () => {
          if (!streams.delete(entry)) return;
          try {
            controller.close();
          } catch {
            // already closed
          }
        },
        { once: true },
      );
    },
    cancel() {
      if (entry) streams.delete(entry);
    },
  });
  return new Response(stream, {
    headers: {
      'content-type': 'text/event-stream',
      'cache-control': 'no-store',
      connection: 'keep-alive',
    },
  });
}

function broadcastSse(streams, bytes) {
  for (const entry of streams) {
    try {
      entry.controller.enqueue(bytes);
    } catch {
      streams.delete(entry);
    }
  }
}

function closeAllStreams(streams) {
  for (const entry of streams) {
    try {
      entry.controller.close();
    } catch {
      // already closed
    }
  }
  streams.clear();
}

function createEventHub() {
  let seq = 0;
  const records = [];
  const streams = new Set();
  const listeners = new Set();

  return {
    seq: () => seq,
    records: () => structuredClone(records),
    record(kind, fields = {}) {
      seq += 1;
      const entry = { seq, kind, at: new Date().toISOString(), ...fields };
      records.push(entry);
      broadcastSse(streams, sseFrame('record', entry));
      for (const listener of listeners) listener(entry);
      return entry;
    },
    openStream(req, label) {
      return openSse(req, streams, () => sseFrame('ready', { seq, site: label }));
    },
    on(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    close() {
      listeners.clear();
      closeAllStreams(streams);
    },
  };
}

/**
 * Starts all five isolated fixture HTTP servers via `Bun.serve`.
 *
 * Every cookie value is freshly generated per run and returned inside `tokens` so the harness can
 * pass those tokens to the redactor / SQLite zero-plaintext auditor (and NEVER log them!).
 */
export async function startFixtureSuite({
  host = '127.0.0.1',
  domainA = 'site-a.test',
  domainB = 'site-b.test',
  domainBound = 'bound.test',
} = {}) {
  const hub = createEventHub();
  const tokens = Object.freeze({
    siteACookie: `fx-sitea-${randomBytes(12).toString('hex')}`,
    siteALocalStorage: `fx-ls-a-${randomBytes(10).toString('hex')}`,
    siteBCookie: `fx-siteb-${randomBytes(12).toString('hex')}`,
    deviceBoundCookie: `fx-bound-${randomBytes(12).toString('hex')}`,
    vaultExpectedHeader: `fx-vault-hdr-${randomBytes(12).toString('hex')}`,
  });

  // Device-bound cookie state: first valid authenticated request on the sender sets/uses the
  // session; once `rejectNextDeviceBound` is armed (or the second distinct client visits), any
  // reload with the cookie is rejected with 302 -> /login (containing a password field).
  let deviceBoundRejectMode = false;
  let deviceBoundAuthorizedHits = 0;
  const formSubmissions = [];

  // 1. Standard cookie-login + form + tall scroll fixture (`siteA`)
  const siteAServer = Bun.serve({
    hostname: host,
    port: 0,
    idleTimeout: 0,
    async fetch(req) {
      const url = new URL(req.url);
      const pathname = url.pathname;
      const cookies = parseCookies(req.headers.get('cookie'));
      const authed = cookies.get('fx_session') === tokens.siteACookie;

      if (pathname === '/events') {
        return hub.openStream(req, 'siteA');
      }
      if (pathname === '/__state') {
        return jsonResponse({
          site: 'siteA',
          seq: hub.seq(),
          formSubmissionCount: formSubmissions.length,
        });
      }

      hub.record('request', { site: 'siteA', method: req.method, path: pathname, authed });

      if (req.method === 'GET' && pathname === '/') {
        return htmlResponse(
          'Site A Home',
          `<h1>Site A Fixture</h1><p id="auth-state">${authed ? 'SIGNED_IN' : 'SIGNED_OUT'}</p><a href="/login">Login</a> <a href="/dashboard">Dashboard</a> <a href="/form">Form</a>`,
        );
      }
      if (req.method === 'GET' && pathname === '/login') {
        return htmlResponse(
          'Site A Login',
          `<h1>Sign in to Site A</h1>
<form method="post" action="/login">
  <label for="user">Username</label><input id="user" name="user" type="text" value="qa-user">
  <label for="pw">Password</label><input id="pw" name="password" type="password">
  <button type="submit">Sign In</button>
</form>`,
        );
      }
      if (req.method === 'POST' && pathname === '/login') {
        hub.record('login', { site: 'siteA', issued: true });
        return htmlResponse(
          'Site A Signed In',
          `<h1>Signed In</h1><p id="status">LOGIN_OK</p><script>try{localStorage.setItem('fx_site_a_marker','${tokens.siteALocalStorage}');}catch(_){}</script><a href="/dashboard">Continue to Dashboard</a>`,
          {
            status: 200,
            headers: {
              'set-cookie': `fx_session=${tokens.siteACookie}; Path=/; HttpOnly; SameSite=Lax`,
            },
          },
        );
      }
      if (req.method === 'GET' && pathname === '/dashboard') {
        if (!authed) {
          return new Response(null, {
            status: 302,
            headers: { location: '/login?next=/dashboard', 'cache-control': 'no-store' },
          });
        }
        hub.record('dashboard-hit', { site: 'siteA', authed: true });
        return htmlResponse(
          'Site A Dashboard',
          '<h1>Dashboard Authenticated</h1><p id="dashboard-badge">SITE_A_AUTH_OK</p><p id="ls-marker">SITE_A_LS_PENDING</p><script>try{document.getElementById("ls-marker").textContent=localStorage.getItem("fx_site_a_marker")?"SITE_A_LS_OK":"SITE_A_LS_MISSING";}catch(_){document.getElementById("ls-marker").textContent="SITE_A_LS_ERR";}</script>',
        );
      }
      if (req.method === 'GET' && pathname === '/whoami') {
        return jsonResponse({ site: 'siteA', authenticated: authed, hasCookie: cookies.has('fx_session') });
      }
      if (req.method === 'GET' && pathname === '/form') {
        return htmlResponse(
          'Site A Form Fixture',
          `<h1>Form and Scroll Fixture</h1>
<form method="post" action="/form">
  <label for="note">Note</label>
  <input id="note" name="note" type="text" autocomplete="off">
  <button id="submit-note" type="submit">Save Note</button>
</form>
<div id="spacer" style="position:relative;height:3000px">Scrollable content marker<div id="scroll-landmark" style="position:absolute;top:400px;left:16px;font-weight:bold">SCROLL_LANDMARK_Y420</div></div>
<p id="bottom-marker">BOTTOM_OF_PAGE</p>`,
        );
      }
      if (req.method === 'POST' && pathname === '/form') {
        const form = await req.formData();
        const note = String(form.get('note') ?? '');
        formSubmissions.push({ noteLength: note.length, at: new Date().toISOString() });
        hub.record('form-submit', { site: 'siteA', noteLength: note.length, nonEmpty: note.length > 0 });
        return htmlResponse(
          'Saved',
          `<h1>Saved</h1><p id="saved-status">FORM_SAVED</p><p id="saved-len">${note.length}</p>`,
        );
      }
      return new Response('not found', { status: 404 });
    },
  });

  // 2. Second unrelated domain cookie fixture (`siteB`)
  const siteBServer = Bun.serve({
    hostname: host,
    port: 0,
    idleTimeout: 0,
    fetch(req) {
      const url = new URL(req.url);
      const pathname = url.pathname;
      const cookies = parseCookies(req.headers.get('cookie'));
      const authed = cookies.get('fx_other_session') === tokens.siteBCookie;
      if (pathname === '/events') return hub.openStream(req, 'siteB');
      hub.record('request', { site: 'siteB', method: req.method, path: pathname, authed });

      if (req.method === 'POST' && pathname === '/login') {
        hub.record('login', { site: 'siteB', issued: true });
        return htmlResponse(
          'Site B Signed In',
          '<h1>Site B Signed In</h1><p id="site-b-status">SITE_B_LOGIN_OK</p>',
          {
            headers: {
              'set-cookie': `fx_other_session=${tokens.siteBCookie}; Path=/; HttpOnly; SameSite=Lax`,
            },
          },
        );
      }
      if (req.method === 'GET' && pathname === '/dashboard') {
        if (!authed) {
          return new Response(null, {
            status: 302,
            headers: { location: '/login', 'cache-control': 'no-store' },
          });
        }
        return htmlResponse('Site B Dashboard', '<h1>Site B Dashboard</h1><p>SITE_B_AUTH_OK</p>');
      }
      if (req.method === 'GET' && pathname === '/login') {
        return htmlResponse(
          'Site B Login',
          '<h1>Sign in to Site B</h1><form method="post" action="/login"><input type="password" name="pw"><button type="submit">Sign In</button></form>',
        );
      }
      if (req.method === 'GET' && pathname === '/whoami') {
        return jsonResponse({
          site: 'siteB',
          authenticated: authed,
          hasCookie: cookies.has('fx_other_session'),
        });
      }
      return new Response('not found', { status: 404 });
    },
  });

  // 3. Device-bound cookie-rejecting fixture (`deviceBound`)
  const deviceBoundServer = Bun.serve({
    hostname: host,
    port: 0,
    idleTimeout: 0,
    fetch(req) {
      const url = new URL(req.url);
      const pathname = url.pathname;
      const cookies = parseCookies(req.headers.get('cookie'));
      const hasBoundCookie = cookies.get('fx_bound_session') === tokens.deviceBoundCookie;
      if (pathname === '/events') return hub.openStream(req, 'deviceBound');

      if (req.method === 'POST' && pathname === '/__set-reject') {
        deviceBoundRejectMode = url.searchParams.get('reject') !== '0';
        hub.record('device-bound-mode', { reject: deviceBoundRejectMode });
        return jsonResponse({ reject: deviceBoundRejectMode });
      }

      if (req.method === 'POST' && pathname === '/login') {
        deviceBoundAuthorizedHits = 0;
        hub.record('login', { site: 'deviceBound', issued: true });
        return htmlResponse(
          'Device Bound Signed In',
          '<h1>Device Bound Session Issued</h1>',
          {
            headers: {
              'set-cookie': `fx_bound_session=${tokens.deviceBoundCookie}; Path=/; HttpOnly; SameSite=Lax`,
            },
          },
        );
      }
      if (req.method === 'GET' && pathname === '/account') {
        // First hit on origin machine succeeds; once reject mode is enabled (or after sender's
        // initial check when handoff target reloads), server rejects the device-bound cookie and
        // redirects to `/login?reason=device_bound` with a password input.
        if (!hasBoundCookie || deviceBoundRejectMode || deviceBoundAuthorizedHits >= 1) {
          hub.record('rejected-device-bound', {
            site: 'deviceBound',
            hadCookie: hasBoundCookie,
            rejectMode: deviceBoundRejectMode,
          });
          return new Response(null, {
            status: 302,
            headers: { location: '/login?reason=device_bound', 'cache-control': 'no-store' },
          });
        }
        deviceBoundAuthorizedHits += 1;
        hub.record('request', { site: 'deviceBound', method: 'GET', path: pathname, authed: true });
        return htmlResponse(
          'Device Bound Account',
          '<h1>Device Bound Account</h1><p id="bound-ok">BOUND_SESSION_OK</p>',
        );
      }
      if (req.method === 'GET' && pathname === '/login') {
        return htmlResponse(
          'Device Bound Login Required',
          '<h1>Sign in required</h1><p>Device binding rejected transferred cookie.</p><form method="post" action="/login"><input type="password" name="pw"><button type="submit">Sign In</button></form>',
        );
      }
      return new Response('not found', { status: 404 });
    },
  });

  // 4. Localhost / Loopback dev fixture (`localDev`)
  const localDevServer = Bun.serve({
    hostname: host,
    port: 0,
    idleTimeout: 0,
    fetch(req) {
      const url = new URL(req.url);
      if (url.pathname === '/events') return hub.openStream(req, 'localDev');
      hub.record('request', { site: 'localDev', method: req.method, path: url.pathname });
      return htmlResponse(
        'Local Dev Server',
        '<h1>Local Dev Server</h1><p id="local-dev-badge">LOCALHOST_DEV_OK</p>',
      );
    },
  });

  // 5. Vault HTTP fixture (`vaultHttp`) for verifying broker header injection + response redaction
  const vaultHttpServer = Bun.serve({
    hostname: host,
    port: 0,
    idleTimeout: 0,
    fetch(req) {
      const url = new URL(req.url);
      const auth = req.headers.get('authorization') ?? '';
      const matched = auth === `Bearer ${tokens.vaultExpectedHeader}` || auth === tokens.vaultExpectedHeader;
      hub.record('vault-http', { path: url.pathname, authorized: matched });
      if (url.pathname === '/echo-secret') {
        // Deliberately echoes the received Authorization value so the vault broker's redactor
        // must strip it before returning to the agent.
        return jsonResponse({ authorized: matched, echoed: auth }, matched ? 200 : 401);
      }
      return jsonResponse({ authorized: matched }, matched ? 200 : 401);
    },
  });

  const servers = [siteAServer, siteBServer, deviceBoundServer, localDevServer, vaultHttpServer];
  const ports = Object.freeze({
    siteA: siteAServer.port,
    siteB: siteBServer.port,
    deviceBound: deviceBoundServer.port,
    localDev: localDevServer.port,
    vaultHttp: vaultHttpServer.port,
  });

  const origins = Object.freeze({
    siteA: `http://${host}:${ports.siteA}`,
    siteB: `http://${host}:${ports.siteB}`,
    deviceBound: `http://${host}:${ports.deviceBound}`,
    localDev127: `http://127.0.0.1:${ports.localDev}`,
    localDevLocalhost: `http://localhost:${ports.localDev}`,
    localDevIpv6: `http://[::1]:${ports.localDev}`,
    vaultHttp: `http://${host}:${ports.vaultHttp}`,
    // Registrable-domain URLs (matching `extract_registrable_domain` in `login_handoff.rs`)
    domainAUrl: `http://${domainA}:${ports.siteA}`,
    domainBUrl: `http://${domainB}:${ports.siteB}`,
    domainBoundUrl: `http://${domainBound}:${ports.deviceBound}`,
  });

  let stopped = false;
  return {
    host,
    ports,
    origins,
    domains: Object.freeze({ a: domainA, b: domainB, bound: domainBound }),
    tokens,
    setDeviceBoundReject(enabled) {
      deviceBoundRejectMode = Boolean(enabled);
    },
    records: () => hub.records(),
    onEvent: (listener) => hub.on(listener),
    async stop() {
      if (stopped) return;
      stopped = true;
      hub.close();
      await Promise.all(servers.map((server) => server.stop(true)));
    },
  };
}

/** Verifies every port in `ports` can be bound again after `stop()`. */
export function verifyFixturePortsReleased(ports, host = '127.0.0.1') {
  return Object.entries(ports).map(([name, port]) => {
    try {
      const probe = Bun.listen({ hostname: host, port, socket: { data() {} } });
      probe.stop(true);
      return { name, port, released: true };
    } catch (error) {
      return { name, port, released: false, error: String(error?.code ?? error?.message ?? error) };
    }
  });
}

function withDeadline(promise, timeoutMs, label, onTimeout) {
  let timer = null;
  return Promise.race([
    promise,
    new Promise((_, reject) => {
      timer = setTimeout(() => {
        onTimeout?.();
        reject(new Error(`deadline ${timeoutMs}ms: ${label}`));
      }, timeoutMs);
    }),
  ]).finally(() => {
    if (timer) clearTimeout(timer);
  });
}

/**
 * Event-driven SSE subscriber for `<origin>/events`. Resolves only after the `ready` frame so
 * callers never race or sleep before triggering an action.
 */
export async function subscribeFixtureEvents(origin, { timeoutMs = 10_000 } = {}) {
  const abort = new AbortController();
  const records = [];
  const waiters = new Set();
  let readyResolve;
  let readyReject;
  let closedError = null;
  const ready = new Promise((resolve, reject) => {
    readyResolve = resolve;
    readyReject = reject;
  });
  ready.catch(() => {});

  const deliver = (event, data) => {
    if (event === 'ready') {
      readyResolve(data);
      return;
    }
    if (event !== 'record') return;
    records.push(data);
    for (const waiter of waiters) {
      if (waiter.predicate(data)) {
        waiters.delete(waiter);
        waiter.resolve(data);
      }
    }
  };

  const failAll = (error) => {
    closedError = error;
    readyReject(error);
    for (const waiter of waiters) waiter.reject(error);
    waiters.clear();
  };

  const response = await withDeadline(
    fetch(`${origin}/events`, {
      signal: abort.signal,
      headers: { accept: 'text/event-stream' },
    }),
    timeoutMs,
    'connect fixture SSE',
    () => abort.abort(),
  );
  if (!response.ok || !response.body) {
    throw new Error(`fixture SSE returned HTTP ${response.status}`);
  }

  (async () => {
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buffer = '';
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });
        let split = buffer.indexOf('\n\n');
        while (split !== -1) {
          const block = buffer.slice(0, split);
          buffer = buffer.slice(split + 2);
          let event = 'message';
          const dataLines = [];
          for (const line of block.split('\n')) {
            if (line.startsWith('event:')) event = line.slice(6).trim();
            else if (line.startsWith('data:')) dataLines.push(line.slice(5).trimStart());
          }
          if (dataLines.length > 0) {
            deliver(event, JSON.parse(dataLines.join('\n')));
          }
          split = buffer.indexOf('\n\n');
        }
      }
      failAll(new Error('fixture SSE stream ended'));
    } catch (error) {
      failAll(abort.signal.aborted ? new Error('fixture SSE closed') : error);
    }
  })();

  const readyFrame = await withDeadline(ready, timeoutMs, 'fixture SSE ready', () => abort.abort());
  return {
    readySeq: readyFrame.seq,
    records,
    waitFor(predicate, { timeoutMs: waitMs = 10_000, label = 'fixture event' } = {}) {
      const hit = records.find(predicate);
      if (hit) return Promise.resolve(hit);
      if (closedError) return Promise.reject(closedError);
      let waiter;
      const promise = new Promise((resolve, reject) => {
        waiter = { predicate, resolve, reject };
        waiters.add(waiter);
      });
      return withDeadline(promise, waitMs, label, () => waiters.delete(waiter));
    },
    close() {
      abort.abort();
    },
  };
}
