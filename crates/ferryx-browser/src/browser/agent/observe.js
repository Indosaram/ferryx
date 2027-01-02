// Ferryx browser-agent page observer, evaluated as `<this file>(<op json>)` in a tab.
//
// Isolation: in a Chromium engine tab the host runs it in an isolated world, whose globals and
// DOM wrappers the page's scripts cannot see or change. In a system webview tab it shares the
// page's world, so every DOM and builtin function it calls comes from a fresh about:blank frame
// made for the call: page code that overwrites document.querySelector, Element.prototype
// methods, JSON or Array.prototype cannot steer it. The page could still reach the ref store
// there; see the known limit below.
//
// Refs name node identity: `<document token>.<n>`, assigned once per node through a WeakMap and
// never reused. A replaced node gets a new ref and the old ref fails as stale; a new document
// has a new token, so no old ref resolves there.
//
// Values are never read: no input, textarea or password value reaches the result.
//
// Frames: an observe enters every same-origin iframe, frame or object document it can reach
// (`contentDocument`) and lists its elements with refs from the same store, so acting on them
// works as on the top document. A frame whose document is out of reach (another origin) is
// listed with `entered: false` and reason `frame_unsupported`; on Chromium engine tabs the host
// enters such frames itself in their own isolated worlds. A click point inside an entered frame
// is translated to this document's viewport through each frame element's content box.
//
// Before acting on a ref the script checks that the node still has the tag, role and name the
// observe showed (`op.expect`, supplied by the host from its own record of that observe).
//
// Known limit (webview tabs only): reaching the clean realm uses the page's own
// Reflect.apply, createElement, setAttribute and appendChild once per call, and a page that
// hooks the frame's synchronous load or mutation events can reach the new realm before this
// script reads it; the ref store is a non-enumerable window property under a per-run random
// key, which page code can still find. Such a page can steer the call, including that check.
// Chromium engine tabs have neither limit.
(function (input) {
  'use strict';
  // The host's op, copied by own properties onto a null-prototype object before anything
  // reads it: a getter the page put on Object.prototype never answers a missing field.
  var op = Object.create(null);
  var OP_FIELDS = ['op', 'key', 'isolated', 'max', 'ref', 'expect', 'action', 'check', 'mode', 'maxChars', 'selector', 'showHidden', 'fullPage'];
  for (var f = 0; f < OP_FIELDS.length; f += 1) {
    var field = Object.getOwnPropertyDescriptor(input, OP_FIELDS[f]);
    op[OP_FIELDS[f]] = field ? field.value : null;
  }
  var frame = null;
  var P = window;
  if (!op.isolated) {
    try {
      frame = Reflect.apply(Document.prototype.createElement, document, ['iframe']);
      Reflect.apply(Element.prototype.setAttribute, frame, ['style', 'display:none']);
      Reflect.apply(Node.prototype.appendChild, document.documentElement, [frame]);
      var realm = frame.contentWindow;
      if (realm && realm.Reflect && realm.Object && realm.Element && realm.WeakMap) P = realm;
    } catch (error) {
      frame = null;
    }
  }
  var apply = P.Reflect.apply;
  var describe = P.Object.getOwnPropertyDescriptor;
  function part(iface, name, kind) {
    var proto = P[iface] && P[iface].prototype;
    var d = proto && describe(proto, name);
    return d ? d[kind] : undefined;
  }
  function method(iface, name) { return part(iface, name, 'value'); }
  function getter(iface, name) { return part(iface, name, 'get'); }
  function setter(iface, name) { return part(iface, name, 'set'); }
  var EMPTY = [];
  function call(fn, self, args) { return apply(fn, self, args || EMPTY); }
  // A pristine accessor where the engine exposes one, else a plain read.
  function read(get, self, name) { return get ? call(get, self) : self[name]; }
  var defineOwn = P.Object.defineProperty;
  // Own-property writes only: a setter the page put on Array.prototype or Object.prototype
  // never runs.
  function push(list, value) {
    defineOwn(list, list.length, { value: value, writable: true, enumerable: true, configurable: true });
  }
  function own(object, key) {
    var d = object ? describe(object, key) : undefined;
    return d ? d.value : undefined;
  }
  // A null-prototype copy of a literal: the browser reads options dictionaries with plain
  // property gets, which would otherwise reach getters the page put on Object.prototype.
  function dict(source) {
    var out = P.Object.create(null);
    var keys = P.Object.keys(source);
    for (var i = 0; i < keys.length; i += 1) {
      defineOwn(out, keys[i], { value: source[keys[i]], writable: true, enumerable: true, configurable: true });
    }
    return out;
  }

  var M = {
    qsa: method('Document', 'querySelectorAll'), fragQsa: method('DocumentFragment', 'querySelectorAll'),
    elQsa: method('Element', 'querySelectorAll'),
    listLength: getter('NodeList', 'length'), attr: method('Element', 'getAttribute'),
    hasAttr: method('Element', 'hasAttribute'), tag: getter('Element', 'tagName'),
    shadow: getter('Element', 'shadowRoot'), parent: getter('Node', 'parentElement'),
    rect: method('Element', 'getBoundingClientRect'), visible: method('Element', 'checkVisibility'),
    scrollIntoView: method('Element', 'scrollIntoView'), scrollBy: method('Element', 'scrollBy'),
    scrollWidth: getter('Element', 'scrollWidth'), clientWidth: getter('Element', 'clientWidth'),
    createElement: method('Document', 'createElement'), setAttribute: method('Element', 'setAttribute'),
    appendChild: method('Node', 'appendChild'), docEl: getter('Document', 'documentElement'),
    text: getter('Node', 'textContent'), setText: setter('Node', 'textContent'),
    connected: getter('Node', 'isConnected'), contains: method('Node', 'contains'),
    root: method('Node', 'getRootNode'), byId: method('Document', 'getElementById'),
    fragById: method('DocumentFragment', 'getElementById'), fromPoint: method('Document', 'elementFromPoint'),
    shadowFromPoint: method('ShadowRoot', 'elementFromPoint'), remove: method('Element', 'remove'),
    title: getter('Document', 'title'), scrolling: getter('Document', 'scrollingElement'),
    exec: method('Document', 'execCommand'), dispatch: method('EventTarget', 'dispatchEvent'),
    click: method('HTMLElement', 'click'), focus: method('HTMLElement', 'focus'),
    inputType: getter('HTMLInputElement', 'type'), checked: getter('HTMLInputElement', 'checked'),
    options: getter('HTMLSelectElement', 'options'), optionsLength: getter('HTMLOptionsCollection', 'length'),
    optionValue: getter('HTMLOptionElement', 'value'), optionText: getter('HTMLOptionElement', 'text'),
    optionSelected: setter('HTMLOptionElement', 'selected'), editable: getter('HTMLElement', 'isContentEditable'),
    mapGet: method('Map', 'get'), mapSet: method('Map', 'set'), mapDelete: method('Map', 'delete'),
    mapKeys: method('Map', 'keys'), weakGet: method('WeakMap', 'get'), weakSet: method('WeakMap', 'set'),
    deref: method('WeakRef', 'deref'), trim: method('String', 'trim'), replace: method('String', 'replace'),
    slice: method('String', 'slice'), lower: method('String', 'toLowerCase'), split: method('String', 'split'),
    indexOf: method('String', 'indexOf'), toString36: method('Number', 'toString'),
    charCode: method('String', 'charCodeAt'), includes: method('String', 'includes'),
    innerText: getter('HTMLElement', 'innerText'), body: getter('Document', 'body'),
    activeElement: getter('Document', 'activeElement'),
    readyState: getter('Document', 'readyState'),
    rectLeft: getter('DOMRectReadOnly', 'left'), rectTop: getter('DOMRectReadOnly', 'top'),
    rectWidth: getter('DOMRectReadOnly', 'width'), rectHeight: getter('DOMRectReadOnly', 'height'),
  };
  function winGetter(name) {
    var d = describe(P, name);
    if (d && d.get) return d.get;
    return getter('Window', name);
  }
  M.scrollX = winGetter('scrollX');
  M.scrollY = winGetter('scrollY');
  M.innerWidth = winGetter('innerWidth');
  M.innerHeight = winGetter('innerHeight');
  var VALUE_SETTERS = {
    input: setter('HTMLInputElement', 'value'), textarea: setter('HTMLTextAreaElement', 'value'),
    select: setter('HTMLSelectElement', 'value'),
  };
  var VALUE_GETTERS = { input: getter('HTMLInputElement', 'value'), textarea: getter('HTMLTextAreaElement', 'value') };
  var LABELS = { input: 'HTMLInputElement', select: 'HTMLSelectElement', textarea: 'HTMLTextAreaElement', button: 'HTMLButtonElement' };
  var SPACES = new P.RegExp('\\s+', 'g');
  var CANDIDATES = 'a[href],button,input,select,textarea,summary,[role],[contenteditable=""],[contenteditable="true"],[tabindex]';
  var FRAMES = 'iframe,frame,object,embed';
  // Most documents one observe walks (the top document and the frames it enters).
  var MAX_DOCUMENTS = 32;
  M.nodeType = getter('Node', 'nodeType');
  M.ownerDocument = getter('Node', 'ownerDocument');
  M.defaultView = getter('Document', 'defaultView');
  M.clientLeft = getter('Element', 'clientLeft');
  M.clientTop = getter('Element', 'clientTop');
  var FRAME_DOCUMENTS = {
    iframe: getter('HTMLIFrameElement', 'contentDocument'),
    frame: getter('HTMLFrameElement', 'contentDocument'),
    object: getter('HTMLObjectElement', 'contentDocument'),
  };
  function isDocument(node) { return call(M.nodeType, node) === 9; }
  // The document a frame element shows, or null when it is out of reach (another origin, not
  // loaded, an embed).
  function frameDocument(el, tag) {
    var get = FRAME_DOCUMENTS[tag];
    if (!get) return null;
    try {
      var doc = call(get, el);
      return doc && isDocument(doc) ? doc : null;
    } catch (error) {
      return null;
    }
  }
  // The frame element hosting `doc`, or null for this world's top document.
  function hostOf(doc) {
    if (doc === document) return null;
    try {
      var view = call(M.defaultView, doc);
      return view ? view.frameElement : null;
    } catch (error) {
      return null;
    }
  }

  function attr(el, name) { return call(M.attr, el, [name]); }
  function tagOf(el) { return call(M.lower, call(M.tag, el)); }
  function clean(value, max) {
    if (value === null || value === undefined) return '';
    var text = call(M.trim, call(M.replace, '' + value, [SPACES, ' ']));
    return call(M.slice, text, [0, max || 160]);
  }
  function each(list, visit) {
    var length = call(M.listLength, list);
    for (var i = 0; i < length; i += 1) if (visit(list[i]) === false) return false;
    return true;
  }

  function storeFor(create) {
    var held = describe(window, op.key);
    if (held) return held.value;
    if (!create) return null;
    var words = new P.Uint32Array(2);
    var token;
    try {
      P.crypto.getRandomValues(words);
      token = call(M.toString36, words[0], [36]) + call(M.toString36, words[1], [36]);
    } catch (error) {
      token = call(M.toString36, P.Math.floor(P.Math.random() * 4294967296), [36]);
    }
    var store = P.Object.create(null);
    store.doc = token;
    store.next = 1;
    store.ids = new P.WeakMap();
    store.refs = new P.Map();
    P.Object.defineProperty(window, op.key, dict({ value: store }));
    return store;
  }
  function hold(el) { return P.WeakRef ? new P.WeakRef(el) : el; }
  function release(held) { return P.WeakRef ? call(M.deref, held) : held; }
  function refFor(store, el) {
    var ref = call(M.weakGet, store.ids, [el]);
    if (ref === undefined) {
      ref = store.doc + '.' + store.next;
      store.next += 1;
      call(M.weakSet, store.ids, [el, ref]);
    }
    call(M.mapSet, store.refs, [ref, hold(el)]);
    return ref;
  }

  function hiddenSelf(el) {
    if (call(M.hasAttr, el, ['hidden']) || attr(el, 'aria-hidden') === 'true') return true;
    var style = null;
    try { style = call(P.getComputedStyle, P, [el]); } catch (error) { style = null; }
    // Some engines refuse another window's element; the page's own function is the fallback
    // (it only decides which elements are listed).
    if (!style) try { style = window.getComputedStyle(el); } catch (error) { style = null; }
    return !!style && (style.display === 'none' || style.visibility === 'hidden');
  }
  var VISIBILITY_OPTS = dict({ visibilityProperty: true });
  function hidden(el) {
    if (M.visible) {
      try { return !call(M.visible, el, [VISIBILITY_OPTS]); } catch (error) { /* walk below */ }
    }
    for (var node = el; node; node = call(M.parent, node)) if (hiddenSelf(node)) return true;
    return false;
  }

  function roleOf(el, tag) {
    var explicit = attr(el, 'role');
    if (explicit) return call(M.split, call(M.trim, explicit), [' '])[0];
    if (tag === 'a') return 'link';
    if (tag === 'button' || tag === 'summary') return 'button';
    if (tag === 'textarea') return 'textbox';
    if (tag === 'select') return call(M.hasAttr, el, ['multiple']) ? 'listbox' : 'combobox';
    if (tag === 'input') {
      var type = call(M.inputType, el);
      if (type === 'checkbox' || type === 'radio') return type;
      if (type === 'submit' || type === 'button' || type === 'reset' || type === 'image') return 'button';
      if (type === 'range') return 'slider';
      if (type === 'search') return 'searchbox';
      return 'textbox';
    }
    if (M.editable && call(M.editable, el)) return 'textbox';
    return tag;
  }
  function textById(el, ids) {
    var root = call(M.root, el);
    var byId = isDocument(root) ? M.byId : M.fragById;
    var parts = call(M.split, ids, [SPACES]);
    var out = '';
    for (var i = 0; i < parts.length; i += 1) {
      var target = parts[i] && byId ? call(byId, root, [parts[i]]) : null;
      if (target) out += ' ' + call(M.text, target);
    }
    return clean(out);
  }
  function nameOf(el, tag) {
    var by = attr(el, 'aria-labelledby');
    var name = by ? textById(el, by) : '';
    if (!name) name = clean(attr(el, 'aria-label'));
    if (!name && LABELS[tag]) {
      var labels = null;
      try { labels = call(getter(LABELS[tag], 'labels'), el); } catch (error) { labels = null; }
      var joined = '';
      if (labels) each(labels, function (label) { joined += ' ' + call(M.text, label); });
      name = clean(joined);
    }
    if (!name && tag === 'input') {
      var type = call(M.inputType, el);
      if (type === 'submit' || type === 'button' || type === 'reset') name = clean(attr(el, 'value')) || type;
      if (type === 'image') name = clean(attr(el, 'alt'));
    }
    if (!name) name = clean(attr(el, 'title'));
    if (!name) name = clean(attr(el, 'placeholder'));
    if (!name && tag !== 'input' && tag !== 'textarea' && tag !== 'select') name = clean(call(M.text, el));
    return name;
  }
  function checkedOf(el, tag, role) {
    if (tag === 'input' && (role === 'checkbox' || role === 'radio')) return !!call(M.checked, el);
    var aria = attr(el, 'aria-checked');
    if (aria === 'true') return true;
    if (aria === 'false') return false;
    return null;
  }
  // What the host checks before acting on a ref. A text box's name can come from its own
  // content (contenteditable), so it is left out for those roles.
  function fingerprint(el) {
    var tag = tagOf(el);
    var role = roleOf(el, tag);
    var name = role === 'textbox' || role === 'searchbox' ? '' : nameOf(el, tag);
    return tag + '\n' + role + '\n' + name;
  }

  function qsaFor(root) {
    if (isDocument(root)) return M.qsa;
    return call(M.nodeType, root) === 1 ? M.elQsa : M.fragQsa;
  }

  function resolveScopeRoot(store, fallbackRoot) {
    if (typeof op.ref === 'string' && op.ref.length > 0) {
      var found = resolve(store);
      if (!found.ok) return found;
      return { ok: true, root: found.el, scoped: true };
    }
    if (typeof op.selector === 'string' && op.selector.length > 0) {
      var matched;
      try {
        matched = call(M.qsa, document, [op.selector]);
      } catch (error) {
        return fail('selector', 'the snapshot selector is invalid');
      }
      if (!call(M.listLength, matched)) {
        return fail('unknown', 'no element matches snapshot selector');
      }
      return { ok: true, root: matched[0], scoped: true };
    }
    return { ok: true, root: fallbackRoot, scoped: false };
  }

  function observe(store) {
    var elements = [];
    var frames = [];
    var truncated = false;
    var max = op.max || 1000;
    var showHidden = op.showHidden === true;
    var scope = resolveScopeRoot(store, document);
    if (!scope.ok) return scope;
    var roots = [];
    var documents = 1;
    push(roots, scope.root);
    function visitCandidate(el) {
      var tag = tagOf(el);
      if (tag === 'input' && call(M.inputType, el) === 'hidden') return true;
      if (!showHidden && hidden(el)) return true;
      if (elements.length >= max) { truncated = true; return false; }
      var role = roleOf(el, tag);
      push(elements, {
        reference: refFor(store, el), role: role, name: nameOf(el, tag), tagName: tag,
        disabled: call(M.hasAttr, el, ['disabled']) || attr(el, 'aria-disabled') === 'true',
        checked: checkedOf(el, tag, role),
      });
      return true;
    }
    for (var r = 0; r < roots.length; r += 1) {
      var root = roots[r];
      var qsa = qsaFor(root);
      if (call(M.nodeType, root) === 1) {
        var rootShadow = call(M.shadow, root);
        if (rootShadow) push(roots, rootShadow);
        if (call(M.matches, root, [CANDIDATES])) {
          if (visitCandidate(root) === false) break;
        }
      }
      each(call(qsa, root, ['*']), function (el) {
        var shadow = call(M.shadow, el);
        if (shadow) push(roots, shadow);
      });
      each(call(qsa, root, [CANDIDATES]), visitCandidate);
      each(call(qsa, root, [FRAMES]), function (el) {
        if (el === frame) return true;
        var tag = tagOf(el);
        var entry = { kind: tag, title: clean(attr(el, 'title')), src: clean(attr(el, tag === 'object' ? 'data' : 'src'), 2048), entered: false };
        var inner = frameDocument(el, tag);
        if (inner && (showHidden || !hidden(el)) && documents < MAX_DOCUMENTS) {
          documents += 1;
          entry.entered = true;
          push(roots, inner);
        } else if (!inner && tag !== 'embed') {
          entry.reason = 'frame_unsupported';
        }
        push(frames, entry);
      });
    }
    var keys = call(M.mapKeys, store.refs);
    var stale = [];
    for (var step = keys.next(); !step.done; step = keys.next()) {
      var node = release(call(M.mapGet, store.refs, [step.value]));
      if (!node || !call(M.connected, node)) push(stale, step.value);
    }
    for (var s = 0; s < stale.length; s += 1) call(M.mapDelete, store.refs, [stale[s]]);
    return {
      ok: true, url: '' + location.href, title: clean(call(M.title, document), 1024), doc: store.doc,
      elements: elements, frames: frames, truncated: truncated,
    };
  }

  function fail(code, message) { return { ok: false, code: code, message: message }; }

  // Text mode: the page's reading order as lines. Headings `#`..`######`, landmarks
  // `[nav]`, interactive elements `[<ref>] role "name"` (the same refs an observe issues),
  // and visible text runs. Form values are never read; hidden subtrees, scripts and styles are
  // skipped; output stops at `maxChars` with `truncated`.
  var SKIP_TEXT = { script: 1, style: 1, noscript: 1, template: 1, svg: 1, head: 1, iframe: 1, frame: 1, object: 1, embed: 1, input: 1, textarea: 1, select: 1 };
  var LANDMARKS = { nav: 'nav', main: 'main', header: 'banner', footer: 'contentinfo', aside: 'complementary', form: 'form', search: 'search' };
  var LANDMARK_ROLES = { navigation: 'nav', main: 'main', banner: 'banner', contentinfo: 'contentinfo', complementary: 'complementary', form: 'form', search: 'search', region: 'region' };
  var HEADINGS = { h1: 1, h2: 2, h3: 3, h4: 4, h5: 5, h6: 6 };
  // Roles a text line names as one ref; any other `[role]` or `[tabindex]` container is walked.
  var LEAF_ROLES = { link: 1, button: 1, textbox: 1, searchbox: 1, checkbox: 1, radio: 1, combobox: 1, listbox: 1, slider: 1, spinbutton: 1, switch: 1, tab: 1, menuitem: 1, menuitemcheckbox: 1, menuitemradio: 1, option: 1 };
  M.childNodes = getter('Node', 'childNodes');
  M.data = getter('CharacterData', 'data');
  M.matches = method('Element', 'matches');
  function observeText(store) {
    var budget = op.maxChars || 20000;
    var showHidden = op.showHidden === true;
    var scope = resolveScopeRoot(store, call(M.body, document));
    if (!scope.ok) return scope;
    var lines = [];
    var used = 0;
    var truncated = false;
    var run = '';
    var elements = [];
    var frames = 1;
    function emit(line) {
      if (truncated || !line) return;
      if (used + line.length + 1 > budget) {
        var room = budget - used;
        if (room > 1) push(lines, call(M.slice, line, [0, room - 1]));
        truncated = true;
        return;
      }
      push(lines, line);
      used += line.length + 1;
    }
    function flush() {
      var text = clean(run, budget);
      run = '';
      if (text) emit(text);
    }
    function visitElement(child, depth) {
      var tag = tagOf(child);
      var isHidden = depth === 0 && scope.scoped ? hidden(child) : hiddenSelf(child);
      if ((tag === 'iframe' || tag === 'frame') && (showHidden || !isHidden)) {
        var inner = frameDocument(child, tag);
        var innerBody = inner ? call(M.body, inner) : null;
        if (innerBody && frames < MAX_DOCUMENTS) {
          frames += 1;
          flush();
          emit('[frame]');
          walk(innerBody, depth + 1);
          flush();
          emit('[/frame]');
        }
        return;
      }
      if (SKIP_TEXT[tag] && !(tag === 'input' || tag === 'textarea' || tag === 'select')) return;
      if (!showHidden && isHidden) return;
      if (tag === 'input' && call(M.inputType, child) === 'hidden') return;
      var shadow = call(M.shadow, child);
      var role = call(M.matches, child, [CANDIDATES]) ? roleOf(child, tag) : '';
      if ((LEAF_ROLES[role] || SKIP_TEXT[tag]) && role && elements.length < (op.max || 1000)) {
        flush();
        var name = nameOf(child, tag);
        var reference = refFor(store, child);
        // The host records these like an observe's, so a text-mode ref can be acted on.
        push(elements, {
          reference: reference, role: role, name: name, tagName: tag,
          disabled: call(M.hasAttr, child, ['disabled']) || attr(child, 'aria-disabled') === 'true',
          checked: checkedOf(child, tag, role),
        });
        emit('[' + reference + '] ' + role + ' "' + name + '"');
        // A link or button's own text is its name; do not repeat it as a text run.
        if (shadow) walk(shadow, depth + 1);
        return;
      }
      if (SKIP_TEXT[tag]) return;
      var level = HEADINGS[tag];
      if (level) {
        flush();
        emit(call(M.slice, '######', [0, level]) + ' ' + clean(call(M.text, child), 300));
        return;
      }
      var explicit = attr(child, 'role');
      var landmark = explicit ? LANDMARK_ROLES[explicit] : LANDMARKS[tag];
      if (landmark) { flush(); emit('[' + landmark + ']'); }
      var block = tag === 'p' || tag === 'div' || tag === 'li' || tag === 'tr' || tag === 'br' || tag === 'section' || tag === 'article' || landmark;
      if (block) flush();
      if (shadow) walk(shadow, depth + 1);
      walk(child, depth + 1);
      if (block) flush();
    }
    function walk(node, depth) {
      if (truncated || depth > 200) return;
      var kids = call(M.childNodes, node);
      var length = call(M.listLength, kids);
      for (var i = 0; i < length && !truncated; i += 1) {
        var child = kids[i];
        var type = call(M.nodeType, child);
        if (type === 3) { run += ' ' + call(M.data, child); continue; }
        if (type !== 1) continue;
        visitElement(child, depth);
      }
    }
    if (scope.root) {
      if (scope.scoped && call(M.nodeType, scope.root) === 1) {
        visitElement(scope.root, 0);
      } else {
        var rootShadow = call(M.nodeType, scope.root) === 1 ? call(M.shadow, scope.root) : null;
        if (rootShadow) walk(rootShadow, 0);
        walk(scope.root, 0);
      }
    }
    flush();
    var text = '';
    for (var l = 0; l < lines.length; l += 1) text += (l ? '\n' : '') + lines[l];
    return {
      ok: true, url: '' + location.href, title: clean(call(M.title, document), 1024), doc: store.doc,
      elements: elements, frames: [], truncated: truncated, text: text,
    };
  }
  // Read mode (`browser read`): the page's main content, distilled on-device the way a reader
  // view does it. Paragraphs score their ancestors (text length, commas, class/id hints, link
  // density); the best-scoring container (or its enclosing <article>) is rendered as markdown or
  // plain text with headings, lists, links, code and tables, while navigation, sidebars, footers,
  // share/comment/ad blocks, forms, hidden subtrees and executable elements are dropped. A page
  // with no such container is read as best-effort body text with page chrome removed, and the
  // result says so in `note`. Only text, attributes and resolved URLs are read: nothing is
  // parsed, inserted or run, links keep only http(s)/mailto targets, and form values never reach
  // the result.
  var READ_SKIP = dict({ script: 1, style: 1, noscript: 1, template: 1, svg: 1, canvas: 1, head: 1, iframe: 1, frame: 1, object: 1, embed: 1, input: 1, textarea: 1, select: 1, button: 1, form: 1, dialog: 1, video: 1, audio: 1, map: 1 });
  var READ_CHROME = dict({ nav: 1, aside: 1, footer: 1 });
  var READ_CHROME_ROLES = dict({ navigation: 1, banner: 1, contentinfo: 1, complementary: 1, search: 1, dialog: 1, alertdialog: 1, menu: 1, menubar: 1, toolbar: 1, tablist: 1 });
  var READ_BLOCKS = dict({ address: 1, article: 1, center: 1, dd: 1, details: 1, div: 1, dl: 1, dt: 1, figcaption: 1, figure: 1, header: 1, li: 1, main: 1, section: 1, summary: 1, td: 1, th: 1 });
  var READ_NEGATIVE = new P.RegExp('(^|[\\s_-])(nav|navbar|navigation|menu|footer|sidebar|comments?|related|share|sharing|social|promo|ads?|advert|advertisement|sponsored|cookie|consent|breadcrumbs?|subscribe|newsletter|popup|modal|widget|masthead|toc)([\\s_-]|$)', 'i');
  var READ_POSITIVE = new P.RegExp('(^|[\\s_-])(article|content|entry|post|story|main|body|text|prose|blog)([\\s_-]|$)', 'i');
  var READ_URL_ESCAPES = [[new P.RegExp('\\(', 'g'), '%28'], [new P.RegExp('\\)', 'g'), '%29'], [new P.RegExp('\\s', 'g'), '%20']];
  var READ_LABEL = new P.RegExp('([\\[\\]])', 'g');
  var READ_PIPE = new P.RegExp('\\|', 'g');
  var READ_LINES = new P.RegExp('\\n', 'g');
  // Page text that looks like markup stays text when the markdown is rendered.
  var READ_ANGLE = new P.RegExp('<', 'g');
  // Paragraph text an article container must hold; below it the page is read best-effort.
  var READ_ARTICLE_CHARS = 200;
  var READ_UNBOUNDED = 1000000000;
  M.test = method('RegExp', 'test');
  M.href = getter('HTMLAnchorElement', 'href');
  M.imgSrc = getter('HTMLImageElement', 'src');
  var READ_PARA_TAGS = dict({ p: 1, pre: 1, blockquote: 1, td: 1 });
  var READ_LEAD_WS = new P.RegExp('^\\s');
  var READ_TRAIL_WS = new P.RegExp('\\s$');
  function readText(el) { return clean(call(M.text, el), READ_UNBOUNDED); }
  function classIdOf(el) {
    var cls = attr(el, 'class') || '';
    var id = attr(el, 'id') || '';
    if (!cls && !id) return '';
    return cls + ' ' + id;
  }
  // Page chrome: navigation, sidebars, footers, menus and blocks whose class or id names them
  // (unless it also names content). `strict` also drops <header>, for the best-effort read of a
  // whole body, where the header is the site's banner rather than an article's.
  function isChrome(el, tag, strict) {
    if (READ_CHROME[tag] || (strict && tag === 'header')) return true;
    var role = attr(el, 'role');
    if (role && READ_CHROME_ROLES[call(M.lower, call(M.trim, role))]) return true;
    var hint = classIdOf(el);
    return !!hint && call(M.test, READ_NEGATIVE, [hint]) && !call(M.test, READ_POSITIVE, [hint]);
  }
  function initialScore(el, tag) {
    var score = 0;
    if (tag === 'article' || tag === 'main' || attr(el, 'role') === 'main') score += 10;
    else if (tag === 'div' || tag === 'section') score += 5;
    else if (tag === 'pre' || tag === 'td' || tag === 'blockquote') score += 3;
    else if (tag === 'ol' || tag === 'ul' || tag === 'dl' || tag === 'li' || tag === 'form' || tag === 'address') score -= 3;
    var hint = classIdOf(el);
    if (hint) {
      if (call(M.test, READ_POSITIVE, [hint])) score += 25;
      if (call(M.test, READ_NEGATIVE, [hint])) score -= 25;
    }
    return score;
  }
  // The element holding the page's main content, or null when no container holds enough
  // paragraph text to count as an article. Single-pass iterative post-order DFS accumulates exact
  // whitespace-collapsed text lengths, comma counts, and descendant <a> link lengths in O(N)
  // without repeated ancestor chrome walks or subtree `textContent`/`querySelectorAll` scans.
  function mainContent(body) {
    var scores = new P.Map();
    var heldByNode = new P.Map();
    var candidates = [];

    var sNode = new P.Array();
    var sKids = new P.Array();
    var sIdx = new P.Array();
    var sLen = new P.Array();
    var sTag = new P.Array();
    var sChrome = new P.Array();
    var sTextLen = new P.Array();
    var sLeadWs = new P.Array();
    var sTrailWs = new P.Array();
    var sLinkLen = new P.Array();
    var sCommas = new P.Array();
    var sHeld = new P.Array();

    var rootKids = call(M.childNodes, body);
    sNode[0] = body;
    sKids[0] = rootKids;
    sIdx[0] = 0;
    sLen[0] = call(M.listLength, rootKids);
    sTag[0] = tagOf(body);
    sChrome[0] = false;
    sTextLen[0] = 0;
    sLeadWs[0] = false;
    sTrailWs[0] = false;
    sLinkLen[0] = 0;
    sCommas[0] = 0;
    sHeld[0] = 0;
    var sp = 0;

    while (sp >= 0) {
      var idx = sIdx[sp];
      if (idx < sLen[sp]) {
        var child = sKids[sp][idx];
        sIdx[sp] = idx + 1;
        var type = call(M.nodeType, child);
        if (type === 3 || type === 4) {
          var data = '' + call(M.data, child);
          var dataLen = data.length;
          if (dataLen > 0) {
            var cleaned = call(M.trim, call(M.replace, data, [SPACES, ' ']));
            var tLen = cleaned.length;
            if (tLen > 0) {
              var tLeadWs = tLen !== dataLen && call(M.test, READ_LEAD_WS, [data]);
              var tTrailWs = tLen !== dataLen && call(M.test, READ_TRAIL_WS, [data]);
              if (sTextLen[sp] === 0) {
                sLeadWs[sp] = sLeadWs[sp] || tLeadWs;
                sTextLen[sp] = tLen;
              } else {
                sTextLen[sp] += tLen + (sTrailWs[sp] || tLeadWs ? 1 : 0);
              }
              sTrailWs[sp] = tTrailWs;
              if (call(M.indexOf, cleaned, [',']) !== -1) {
                sCommas[sp] += call(M.split, cleaned, [',']).length - 1;
              }
            } else {
              if (sTextLen[sp] === 0) sLeadWs[sp] = true;
              sTrailWs[sp] = true;
            }
          }
        } else if (type === 1) {
          var cTag = tagOf(child);
          var cKids = call(M.childNodes, child);
          var nextSp = sp + 1;
          sNode[nextSp] = child;
          sKids[nextSp] = cKids;
          sIdx[nextSp] = 0;
          sLen[nextSp] = call(M.listLength, cKids);
          sTag[nextSp] = cTag;
          sChrome[nextSp] = sChrome[sp] || isChrome(child, cTag, false);
          sTextLen[nextSp] = 0;
          sLeadWs[nextSp] = false;
          sTrailWs[nextSp] = false;
          sLinkLen[nextSp] = 0;
          sCommas[nextSp] = 0;
          sHeld[nextSp] = 0;
          sp = nextSp;
        }
      } else {
        var node = sNode[sp];
        var tag = sTag[sp];
        var nTextLen = sTextLen[sp];
        var nLeadWs = sLeadWs[sp];
        var nTrailWs = sTrailWs[sp];
        var nLinkLen = sLinkLen[sp];
        var nCommas = sCommas[sp];
        var nHeld = sHeld[sp];

        if (sp > 0 && !sChrome[sp] && READ_PARA_TAGS[tag] && nTextLen >= 25 && !hidden(node)) {
          nHeld += nTextLen;
          var pScore = (nCommas + 1) + (nTextLen >= 300 ? 3 : nTextLen >= 200 ? 2 : nTextLen >= 100 ? 1 : 0);
          for (var level = 1; level <= 3 && sp - level >= 0; level += 1) {
            var anc = sNode[sp - level];
            var entry = call(M.mapGet, scores, [anc]);
            if (entry === undefined) {
              entry = { el: anc, score: initialScore(anc, sTag[sp - level]), density: 1 };
              call(M.mapSet, scores, [anc, entry]);
              push(candidates, entry);
            }
            entry.score += pScore / level;
          }
        }

        var scored = call(M.mapGet, scores, [node]);
        if (scored !== undefined) {
          scored.density = nTextLen === 0 ? 1 : nLinkLen / nTextLen;
          call(M.mapSet, heldByNode, [node, nHeld]);
        } else if (tag === 'article' && nHeld > 0) {
          call(M.mapSet, heldByNode, [node, nHeld]);
        }

        if (sp > 0) {
          var parentSp = sp - 1;
          if (nTextLen > 0) {
            if (sTextLen[parentSp] === 0) {
              sLeadWs[parentSp] = sLeadWs[parentSp] || nLeadWs;
              sTextLen[parentSp] = nTextLen;
            } else {
              sTextLen[parentSp] += nTextLen + (sTrailWs[parentSp] || nLeadWs ? 1 : 0);
            }
            sTrailWs[parentSp] = nTrailWs;
          } else if (nLeadWs || nTrailWs) {
            if (sTextLen[parentSp] === 0) sLeadWs[parentSp] = true;
            sTrailWs[parentSp] = true;
          }
          sCommas[parentSp] += nCommas;
          sLinkLen[parentSp] += nLinkLen + (tag === 'a' ? nTextLen : 0);
          sHeld[parentSp] += nHeld;
        }
        sp -= 1;
      }
    }

    var best = null;
    var bestScore = 0;
    for (var c = 0; c < candidates.length; c += 1) {
      var weighted = candidates[c].score * (1 - candidates[c].density);
      if (weighted > bestScore) { best = candidates[c].el; bestScore = weighted; }
    }
    if (!best) return null;
    // An article's title and byline sit beside its body inside the <article>.
    for (var up = best; up && up !== body; up = call(M.parent, up)) {
      if (tagOf(up) === 'article') { best = up; break; }
    }
    var held = call(M.mapGet, heldByNode, [best]) || 0;
    return held >= READ_ARTICLE_CHARS ? best : null;
  }
  function safeUrl(url) {
    var text = '' + (url || '');
    var lower = call(M.lower, text);
    var allowed = call(M.indexOf, lower, ['https:']) === 0 || call(M.indexOf, lower, ['http:']) === 0 || call(M.indexOf, lower, ['mailto:']) === 0;
    if (!allowed) return '';
    for (var i = 0; i < READ_URL_ESCAPES.length; i += 1) text = call(M.replace, text, READ_URL_ESCAPES[i]);
    return text;
  }
  // Renders `root` as blocks of markdown (or plain text), at most `budget` characters.
  function render(root, markdown, strict, budget) {
    var blocks = [];
    var used = 0;
    var truncated = false;
    var run = '';
    var page = call(M.split, '' + location.href, ['#'])[0] + '#';
    function emit(block) {
      if (truncated || !block) return;
      if (used + block.length + 2 > budget) {
        var room = budget - used;
        if (room > 1) push(blocks, call(M.slice, block, [0, room - 1]));
        truncated = true;
        return;
      }
      push(blocks, block);
      used += block.length + 2;
    }
    // A text node's characters; in markdown a `<` is escaped so page text never becomes HTML.
    function textOf(node) {
      var data = '' + call(M.data, node);
      return markdown ? call(M.replace, data, [READ_ANGLE, '\\<']) : data;
    }
    function flush() {
      var text = clean(run, READ_UNBOUNDED);
      run = '';
      if (text) emit(text);
    }
    function skip(el, tag) {
      return !!READ_SKIP[tag] || hiddenSelf(el) || (el !== root && isChrome(el, tag, strict));
    }
    function link(el, text) {
      var href = safeUrl(call(M.href, el));
      if (!markdown || !href || call(M.indexOf, href, [page]) === 0) return text;
      return '[' + call(M.replace, text, [READ_LABEL, '\\$1']) + '](' + href + ')';
    }
    function image(el) {
      var alt = clean(attr(el, 'alt'), 200);
      var src = safeUrl(call(M.imgSrc, el));
      return markdown && alt && src ? ' ![' + call(M.replace, alt, [READ_LABEL, '\\$1']) + '](' + src + ') ' : '';
    }
    // One element's inline text with its markdown emphasis, code and link.
    function inlineNode(el, tag, depth) {
      if (tag === 'br') return ' ';
      if (tag === 'img') return image(el);
      var inner = inline(el, depth + 1);
      if (READ_BLOCKS[tag]) return ' ' + inner + ' ';
      if (tag === 'a') {
        var label = clean(inner, READ_UNBOUNDED);
        return label ? link(el, label) : '';
      }
      if (!markdown) return inner;
      // Code spans show their characters verbatim, so they take the raw text, unescaped.
      if (tag === 'code' || tag === 'kbd' || tag === 'samp') {
        var code = readText(el);
        return code ? '`' + code + '`' : '';
      }
      var text = clean(inner, READ_UNBOUNDED);
      if (!text) return inner;
      if (tag === 'strong' || tag === 'b') return '**' + text + '**';
      if (tag === 'em' || tag === 'i') return '_' + text + '_';
      return inner;
    }
    function inline(node, depth) {
      var out = '';
      if (depth > 200) return out;
      var kids = call(M.childNodes, node);
      var length = call(M.listLength, kids);
      for (var i = 0; i < length; i += 1) {
        var child = kids[i];
        var type = call(M.nodeType, child);
        if (type === 3) { out += textOf(child); continue; }
        if (type !== 1) continue;
        var tag = tagOf(child);
        if (!skip(child, tag)) out += inlineNode(child, tag, depth);
      }
      return out;
    }
    function list(el, ordered, indent) {
      var out = '';
      var n = 1;
      var pad = call(M.slice, '                ', [0, indent * 2]);
      each(call(M.childNodes, el), function (item) {
        if (call(M.nodeType, item) !== 1 || tagOf(item) !== 'li' || skip(item, 'li')) return true;
        var text = '';
        var nested = '';
        each(call(M.childNodes, item), function (part) {
          var type = call(M.nodeType, part);
          if (type === 3) { text += textOf(part); return true; }
          if (type !== 1) return true;
          var tag = tagOf(part);
          if (skip(part, tag)) return true;
          if ((tag === 'ul' || tag === 'ol') && indent < 8) {
            var sub = list(part, tag === 'ol', indent + 1);
            if (sub) nested += '\n' + sub;
          } else {
            text += inlineNode(part, tag, 0);
          }
          return true;
        });
        text = clean(text, READ_UNBOUNDED);
        if (!text && !nested) return true;
        out += (out ? '\n' : '') + pad + (ordered ? n + '. ' : '- ') + text + nested;
        n += 1;
        return true;
      });
      return out;
    }
    function table(el) {
      var out = '';
      var rows = 0;
      each(call(M.elQsa, el, ['tr']), function (row) {
        var cells = '';
        var count = 0;
        each(call(M.childNodes, row), function (cell) {
          if (call(M.nodeType, cell) !== 1) return true;
          var tag = tagOf(cell);
          if ((tag !== 'td' && tag !== 'th') || skip(cell, tag)) return true;
          var text = call(M.replace, clean(inline(cell, 0), READ_UNBOUNDED), [READ_PIPE, '\\|']);
          cells += (count ? ' | ' : '') + text;
          count += 1;
          return true;
        });
        if (!count) return true;
        out += (out ? '\n' : '') + (markdown ? '| ' + cells + ' |' : cells);
        if (markdown && rows === 0) {
          var rule = '|';
          for (var k = 0; k < count; k += 1) rule += ' --- |';
          out += '\n' + rule;
        }
        rows += 1;
        return true;
      });
      return out;
    }
    function walk(node, depth) {
      if (truncated || depth > 200) return;
      var kids = call(M.childNodes, node);
      var length = call(M.listLength, kids);
      for (var i = 0; i < length && !truncated; i += 1) {
        var child = kids[i];
        var type = call(M.nodeType, child);
        if (type === 3) { run += textOf(child); continue; }
        if (type !== 1) continue;
        var tag = tagOf(child);
        if (skip(child, tag)) continue;
        var level = HEADINGS[tag];
        if (level) {
          flush();
          var heading = clean(inline(child, depth + 1), READ_UNBOUNDED);
          if (heading) emit(markdown ? call(M.slice, '######', [0, level]) + ' ' + heading : heading);
        } else if (tag === 'p') {
          flush();
          emit(clean(inline(child, depth + 1), READ_UNBOUNDED));
        } else if (tag === 'ul' || tag === 'ol') {
          flush();
          emit(list(child, tag === 'ol', 0));
        } else if (tag === 'pre') {
          flush();
          var code = call(M.trim, '' + call(M.text, child));
          if (code) emit(markdown ? '```\n' + code + '\n```' : code);
        } else if (tag === 'table') {
          flush();
          emit(table(child));
        } else if (tag === 'blockquote') {
          flush();
          var start = blocks.length;
          walk(child, depth + 1);
          flush();
          if (markdown) {
            for (var b = start; b < blocks.length; b += 1) blocks[b] = '> ' + call(M.replace, blocks[b], [READ_LINES, '\n> ']);
          }
        } else if (tag === 'hr') {
          flush();
          if (markdown) emit('---');
        } else if (READ_BLOCKS[tag]) {
          flush();
          walk(child, depth + 1);
          flush();
        } else {
          run += inlineNode(child, tag, depth);
        }
      }
    }
    walk(root, 0);
    flush();
    return { blocks: blocks, truncated: truncated };
  }
  function metaContent(selector) {
    var found = call(M.qsa, document, [selector]);
    return call(M.listLength, found) ? clean(attr(found[0], 'content'), 300) : '';
  }
  // The article's author line: a `.byline`/`.author`/`rel=author` element (preferring one inside
  // the article) or the author meta tag. `shown` is true when the rendered article already holds it.
  function bylineOf(root) {
    var fallback = null;
    var found = call(M.qsa, document, ['.byline,.author,[rel="author"],[itemprop="author"]']);
    var length = call(M.listLength, found);
    for (var i = 0; i < length; i += 1) {
      var text = readText(found[i]);
      if (!text || text.length > 120 || hidden(found[i])) continue;
      if (call(M.contains, root, [found[i]])) return { text: text, shown: true };
      if (!fallback && !insideChrome(found[i], call(M.body, document))) fallback = { text: text, shown: false };
    }
    if (fallback) return fallback;
    var meta = metaContent('meta[name="author"]');
    return meta ? { text: meta, shown: false } : null;
  }
  function readPage() {
    var markdown = op.mode === 'markdown';
    if (!markdown && op.mode !== 'text') return fail('unsupported', 'unknown read format');
    var budget = op.maxChars || 20000;
    var title = clean(call(M.title, document), 1024) || metaContent('meta[property="og:title"]');
    var result = { ok: true, url: '' + location.href, title: title, byline: null, content: '', truncated: false, distilled: false, note: null };
    var body = call(M.body, document);
    if (!body) {
      result.note = 'the page has no body to read';
      return result;
    }
    var root = mainContent(body);
    var rendered = render(root || body, markdown, !root, budget);
    // A page that is all chrome still reads as something rather than nothing.
    if (!root && !rendered.blocks.length) rendered = render(body, markdown, false, budget);
    var head = '';
    if (root) {
      var hasTitle = tagOf(root) === 'h1' || call(M.listLength, call(M.elQsa, root, ['h1'])) > 0;
      if (title && !hasTitle) head += (markdown ? '# ' : '') + title + '\n\n';
      var byline = bylineOf(root);
      if (byline) {
        result.byline = byline.text;
        if (!byline.shown) head += (markdown ? '_' + byline.text + '_' : byline.text) + '\n\n';
      }
    } else {
      result.note = 'no main article was found; this is best-effort page text with navigation and page chrome removed';
    }
    var content = head;
    for (var i = 0; i < rendered.blocks.length; i += 1) content += (i ? '\n\n' : '') + rendered.blocks[i];
    result.content = call(M.slice, content, [0, budget]);
    result.truncated = rendered.truncated || content.length > budget;
    result.distilled = !!root;
    return result;
  }
  function resolve(store) {
    var ref = '' + op.ref;
    var dot = call(M.indexOf, ref, ['.']);
    if (dot < 0 || call(M.slice, ref, [0, dot]) !== store.doc) {
      return fail('stale', 'the ref belongs to another document; observe again');
    }
    var held = call(M.mapGet, store.refs, [ref]);
    if (held === undefined) return fail('unknown', 'no element has this ref');
    var el = release(held);
    if (!el || !call(M.connected, el)) return fail('stale', 'the element was removed or replaced; observe again');
    if (typeof op.expect === 'string' && fingerprint(el) !== op.expect) {
      return fail('changed', 'the element changed since the observe; observe again');
    }
    return { ok: true, el: el };
  }

  function fire(el, type, kind, extra) {
    var Ctor = P[kind] || P.Event;
    var quiet = own(extra, 'quiet') === true;
    var options = dict({ bubbles: !quiet, cancelable: !quiet, composed: true });
    var names = ['detail', 'key', 'data'];
    for (var i = 0; i < names.length; i += 1) {
      var value = own(extra, names[i]);
      if (value !== undefined) defineOwn(options, names[i], { value: value, enumerable: true });
    }
    return call(M.dispatch, el, [new Ctor(type, options)]);
  }
  function reveal(el) {
    if (M.scrollIntoView) call(M.scrollIntoView, el, [dict({ behavior: 'instant', block: 'center', inline: 'center' })]);
  }
  function focus(el) { if (M.focus) try { call(M.focus, el); } catch (error) { /* not focusable */ } }
  // The pristine HTMLElement click (the page's own may be replaced); an SVG or MathML element
  // has none, so it gets a dispatched click event.
  function activate(el) {
    try {
      call(M.click, el);
    } catch (error) {
      fire(el, 'click', 'MouseEvent');
    }
  }
  function setValue(el, tag, value) {
    var set = VALUE_SETTERS[tag];
    if (set) {
      call(set, el, [value]);
    } else if (M.editable && call(M.editable, el)) {
      call(M.setText, el, [value]);
    } else {
      return false;
    }
    fire(el, 'input', 'InputEvent');
    fire(el, 'change', 'Event');
    return true;
  }
  function typeInto(el, tag, text) {
    focus(el);
    var set = tag === 'select' ? undefined : VALUE_SETTERS[tag];
    var current = set ? '' + call(VALUE_GETTERS[tag], el) : '';
    for (var i = 0; i < text.length; i += 1) {
      // One key per code point: a surrogate pair stays together.
      var code = call(M.charCode, text, [i]);
      var ch = call(M.slice, text, [i, code >= 0xd800 && code <= 0xdbff ? i + 2 : i + 1]);
      i += ch.length - 1;
      fire(el, 'keydown', 'KeyboardEvent', { key: ch });
      fire(el, 'keypress', 'KeyboardEvent', { key: ch });
      if (set) {
        current += ch;
        call(set, el, [current]);
        fire(el, 'input', 'InputEvent', { data: ch });
      } else if (M.editable && call(M.editable, el) && M.exec) {
        call(M.exec, document, ['insertText', false, ch]);
      }
      fire(el, 'keyup', 'KeyboardEvent', { key: ch });
    }
    if (set) fire(el, 'change', 'Event');
  }
  function select(el, value) {
    var options = call(M.options, el);
    var length = read(M.optionsLength, options, 'length');
    for (var i = 0; i < length; i += 1) {
      var option = options[i];
      if (call(M.optionValue, option) === value || clean(call(M.optionText, option)) === value) {
        call(M.optionSelected, option, [true]);
        fire(el, 'input', 'InputEvent');
        fire(el, 'change', 'Event');
        return true;
      }
    }
    return false;
  }
  // Offset of a frame element's content box (inside its border and padding) in its document.
  function contentOffset(host) {
    var rect = call(M.rect, host);
    var style = null;
    try { style = call(P.getComputedStyle, P, [host]); } catch (error) { style = null; }
    var padLeft = style ? P.parseFloat(style.paddingLeft) || 0 : 0;
    var padTop = style ? P.parseFloat(style.paddingTop) || 0 : 0;
    return {
      x: read(M.rectLeft, rect, 'left') + call(M.clientLeft, host) + padLeft,
      y: read(M.rectTop, rect, 'top') + call(M.clientTop, host) + padTop,
    };
  }
  function point(el) {
    reveal(el);
    var rect = call(M.rect, el);
    var width = read(M.rectWidth, rect, 'width');
    var height = read(M.rectHeight, rect, 'height');
    if (!(width > 0 && height > 0) || !M.fromPoint) return null;
    var x = read(M.rectLeft, rect, 'left') + width / 2;
    var y = read(M.rectTop, rect, 'top') + height / 2;
    var doc = call(M.ownerDocument, el);
    var root = call(M.root, el);
    var hit = root !== doc && M.shadowFromPoint
      ? call(M.shadowFromPoint, root, [x, y])
      : call(M.fromPoint, doc, [x, y]);
    if (!hit || !(hit === el || call(M.contains, el, [hit]))) return null;
    // Up through each entered frame to this world's top document: the point moves by the frame
    // element's content box, and the frame element itself must be what is hit there.
    for (var host = hostOf(doc), depth = 0; host && depth < MAX_DOCUMENTS; depth += 1) {
      var offset = contentOffset(host);
      x += offset.x;
      y += offset.y;
      doc = call(M.ownerDocument, host);
      if (call(M.fromPoint, doc, [x, y]) !== host) return null;
      host = hostOf(doc);
    }
    return { x: x, y: y };
  }
  // Whether `el` has the focus of its document and every frame up to this world's top one.
  function focused(el) {
    var doc = call(M.ownerDocument, el);
    if (read(M.activeElement, doc, 'activeElement') !== el) return false;
    for (var host = hostOf(doc), depth = 0; host && depth < MAX_DOCUMENTS; depth += 1) {
      doc = call(M.ownerDocument, host);
      if (read(M.activeElement, doc, 'activeElement') !== host) return false;
      host = hostOf(doc);
    }
    return true;
  }

  function act(store) {
    var found = resolve(store);
    if (!found.ok) return found;
    var el = found.el;
    var tag = tagOf(el);
    var action = op.action;
    function arg(name) { return own(action, name); }
    if ((arg('type') === 'fill' || arg('type') === 'type' || arg('type') === 'credentialCheck') &&
        tag === 'input' && call(M.inputType, el) === 'password') {
      return fail('BROWSER_CREDENTIAL_BLOCKED', 'password fields require `ferryx browser vault`; raw credential access is blocked');
    }
    switch (arg('type')) {
      case 'credentialCheck': return { ok: true };
      // Focus the resolved element and prove the focus stayed on it. Trusted text insertion
      // writes wherever the focus is, so a page that moves focus in a handler must not be
      // able to redirect a write meant for the authorised element.
      case 'focusBind':
        focus(el);
        if (!focused(el)) {
          return fail('BROWSER_FOCUS_REDIRECTED', 'the page moved focus away from the addressed element');
        }
        return { ok: true };
      case 'point': return { ok: true, point: point(el) };
      case 'click': reveal(el); activate(el); break;
      case 'dblclick': reveal(el); fire(el, 'dblclick', 'MouseEvent', { detail: 2 }); break;
      case 'hover':
        fire(el, 'mouseover', 'MouseEvent');
        fire(el, 'mouseenter', 'MouseEvent', { quiet: true });
        fire(el, 'mousemove', 'MouseEvent');
        break;
      case 'focus': focus(el); break;
      case 'fill':
        focus(el);
        if (!setValue(el, tag, '' + arg('value'))) return fail('unsupported', 'the element takes no text');
        break;
      case 'check':
      case 'uncheck': {
        var want = arg('type') === 'check';
        var role = roleOf(el, tag);
        var state = checkedOf(el, tag, role);
        if (state === null) return fail('unsupported', 'the element has no checked state');
        if (state !== want) activate(el);
        break;
      }
      case 'scrollIntoView': reveal(el); break;
      case 'select':
        if (tag !== 'select') return fail('unsupported', 'the element is not a select');
        if (!select(el, '' + arg('value'))) return fail('noOption', 'no option has this value or text');
        break;
      case 'scroll':
        if (M.scrollBy) call(M.scrollBy, el, [dict({ left: arg('x') || 0, top: arg('y') || 0, behavior: 'instant' })]);
        break;
      case 'type': typeInto(el, tag, '' + arg('text')); break;
      case 'secretFill': {
        if (!op.isolated) return fail('unsupported', 'secret fill requires an isolated world');
        focus(el);
        if (!setValue(el, tag, '' + arg('value'))) return fail('unsupported', 'the element takes no text');
        break;
      }
      case 'secretType': {
        if (!op.isolated) return fail('unsupported', 'secret type requires an isolated world');
        typeInto(el, tag, '' + arg('text'));
        break;
      }
      case 'upload': {
        if (tag !== 'input' || call(M.lower, '' + (call(M.inputType, el) || '')) !== 'file') {
          return fail('unsupported', 'the element is not a file input');
        }
        var rawB64 = '' + (arg('base64') || '');
        var fileName = '' + (arg('name') || 'upload.bin');
        var fileMime = '' + (arg('mime') || 'application/octet-stream');
        var bin = P.atob(rawB64);
        var bytes = new P.Uint8Array(bin.length);
        for (var i = 0; i < bin.length; i += 1) bytes[i] = call(M.charCode, bin, [i]);
        var file = new P.File([bytes], fileName, dict({ type: fileMime }));
        var dt = new P.DataTransfer();
        dt.items.add(file);
        var filesDesc = P.Object.getOwnPropertyDescriptor(P.HTMLInputElement.prototype, 'files');
        if (!filesDesc || !filesDesc.set) {
          return fail('unsupported', 'file input assignment is unavailable in this webview');
        }
        call(filesDesc.set, el, [dt.files]);
        fire(el, 'input', 'Event');
        fire(el, 'change', 'Event');
        break;
      }
      default: return fail('unsupported', 'unknown action');
    }
    return { ok: true };
  }

  // Whether the page now shows the state an act's postcondition names. Reads only: it never
  // creates the ref store.
  function check() {
    var value = '' + own(op.check, 'value');
    switch (own(op.check, 'kind')) {
      case 'text': {
        var body = call(M.body, document);
        var text = body ? (M.innerText ? call(M.innerText, body) : call(M.text, body)) : '';
        return { ok: true, matched: call(M.includes, '' + (text || ''), [value]) };
      }
      case 'selector':
        try {
          return { ok: true, matched: call(M.listLength, call(M.qsa, document, [value])) > 0 };
        } catch (error) {
          return fail('selector', 'the postcondition selector is invalid');
        }
      case 'url': return { ok: true, matched: call(M.includes, '' + location.href, [value]) };
      case 'load': {
        var state = call(M.readyState, document);
        return { ok: true, matched: value === 'complete' ? state === 'complete' : state !== 'loading' };
      }
      default: return fail('unsupported', 'unknown postcondition');
    }
  }

  function rectOf(store) {
    var found = resolve(store);
    if (!found.ok) return found;
    var el = found.el;
    var r = call(M.rect, el);
    var x = read(M.rectLeft, r, 'left');
    var y = read(M.rectTop, r, 'top');
    var width = read(M.rectWidth, r, 'width');
    var height = read(M.rectHeight, r, 'height');
    if (!(width > 0 && height > 0)) {
      return fail('unsupported', 'the addressed element has no visible bounding box');
    }
    var doc = call(M.ownerDocument, el);
    for (var host = hostOf(doc), depth = 0; host && depth < MAX_DOCUMENTS; depth += 1) {
      var offset = contentOffset(host);
      x += offset.x;
      y += offset.y;
      doc = call(M.ownerDocument, host);
      host = hostOf(doc);
    }
    var rawSx = read(M.scrollX, window, 'scrollX');
    var rawSy = read(M.scrollY, window, 'scrollY');
    var sx = typeof rawSx === 'number' ? rawSx : 0;
    var sy = typeof rawSy === 'number' ? rawSy : 0;
    return {
      ok: true,
      url: '' + location.href,
      rect: {
        x: x,
        y: y,
        width: width,
        height: height,
        pageX: x + sx,
        pageY: y + sy,
      },
    };
  }

  var OVERLAY_ID = '__ferryx_agent_overlay';

  function clearAnnotations() {
    var existing = call(M.byId, document, [OVERLAY_ID]);
    if (existing && M.remove) {
      try { call(M.remove, existing); } catch (error) { /* already removed */ }
    }
    return { ok: true };
  }

  function badgeLabelFor(reference, index) {
    var dot = call(M.indexOf, reference, ['.']);
    if (dot >= 0) {
      var suffix = call(M.slice, reference, [dot + 1]);
      if (suffix) return 'e' + suffix;
    }
    return 'e' + (index + 1);
  }

  function annotate(store) {
    clearAnnotations();
    var docEl = call(M.docEl, document);
    if (!docEl) return { ok: true, count: 0 };
    var fullPage = op.fullPage === true;
    var max = op.max || 1000;
    var rawSx = read(M.scrollX, window, 'scrollX');
    var rawSy = read(M.scrollY, window, 'scrollY');
    var rawVw = read(M.innerWidth, window, 'innerWidth');
    var rawVh = read(M.innerHeight, window, 'innerHeight');
    var sx = typeof rawSx === 'number' ? rawSx : 0;
    var sy = typeof rawSy === 'number' ? rawSy : 0;
    var vw = typeof rawVw === 'number' ? rawVw : 0;
    var vh = typeof rawVh === 'number' ? rawVh : 0;
    var container = call(M.createElement, document, ['div']);
    call(M.setAttribute, container, ['id', OVERLAY_ID]);
    call(M.setAttribute, container, ['data-ferryx-agent-overlay', '1']);
    call(M.setAttribute, container, [
      'style',
      (fullPage ? 'position:absolute;top:0;left:0;width:100%;height:100%;' : 'position:fixed;inset:0;') +
      'pointer-events:none;z-index:2147483647;overflow:visible;margin:0;padding:0;',
    ]);
    var count = 0;
    var documents = 1;
    var roots = [];
    push(roots, { node: document, dx: 0, dy: 0 });
    for (var r = 0; r < roots.length && count < max; r += 1) {
      var entry = roots[r];
      var root = entry.node;
      var dx = entry.dx;
      var dy = entry.dy;
      var qsa = qsaFor(root);
      each(call(qsa, root, ['*']), function (el) {
        var shadow = call(M.shadow, el);
        if (shadow) push(roots, { node: shadow, dx: dx, dy: dy });
      });
      each(call(qsa, root, [CANDIDATES]), function (el) {
        if (count >= max) return false;
        var tag = tagOf(el);
        if ((tag === 'input' && call(M.inputType, el) === 'hidden') || hidden(el)) return true;
        var rect = call(M.rect, el);
        var width = read(M.rectWidth, rect, 'width');
        var height = read(M.rectHeight, rect, 'height');
        if (!(width > 0 && height > 0)) return true;
        var left = read(M.rectLeft, rect, 'left') + dx;
        var top = read(M.rectTop, rect, 'top') + dy;
        if (!fullPage && (left + width < 0 || top + height < 0 || (vw > 0 && left > vw) || (vh > 0 && top > vh))) {
          return true;
        }
        var ref = refFor(store, el);
        var label = badgeLabelFor(ref, count);
        var bx = fullPage ? (left + sx) : left;
        var by = fullPage ? (top + sy) : top;
        if (bx < 0) bx = 0;
        if (by < 0) by = 0;
        var badge = call(M.createElement, document, ['div']);
        call(M.setAttribute, badge, [
          'style',
          'position:absolute;left:' + bx + 'px;top:' + by + 'px;' +
          'background:#111827;color:#f9fafb;border:1px solid #f59e0b;border-radius:3px;' +
          'padding:1px 4px;font:700 10px/1.2 ui-monospace,SFMono-Regular,Menlo,monospace;' +
          'box-shadow:0 1px 2px rgba(0,0,0,0.45);pointer-events:none;white-space:nowrap;',
        ]);
        call(M.setText, badge, [label]);
        call(M.appendChild, container, [badge]);
        count += 1;
        return true;
      });
      each(call(qsa, root, [FRAMES]), function (el) {
        if (el === frame) return true;
        var tag = tagOf(el);
        var inner = frameDocument(el, tag);
        if (inner && !hidden(el) && documents < MAX_DOCUMENTS) {
          documents += 1;
          var offset = contentOffset(el);
          push(roots, { node: inner, dx: dx + offset.x, dy: dy + offset.y });
        }
        return true;
      });
    }
    call(M.appendChild, docEl, [container]);
    return { ok: true, count: count };
  }

  var MAX_LAYOUT_ELEMENTS = 5000;
  var MAX_LAYOUT_RESULTS = 10;
  var SVG_DRAWABLES = dict({ path: 1, circle: 1, rect: 1, line: 1, polygon: 1, polyline: 1, ellipse: 1, use: 1, text: 1, image: 1, foreignobject: 1, g: 1 });
  function compactSelector(el, tag) {
    var out = tag;
    var id = clean(attr(el, 'id'), 48);
    if (id) out += '#' + id;
    var cls = clean(attr(el, 'class'), 96);
    if (cls) {
      var parts = call(M.split, cls, [SPACES]);
      var added = 0;
      for (var i = 0; i < parts.length && added < 2; i += 1) {
        if (parts[i]) { out += '.' + parts[i]; added += 1; }
      }
    }
    return out;
  }
  function svgHasDrawable(svg) {
    var found = false;
    each(call(M.elQsa, svg, ['*']), function (child) {
      if (SVG_DRAWABLES[tagOf(child)]) { found = true; return false; }
      return true;
    });
    return found;
  }
  function checkLayout() {
    var docEl = call(M.docEl, document);
    var docScrollW = docEl ? call(M.scrollWidth, docEl) : 0;
    var docClientW = docEl ? call(M.clientWidth, docEl) : 0;
    var overflowX = docClientW > 0 && docScrollW > docClientW + 1;
    var overflowingContainers = [];
    var emptySvgs = [];
    var truncated = false;
    var all = call(M.qsa, document, ['*']);
    var total = call(M.listLength, all);
    var limit = total > MAX_LAYOUT_ELEMENTS ? MAX_LAYOUT_ELEMENTS : total;
    if (total > MAX_LAYOUT_ELEMENTS) truncated = true;
    for (var i = 0; i < limit; i += 1) {
      var el = all[i];
      var tag = tagOf(el);
      if (tag === 'script' || tag === 'style' || tag === 'meta' || tag === 'link' || tag === 'head' || tag === 'title') continue;
      if (attr(el, 'id') === OVERLAY_ID) continue;
      if (hidden(el)) continue;
      if (tag === 'svg') {
        var r = call(M.rect, el);
        var w = read(M.rectWidth, r, 'width');
        var h = read(M.rectHeight, r, 'height');
        if (w <= 0 || h <= 0 || !svgHasDrawable(el)) {
          if (emptySvgs.length < MAX_LAYOUT_RESULTS) {
            push(emptySvgs, { selector: compactSelector(el, tag), width: P.Math.round(w), height: P.Math.round(h) });
          } else {
            truncated = true;
          }
        }
        continue;
      }
      if (tag === 'html' || tag === 'body') continue;
      var sw = call(M.scrollWidth, el);
      var cw = call(M.clientWidth, el);
      if (cw > 0 && sw > cw + 1) {
        var style = null;
        try { style = call(P.getComputedStyle, P, [el]); } catch (error) { style = null; }
        if (!style) try { style = window.getComputedStyle(el); } catch (error) { style = null; }
        var ox = style ? style.overflowX : '';
        if (ox !== 'hidden' && ox !== 'clip' && ox !== 'auto' && ox !== 'scroll') {
          if (overflowingContainers.length < MAX_LAYOUT_RESULTS) {
            push(overflowingContainers, {
              selector: compactSelector(el, tag),
              scrollWidth: sw,
              clientWidth: cw,
              overflowPx: sw - cw,
            });
          } else {
            truncated = true;
          }
        }
      }
    }
    return {
      ok: true,
      url: '' + location.href,
      overflowX: overflowX,
      overflowingContainers: overflowingContainers,
      emptySvgs: emptySvgs,
      truncated: truncated,
    };
  }

  function secretTypeFocused() {
    if (!op.isolated) return fail('unsupported', 'secret type requires an isolated world');
    var el = read(M.activeElement, document, 'activeElement');
    var body = call(M.body, document);
    if (!el || el === body || el === call(M.docEl, document)) {
      return fail('unknown', 'no focused element for secret typing');
    }
    var tag = tagOf(el);
    if (tag === 'iframe' || tag === 'frame' || tag === 'object' || tag === 'embed' || tag === 'button' || tag === 'select') {
      return fail('unsupported', 'focused element is not a fillable text control');
    }
    var hasValueSetter = !!VALUE_SETTERS[tag];
    if (tag === 'input') {
      var inputType = call(M.lower, '' + (call(M.inputType, el) || 'text'));
      if (inputType === 'button' || inputType === 'submit' || inputType === 'reset' || inputType === 'image' ||
          inputType === 'checkbox' || inputType === 'radio' || inputType === 'file' || inputType === 'hidden') {
        return fail('unsupported', 'focused element is not a fillable text control');
      }
    }
    var isEditable = !!(M.editable && call(M.editable, el) === true);
    if (!hasValueSetter && !isEditable) {
      return fail('unsupported', 'focused element is not a fillable text control');
    }
    typeInto(el, tag, '' + own(op.action, 'text'));
    return { ok: true };
  }

  try {
    if (op.op === 'check') return check();
    if (op.op === 'read') return readPage();
    if (op.op === 'checkLayout') return checkLayout();
    if (op.op === 'clearAnnotations') return clearAnnotations();
    if (op.op === 'annotate') return annotate(storeFor(true));
    if (op.op === 'secretTypeFocused') return secretTypeFocused();
    if (op.op === 'observe') return op.mode === 'text' ? observeText(storeFor(true)) : observe(storeFor(true));
    // The element the user picked with Ferryx's element picker (Chromium engine tabs, where the
    // picker runs in this same isolated world): it gets a ref from the observe store, so an
    // agent can act on the picked element as on one an observe listed.
    if (op.op === 'pickRef') {
      var world = globalThis.__ferryxWorld;
      var picked = world && world.picker ? world.picker.target : null;
      if (!picked || !picked.isConnected) return fail('stale', 'no picked element is on the page');
      var pickedTag = tagOf(picked);
      return {
        ok: true,
        ref: refFor(storeFor(true), picked),
        tag: pickedTag,
        role: roleOf(picked, pickedTag),
        name: nameOf(picked, pickedTag),
      };
    }
    var store = storeFor(false);
    if (!store) {
      if (op.op === 'resolveFileInput') throw new P.Error('FERRYX_UPLOAD_ERR:stale:this document has not been observed; observe again');
      return fail('stale', 'this document has not been observed; observe again');
    }
    if (op.op === 'rect') return rectOf(store);
    if (op.op === 'resolveFileInput') {
      var foundFile = resolve(store);
      if (!foundFile.ok) {
        throw new P.Error('FERRYX_UPLOAD_ERR:' + (foundFile.code || 'unknown') + ':' + (foundFile.message || 'file input lookup failed'));
      }
      var fileEl = foundFile.el;
      var fileTag = tagOf(fileEl);
      if (fileTag !== 'input' || call(M.lower, '' + (call(M.inputType, fileEl) || '')) !== 'file') {
        throw new P.Error('FERRYX_UPLOAD_ERR:unsupported:the addressed element is not a file input');
      }
      return fileEl;
    }
    return act(store);
  } finally {
    if (frame && M.remove) try { call(M.remove, frame); } catch (error) { /* page removed it */ }
  }
})
