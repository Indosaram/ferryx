// Phone navigation for the supervisor-first home: the Supervisor panel (home), the Worktrees
// screen "+" opens to start a session, and a Session screen pushed on top. There is no tab bar.
// Moving between the two home screens replaces the history entry; a Session screen and every
// overlay push one, so the back gesture closes the topmost overlay first, then returns from the
// session, then leaves.
// Entering and leaving the Session screen runs through runPhoneTransition (a push/pop slide
// where the browser supports view transitions); home switches and resets stay instant.
import { useCallback, useEffect, useReducer, useRef, useState } from "react";

import { runPhoneTransition } from "./phoneTransition";

export type PhoneDestination = "supervisor" | "worktrees" | "fleet" | "mail";

export type PhoneScreen =
  | { readonly kind: "home"; readonly destination: PhoneDestination }
  | { readonly kind: "session"; readonly from: PhoneDestination };

/** The key this hook owns inside `history.state`; other keys there are left untouched. */
export const PHONE_HISTORY_KEY = "ferryxPhone";

const HOME_DEFAULT: PhoneScreen = { kind: "home", destination: "worktrees" };

function isDestination(value: unknown): value is PhoneDestination {
  return value === "supervisor" || value === "worktrees" || value === "fleet" || value === "mail";
}

function sameScreen(a: PhoneScreen, b: PhoneScreen): boolean {
  return a.kind === "home"
    ? b.kind === "home" && a.destination === b.destination
    : b.kind === "session" && a.from === b.from;
}

function screenFromState(state: unknown): PhoneScreen | null {
  if (!state || typeof state !== "object") return null;
  const raw = (state as Record<string, unknown>)[PHONE_HISTORY_KEY];
  if (!raw || typeof raw !== "object") return null;
  const entry = raw as Record<string, unknown>;
  if (entry.kind === "home" && isDestination(entry.destination)) return { kind: "home", destination: entry.destination };
  if (entry.kind === "session" && isDestination(entry.from)) return { kind: "session", from: entry.from };
  return null;
}

function overlayIdFromState(state: unknown): string | null {
  if (!state || typeof state !== "object") return null;
  const raw = (state as Record<string, unknown>)[OVERLAY_HISTORY_KEY];
  return typeof raw === "string" ? raw : null;
}

function writeHistory(screen: PhoneScreen, mode: "push" | "replace"): void {
  const base = window.history.state && typeof window.history.state === "object" ? window.history.state : {};
  const { [OVERLAY_HISTORY_KEY]: overlay, ...page } = base as Record<string, unknown>;
  const overlayDead =
    typeof overlay === "string" && (closedOverlayIds.delete(overlay) || inFlightOverlayIds.delete(overlay));
  // A session opened from an open menu or sheet takes over that overlay's entry, so the overlay's
  // own cleanup has nothing to pop and one back gesture returns home. A closed or already-popping
  // overlay no longer owns the entry: push a fresh one so pending history traversals cancel.
  if (mode === "push" && (overlay === undefined || overlayDead)) {
    inFlightOverlayIds.clear();
    window.history.pushState({ ...page, [PHONE_HISTORY_KEY]: screen }, "");
  } else if (mode === "push") {
    window.history.replaceState({ ...page, [PHONE_HISTORY_KEY]: screen }, "");
  } else {
    window.history.replaceState({ ...base, [PHONE_HISTORY_KEY]: screen }, "");
  }
}

export type PhoneBackOptions = {
  /** The caller has already moved the Session screen away: no pop slide on top of that. */
  readonly instant?: boolean;
};

export type PhoneNavigation = {
  readonly screen: PhoneScreen;
  /** The home screen on show (the one a Session screen returns to). */
  readonly destination: PhoneDestination;
  readonly selectTab: (destination: PhoneDestination) => void;
  readonly openSession: () => void;
  readonly back: (options?: PhoneBackOptions) => void;
  readonly reset: () => void;
};

/**
 * `enabled` is false on wide layouts and before sign-in: then the hook neither reads nor
 * writes history, and the screen stays at the Supervisor home default.
 *
 * `openSessionId` is the session the page has open in either layout. Rotating a phone passes
 * through the wide layout, so narrowing again returns to the Session screen it left, or to the
 * session opened while the layout was wide.
 */
