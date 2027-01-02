// Holds the rows outside of React. The list hears of a change only when rows come or go; a row that
// says something new tells just the component that draws it. Giving the list new data for every word
// that an agent writes makes its memory grow without an end.
import { useSyncExternalStore } from "react";

import type { Row } from "./rows";

export type RowStore = ReturnType<typeof createRowStore>;

export function createRowStore() {
  let keys: readonly string[] = [];
  let rows = new Map<string, Row>();
  const listListeners = new Set<() => void>();
  const rowListeners = new Map<string, Set<() => void>>();
  return {
    keys: () => keys,
    row: (key: string) => rows.get(key),
    set(next: readonly Row[]): void {
      const before = rows;
      rows = new Map(next.map((row) => [row.key, row]));
      const same = next.length === keys.length && next.every(({ key }, index) => key === keys[index]);
      if (!same) keys = next.map(({ key }) => key);
      for (const row of next) if (before.get(row.key) !== row) for (const listener of rowListeners.get(row.key) ?? []) listener();
      for (const key of before.keys()) if (!rows.has(key)) for (const listener of rowListeners.get(key) ?? []) listener();
      if (!same) for (const listener of listListeners) listener();
    },
    subscribeKeys(listener: () => void) {
      listListeners.add(listener);
      return () => void listListeners.delete(listener);
    },
    subscribeRow(key: string, listener: () => void) {
      const listeners = rowListeners.get(key) ?? new Set();
      rowListeners.set(key, listeners.add(listener));
      return () => {
        listeners.delete(listener);
        if (listeners.size === 0 && rowListeners.get(key) === listeners) rowListeners.delete(key);
      };
    },
  };
}

export const useRowKeys = (store: RowStore) => useSyncExternalStore(store.subscribeKeys, store.keys);
export const useRow = (store: RowStore, key: string) => useSyncExternalStore((listener) => store.subscribeRow(key, listener), () => store.row(key));
