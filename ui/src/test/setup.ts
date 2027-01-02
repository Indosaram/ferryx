import "@testing-library/jest-dom/vitest";
import { cleanup as cleanupRenderedTrees } from "@testing-library/react";
import { afterEach as setupAfterEach, beforeEach as setupBeforeEach, vi } from "vitest";
import { setAdvancedFeaturesFallbackForTests } from "../lib/advancedFeatures";
import { clearHmrWorkspaceState } from "../state/hmrWorkspaceState";
import { clearWorkspaceSnapshot } from "../state/workspaceSnapshotCache";
import { cancelTimersWithWindow } from "./windowTimers";

cancelTimersWithWindow();

// Unit tests must explicitly supply their network responses. Never let an incomplete
// component mock contact an account/relay server (including through jsdom's XHR).
// These are the baseline implementations, so restoreAllMocks/unstubAllGlobals restore
// an offline default rather than accidentally re-enabling the real network.
Object.defineProperty(globalThis, "fetch", {
  configurable: true,
  writable: true,
  value: async () => { throw new Error("Unexpected network request in unit test: mock fetch explicitly"); },
});
if (typeof XMLHttpRequest !== "undefined") {
  XMLHttpRequest.prototype.send = function () {
    throw new Error("Unexpected network request in unit test: mock XMLHttpRequest explicitly");
  };
}

// NWSAPI does not implement :modal or :fullscreen. We delegate top-layer
// states without recursive loops while preserving compound selectors and
// full document.fullscreenElement state tracking.
if (typeof Element !== "undefined") {
  const originalMatches = Element.prototype.matches;
  const activeStateMatches = new WeakMap<Element, Set<string>>();

  function isFullscreen(el: Element): boolean {
    const doc = el.ownerDocument ?? (typeof document !== "undefined" ? document : null);
    return Boolean(doc && doc.fullscreenElement === el);
  }

  function isModal(el: Element): boolean {
    if (el.matches(":fullscreen")) return true;
    if (el.tagName === "DIALOG" && (el as HTMLDialogElement).open) {
      return el.getAttribute("aria-modal") === "true";
    }
    return false;
  }

  Element.prototype.matches = function (selector: string): boolean {
    if (!selector.includes(":modal") && !selector.includes(":fullscreen")) {
      return originalMatches.call(this, selector);
    }

    const active = activeStateMatches.get(this) ?? new Set<string>();
    if (active.has(selector)) return false;
    active.add(selector);
    activeStateMatches.set(this, active);

    try {
      if (selector === ":fullscreen") {
        return isFullscreen(this);
      }
      if (selector === ":modal") {
        return isModal(this);
      }

      if (selector.includes(",")) {
        return selector.split(",").some((part) => this.matches(part.trim()));
      }

      let currentSelector = selector;

      if (currentSelector.includes(":not(:fullscreen)")) {
        if (this.matches(":fullscreen")) return false;
        currentSelector = currentSelector.replaceAll(":not(:fullscreen)", "");
      }
      if (currentSelector.includes(":not(:modal)")) {
        if (this.matches(":modal")) return false;
        currentSelector = currentSelector.replaceAll(":not(:modal)", "");
      }

      if (currentSelector.includes(":fullscreen")) {
        if (!this.matches(":fullscreen")) return false;
        currentSelector = currentSelector.replaceAll(":fullscreen", "");
      }
      if (currentSelector.includes(":modal")) {
        if (!this.matches(":modal")) return false;
        currentSelector = currentSelector.replaceAll(":modal", "");
      }

      const remainder = currentSelector.trim();
      if (!remainder || remainder === "*") return true;
      return originalMatches.call(this, remainder);
    } finally {
      active.delete(selector);
      if (active.size === 0) activeStateMatches.delete(this);
    }
  };
}

class ResizeObserverStub implements ResizeObserver {
  disconnect() {}
  observe() {}
  unobserve() {}
}

Object.defineProperty(globalThis, "ResizeObserver", {
  configurable: true,
  writable: true,
  value: ResizeObserverStub,
});

