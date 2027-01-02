import {
  createContext,
  useContext,
  useEffect,
  useState,
  type PropsWithChildren,
  type ReactElement,
  type RefObject,
} from "react";
import { isMacShortcutPlatform } from "./shortcuts";
import { setNativeTerminalDomOverlayInput } from "./tauri";

const NativeTerminalVisibilityContext = createContext({ visible: true, occluded: false });
// Match modal dialogs (including alert dialogs such as the window-level agent approval
// card) and search overlays that own input. Non-modal notifications like toasts do NOT
// own input and must never block terminal interactivity. An in-flow alertdialog inside a
// pane opts out with data-native-terminal-yield="off".
const YIELDING_SURFACE_SELECTOR = '[role="dialog"], [role="alertdialog"], [role="search"], [data-slot="menu-popup"][role="menu"]';
const OPT_OUT_SELECTOR = '[data-native-terminal-yield="off"]';
// A hidden surface (aria-hidden, [hidden]) is painted but cannot receive a keystroke,
// so it must never take the keyboard away from a terminal behind it: a dialog left
// mounted after it closed used to freeze pane input for as long as it stayed in the DOM.
const HIDDEN_SURFACE_SELECTOR = '[aria-hidden="true"], [hidden]';
// The one surface that must keep yielding while hidden: the sidebar resize mask. It is
// invisible, but a native pane under the pointer would otherwise swallow the drag's
// pointerup and leave the drag (and its mask) running forever.
const FORCE_YIELD_SELECTOR = '[data-native-terminal-force-yield="true"]';
// A non-modal surface that handles its own keystrokes while on screen (the Remote Desktop
// canvas) marks itself here so the terminal behind it stops claiming document-level input.
const INPUT_OWNER_SELECTOR = '[data-native-terminal-input-owner="true"]';
// A non-modal fullscreen surface covering sibling native terminals marks itself here so the
// macOS AppKit wheel monitor yields wheel events to WebKit without detaching/occluding terminals.
const WHEEL_OWNER_SELECTOR = '[data-native-terminal-wheel-owner="true"]';

// Docked search sits outside native bounds: retain rendering, not terminal input.
// This applies to the marked surface only; it never exempts a separate modal.
const KEEP_VISIBLE_SELECTOR = '[data-native-terminal-keep-visible="true"]';

// A surface anchored to a trigger (a Radix popover or menu, or one that marks itself) covers
// only its own box, so a native surface elsewhere on screen can stay visible under it. Every
// other yielding surface is treated as covering the whole viewport: modal dialogs draw a
// full-window backdrop that is not itself the dialog element.
const RECT_OCCLUDER_SELECTOR = '[data-radix-popper-content-wrapper], [data-native-terminal-occlusion="rect"]';

// Non-modal overlays (floating mini card, toasts, Radix dropdown/context/select poppers)
// cover native browser views drawn above the DOM without yielding terminals: terminals keep
// input and stay attached beside/under them. Tooltips and hover cards are excluded on purpose
// so hovering never hides or flickers a browser page.
const POPPER_MENU_SELECTOR =
  '[data-radix-popper-content-wrapper] [role="menu"], [data-radix-popper-content-wrapper] [role="listbox"], [data-slot="popover-popup"][role="listbox"]';

const NON_MAC_TERMINAL_RECT_OCCLUDER_SELECTOR = '[data-native-terminal-nonmac-occluder="rect"]';

const BROWSER_ONLY_RECT_OCCLUDER_SELECTOR = [
  '[data-native-browser-occlusion="rect"]',
  NON_MAC_TERMINAL_RECT_OCCLUDER_SELECTOR,
  // Dismissed toasts set data-removed="true" and stop masking immediately so the page returns at exit start.
  '[data-sonner-toast]:not([data-removed="true"]):not([data-visible="false"])',
  POPPER_MENU_SELECTOR,
].join(", ");

// Marks the toaster while it shows a toast that stays until dismissed. Masking the page for that
// long would freeze it, so a browser pane gives the toast stack a strip of its own instead.
const PERSISTENT_TOASTS_SELECTOR = '[data-persistent-toasts="true"]';
const TOASTER_SELECTOR = ".ferryx-toaster";
/** Space between the page and the toast stack below it. */
const TOAST_GUTTER_GAP_PX = 8;
/** The least pane worth keeping above the stack, or else beside it. With neither, the toast masks the page. */
const MIN_PANE_HEIGHT_ABOVE_TOASTS_PX = 96;
const MIN_PANE_WIDTH_BESIDE_TOASTS_PX = 240;

