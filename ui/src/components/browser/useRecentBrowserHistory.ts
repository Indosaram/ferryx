import { useCallback, useEffect, useRef, useState } from "react";
import type { UnlistenFn } from "@tauri-apps/api/event";

import { listHostHistory, onBrowserLibraryChanged, type HostHistoryEntry } from "../../lib/browserLibrary";

/**
 * Recent pages from the host history store, for the History menu and the omnibox before typing.
 * Any window's visit refreshes the list; with history off it stays empty.
 */
export function useRecentBrowserHistory(remember: boolean): { entries: HostHistoryEntry[]; refresh: () => void } {
  const [entries, setEntries] = useState<HostHistoryEntry[]>([]);
  const refreshRef = useRef(() => undefined as void);
  refreshRef.current = () => {
    if (!remember) {
      setEntries([]);
      return;
    }
    void Promise.resolve()
      .then(() => listHostHistory("", undefined, 50))
      .then((loaded) => setEntries(loaded ?? []))
      .catch((error: unknown) => {
        console.warn("Loading recent browser history failed", error);
        setEntries([]);
      });
  };
  useEffect(() => {
    refreshRef.current();
  }, [remember]);
  useEffect(() => {
    let disposed = false;
    let unlisten: UnlistenFn | undefined;
    void Promise.resolve()
      .then(() => onBrowserLibraryChanged((kind) => {
        if (kind === "history") refreshRef.current();
      }))
      .then((cleanup) => {
        if (disposed) cleanup?.();
        else unlisten = cleanup;
      })
      .catch((error: unknown) => console.warn("Browser library change subscription failed", error));
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);
  const refresh = useCallback(() => refreshRef.current(), []);
  return { entries, refresh };
}