if (!globalThis.PointerEvent) {
  if (typeof MouseEvent !== "undefined") {
    Object.defineProperty(globalThis, "PointerEvent", {
      configurable: true,
      value: MouseEvent,
    });
  }
}

// Deterministic capture delivery for JSDOM. Synthetic dispatch represents platform
// pointer input here; capture is applied before DOM propagation. Disconnection
// deliberately does not erase ownership: tests must observe explicit cleanup.
if (typeof Element !== "undefined") {
  const pointerCaptures = new Map<number, Element>();
  const dispatchEvent = EventTarget.prototype.dispatchEvent;

  function emitCaptureLoss(owner: Element, pointerId: number) {
    // The MouseEvent fallback ignores PointerEventInit.pointerId.
    const event = new PointerEvent("lostpointercapture", { bubbles: true, pointerId });
    Object.defineProperty(event, "pointerId", { value: pointerId });
    owner.dispatchEvent(event);
  }

  EventTarget.prototype.dispatchEvent = function (event: Event) {
    if ((event.type === "pointermove" || event.type === "pointerup" || event.type === "pointercancel") &&
        "pointerId" in event && typeof event.pointerId === "number") {
      const owner = pointerCaptures.get(event.pointerId);
      const result = dispatchEvent.call(owner ?? this, event);
      if (event.type !== "pointermove") {
        pointerCaptures.get(event.pointerId)?.releasePointerCapture(event.pointerId);
      }
      return result;
    }
    return dispatchEvent.call(this, event);
  };

  Element.prototype.hasPointerCapture = function (pointerId: number) {
    return pointerCaptures.get(pointerId) === this;
  };

  Element.prototype.setPointerCapture = function (pointerId: number) {
    if (!this.isConnected && typeof document !== "undefined" && !document.contains(this)) {
      throw new DOMException("The element is not connected to the document.", "InvalidStateError");
    }
    const prev = pointerCaptures.get(pointerId);
    if (prev && prev !== this) {
      pointerCaptures.delete(pointerId);
      emitCaptureLoss(prev, pointerId);
    }
    pointerCaptures.set(pointerId, this);
  };

  Element.prototype.releasePointerCapture = function (pointerId: number) {
    if (pointerCaptures.get(pointerId) === this) {
      pointerCaptures.delete(pointerId);
      emitCaptureLoss(this, pointerId);
    }
  };

  (globalThis as unknown as { __clearPointerCaptures?: () => void }).__clearPointerCaptures = () => {
    pointerCaptures.clear();
  };

  if (!Element.prototype.scrollIntoView) {
    Element.prototype.scrollIntoView = () => {};
  }
  if (!Element.prototype.scrollTo) {
    Element.prototype.scrollTo = () => {};
  }
}

// jsdom does not currently expose DragEvent. Testing Library falls back to a plain Event in
// that case, which silently drops MouseEvent coordinates such as clientX/clientY. Use the
// MouseEvent constructor as the closest available browser primitive so drag/drop tests exercise
// the same edge calculations as the real WebView. Testing Library supplies dataTransfer itself.
if (!globalThis.DragEvent) {
  if (typeof MouseEvent !== "undefined") {
    Object.defineProperty(globalThis, "DragEvent", {
      configurable: true,
      value: MouseEvent,
    });
  }
}

if (!globalThis.requestAnimationFrame) {
  Object.defineProperty(globalThis, "requestAnimationFrame", {
    configurable: true,
    value: (callback: FrameRequestCallback) => globalThis.setTimeout(() => callback(performance.now()), 0),
  });
}

if (!globalThis.cancelAnimationFrame) {
  Object.defineProperty(globalThis, "cancelAnimationFrame", {
    configurable: true,
    value: (handle: number) => globalThis.clearTimeout(handle),
  });
}

