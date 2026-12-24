// Isolated-world broker (design 3.4), loaded by bridge/mod.rs via include_str!.
// `hooks` is the literal null in production; ui/src/lib/bridgeBroker.test.ts rewrites only
// that one declaration to inject a channel stub and an isTrusted reader under jsdom.
(() => {
  const hooks = null;
  if (globalThis.__ferryxWorld) return;
  // Top frame only. WebView2 registers this as a CDP new-document script, which runs in
  // every frame, and its binding is visible in every frame's ferryx-bridge world, but the
  // host accepts posts only from the main frame. A subframe broker would cancel clicks the
  // host then drops, so it installs nothing and in-frame links and downloads stay native.
  // macOS and Linux already inject into the top frame only. Reading window.top is treated
  // as "not the top frame" if it ever throws.
  let topFrame = false;
  try {
    topFrame = window.top === window;
  } catch (error) {
    topFrame = false;
  }
  if (!topFrame) return;
  const ACTIVATION_WINDOW_MS = 1000;
  let lastActivationMs = -Infinity;
  // One physical click delivers pointerup and then click (or auxclick). When a popup
  // already spent the pointerup's activation, the click that completes the same gesture
  // must not stamp a fresh one, or one click would admit two popups.
  let activationType = null;
  let spentPointerGesture = false;
  // The popupOpen this broker last admitted ({ url, at }), which the shim's scriptedOpen note
  // must match; null once spent.
  let admittedOpen = null;
  const isTrusted = (event) => (hooks ? hooks.isTrusted(event) : event.isTrusted === true);
  // The world-scoped channel, or null when this document has none. Callers that cancel a
  // native default must check this first: a missing channel falls back to native behaviour.
  // A downgraded WebView2 tab sets __ferryxBridgeDisabled in this world, because
  // Runtime.removeBinding leaves the __ferryxTrusted function in place.
  const channel = () => {
    if (hooks) return hooks.channel();
    if (globalThis.__ferryxBridgeDisabled === true) return null;
    const handler = typeof webkit === 'object' && webkit && webkit.messageHandlers
      ? webkit.messageHandlers.ferryxTrusted
      : null;
    if (handler && typeof handler.postMessage === 'function') {
      return (body) => handler.postMessage(body);
    }
    if (typeof __ferryxTrusted === 'function') {
      return (body) => __ferryxTrusted(body);
    }
    return null;
  };
  const post = (envelope) => {
    const send = channel();
    if (!send) {
      console.warn('[ferryx] the trusted bridge channel is unavailable in this document');
      return false;
    }
    send(JSON.stringify(envelope));
    return true;
  };
  const activationAgeMs = () => performance.now() - lastActivationMs;
  const stamp = (event) => {
    if (!isTrusted(event)) return;
    // A held key auto-repeats keydown; only the first press is a user activation.
    if (event.type === 'keydown' && event.repeat === true) return;
    const completesSpentGesture = spentPointerGesture && (event.type === 'click' || event.type === 'auxclick');
    spentPointerGesture = false;
    if (completesSpentGesture) return;
    lastActivationMs = performance.now();
    activationType = event.type;
  };
  ['click', 'auxclick', 'keydown', 'pointerup', 'drop'].forEach((type) => {
    window.addEventListener(type, stamp, true);
  });
  const resolveHttpUrl = (raw) => {
    if (!raw) return null;
    try {
      const parsed = new URL(String(raw), location.href);
      return parsed.protocol === 'http:' || parsed.protocol === 'https:' ? parsed.href : null;
    } catch (error) {
      console.warn('[ferryx] could not resolve a URL', error);
      return null;
    }
  };
  // Schemes a click leaves native: page script and document carriers, local files, the
  // browser's own pages and Windows shell handlers with known exploits. Every other non-web
  // scheme (mailto:, tel:, app links) is offered to the OS handler. Mirrors the host's
  // DENIED_EXTERNAL_SCHEMES, which re-validates.
  const NATIVE_SCHEMES = ['javascript:', 'data:', 'file:', 'vbscript:', 'blob:', 'about:', 'filesystem:', 'view-source:', 'chrome:', 'chrome-extension:', 'devtools:', 'ferryx:', 'tauri:', 'asset:', 'ipc:', 'ws:', 'wss:', 'shell:', 'ms-msdt:', 'search-ms:', 'search:', 'ms-officecmd:', 'edge:', 'ms-appinstaller:', 'microsoft-edge:', 'ms-word:', 'ms-excel:', 'ms-powerpoint:', 'hcp:', 'ms-its:', 'its:', 'mk:', 'ms-cxh:', 'ms-cxh-full:', 'ms-settings:', 'ms-visio:', 'ms-access:', 'ms-project:', 'ms-publisher:', 'ms-spd:', 'ms-infopath:', 'onenote:'];
  const resolveExternalSchemeUrl = (raw) => {
    if (!raw) return null;
    try {
      const parsed = new URL(String(raw), location.href);
      if (parsed.protocol === 'http:' || parsed.protocol === 'https:') return null;
      // A one-letter scheme is a Windows drive path (c:/Windows/...), never an app link.
      if (parsed.protocol.length < 3) return null;
      return NATIVE_SCHEMES.includes(parsed.protocol) ? null : parsed.href;
    } catch (error) {
      return null;
    }
  };
  const isMac = /Mac|iPhone|iPod|iPad/.test(navigator.platform || '') || /Macintosh/.test(navigator.userAgent || '');
  const api = { picker: null, post, activationAgeMs, isTrusted, channel };
  // A link click to a fragment of the current document stays a native in-page jump.
  const isSameDocumentFragment = (url) => {
    try {
      const next = new URL(url);
      const here = new URL(location.href);
      next.hash = '';
      here.hash = '';
      return url.includes('#') && next.href === here.href;
    } catch (error) {
      return false;
    }
  };
  // The capture phase only records a trusted link click. The decision waits for the
  // bubble phase at window, after the page's own handlers ran, so a page that cancels the
  // click (a client-side router, a confirm dialog) keeps it, and the host is not asked to
  // navigate as well.
  // The trusted anchor a click or auxclick landed on, or null.
  const trustedAnchor = (event) => {
    if (!isTrusted(event)) return null;
    if (api.picker && api.picker.armed) return null;
    const target = event.target;
    if (!(target instanceof Element)) return null;
    const anchor = target.closest('a[href]');
    return anchor instanceof HTMLAnchorElement ? anchor : null;
  };
  let pendingLink = null;
  document.addEventListener('click', (event) => {
    pendingLink = null;
    const anchor = trustedAnchor(event);
    if (!anchor) return;
    const url = resolveHttpUrl(anchor.href);
    if (!url) {
      const external = resolveExternalSchemeUrl(anchor.href);
      if (external) pendingLink = { event, envelope: { v: 1, kind: 'externalScheme', url: external } };
      return;
    }
    if (anchor.hasAttribute('download')) {
      pendingLink = { event, envelope: { v: 1, kind: 'download', url } };
      return;
    }
    if (isSameDocumentFragment(url)) return;
    const modifier = isMac ? (event.metaKey && !event.ctrlKey) : (event.ctrlKey && !event.metaKey);
    const blank = (anchor.target || '').toLowerCase() === '_blank';
    pendingLink = { event, envelope: { v: 1, kind: 'link', url, modifier: Boolean(modifier), blank, background: false } };
  }, true);
  // A middle-click on a web link opens it in a background tab. Only anchors are taken, so a
  // middle-click elsewhere (Linux primary-selection paste) stays native.
  document.addEventListener('auxclick', (event) => {
    pendingLink = null;
    if (event.button !== 1) return;
    const anchor = trustedAnchor(event);
    if (!anchor || anchor.hasAttribute('download')) return;
    const url = resolveHttpUrl(anchor.href);
    if (!url) return;
    pendingLink = { event, envelope: { v: 1, kind: 'link', url, modifier: true, blank: false, background: true } };
  }, true);
  const finishLink = (event) => {
    const pending = pendingLink;
    if (!pending || pending.event !== event) return;
    pendingLink = null;
    // The page cancelled the click itself: it owns the outcome.
    if (event.defaultPrevented) return;
    // No channel: leave the event alone so native navigation or download proceeds.
    const send = channel();
    if (!send) return;
    event.preventDefault();
    send(JSON.stringify(pending.envelope));
  };
  window.addEventListener('click', finishLink, false);
  window.addEventListener('auxclick', finishLink, false);
  // The guest bridge's dialog report tokens (see the `dialogHello` intent); null until bound.
  let dialogTokens = null;
  // Intents are dispatched on the document, so their path starts at window in the capture
  // phase. This listener is added there at document start, before any page script, so it runs
  // first: a page capture listener added later cannot stop a report or read an unspent token.
  window.addEventListener('ferryx-intent', (event) => {
    let intent;
    try {
      intent = JSON.parse(String(event.detail));
    } catch (error) {
      console.warn('[ferryx] ignored a malformed intent', error);
      return;
    }
    if (!intent || typeof intent !== 'object') return;
    if (intent.op === 'open') {
      const age = activationAgeMs();
      if (!(age <= ACTIVATION_WINDOW_MS)) {
        console.warn('[popup:blocked] window.open needs a user click within 1000 ms: ' + intent.url);
        return;
      }
      const url = resolveHttpUrl(intent.url);
      if (!url || typeof intent.handle !== 'string') return;
      if (post({ v: 1, kind: 'popupOpen', url, handle: intent.handle, activationAgeMs: age })) {
        // One activation admits one popup.
        lastActivationMs = -Infinity;
        spentPointerGesture = activationType === 'pointerup';
        // Only this admitted open may vouch for the engine window.open that follows it.
        admittedOpen = { url, at: performance.now() };
      }
    } else if (intent.op === 'scriptedOpen') {
      // Bookkeeping only: the host pre-links an opener for the native new-window request that
      // follows, and opens nothing on this note. Page script can dispatch this intent itself,
      // so it is relayed only for the URL of the open this broker just admitted, once.
      const url = resolveHttpUrl(intent.url);
      const admitted = admittedOpen;
      admittedOpen = null;
      if (url && admitted && admitted.url === url && performance.now() - admitted.at <= ACTIVATION_WINDOW_MS) {
        post({ v: 1, kind: 'scriptedOpen', url });
      }
    } else if (intent.op === 'selfClose') {
      post({ v: 1, kind: 'popupSelfClose' });
    } else if (intent.op === 'geolocationDenied') {
      // The origin is read here from this frame's own location, never from the page's intent,
      // so page script cannot name another site. The guest wraps geolocation in this same
      // (top) frame, so this is the frame that asked. The host decides whether to explain it.
      post({ v: 1, kind: 'geolocationDenied', origin: location.origin });
    } else if (intent.op === 'media') {
      // A Now Playing report. The host re-validates and clamps every field: the report's text is
      // page-controlled, so this envelope only ever carries display data.
      const report = intent.report;
      if (!report || typeof report !== 'object') return;
      post({ v: 1, kind: 'media', report });
    } else if (intent.op === 'dialogHello') {
      // The guest bridge's one-time report tokens, sent while the document starts. Only the
      // first hello binds: a later one comes from page script.
      if (dialogTokens === null && Array.isArray(intent.tokens)) {
        dialogTokens = new Set(intent.tokens.filter((token) => typeof token === 'string' && token.length > 0).slice(0, 256));
        document.dispatchEvent(new CustomEvent('ferryx-dialog-bound'));
      }
    } else if (intent.op === 'dialog') {
      // The page's JavaScript dialog opened (open: true, with its type and text) or closed. Host
      // bookkeeping only: it names the dialog when an agent call times out behind it. A report
      // must spend one of the guest's tokens; page script never saw an unspent one.
      if (!dialogTokens || typeof intent.token !== 'string' || !dialogTokens.delete(intent.token)) return;
      if (intent.open === true) {
        post({ v: 1, kind: 'dialog', open: true, type: String(intent.type).slice(0, 16), message: String(intent.message).slice(0, 1024) });
      } else {
        post({ v: 1, kind: 'dialog', open: false });
      }
    }
  }, true);
  // A guest bridge that ran before this broker already sent its hello into nothing: ask for it.
  document.dispatchEvent(new CustomEvent('ferryx-dialog-hello-request'));
  Object.defineProperty(globalThis, '__ferryxWorld', { value: api, writable: false, configurable: false });
})();