// Entering toasts mask from first overlap and re-measure on transition events (child transitions
// only cause a harmless re-measure).
const RECT_OCCLUDER_TRANSITION_EVENTS = [
  "transitionrun",
  "transitionend",
  "transitioncancel",
  "animationstart",
  "animationend",
  "animationcancel",
] as const;

const RECT_OCCLUDER_ATTRIBUTE_FILTER = [
  "style",
  "class",
  "data-mounted",
  "data-expanded",
  "data-front",
  "data-visible",
  "data-removed",
  "data-swiping",
  "data-swipe-out",
  "data-y-position",
  "data-x-position",
  "data-index",
  "data-state",
];

// The surfaces getOverlayState scans. Every other selector is read through closest() from one
// of them, so a subtree added or removed without one inside cannot change the overlay state.
const SCANNED_SURFACE_SELECTOR = [
  YIELDING_SURFACE_SELECTOR, INPUT_OWNER_SELECTOR, WHEEL_OWNER_SELECTOR, BROWSER_ONLY_RECT_OCCLUDER_SELECTOR,
].join(", ");

const SURFACE_CONTAINER_SELECTOR = `${SCANNED_SURFACE_SELECTOR}, [data-radix-popper-content-wrapper], [data-sonner-toast]`;
const SURFACE_IDENTITY_ATTRIBUTES = new Set([
  "role",
  "data-slot",
  "data-native-terminal-input-owner",
  "data-native-terminal-wheel-owner",
  "data-native-browser-occlusion",
  "data-native-terminal-nonmac-occluder",
]);

type OcclusionRect = Readonly<{ left: number; top: number; right: number; bottom: number; element: Element }>;
type Occluder = OcclusionRect | "viewport";

type OverlayState = {
  inputOwned: boolean;
  occluding: boolean;
  externalInputOwned: boolean;
  wheelOwned: boolean;
  /** What each occluding surface covers, for owners that hide only under an overlap. */
  occluders: readonly Occluder[];
};

type BoxReader = (element: Element) => DOMRect;
type OverlaySubscriber = (state: OverlayState, readBox: BoxReader) => void;

const overlaySubscribers = new Set<OverlaySubscriber>();
let overlayObserver: MutationObserver | null = null;
let rectOccluderCleanup: (() => void) | null = null;
let observedRectOccluders: Element[] = [];
let currentOverlayState: OverlayState | null = null;
let rectRefreshFrame: number | null = null;
let rectRefreshPending = false;
let mountLayoutFrame: number | null = null;
let lastReportedInputOwner: boolean | undefined;

const RECT_VISIBILITY_ATTRIBUTES = new Set(["data-visible", "data-removed", "data-state"]);
const RECT_SETTLED_EVENTS = new Set(["transitionend", "transitioncancel", "animationend", "animationcancel"]);

function readElementBox(element: Element): DOMRect {
  return element.getBoundingClientRect();
}

function createBoxReader(): BoxReader {
  let cache: Map<Element, DOMRect> | null = null;
  return (element: Element) => {
    if (cache === null) {
      cache = new Map();
    } else {
      const hit = cache.get(element);
      if (hit !== undefined) return hit;
    }
    const rect = element.getBoundingClientRect();
    cache.set(element, rect);
    return rect;
  };
}

function hasAnyOverlaySurface(state: OverlayState | null): boolean {
  if (!state) return false;
  return (
    state.inputOwned ||
    state.occluding ||
    state.externalInputOwned ||
    state.wheelOwned ||
    state.occluders.length > 0
  );
}

