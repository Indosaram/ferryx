import { useSyncExternalStore } from "react";

const DEFAULT_MAX_THUMBNAILS = 12;
const EMPTY_SNAPSHOT: Readonly<Record<string, string>> = Object.freeze({});

export type MahoThumbnailStore = {
  getSnapshot: () => Readonly<Record<string, string>>;
  subscribe: (listener: () => void) => () => void;
  set: (browserId: string, dataUrl: string) => void;
  prune: (keep: (browserId: string) => boolean) => void;
  size: () => number;
};

/**
 * Bounded LRU external store for browser tab thumbnails.
 * Keeps `MahoBrowserShell` free of base64 data URLs in React state so capturing
 * thumbnails never triggers full shell/sidebar/canvas re-renders.
 */
export function createMahoThumbnailStore(maxEntries = DEFAULT_MAX_THUMBNAILS): MahoThumbnailStore {
  const entries = new Map<string, string>();
  let snapshot: Readonly<Record<string, string>> = EMPTY_SNAPSHOT;
  const listeners = new Set<() => void>();

  const publish = () => {
    snapshot = entries.size === 0 ? EMPTY_SNAPSHOT : Object.fromEntries(entries);
    for (const listener of listeners) listener();
  };

  return {
    getSnapshot: () => snapshot,
    subscribe: (listener) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    set: (browserId, dataUrl) => {
      if (entries.get(browserId) === dataUrl) {
        // Refresh LRU position without notifying subscribers.
        entries.delete(browserId);
        entries.set(browserId, dataUrl);
        return;
      }
      if (entries.has(browserId)) entries.delete(browserId);
      entries.set(browserId, dataUrl);
      while (entries.size > maxEntries) {
        const oldest = entries.keys().next().value;
        if (oldest === undefined) break;
        entries.delete(oldest);
      }
      publish();
    },
    prune: (keep) => {
      let changed = false;
      for (const id of Array.from(entries.keys())) {
        if (!keep(id)) {
          entries.delete(id);
          changed = true;
        }
      }
      if (changed) publish();
    },
    size: () => entries.size,
  };
}

export function useMahoThumbnails(store: MahoThumbnailStore): Readonly<Record<string, string>> {
  return useSyncExternalStore(store.subscribe, store.getSnapshot, store.getSnapshot);
}