// Tests never reach a real server. jsdom's WebSocket dials the URL for real, and under the
// Bun runtime its `ws` transport surfaces the refused connection as an uncaught error. A test
// that drives a socket stubs its own (vi.stubGlobal), which takes precedence over this one.
if (typeof window !== "undefined") {
  class OfflineWebSocket extends EventTarget {
    static readonly CONNECTING = 0;
    static readonly OPEN = 1;
    static readonly CLOSING = 2;
    static readonly CLOSED = 3;
    readonly url: string;
    readyState = OfflineWebSocket.CONNECTING;
    binaryType = "blob";
    onopen: ((event: Event) => void) | null = null;
    onmessage: ((event: MessageEvent) => void) | null = null;
    onerror: ((event: Event) => void) | null = null;
    onclose: ((event: CloseEvent) => void) | null = null;
    constructor(url: string | URL) {
      super();
      this.url = String(url);
    }
    send() {}
    close() {
      this.readyState = OfflineWebSocket.CLOSED;
    }
  }
  Object.defineProperty(globalThis, "WebSocket", { configurable: true, writable: true, value: OfflineWebSocket });
}

// React Testing Library only registers its automatic cleanup when it finds a *global*
// `afterEach`, and this config runs without `globals: true`. Nothing called it, so every
// test inherited the previous test's mounted tree: duplicated `screen` matches, stale
// portals, and handlers firing twice. Register it here, where the suite's lifecycle lives.
let historyDirty = false;
if (typeof window !== "undefined" && window.history) {
  for (const method of ["pushState", "replaceState", "back", "forward", "go"] as const) {
    const orig = window.history[method];
    if (typeof orig === "function") {
      Object.defineProperty(window.history, method, {
        configurable: true,
        writable: true,
        value: function (...args: unknown[]) {
          historyDirty = true;
          return (orig as (...a: unknown[]) => unknown).apply(this, args);
        },
      });
    }
  }
}

setupAfterEach(async () => {
  cleanupRenderedTrees();
  // Unmounting an open phone sheet pops the history entry it owns (useOverlayHistory pops from a
  // microtask), and jsdom runs that traversal as a queued task. Only pay the macrotask flush when
  // the test actually touched window.history (saves ~16,000 unnecessary setTimeout(0) ticks).
  if (typeof window === "undefined") return;
  if (!historyDirty && window.history.state === null && window.history.length <= 1) return;
  await Promise.resolve();
  // Under a test's fake clock a timer never fires on its own; that test drove its own timers.
  if (!vi.isFakeTimers()) await new Promise<void>((settled) => setTimeout(settled, 0));
  window.history.replaceState(null, "");
  historyDirty = false;
});

// jsdom can expose a `localStorage` accessor whose getter returns undefined (measured on the
// Linux bun runtime, jsdom 26.1.0, url http://localhost:3000). Suites that persist settings then
// die on `undefined.clear()`, so install an in-memory Storage whenever the platform one is absent.
if (typeof window !== "undefined") {
  let platformStorage: Storage | undefined;
  try {
    platformStorage = window.localStorage;
  } catch {
    platformStorage = undefined;
  }
  if (!platformStorage) {
    const entries = new Map<string, string>();
    const fallback: Storage = {
      get length() { return entries.size; },
      clear: () => { entries.clear(); },
      getItem: (key: string) => entries.get(key) ?? null,
      key: (index: number) => Array.from(entries.keys())[index] ?? null,
      removeItem: (key: string) => { entries.delete(key); },
      setItem: (key: string, value: string) => { entries.set(key, String(value)); },
    };
    Object.defineProperty(window, "localStorage", { configurable: true, writable: true, value: fallback });
  }
}

setupBeforeEach(() => {
  // Suites that clear localStorage still render every surface; advancedFeatures tests opt out.
  setAdvancedFeaturesFallbackForTests(true);
  const clearCaptures = (globalThis as unknown as { __clearPointerCaptures?: () => void }).__clearPointerCaptures;
  if (clearCaptures) clearCaptures();
  clearHmrWorkspaceState();
  clearWorkspaceSnapshot();
  // jsdom has no media-query engine; tests that change density provide their own signals.
  if (typeof window !== "undefined" && typeof window.matchMedia !== "function") {
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      writable: true,
      value: (media: string): MediaQueryList => Object.assign(new EventTarget(), {
        media,
        matches: false,
        onchange: null,
        addListener() {},
        removeListener() {},
      }),
    });
  }
});