function getOverlayState(): OverlayState {
  if (typeof document === "undefined") {
    return { inputOwned: false, occluding: false, externalInputOwned: false, wheelOwned: false, occluders: [] };
  }
  // A surface only forces the terminal to yield when it (and its ancestors) has
  // not opted out. Consulting the closest opt-out for every matching surface
  // means an opted-out popover cannot suppress a second, real modal.
  let inputOwned = false;
  let occluding = false;
  const occluders: Occluder[] = [];
  const yieldedElements = new Set<Element>();
  const surfaces = document.querySelectorAll(YIELDING_SURFACE_SELECTOR);
  for (const surface of surfaces) {
    if (surface.closest(OPT_OUT_SELECTOR) !== null) continue;
    // An invisible surface cannot own input, so it must not suppress a live terminal.
    if (surface.closest(FORCE_YIELD_SELECTOR) === null &&
        surface.closest(HIDDEN_SURFACE_SELECTOR) !== null) {
      continue;
    }
    inputOwned = true;
    // A docked surface keeps the terminal rendering beside it, but a browser surface drawn
    // above the app webview would still paint over it wherever the two boxes meet.
    if (surface.matches(KEEP_VISIBLE_SELECTOR)) {
      occluders.push(boxOf(surface));
      yieldedElements.add(surface);
      continue;
    }
    occluding = true;
    const occluder = occluderFor(surface);
    occluders.push(occluder);
    if (occluder !== "viewport") yieldedElements.add(occluder.element);
  }
  const seenBrowserOccluders = new Set<Element>();
  for (const browserOccluder of document.querySelectorAll(BROWSER_ONLY_RECT_OCCLUDER_SELECTOR)) {
    if (browserOccluder.closest(HIDDEN_SURFACE_SELECTOR) !== null) continue;
    if (browserOccluder.getAttribute("data-state") === "closed") continue;
    const popperWrapper = browserOccluder.matches('[role="menu"], [role="listbox"]')
      ? browserOccluder.closest('[data-radix-popper-content-wrapper]')
      : null;
    const rectElement = popperWrapper ?? browserOccluder;
    if (rectElement !== browserOccluder && rectElement.closest(HIDDEN_SURFACE_SELECTOR) !== null) continue;
    if (yieldedElements.has(rectElement) || yieldedElements.has(browserOccluder)) continue;
    if (seenBrowserOccluders.has(rectElement)) continue;
    seenBrowserOccluders.add(rectElement);
    occluders.push(boxOf(rectElement));
  }
  // An input owner takes the keys only: it never hides or detaches the terminal behind it,
  // because a pane that stays attached keeps its PTY binding and scrollback across the switch.
  let externalInputOwned = false;
  for (const owner of document.querySelectorAll(INPUT_OWNER_SELECTOR)) {
    if (owner.closest(OPT_OUT_SELECTOR) !== null) continue;
    if (owner.closest(HIDDEN_SURFACE_SELECTOR) !== null) continue;
    externalInputOwned = true;
    break;
  }
  let hasWheelOwner = false;
  for (const owner of document.querySelectorAll(WHEEL_OWNER_SELECTOR)) {
    if (owner.closest(OPT_OUT_SELECTOR) !== null) continue;
    if (owner.closest(HIDDEN_SURFACE_SELECTOR) !== null) continue;
    hasWheelOwner = true;
    break;
  }
  const wheelOwned = inputOwned || hasWheelOwner;
  return { inputOwned, occluding, externalInputOwned, wheelOwned, occluders };
}

function occluderFor(surface: Element): Occluder {
  if (surface.closest(FORCE_YIELD_SELECTOR) !== null) return "viewport";
  const anchored = surface.closest(RECT_OCCLUDER_SELECTOR);
  return anchored === null ? "viewport" : boxOf(anchored);
}

function boxOf(element: Element): OcclusionRect {
  const { left, top, right, bottom } = element.getBoundingClientRect();
  return { left, top, right, bottom, element };
}

/** CSS box offsets that keep `target`'s content off the toasts inside `toasterSelector`. */
function toastInset(
  occluders: readonly Occluder[],
  target: Element | null,
  toasterSelector: string,
  readBox: BoxReader = readElementBox,
): string {
  if (target === null) return "0px";
  const box = readBox(target);
  let top = box.bottom;
  let left = box.right;
  for (const occluder of occluders) {
    if (occluder === "viewport" || occluder.element.closest(toasterSelector) === null) continue;
    if (
      occluder.left < box.right &&
      occluder.right > box.left &&
      occluder.top < box.bottom &&
      occluder.bottom > box.top
    ) {
      top = Math.min(top, occluder.top - TOAST_GUTTER_GAP_PX);
      left = Math.min(left, occluder.left - TOAST_GUTTER_GAP_PX);
    }
  }
  if (top === box.bottom) return "0px";
  if (top - box.top >= MIN_PANE_HEIGHT_ABOVE_TOASTS_PX) return `0px 0px ${Math.ceil(box.bottom - top)}px 0px`;
  // A short pane keeps its page live to the left of the stack.
  if (left - box.left >= MIN_PANE_WIDTH_BESIDE_TOASTS_PX) return `0px ${Math.ceil(box.right - left)}px 0px 0px`;
  return "0px";
}

