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
const YIELDING_SURFACE_SELECTOR = '[role="dialog"], [role="alertdialog"], [role="search"]';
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

// The surfaces getOverlayState scans. Every other selector is read through closest() from one
// of them, so a subtree added or removed without one inside cannot change the overlay state.
const SCANNED_SURFACE_SELECTOR = [
  YIELDING_SURFACE_SELECTOR, INPUT_OWNER_SELECTOR, WHEEL_OWNER_SELECTOR,
].join(", ");

type OcclusionRect = Readonly<{ left: number; top: number; right: number; bottom: number }>;
type Occluder = OcclusionRect | "viewport";

type OverlayState = {
  inputOwned: boolean;
  occluding: boolean;
  externalInputOwned: boolean;
  wheelOwned: boolean;
  /** What each occluding surface covers, for owners that hide only under an overlap. */
  occluders: readonly Occluder[];
};

const overlaySubscribers = new Set<(state: OverlayState) => void>();
let overlayObserver: MutationObserver | null = null;
let lastReportedInputOwner: boolean | undefined;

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
      continue;
    }
    occluding = true;
    occluders.push(occluderFor(surface));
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
  return { left, top, right, bottom };
}

/** Whether any occluder covers part of `target`. An unmeasured target counts as covered. */
function occludesTarget(occluders: readonly Occluder[], target: Element | null): boolean {
  if (occluders.length === 0) return false;
  if (target === null) return true;
  const box = target.getBoundingClientRect();
  return occluders.some((occluder) => occluder === "viewport" || (
    occluder.left < box.right && occluder.right > box.left &&
    occluder.top < box.bottom && occluder.bottom > box.top
  ));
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

function updateOverlayState(): void {
  const next = getOverlayState();
  reportDomOverlayInputOwner(next.inputOwned || next.wheelOwned);
  for (const subscriber of overlaySubscribers) subscriber(next);
}

function holdsScannedSurface(node: Node): boolean {
  // Removed subtrees are detached but still queryable.
  return node instanceof Element &&
    (node.matches(SCANNED_SURFACE_SELECTOR) || node.querySelector(SCANNED_SURFACE_SELECTOR) !== null);
}

/** Whether a mutation can change what getOverlayState reports; any other DOM churn is skipped. */
function affectsOverlayState(record: MutationRecord): boolean {
  if (record.type === "attributes") return true;
  // Content changing inside a surface can resize the box it occludes.
  if (record.target instanceof Element && record.target.closest(SCANNED_SURFACE_SELECTOR) !== null) return true;
  for (const node of record.addedNodes) if (holdsScannedSurface(node)) return true;
  for (const node of record.removedNodes) if (holdsScannedSurface(node)) return true;
  return false;
}

function subscribeOverlayState(subscriber: (state: OverlayState) => void): () => void {
  overlaySubscribers.add(subscriber);
  if (!overlayObserver) {
    overlayObserver = new MutationObserver((records) => {
      if (records.some(affectsOverlayState)) updateOverlayState();
    });
    overlayObserver.observe(document.body, {
      childList: true, subtree: true, attributes: true,
      attributeFilter: [
        "role", "data-native-terminal-yield", "data-native-terminal-keep-visible",
        "data-native-terminal-force-yield", "data-native-terminal-input-owner",
        "data-native-terminal-wheel-owner", "aria-hidden", "hidden",
      ],
    });
  }
  updateOverlayState();
  return () => {
    overlaySubscribers.delete(subscriber);
    if (overlaySubscribers.size === 0) {
      overlayObserver?.disconnect();
      overlayObserver = null;
      lastReportedInputOwner = undefined;
    }
  };
}

export function resetNativeTerminalVisibilityForTests(): void {
  overlayObserver?.disconnect();
  overlayObserver = null;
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

/**
 * Whether a native surface drawn above the app webview (a browser child webview) may stay on
 * screen at `target`'s box: its owner shows it and no occluding overlay overlaps that box.
 * Unlike the terminal, such a surface paints over DOM overlays on every platform, so it hides
 * under any overlap; an overlay elsewhere on screen leaves it visible.
 */
export function useNativeSurfaceUnobstructed(target: RefObject<Element | null>): boolean {
  const owner = useContext(NativeTerminalVisibilityContext);
  const [covered, setCovered] = useState(() => occludesTarget(getOverlayState().occluders, null));

  useEffect(() => {
    if (typeof document === "undefined" || typeof MutationObserver === "undefined") {
      return;
    }

    let frame: number | null = null;
    const unsubscribe = subscribeOverlayState((next) => {
      setCovered(occludesTarget(next.occluders, target.current));
      if (frame !== null) cancelAnimationFrame(frame);
      frame = null;
      if (!next.occluders.some((occluder) => occluder !== "viewport")) return;
      // An anchored popover is placed by a style write the observer does not watch (it starts
      // off screen until its position is computed), so its box is measured again once laid out.
      frame = requestAnimationFrame(() => {
        frame = null;
        setCovered(occludesTarget(getOverlayState().occluders, target.current));
      });
    });
    return () => {
      if (frame !== null) cancelAnimationFrame(frame);
      unsubscribe();
    };
  }, [target]);

  return owner.visible && !owner.occluded && !covered;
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
