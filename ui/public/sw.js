// Ferryx Remote Service Worker - offline shell cache and phone alert (Web Push) display.
// The shell is network-first so a rebuilt client reaches an installed phone on its next load;
// hashed files under /assets are immutable: cached on first fetch, then served cache-first, so
// the shell the last online load used boots offline too.
const CACHE_NAME = 'ferryx-remote-v4';
const ASSETS_TO_CACHE = [
  '/',
  '/index.html',
  '/manifest.webmanifest',
  '/ferryx-icon.png',
  '/icon-192.png',
  '/badge-mono.png'
];

self.addEventListener('install', (event) => {
  event.waitUntil(
    caches.open(CACHE_NAME).then((cache) => cache.addAll(ASSETS_TO_CACHE))
  );
  self.skipWaiting();
});

self.addEventListener('activate', (event) => {
  event.waitUntil(
    caches.keys().then((keys) =>
      Promise.all(
        keys.filter((key) => key !== CACHE_NAME).map((key) => caches.delete(key))
      )
    )
  );
  self.clients.claim();
});

self.addEventListener('fetch', (event) => {
  if (event.request.method !== 'GET' || event.request.url.includes('/api/')) {
    return;
  }
  if (event.request.mode === 'navigate' || event.request.destination === 'document') {
    event.respondWith(
      fetch(event.request)
        .then(async (response) => {
          if (response && response.ok) {
            const cached = await caches.open(CACHE_NAME);
            await cached.put(event.request, response.clone());
          }
          return response;
        })
        .catch(async () => {
          const cached = await caches.match(event.request);
          if (cached) return cached;
          const shell = await caches.match('/index.html');
          return shell || Response.error();
        })
    );
    return;
  }
  const url = new URL(event.request.url);
  if (url.origin === self.location.origin && url.pathname.startsWith('/assets/')) {
    event.respondWith(
      caches.match(event.request).then((cachedResponse) => {
        if (cachedResponse) return cachedResponse;
        return fetch(event.request).then(async (response) => {
          if (response && response.ok) {
            const cache = await caches.open(CACHE_NAME);
            await cache.put(event.request, response.clone());
          }
          return response;
        });
      })
    );
    return;
  }
  event.respondWith(
    caches.match(event.request).then((cachedResponse) => {
      return cachedResponse || fetch(event.request);
    })
  );
});

// Phone alerts. The gateway's payload (src-tauri/src/remote/push.rs AgentStateNotification)
// carries only the agent name, worktree, state, title, body, its canonical deep link and its
// loudness; `agent_id` is the session, so one notification per session is kept (tag).
const TEST_ALERT_TAG = 'ferryx-test';
const DECISION_TAG = 'ferryx-decision';
const SESSION_ALERT_TAG = 'ferryx-session';

// A push carries its own deep link (`/?panel=decision&session=<sessionRef>` for a decision,
// `/?panel=session&session=<sessionRef>` for a finished turn or an error; the APNs payload carries
// the same link). Only a path that resolves to this origin is followed: `//host` and `/\host` are
// what a browser reads as another origin, and a control character is never part of a path we
// issued.
function deepLink(data) {
  const raw = typeof data.url === 'string' ? data.url : '';
  if (!raw.startsWith('/') || /[\\\u0000-\u001f]/.test(raw)) return '';
  try {
    const url = new URL(raw, self.location.origin);
    if (url.origin !== self.location.origin) return '';
    return url.pathname + url.search + url.hash;
  } catch (_) {
    return '';
  }
}

// A decision alert never falls back to `#session=`: its agent_id is a `<hostId>:<sessionId>`
// ref, which the session route would read as a backend id and open the wrong (or no) session.
// Finished and error alerts fall back to the session panel for the same reason.
const PANEL_URL = '/?panel=decision';
const SESSION_PANEL_URL = '/?panel=session';

function isPanelAlert(state) {
  return state === 'decision' || state === 'finished' || state === 'error';
}

// A supervisor chat reply links `/?panel=chat&thread=<threadId>` (push_policy::supervisor_chat_deep_link).
function isPanelLink(path) {
  return path.startsWith('/?panel=decision') || path.startsWith('/?panel=session') || path.startsWith('/?panel=chat&');
}

function alertUrl(data, sessionId) {
  const link = deepLink(data);
  if (link) return link;
  if (data.state === 'decision') return PANEL_URL;
  if (data.state === 'finished' || data.state === 'error') return SESSION_PANEL_URL;
  return sessionUrl(sessionId);
}

function sessionUrl(sessionId) {
  return sessionId ? '/#session=' + encodeURIComponent(sessionId) : '/';
}

function fallbackTag(state) {
  if (state === 'decision') return DECISION_TAG;
  if (state === 'finished' || state === 'error') return SESSION_ALERT_TAG;
  return TEST_ALERT_TAG;
}

function notificationFromPush(payload) {
  const data = payload && typeof payload === 'object' ? payload : {};
  const sessionId = typeof data.agent_id === 'string' ? data.agent_id : '';
  const options = {
    body: typeof data.body === 'string' && data.body ? data.body : 'An agent on your computer needs you.',
    tag: sessionId || fallbackTag(data.state),
    renotify: true,
    icon: '/icon-192.png',
    badge: '/badge-mono.png',
    actions: sessionId ? [{ action: 'open', title: 'Open' }] : [],
    data: {
      sessionId,
      state: typeof data.state === 'string' ? data.state : '',
      url: alertUrl(data, sessionId),
    },
  };
  // Loudness is independent of severity: it only decides how hard the alert interrupts.
  if (data.loudness === 'passive') {
    options.silent = true;
    options.renotify = false;
  } else if (data.loudness === 'timeSensitive') {
    options.requireInteraction = true;
  }
  return {
    title: typeof data.title === 'string' && data.title ? data.title : 'Ferryx',
    options,
  };
}

function readPushPayload(event) {
  if (!event.data) return {};
  try {
    return event.data.json();
  } catch (_) {
    return { body: event.data.text() };
  }
}

// A window of this origin the person is looking at right now.
function foregroundWindow(windows) {
  return windows.find(
    (client) =>
      new URL(client.url).origin === self.location.origin &&
      client.visibilityState === 'visible' &&
      client.focused === true
  );
}

self.addEventListener('push', (event) => {
  const { title, options } = notificationFromPush(readPushPayload(event));
  event.waitUntil(
    self.clients.matchAll({ type: 'window', includeUncontrolled: true }).then((windows) => {
      const front = foregroundWindow(windows || []);
      // The app is in front: one in-app chip instead of an OS notification, never both.
      if (front && isPanelAlert(options.data.state)) {
        front.postMessage({
          type: 'ferryx:alert-chip',
          title,
          body: options.body,
          state: options.data.state,
          url: options.data.url,
        });
        return undefined;
      }
      return self.registration.showNotification(title, options);
    })
  );
});

self.addEventListener('notificationclick', (event) => {
  event.notification.close();
  const data = event.notification.data || {};
  const sessionId = typeof data.sessionId === 'string' ? data.sessionId : '';
  const path = alertUrl(data, sessionId);
  const panelLink = isPanelLink(path);
  const url = new URL(path, self.location.origin).href;
  event.waitUntil(
    self.clients.matchAll({ type: 'window', includeUncontrolled: true }).then((windows) => {
      const open = windows.find((client) => new URL(client.url).origin === self.location.origin);
      if (open) {
        if (panelLink) open.postMessage({ type: 'ferryx:open-url', url: path });
        else if (sessionId) open.postMessage({ type: 'ferryx:open-session', sessionId });
        return open.focus();
      }
      return self.clients.openWindow(url);
    })
  );
});
