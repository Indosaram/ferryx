// A session that failed to come up or lost its engine keeps its failure on its Browser-mode row
// (`hydrationError`); a session shown only by a workspace layout (a worktree split, a workspace
// browser tab) has no row, so its failure is kept here until a retry brings the session back.

import { useSyncExternalStore } from "react";

import type { BrowserState } from "../lib/types";
import { browserStore, useBrowserStore, type BrowserStore } from "./browserStore";

const layoutFailures = new Map<string, string>();
const failureEpochs = new Map<string, number>();
const listeners = new Set<() => void>();

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

function setLayoutFailure(browserId: string, code: string | null): void {
  if ((layoutFailures.get(browserId) ?? null) === code) return;
  if (code === null) layoutFailures.delete(browserId);
  else layoutFailures.set(browserId, code);
  for (const listener of listeners) listener();
}

/**
 * Records that `browserId` has no live session because of `code`. Each failure advances the id's
 * epoch, so a retry already on its way cannot clear a failure reported after it started.
 */
export function markBrowserSessionFailure(store: BrowserStore, browserId: string, code: string): void {
  failureEpochs.set(browserId, (failureEpochs.get(browserId) ?? 0) + 1);
  if (!store.getState().tabs[browserId]) {
    setLayoutFailure(browserId, code);
    return;
  }
  store.setState((prev) => {
    const current = prev.tabs[browserId];
    if (!current || current.hydrationError === code) return prev;
    return { ...prev, tabs: { ...prev.tabs, [browserId]: { ...current, hydrationError: code } } };
  });
}

/** The failure every pane of `browserId` shows, from its row or its layout entry, or null. */
export function useBrowserSessionFailure(browserId: string, store: BrowserStore = browserStore): string | null {
  const rowFailure = useBrowserStore((state) => state.tabs[browserId]?.hydrationError ?? null, store);
  const layoutFailure = useSyncExternalStore(subscribe, () => layoutFailures.get(browserId) ?? null);
  return rowFailure ?? layoutFailure;
}

/**
 * Runs `open` for `browserId` and, once it succeeds, clears the id's layout failure unless the
 * host reported a newer failure (a fast `createFailed`) while `open` was running. Every create or
 * adopt of an id goes through this (`browserTauri`), so a session that came back by any path, a
 * workspace restore included, no longer shows the old failure.
 */
export async function openClearingLayoutFailure<T>(browserId: string, open: () => Promise<T>): Promise<T> {
  const epoch = failureEpochs.get(browserId) ?? 0;
  const opened = await open();
  if ((failureEpochs.get(browserId) ?? 0) === epoch) setLayoutFailure(browserId, null);
  return opened;
}

/**
 * Brings a failed or unloaded session back with `open`, then clears its failure and suspended
 * flag, unless the host reported a newer failure while `open` was running.
 */
export async function recoverBrowserSession(
  store: BrowserStore,
  browserId: string,
  open: () => Promise<BrowserState>,
): Promise<void> {
  const epoch = failureEpochs.get(browserId) ?? 0;
  await openClearingLayoutFailure(browserId, open);
  if ((failureEpochs.get(browserId) ?? 0) !== epoch) return;
  if (store.getState().tabs[browserId]) store.setSuspended(browserId, false);
}

