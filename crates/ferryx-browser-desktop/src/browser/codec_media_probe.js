(() => {
  const send = globalThis.ferryxMediaUnsupported;
  if (typeof send !== 'function' || globalThis.__ferryxMediaProbe) return;
  Object.defineProperty(globalThis, '__ferryxMediaProbe', { value: true });
  // Each kind is reported once per page address: a same-document navigation (a single-page app
  // moving to another video) is another page to the user, whose bar Ferryx cleared on the move.
  const sent = new Set();
  const report = (kind) => {
    const key = kind + ' ' + location.href;
    if (sent.has(key)) return;
    sent.add(key);
    try { send.call(globalThis, kind); } catch (_) {}
  };
  // Only a media error says an element failed: MEDIA_ERR_DECODE (3), or
  // MEDIA_ERR_SRC_NOT_SUPPORTED (4, what an H.264/AAC source gives this build). The network
  // state alone is no failure: the resource selection algorithm sets NETWORK_NO_SOURCE as its
  // first step and again while it waits for <source> children, so every element of a page that
  // is still loading reads it until selection has run.
  const failed = (media) => {
    const code = media.error && media.error.code;
    return code === 3 || code === 4;
  };
  // Sources are tried in order and the first playable one ends the search, so an error on the
  // last <source> means none of them could play.
  const lastSource = (source, media) => {
    const sources = media.querySelectorAll(':scope > source');
    return sources[sources.length - 1] === source;
  };
  // Every <source> names a type this engine cannot play. Selection skips such sources without
  // setting media.error, so an element that failed that way before the probe was installed is
  // found by asking the engine about the types.
  const unplayableSources = (media) => {
    if (media.hasAttribute('src')) return false;
    const sources = media.querySelectorAll(':scope > source');
    if (sources.length === 0) return false;
    for (const source of sources) {
      const type = source.getAttribute('type');
      if (!type || media.canPlayType(type) !== '') return false;
    }
    return true;
  };
  document.addEventListener('error', (event) => {
    const target = event.target;
    if (target instanceof HTMLMediaElement) {
      if (failed(target)) report('decode');
    } else if (target instanceof HTMLSourceElement && target.parentElement instanceof HTMLMediaElement) {
      if (lastSource(target, target.parentElement) || failed(target.parentElement)) report('decode');
    }
  }, true);
  // Media that failed before the probe was installed (it is armed once the engine reports the
  // tab, while that tab's first or restored page may already be loading).
  for (const media of document.querySelectorAll('video, audio')) {
    if (failed(media) || unplayableSources(media)) { report('decode'); break; }
  }
  const request = navigator.requestMediaKeySystemAccess;
  if (typeof request === 'function') {
    navigator.requestMediaKeySystemAccess = function (...args) {
      return request.apply(this, args).catch((error) => { report('drm'); throw error; });
    };
  }
})()
