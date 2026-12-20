(() => {
  const api = globalThis.__ferryxWorld;
  if (!api) throw new Error('the ferryx trusted bridge is not installed in this document');
  const previous = api.picker;
  if (previous && previous.armed) previous.disarm();
  const outlined = { el: null, outline: '' };
  const restore = () => {
    if (outlined.el) outlined.el.style.outline = outlined.outline;
    outlined.el = null;
  };
  const onOver = (event) => {
    if (event.isTrusted !== true) return;
    const target = event.target;
    if (!target || !target.style) return;
    if (outlined.el && outlined.el !== target) restore();
    outlined.outline = target.style.outline;
    outlined.el = target;
    target.style.outline = '2px solid #4c8dff';
  };
  const onOut = (event) => {
    if (outlined.el === event.target) restore();
  };
  // `target` keeps the picked element for the Chromium engine's ref lookup (observe.js
  // `pickRef`), which runs in this same world.
  const state = { armed: true, token: __FERRYX_PICK_TOKEN__, pick: null, target: null };
  // A pick is a click whose press began while the picker was armed. The click that armed it
  // (its press already under way when the picker arrived), or any click whose press the page
  // never saw, goes on to the page and picks nothing: it must not pick the page's root.
  // "Began" is the press's own time (`timeStamp`, the OS event time on the same clock as
  // `performance.now()`), not when it reached the page: an engine can hold a tab's input and hand
  // the page a click made before the picker was installed (F3 r2: a click on the empty page of a
  // tab shown in two hosts, then the pick chord, picked `html#` at once).
  const armedAt = performance.now();
  let pressed = false;
  const onDown = (event) => {
    if (event.isTrusted === true && event.button === 0 && event.timeStamp >= armedAt) {
      pressed = true;
    }
  };
  const onClick = (event) => {
    if (event.isTrusted !== true) return;
    if (!pressed) return;
    pressed = false;
    event.preventDefault();
    event.stopPropagation();
    const target = event.target;
    const rect = target.getBoundingClientRect();
    state.target = target;
    state.pick = JSON.stringify({
      outerHTML: target.outerHTML,
      css: getComputedStyle(target).cssText,
      devicePixelRatio: devicePixelRatio || 1,
      rect: { x: rect.x, y: rect.y, width: rect.width, height: rect.height },
    });
    if (api.post({ v: 1, kind: 'pickReady', token: state.token })) {
      // One pick per arm: stop capturing but keep state.pick for PICKER_READ_SCRIPT.
      detach();
      state.armed = false;
    }
  };
  const detach = () => {
    document.removeEventListener('mouseover', onOver, true);
    document.removeEventListener('mouseout', onOut, true);
    document.removeEventListener('mousedown', onDown, true);
    document.removeEventListener('click', onClick, true);
    restore();
  };
  state.disarm = () => {
    detach();
    state.armed = false;
    state.pick = null;
    state.target = null;
  };
  document.addEventListener('mouseover', onOver, true);
  document.addEventListener('mouseout', onOut, true);
  document.addEventListener('mousedown', onDown, true);
  document.addEventListener('click', onClick, true);
  api.picker = state;
  return 'armed';
})()