function persistentToastPadding(
  occluders: readonly Occluder[],
  target: Element | null,
  readBox: BoxReader = readElementBox,
): string {
  return toastInset(occluders, target, PERSISTENT_TOASTS_SELECTOR, readBox);
}

/** macOS terminals sit below the DOM, so toasts already paint over them there. */
function terminalToastInset(
  occluders: readonly Occluder[],
  target: Element | null,
  readBox: BoxReader = readElementBox,
): string {
  return isMacShortcutPlatform() ? "0px" : toastInset(occluders, target, TOASTER_SELECTOR, readBox);
}

/** Whether any occluder covers part of `target`. An unmeasured target counts as covered. */
function occludesTarget(
  occluders: readonly Occluder[],
  target: Element | null,
  readBox: BoxReader = readElementBox,
): boolean {
  if (occluders.length === 0) return false;
  if (target === null) return true;
  const box = readBox(target);
  return occluders.some((occluder) => {
    if (occluder === "viewport") return true;
    // An occluder that wraps `target` (such as a floating card around its own browser pane)
    // must not hide the native surface inside it.
    if (occluder.element.contains(target)) return false;
    return (
      occluder.left < box.right &&
      occluder.right > box.left &&
      occluder.top < box.bottom &&
      occluder.bottom > box.top
    );
  });
}

/**
 * Mirrors overlay input ownership into the desktop host.
 *
 * macOS keeps native terminal surfaces attached underneath DOM overlays, so the
 * host's AppKit wheel monitor still finds a surface under the pointer and would
 * claim the wheel event for the terminal behind the overlay. Reporting the
 * overlay tells the host to hand those events back to WebKit instead.
 */
function reportDomOverlayInputOwner(active: boolean): void {
  if (lastReportedInputOwner === active) return;
  lastReportedInputOwner = active;
  void setNativeTerminalDomOverlayInput(active).catch((error: unknown) => {
    console.warn("Failed to report DOM overlay input ownership to the native terminal host:", error);
  });
}

function notifyOverlaySubscribers(state: OverlayState): void {
  if (overlaySubscribers.size === 0) return;
  const readBox = createBoxReader();
  for (const subscriber of overlaySubscribers) subscriber(state, readBox);
}

function cancelPendingRectRefresh(): void {
  if (rectRefreshFrame !== null) {
    cancelAnimationFrame(rectRefreshFrame);
    rectRefreshFrame = null;
  }
  if (mountLayoutFrame !== null) {
    cancelAnimationFrame(mountLayoutFrame);
    mountLayoutFrame = null;
  }
  rectRefreshPending = false;
}

/**
 * Re-measures only the tracked rect occluders without re-running the 4 full-document
 * `querySelectorAll` scans. Falls back to a full `updateOverlayState()` if any tracked
 * occluder was detached from the DOM.
 */
function refreshObservedRectOccluders(): void {
  if (overlaySubscribers.size === 0) return;
  const current = currentOverlayState;
  if (!current || observedRectOccluders.length === 0) {
    updateOverlayState();
    return;
  }
  const nextOccluders: Occluder[] = [];
  for (const occluder of current.occluders) {
    if (occluder === "viewport") {
      nextOccluders.push("viewport");
      continue;
    }
    if (!occluder.element.isConnected) {
      updateOverlayState();
      return;
    }
    nextOccluders.push(boxOf(occluder.element));
  }
  const next: OverlayState = { ...current, occluders: nextOccluders };
  currentOverlayState = next;
  notifyOverlaySubscribers(next);
}

/**
 * Leading + trailing rAF coalescing for rect-occluder geometry changes (`style`/`class`/
 * `ResizeObserver`/transition events): the first change in a frame re-measures immediately
 * (so animations/transitions never unmask for a frame), and any further mutations in the
 * same frame coalesce into at most one trailing `requestAnimationFrame`.
 */
