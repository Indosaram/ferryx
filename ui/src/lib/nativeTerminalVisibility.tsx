import {
  createContext,
  useContext,
  useEffect,
  useState,
  type PropsWithChildren,
  type ReactElement,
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

// Docked search sits outside native bounds: retain rendering, not terminal input.
// This applies to the marked surface only; it never exempts a separate modal.
const KEEP_VISIBLE_SELECTOR = '[data-native-terminal-keep-visible="true"]';

type OverlayState = { inputOwned: boolean; occluding: boolean; externalInputOwned: boolean };

const overlaySubscribers = new Set<(state: OverlayState) => void>();
let overlayObserver: MutationObserver | null = null;
let lastReportedInputOwner: boolean | undefined;

function getOverlayState(): OverlayState {
  if (typeof document === "undefined") {
    return { inputOwned: false, occluding: false, externalInputOwned: false };
  }
  // A surface only forces the terminal to yield when it (and its ancestors) has
  // not opted out. Consulting the closest opt-out for every matching surface
  // means an opted-out popover cannot suppress a second, real modal.
  let inputOwned = false;
  let occluding = false;
  const surfaces = document.querySelectorAll(YIELDING_SURFACE_SELECTOR);
  for (const surface of surfaces) {
    if (surface.closest(OPT_OUT_SELECTOR) !== null) continue;
    // An invisible surface cannot own input, so it must not suppress a live terminal.
    if (surface.closest(FORCE_YIELD_SELECTOR) === null &&
        surface.closest(HIDDEN_SURFACE_SELECTOR) !== null) {
      continue;
    }
    inputOwned = true;
    if (!surface.matches(KEEP_VISIBLE_SELECTOR)) occluding = true;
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
  return { inputOwned, occluding, externalInputOwned };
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
  reportDomOverlayInputOwner(next.inputOwned);
  for (const subscriber of overlaySubscribers) subscriber(next);
}

function subscribeOverlayState(subscriber: (state: OverlayState) => void): () => void {
  overlaySubscribers.add(subscriber);
  if (!overlayObserver) {
    overlayObserver = new MutationObserver(updateOverlayState);
    overlayObserver.observe(document.body, {
      childList: true, subtree: true, attributes: true,
      attributeFilter: [
        "role", "data-native-terminal-yield", "data-native-terminal-keep-visible",
        "data-native-terminal-force-yield", "data-native-terminal-input-owner",
        "aria-hidden", "hidden",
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
  return (
    <NativeTerminalVisibilityContext.Provider value={{ visible, occluded }}>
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
