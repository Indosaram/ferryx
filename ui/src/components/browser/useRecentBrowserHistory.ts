import { useCallback, useEffect, useState } from "react";
import type { UnlistenFn } from "@tauri-apps/api/event";

import { listHostHistory, onBrowserLibraryChanged, type HostHistoryEntry } from "../../lib/browserLibrary";

const EMPTY_ENTRIES: HostHistoryEntry[] = [];

type Listener = (entries: HostHistoryEntry[]) => void;

let cachedEntries: HostHistoryEntry[] = EMPTY_ENTRIES;
let hasLoaded = false;
let inFlight: Promise<HostHistoryEntry[]> | null = null;
let sharedUnlisten: UnlistenFn | undefined;
let listenerSetupStarted = false;
const subscribers = new Set<Listener>();

function notify(): void {
  for (const listener of subscribers) {
    listener(cachedEntries);
  }
}

function fetchSharedHistory(force = false): Promise<HostHistoryEntry[]> {
  if (!force && inFlight) return inFlight;
  const request = Promise.resolve()
    .then(() => listHostHistory("", undefined, 50))
    .then((loaded) => {
      if (inFlight !== request) return EMPTY_ENTRIES;
      const next = loaded ?? EMPTY_ENTRIES;
      cachedEntries = next;
      hasLoaded = true;
      notify();
      return next;
    })
    .catch((error: unknown) => {
      if (inFlight !== request) return EMPTY_ENTRIES;
      console.warn("Loading recent browser history failed", error);
      cachedEntries = EMPTY_ENTRIES;
      hasLoaded = true;
      notify();
      return EMPTY_ENTRIES;
    })
    .finally(() => {
      if (inFlight === request) inFlight = null;
    });
  inFlight = request;
  return request;
}

function ensureSharedListener(): void {
  if (listenerSetupStarted) return;
  listenerSetupStarted = true;
  void Promise.resolve()
    .then(() =>
      onBrowserLibraryChanged((kind) => {
        if (kind === "history" && subscribers.size > 0) {
          void fetchSharedHistory(false);
        }
      }),
    )
    .then((cleanup) => {
      if (subscribers.size === 0) {
        cleanup?.();
        listenerSetupStarted = false;
      } else {
        sharedUnlisten = cleanup;
      }
    })
    .catch((error: unknown) => {
      listenerSetupStarted = false;
      console.warn("Browser library change subscription failed", error);
    });
}

function maybeReleaseSharedListener(): void {
  if (subscribers.size > 0) return;
  sharedUnlisten?.();
  sharedUnlisten = undefined;
  listenerSetupStarted = false;
  cachedEntries = EMPTY_ENTRIES;
  hasLoaded = false;
  inFlight = null;
}

/** @internal Test helper to reset module-level shared state between test cases. */
export function __resetRecentBrowserHistoryCacheForTests(): void {
  cachedEntries = EMPTY_ENTRIES;
  hasLoaded = false;
  inFlight = null;
  sharedUnlisten?.();
  sharedUnlisten = undefined;
  listenerSetupStarted = false;
  subscribers.clear();
}

/**
 * Recent pages from the host history store, for the History menu and the omnibox before typing.
 * Shares one cached fetch, one in-flight promise, and one Tauri listener across all mounted panes.
 * Any window's visit refreshes the list; with history off it stays empty.
 */
export function useRecentBrowserHistory(remember: boolean): { entries: HostHistoryEntry[]; refresh: () => void } {
  const [entries, setEntries] = useState<HostHistoryEntry[]>(() => (remember && hasLoaded ? cachedEntries : EMPTY_ENTRIES));

  useEffect(() => {
    if (!remember) {
      setEntries(EMPTY_ENTRIES);
      return;
    }
    const listener: Listener = (next) => setEntries(next);
    subscribers.add(listener);
    ensureSharedListener();
    if (hasLoaded) {
      setEntries(cachedEntries);
    } else {
      void fetchSharedHistory(false);
    }
    return () => {
      subscribers.delete(listener);
      maybeReleaseSharedListener();
    };
  }, [remember]);

  const refresh = useCallback(() => {
    if (!remember) {
      setEntries(EMPTY_ENTRIES);
      return;
    }
    void fetchSharedHistory(false);
  }, [remember]);

  return { entries: remember ? entries : EMPTY_ENTRIES, refresh };
}