function scheduleRectOccluderRefresh(trailingOnly = false): void {
  if (overlaySubscribers.size === 0) return;
  if (typeof requestAnimationFrame !== "function") {
    refreshObservedRectOccluders();
    return;
  }
  if (mountLayoutFrame !== null) {
    cancelAnimationFrame(mountLayoutFrame);
    mountLayoutFrame = null;
  }
  if (rectRefreshFrame !== null) {
    rectRefreshPending = true;
    return;
  }
  if (!trailingOnly) {
    refreshObservedRectOccluders();
  } else {
    rectRefreshPending = true;
  }
  rectRefreshFrame = requestAnimationFrame(() => {
    rectRefreshFrame = null;
    if (rectRefreshPending) {
      rectRefreshPending = false;
      refreshObservedRectOccluders();
    }
  });
}

function scheduleMountLayoutRefresh(): void {
  if (overlaySubscribers.size === 0 || typeof requestAnimationFrame !== "function") return;
  if (mountLayoutFrame !== null) return;
  mountLayoutFrame = requestAnimationFrame(() => {
    mountLayoutFrame = null;
    refreshObservedRectOccluders();
  });
}

function syncRectOccluderObservers(occluders: readonly Occluder[]): void {
  const nextElements: Element[] = [];
  for (const occluder of occluders) {
    if (occluder !== "viewport" && !nextElements.includes(occluder.element)) {
      nextElements.push(occluder.element);
    }
  }
  const unchanged =
    nextElements.length === observedRectOccluders.length &&
    nextElements.every((el, idx) => observedRectOccluders[idx] === el);
  if (unchanged) return;
  observedRectOccluders = nextElements;

  rectOccluderCleanup?.();
  rectOccluderCleanup = null;

  if (nextElements.length === 0) {
    cancelPendingRectRefresh();
    return;
  }

  const styleObserver = typeof MutationObserver !== "undefined"
    ? new MutationObserver((records) => {
        for (const record of records) {
          if (record.attributeName !== null && RECT_VISIBILITY_ATTRIBUTES.has(record.attributeName)) {
            updateOverlayState();
            return;
          }
        }
        scheduleRectOccluderRefresh();
      })
    : null;
  const resizeObserver = typeof ResizeObserver !== "undefined"
    ? new ResizeObserver(() => {
        scheduleRectOccluderRefresh();
      })
    : null;
  const onTransitionOrAnimation = (event: Event) => {
    if (RECT_SETTLED_EVENTS.has(event.type)) {
      cancelPendingRectRefresh();
      refreshObservedRectOccluders();
      return;
    }
    scheduleRectOccluderRefresh();
  };
  const onWindowResize = () => {
    scheduleRectOccluderRefresh(true);
  };

  for (const el of nextElements) {
    styleObserver?.observe(el, {
      attributes: true,
      attributeFilter: RECT_OCCLUDER_ATTRIBUTE_FILTER,
    });
    resizeObserver?.observe(el);
    for (const eventName of RECT_OCCLUDER_TRANSITION_EVENTS) {
      el.addEventListener(eventName, onTransitionOrAnimation);
    }
  }
  if (typeof window !== "undefined") {
    window.addEventListener("resize", onWindowResize);
  }

  rectOccluderCleanup = () => {
    styleObserver?.disconnect();
    resizeObserver?.disconnect();
    for (const el of nextElements) {
      for (const eventName of RECT_OCCLUDER_TRANSITION_EVENTS) {
        el.removeEventListener(eventName, onTransitionOrAnimation);
      }
    }
    if (typeof window !== "undefined") {
      window.removeEventListener("resize", onWindowResize);
    }
  };

  // An anchored popover may be placed by a style write after mount (it starts off screen until
  // its position is computed), so schedule a single shared rAF re-measure once laid out.
  scheduleMountLayoutRefresh();
}

function updateOverlayState(): void {
  cancelPendingRectRefresh();
  const next = getOverlayState();
  currentOverlayState = next;
  syncRectOccluderObservers(next.occluders);
  reportDomOverlayInputOwner(next.inputOwned || next.wheelOwned);
  notifyOverlaySubscribers(next);
}

/** Re-measures active occlusion boxes after a programmatic move/resize without a DOM mutation. */
export function notifyNativeSurfaceOcclusionChanged(): void {
  if (overlaySubscribers.size === 0) return;
  updateOverlayState();
}

