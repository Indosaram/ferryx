import { useEffect, useRef, useState } from "react";

import { onOpenPaneRequest } from "../lib/openPaneRequest";

/** How long a requested pane may take to appear in its computer's session list. */
export const PANE_LIST_WAIT_MS = 60_000;

/**
 * Opens a pane the supervisor's computer opened for the owner once a session list names it: the
 * list usually arrives after the request, from the computer's next inventory event.
 * `open` answers false while the list does not name the session yet. Past the wait, `onMissing`
 * says so and the request is dropped.
 */
export function usePaneToOpen<T>(
  options: T,
  open: (sessionId: string, options: T) => boolean,
  onMissing: (sessionId: string) => void,
  waitMs: number = PANE_LIST_WAIT_MS,
): void {
  const [pending, setPending] = useState<string | null>(null);
  const latest = useRef({ open, onMissing });
  latest.current = { open, onMissing };
  useEffect(() => onOpenPaneRequest(({ sessionId }) => setPending(sessionId)), []);
  useEffect(() => {
    if (pending && latest.current.open(pending, options)) setPending(null);
  }, [pending, options]);
  useEffect(() => {
    if (!pending) return;
    const timer = window.setTimeout(() => {
      latest.current.onMissing(pending);
      setPending(null);
    }, waitMs);
    return () => window.clearTimeout(timer);
  }, [pending, waitMs]);
}