export function usePhoneNavigation(enabled: boolean, openSessionId: string | null = null): PhoneNavigation {
  const [screen, setScreen] = useState<PhoneScreen>(HOME_DEFAULT);
  /** A screen a view transition has committed to but not yet rendered (its update runs async). */
  const pendingRef = useRef<PhoneScreen | null>(null);
  const pendingBackToHomeRef = useRef(false);
  const moveSeqRef = useRef(0);
  const openSessionIdRef = useRef(openSessionId);
  openSessionIdRef.current = openSessionId;
  /** What was on screen when the layout widened; null while the phone layout is the one shown. */
  const widenedRef = useRef<{ readonly inSession: boolean; readonly sessionId: string | null } | null>(null);
  const screenRef = useRef(screen);
  screenRef.current = pendingRef.current ?? screen;
  /** Every screen change goes through here. Home <-> Session runs the matching slide unless
      `instant`; the refs lead the state so a call before the transition's update runs (or a
      render in between) sees the screen already chosen, and a superseded transition's late
      update never overwrites a newer screen. */
  const moveTo = useCallback((next: PhoneScreen, instant = false) => {
    const previous = screenRef.current;
    // back() already moved home; the popstate its history.back() fires asks for the same
    // screen and must not cut the running pop transition short.
    if (sameScreen(previous, next)) return;
    const seq = (moveSeqRef.current += 1);
    screenRef.current = next;
    pendingRef.current = next;
    const apply = () => {
      if (moveSeqRef.current !== seq) return;
      pendingRef.current = null;
      setScreen(next);
    };
    if (instant || previous.kind === next.kind) apply();
    else runPhoneTransition(next.kind === "session" ? "push" : "pop", apply);
  }, []);

  useEffect(() => {
    if (!enabled) {
      // Widened past the phone layout: keep the person's tab and drop only the pushed Session
      // screen, whose history entry the wide layout does not own. Sign-out calls reset().
      pendingBackToHomeRef.current = false;
      const current = screenRef.current;
      widenedRef.current = { inSession: current.kind === "session", sessionId: openSessionIdRef.current };
      if (current.kind === "session") moveTo({ kind: "home", destination: current.from }, true);
      return;
    }
    const widened = widenedRef.current;
    widenedRef.current = null;
    const home = screenRef.current;
    const returning = widened !== null && home.kind === "home" && openSessionIdRef.current !== null &&
      (widened.inSession || openSessionIdRef.current !== widened.sessionId);
    if (returning) {
      const session: PhoneScreen = { kind: "session", from: home.destination };
      // The entry pushed before the layout widened is still the current one and is used again.
      if (screenFromState(window.history.state)?.kind !== "session") {
        writeHistory(home, "replace");
        writeHistory(session, "push");
      }
      moveTo(session, true);
    } else {
      // Anchor the current entry as the home the back gesture lands on.
      writeHistory(home, "replace");
    }
    const onPop = (event: PopStateEvent) => {
      const activeOverlay = overlayIdFromState(event.state);
      for (const id of inFlightOverlayIds) {
        if (id !== activeOverlay) inFlightOverlayIds.delete(id);
      }
      // An entry this hook did not write is the one it anchored on: that is the home.
      const next = screenFromState(event.state);
      const current = screenRef.current;
      if (pendingBackToHomeRef.current && current.kind === "home") {
        if (next?.kind === "session") {
          // Back ran while a closing overlay (or stacked session entry) was still unwinding; keep
          // the UI on home and step back once more to reach the home entry.
          if (!activeOverlay || !inFlightOverlayIds.has(activeOverlay)) {
            if (activeOverlay) closedOverlayIds.delete(activeOverlay);
            window.history.back();
          }
          return;
        }
        pendingBackToHomeRef.current = false;
        if (next?.kind === "home" && !sameScreen(current, next)) writeHistory(current, "replace");
        return;
      }
      // Home tabs replace their entry and never stack, so an entry naming another tab is one an
      // overlay covered while the tab changed: the tab stays and the entry is brought up to date.
      if (current.kind === "home" && next?.kind === "home") {
        if (!sameScreen(current, next)) writeHistory(current, "replace");
        return;
      }
      moveTo(next ?? { kind: "home", destination: current.kind === "home" ? current.destination : current.from });
    };
    window.addEventListener("popstate", onPop);
    return () => window.removeEventListener("popstate", onPop);
  }, [enabled, moveTo]);

  const selectTab = useCallback(
    (destination: PhoneDestination) => {
      const current = screenRef.current;
      if (current.kind === "home" && current.destination === destination) return;
      const next: PhoneScreen = { kind: "home", destination };
      moveTo(next, true);
      if (enabled) writeHistory(next, "replace");
    },
    [enabled, moveTo],
  );

  const openSession = useCallback(() => {
    const current = screenRef.current;
    if (current.kind === "session") return;
    pendingBackToHomeRef.current = false;
    const next: PhoneScreen = { kind: "session", from: current.destination };
    moveTo(next, !enabled);
    if (enabled) writeHistory(next, "push");
  }, [enabled, moveTo]);

  const back = useCallback((options?: PhoneBackOptions) => {
    const current = screenRef.current;
    if (current.kind !== "session") return;
    moveTo({ kind: "home", destination: current.from }, !enabled || options?.instant === true);
    if (!enabled) return;
    const state = window.history.state;
    const overlayId = overlayIdFromState(state);
    if (overlayId && inFlightOverlayIds.has(overlayId)) {
      // Wait for the closing overlay's in-flight history.back() to land on the session entry before
      // popping the session entry itself.
      pendingBackToHomeRef.current = true;
      return;
    }
    if (overlayId && closedOverlayIds.delete(overlayId)) {
      // Take over the pending overlay pop so only one history.back() is in flight at a time.
      pendingBackToHomeRef.current = true;
      window.history.back();
      return;
    }
    // Pop the entry openSession pushed so the back gesture does not revisit the session.
    if (screenFromState(state)?.kind === "session") {
      pendingBackToHomeRef.current = true;
      window.history.back();
    }
  }, [enabled, moveTo]);

  const reset = useCallback(() => {
    pendingBackToHomeRef.current = false;
    if (widenedRef.current) widenedRef.current = { inSession: false, sessionId: openSessionIdRef.current };
    moveTo(HOME_DEFAULT, true);
    if (enabled) writeHistory(HOME_DEFAULT, "replace");
  }, [enabled, moveTo]);

  return {
    screen,
    destination: screen.kind === "home" ? screen.destination : screen.from,
    selectTab,
    openSession,
    back,
    reset,
  };
}