function couldBeScannedSurface(el: Element): boolean {
  return (
    el.hasAttribute("role") ||
    el.hasAttribute("data-native-terminal-input-owner") ||
    el.hasAttribute("data-native-terminal-wheel-owner") ||
    el.hasAttribute("data-native-browser-occlusion") ||
    el.hasAttribute("data-native-terminal-nonmac-occluder") ||
    el.hasAttribute("data-sonner-toast")
  );
}

function holdsScannedSurface(node: Node): boolean {
  // Removed subtrees are detached but still queryable.
  if (!(node instanceof Element)) return false;
  if (couldBeScannedSurface(node) && node.matches(SCANNED_SURFACE_SELECTOR)) return true;
  if (node.firstElementChild === null) return false;
  // Walk descendants checking cheap O(1) attribute presence before running complex CSS selector matching.
  const stack: Element[] = [node];
  while (stack.length > 0) {
    const parent = stack.pop()!;
    let child = parent.firstElementChild;
    while (child !== null) {
      if (couldBeScannedSurface(child) && child.matches(SCANNED_SURFACE_SELECTOR)) return true;
      if (child.firstElementChild !== null) stack.push(child);
      child = child.nextElementSibling;
    }
  }
  return false;
}

/** Whether a mutation can change what getOverlayState reports; any other DOM churn is skipped. */
function affectsOverlayState(record: MutationRecord): boolean {
  if (record.type === "attributes") {
    if (!(record.target instanceof Element)) return false;
    if (record.attributeName !== null && SURFACE_IDENTITY_ATTRIBUTES.has(record.attributeName)) {
      return true;
    }
    if (holdsScannedSurface(record.target)) return true;
    return hasAnyOverlaySurface(currentOverlayState) && record.target.closest(SURFACE_CONTAINER_SELECTOR) !== null;
  }
  // Content changing inside an active surface (or a menu inside a popper wrapper) can resize or open it.
  if (
    hasAnyOverlaySurface(currentOverlayState) &&
    record.target instanceof Element &&
    record.target.closest(SURFACE_CONTAINER_SELECTOR) !== null
  ) {
    return true;
  }
  for (const node of record.addedNodes) if (holdsScannedSurface(node)) return true;
  for (const node of record.removedNodes) if (holdsScannedSurface(node)) return true;
  return false;
}

function subscribeOverlayState(subscriber: OverlaySubscriber): () => void {
  overlaySubscribers.add(subscriber);
  if (!overlayObserver) {
    overlayObserver = new MutationObserver((records) => {
      if (records.some(affectsOverlayState)) updateOverlayState();
    });
    overlayObserver.observe(document.body, {
      childList: true, subtree: true, attributes: true,
      attributeFilter: [
        "role", "data-slot", "data-native-terminal-yield", "data-native-terminal-keep-visible",
        "data-native-terminal-force-yield", "data-native-terminal-input-owner",
        "data-native-terminal-wheel-owner", "data-native-terminal-occlusion",
        "data-native-browser-occlusion", "data-native-terminal-nonmac-occluder",
        "data-removed", "data-visible", "data-state",
        "aria-hidden", "hidden",
      ],
    });
    updateOverlayState();
  } else if (currentOverlayState !== null) {
    subscriber(currentOverlayState, createBoxReader());
  } else {
    updateOverlayState();
  }
  return () => {
    overlaySubscribers.delete(subscriber);
    if (overlaySubscribers.size === 0) {
      overlayObserver?.disconnect();
      overlayObserver = null;
      rectOccluderCleanup?.();
      rectOccluderCleanup = null;
      cancelPendingRectRefresh();
      observedRectOccluders = [];
      currentOverlayState = null;
      lastReportedInputOwner = undefined;
    }
  };
}

/** Resets module observers/subscribers between tests; callers unmount hooks via test cleanup() first. */
export function resetNativeTerminalVisibilityForTests(): void {
  overlayObserver?.disconnect();
  overlayObserver = null;
  rectOccluderCleanup?.();
  rectOccluderCleanup = null;
  cancelPendingRectRefresh();
  observedRectOccluders = [];
  currentOverlayState = null;
  overlaySubscribers.clear();
  lastReportedInputOwner = undefined;
}

