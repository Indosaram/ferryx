/** Sent to the window that owns a page when the user moves native focus into that page. */
export const BROWSER_PAGE_FOCUSED_EVENT = "browser_page_focused";

/**
 * The page of this window that last took native keyboard focus. The app DOM cannot tell pages
 * apart: with two pages side by side `document.activeElement` is `body` whichever one is typed in.
 */
let focusedPageId: string | null = null;

export function notePageFocused(browserId: string | null): void {
  focusedPageId = browserId;
}

export function lastFocusedPageId(): string | null {
  return focusedPageId;
}