/** The key an open overlay owns inside `history.state`. */
export const OVERLAY_HISTORY_KEY = "ferryxOverlay";

let overlaySeq = 0;
const closedOverlayIds = new Set<string>();
const inFlightOverlayIds = new Set<string>();

/**
 * Gives an open sheet or drawer its own history entry, so the platform back gesture closes it
 * before it touches the page underneath. Closing it any other way pops that entry again. When
 * one sheet closes and another opens in the same commit, the incoming sheet reuses the slot via
 * replaceState so the outgoing cleanup does not pop the incoming sheet on the next tick.
 *
 * `onClose` may decline (work in flight) or close only an inner menu. The back gesture has used up
 * the entry by then, so an overlay that is still open afterwards gets a new one.
 */
export function useOverlayHistory(open: boolean, onClose: () => void): void {
  const [pops, countPop] = useReducer((count: number) => count + 1, 0);
  const closeRef = useRef(onClose);
  closeRef.current = onClose;
  useEffect(() => {
    if (!open) return;
    const id = `overlay-${(overlaySeq += 1)}`;
    const base = window.history.state && typeof window.history.state === "object" ? window.history.state : {};
    const prevId = typeof (base as Record<string, unknown>)[OVERLAY_HISTORY_KEY] === "string"
      ? ((base as Record<string, unknown>)[OVERLAY_HISTORY_KEY] as string)
      : null;
    if (prevId && closedOverlayIds.delete(prevId)) {
      window.history.replaceState({ ...base, [OVERLAY_HISTORY_KEY]: id }, "");
    } else {
      window.history.pushState({ ...base, [OVERLAY_HISTORY_KEY]: id }, "");
    }
    let owned = true;
    const onPop = (event: PopStateEvent) => {
      const state = event.state as Record<string, unknown> | null;
      if (state?.[OVERLAY_HISTORY_KEY] === id) return;
      inFlightOverlayIds.delete(id);
      owned = false;
      closeRef.current();
      countPop();
    };
    window.addEventListener("popstate", onPop);
    return () => {
      window.removeEventListener("popstate", onPop);
      const state = window.history.state as Record<string, unknown> | null;
      if (owned && state?.[OVERLAY_HISTORY_KEY] === id) {
        closedOverlayIds.add(id);
        queueMicrotask(() => {
          if (!closedOverlayIds.delete(id)) return;
          const latest = window.history.state as Record<string, unknown> | null;
          if (latest?.[OVERLAY_HISTORY_KEY] === id) {
            inFlightOverlayIds.add(id);
            window.addEventListener("popstate", () => inFlightOverlayIds.delete(id), { once: true });
            window.history.back();
          }
        });
      }
    };
  }, [open, pops]);
}