export function NativeTerminalVisibilityProvider({
  visible,
  occluded = false,
  children,
}: PropsWithChildren<{ visible: boolean; occluded?: boolean }>): ReactElement {
  // A nested owner narrows its parent: a tab shown inside a hidden surface is still hidden.
  const parent = useContext(NativeTerminalVisibilityContext);
  return (
    <NativeTerminalVisibilityContext.Provider
      value={{ visible: parent.visible && visible, occluded: parent.occluded || occluded }}
    >
      {children}
    </NativeTerminalVisibilityContext.Provider>
  );
}

/**
 * macOS surfaces are below WebKit, so overlays block input without hiding the
 * terminal. Other platforms still yield their native surfaces to DOM overlays.
 * Explicit owner hiding applies on every platform.
 */
export function useNativeTerminalVisibilityState(): { readonly visible: boolean; readonly interactive: boolean } {
  const owner = useContext(NativeTerminalVisibilityContext);
  const [overlay, setOverlay] = useState(getOverlayState);

  useEffect(() => {
    if (typeof document === "undefined" || typeof MutationObserver === "undefined") {
      return;
    }

    return subscribeOverlayState((next) => {
      // Only the fields this hook derives from decide whether it re-renders; a surface that
      // merely takes the keys leaves visible/interactive untouched for its readers.
      setOverlay((current) => (current.inputOwned === next.inputOwned &&
        current.occluding === next.occluding
        ? current : next));
    });
  }, []);

  const occluded = owner.occluded || overlay.occluding;
  return {
    visible: owner.visible && (isMacShortcutPlatform() || !occluded),
    interactive: owner.visible && !owner.occluded && !overlay.inputOwned,
  };
}

export function useNativeTerminalVisibility(): boolean {
  return useNativeTerminalVisibilityState().interactive;
}

/**
 * Whether the enclosing workspace/pane visibility owner is shown (ignoring DOM overlay occlusion).
 * DOM panes inside the hidden Worktrees surface use this so their hotkeys and listeners stay idle
 * while another Activity Mode (Browser, Mail, Remote Desktop, Supervisor) is active.
 */
export function useNativeSurfaceOwnerVisible(): boolean {
  return useContext(NativeTerminalVisibilityContext).visible;
}

/** Whether the enclosing owner covers its panes itself, for as long as a drag moves or targets them. */
export function useNativeSurfaceOwnerOccluded(): boolean {
  return useContext(NativeTerminalVisibilityContext).occluded;
}

/** `measure` of the current occluders against `target`, kept current as either moves. */
function useOcclusionMeasure<T extends boolean | string>(
  target: RefObject<Element | null>,
  measure: (occluders: readonly Occluder[], target: Element | null, readBox?: BoxReader) => T,
  disabled = false,
): T {
  const [measured, setMeasured] = useState<T>(() =>
    disabled ? measure([], null) : measure((currentOverlayState ?? getOverlayState()).occluders, null),
  );

  useEffect(() => {
    if (disabled || typeof document === "undefined" || typeof MutationObserver === "undefined") {
      return;
    }

    let frame: number | null = null;
    let targetMoveCleanup: (() => void) | null = null;

    const recheck = () => {
      const occluders = (currentOverlayState ?? getOverlayState()).occluders;
      setMeasured(measure(occluders, target.current));
    };

    const scheduleRecheck = () => {
      if (frame !== null) return;
      frame = requestAnimationFrame(() => {
        frame = null;
        recheck();
      });
    };

    const syncTargetMoveWatchers = (hasRectOccluder: boolean) => {
      if (!hasRectOccluder || !target.current) {
        targetMoveCleanup?.();
        targetMoveCleanup = null;
        return;
      }
      if (targetMoveCleanup) return;
      const el = target.current;
      const resizeObserver = typeof ResizeObserver !== "undefined"
        ? new ResizeObserver(scheduleRecheck)
        : null;
      const ancestorObserver = typeof MutationObserver !== "undefined"
        ? new MutationObserver(scheduleRecheck)
        : null;

      // Start at `el` so style/class moves on the target itself are caught without watching its inner DOM.
      let cursor: Element | null = el;
      while (cursor && cursor !== document.documentElement) {
        resizeObserver?.observe(cursor);
        ancestorObserver?.observe(cursor, {
          childList: cursor !== el,
          subtree: false,
          attributes: true,
          attributeFilter: ["style", "class", "hidden", "data-state"],
        });
        cursor = cursor.parentElement;
      }
      const onScroll = (event: Event) => {
        const current = target.current;
        if (!current) return;
        if (!(event.target instanceof Node) || !event.target.contains(current)) return;
        scheduleRecheck();
      };
      document.addEventListener("scroll", onScroll, { capture: true, passive: true });

      targetMoveCleanup = () => {
        resizeObserver?.disconnect();
        ancestorObserver?.disconnect();
        document.removeEventListener("scroll", onScroll, { capture: true });
      };
    };

    const unsubscribe = subscribeOverlayState((next, readBox) => {
      setMeasured(measure(next.occluders, target.current, readBox));
      const hasRectOccluder = next.occluders.some((occluder) => occluder !== "viewport");
      syncTargetMoveWatchers(hasRectOccluder);
      if (frame !== null) {
        cancelAnimationFrame(frame);
        frame = null;
      }
    });
    return () => {
      if (frame !== null) cancelAnimationFrame(frame);
      targetMoveCleanup?.();
      targetMoveCleanup = null;
      unsubscribe();
    };
  }, [disabled, measure, target]);

  return disabled ? measure([], null) : measured;
}

