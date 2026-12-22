import { listen, type UnlistenFn } from "@tauri-apps/api/event";

import { currentWindowLabel } from "./windowIdentity";

/** Sent to the window that owns a page when the user moves native focus into that page. */
export const BROWSER_PAGE_FOCUSED_EVENT = "browser_page_focused";

export interface BrowserPageFocusedPayload {
  browserId: string;
}

/** Native page focus notifications scoped to the window that owns the focused page. */
export function onBrowserPageFocused(
  listener: (payload: BrowserPageFocusedPayload) => void,
): Promise<UnlistenFn> {
  return listen<BrowserPageFocusedPayload>(
    BROWSER_PAGE_FOCUSED_EVENT,
    (event) => listener(event.payload),
    { target: currentWindowLabel() },
  );
}

/**
 * The page of this window that holds native keyboard focus, or `null` while the app UI does. The
 * app DOM cannot tell pages apart: with two pages side by side `document.activeElement` is
 * `body` whichever one is typed in.
 */
let focusedPageId: string | null = null;
let stopTracking: (() => void) | null = null;
let trackers = 0;

export function notePageFocused(browserId: string | null): void {
  focusedPageId = browserId;
}

export function lastFocusedPageId(): string | null {
  return focusedPageId;
}

/** Keeps `lastFocusedPageId` current while any pane is mounted; all panes share one listener. */
export function trackPageFocus(): () => void {
  trackers += 1;
  if (!stopTracking) {
    let stopped = false;
    let unlisten: UnlistenFn | undefined;
    // The app window gains DOM focus exactly when native focus leaves a page for the app UI.
    const appFocused = () => notePageFocused(null);
    window.addEventListener("focus", appFocused);
    void onBrowserPageFocused(({ browserId }) => notePageFocused(browserId)).then(
      (dispose) => {
        if (stopped) dispose();
        else unlisten = dispose;
      },
      (error: unknown) => console.warn("[browser] page focus updates could not start", error),
    );
    stopTracking = () => {
      stopped = true;
      unlisten?.();
      window.removeEventListener("focus", appFocused);
    };
  }
  let released = false;
  return () => {
    if (released) return;
    released = true;
    trackers -= 1;
    if (trackers > 0) return;
    stopTracking?.();
    stopTracking = null;
    focusedPageId = null;
  };
}
