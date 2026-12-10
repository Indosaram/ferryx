import { useCallback, useEffect, useMemo, useRef } from "react";

/** How long an archive or delete can be undone before it reaches the server. */
export const UNDO_WINDOW_MS = 6_000;

interface PendingCommit {
  readonly timer: ReturnType<typeof setTimeout>;
  readonly commit: () => Promise<void>;
}

/**
 * Archive and delete act at once in the list and reach the server only after the undo window,
 * so Undo never has to chase a message the server already moved (and renumbered). A commit
 * still pending when the client unmounts runs then: leaving the pane never drops an action.
 */
export function useDeferredCommits() {
  const pending = useRef(new Map<string, PendingCommit>());

  useEffect(() => {
    const commits = pending.current;
    return () => {
      const all = [...commits.values()];
      commits.clear();
      for (const entry of all) {
        clearTimeout(entry.timer);
        void entry.commit();
      }
    };
  }, []);

  const schedule = useCallback((key: string, commit: () => Promise<void>, delayMs: number = UNDO_WINDOW_MS) => {
    const existing = pending.current.get(key);
    if (existing) clearTimeout(existing.timer);
    const timer = setTimeout(() => {
      pending.current.delete(key);
      void commit();
    }, delayMs);
    pending.current.set(key, { timer, commit });
  }, []);

  /** True when the action had not reached the server yet and is now dropped. */
  const cancel = useCallback((key: string): boolean => {
    const entry = pending.current.get(key);
    if (!entry) return false;
    clearTimeout(entry.timer);
    pending.current.delete(key);
    return true;
  }, []);

  return useMemo(() => ({ schedule, cancel }), [schedule, cancel]);
}