/**
 * Whether a native surface drawn above the app webview (a browser child webview) may stay on
 * screen at `target`'s box: its owner shows it and no occluding overlay overlaps that box.
 * Unlike the terminal, such a surface paints over DOM overlays on every platform, so it hides
 * under any overlap; an overlay elsewhere on screen leaves it visible.
 */
export function useNativeSurfaceUnobstructed(target: RefObject<Element | null>): boolean {
  const owner = useContext(NativeTerminalVisibilityContext);
  const covered = useOcclusionMeasure(target, occludesTarget);
  return owner.visible && !owner.occluded && !covered;
}

/**
 * CSS padding a browser pane takes so a toast that stays until dismissed sits next to the page
 * instead of masking it. `target` is the whole border-box pane, whose box the padding does not change.
 */
export function usePersistentToastPadding(target: RefObject<Element | null>): string {
  return useOcclusionMeasure(target, persistentToastPadding);
}

function nonMacTerminalOverlayOccludesTarget(
  occluders: readonly Occluder[],
  target: Element | null,
  readBox: BoxReader = readElementBox,
): boolean {
  if (isMacShortcutPlatform() || target === null) return false;
  const nonMacOccluders = occluders.filter(
    (occluder) =>
      occluder !== "viewport" && occluder.element.matches(NON_MAC_TERMINAL_RECT_OCCLUDER_SELECTOR),
  );
  if (nonMacOccluders.length === 0) return false;
  return occludesTarget(nonMacOccluders, target, readBox);
}

/**
 * Whether a non-macOS floating DOM overlay (such as MailOtpBanner, StarNagCard, or active
 * ShortcutHints) overlaps `target`'s rect. On macOS, native terminal surfaces render below the
 * WebView so this always returns false.
 */
export function useNonMacTerminalOverlayOccluded(target: RefObject<Element | null>): boolean {
  return useOcclusionMeasure(target, nonMacTerminalOverlayOccludesTarget, isMacShortcutPlatform());
}

/**
 * CSS margin that keeps a native terminal surface off every toast outside macOS, where the surface
 * paints above the DOM. The terminal stays visible and keeps its input. `target` is the whole pane,
 * whose box the margin does not change.
 */
export function useTerminalToastInset(target: RefObject<Element | null>): string {
  return useOcclusionMeasure(target, terminalToastInset);
}

/**
 * True while a surface that is not a dialog owns the keyboard (the Remote Desktop canvas).
 *
 * The terminal keeps its PTY binding and scrollback, so it must stay attached; what it must
 * stop doing is claiming input: document keystrokes, native paste/copy events, and DOM focus.
 * Each of those would deliver a key the user typed on the remote screen to the local PTY.
 */
export function useExternalInputOwner(): boolean {
  const owner = useContext(NativeTerminalVisibilityContext);
  const [overlay, setOverlay] = useState(getOverlayState);

  useEffect(() => {
    if (typeof document === "undefined" || typeof MutationObserver === "undefined") {
      return;
    }

    return subscribeOverlayState((next) => {
      setOverlay((current) => (current.externalInputOwned === next.externalInputOwned ? current : next));
    });
  }, []);

  return owner.visible && !owner.occluded && overlay.externalInputOwned;
}
