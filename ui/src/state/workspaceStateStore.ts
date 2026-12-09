import { useRef, useSyncExternalStore } from "react";
import type { WorkspaceState } from "./workspaceStore";

/**
 * The fields a per-pane report rewrites: titles, activity, agent state and the unread/attention
 * bookkeeping derived from them. Everything else is the workspace's structure (layout, sessions,
 * worktrees, lanes), which is what the app shell renders.
 */
const VOLATILE_KEYS: ReadonlySet<string> = new Set<keyof WorkspaceState>([
  "activityBySessionId",
  "unreadTabIds",
  "bellUnreadTabIds",
  "unreadWorktreePaths",
  "attentionEpisodeAtBySession",
  "attentionSuppressions",
]);

function sameStructure(a: WorkspaceState, b: WorkspaceState): boolean {
  const left = a as Record<string, unknown>;
  const right = b as Record<string, unknown>;
  for (const key of Object.keys(left)) {
    if (!VOLATILE_KEYS.has(key) && !Object.is(left[key], right[key])) return false;
  }
  for (const key of Object.keys(right)) {
    if (!VOLATILE_KEYS.has(key) && !(key in left)) return false;
  }
  return true;
}

/**
 * The mounted workspace's state, held outside React so `useWorkspaceStore`'s dispatch reduces each
 * action exactly once and publishes the result; readers subscribe through `useSyncExternalStore`.
 * Publishing the object already held notifies nobody, so a reducer that returns its input costs no
 * render at all.
 */
export type WorkspaceStateStore = {
  getState: () => WorkspaceState;
  /**
   * The structure slice: the state as of its last structural change. A report that only touches
   * volatile fields returns the same object, so a structure subscriber does not render for it;
   * its volatile fields may be stale and must be read through `getState` or a selector instead.
   */
  getStructure: () => WorkspaceState;
  setState: (next: WorkspaceState) => void;
  subscribe: (listener: () => void) => () => void;
};

export function createWorkspaceStateStore(initial: WorkspaceState): WorkspaceStateStore {
  let state = initial;
  let structure = initial;
  const listeners = new Set<() => void>();
  return {
    getState: () => state,
    getStructure: () => {
      if (structure !== state && !sameStructure(structure, state)) structure = state;
      return structure;
    },
    setState: (next) => {
      if (next === state) return;
      state = next;
      for (const listener of [...listeners]) listener();
    },
    subscribe: (listener) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
}

/**
 * `useSyncExternalStore` with a selector: the component renders only when the selected value
 * changes under `isEqual`. The selection is cached per (snapshot, selector), so an inline selector
 * is re-run once per render and once per store change, never on every `getSnapshot` call.
 */
export function useExternalSelector<S, T>(
  subscribe: (listener: () => void) => () => void,
  getSnapshot: () => S,
  selector: (snapshot: S) => T,
  isEqual: (a: T, b: T) => boolean = Object.is,
): T {
  const cache = useRef<{ snapshot: S; selector: (snapshot: S) => T; value: T } | null>(null);
  const getSelection = () => {
    const snapshot = getSnapshot();
    const cached = cache.current;
    if (cached && cached.snapshot === snapshot && cached.selector === selector) return cached.value;
    const next = selector(snapshot);
    const value = cached && isEqual(cached.value, next) ? cached.value : next;
    cache.current = { snapshot, selector, value };
    return value;
  };
  return useSyncExternalStore(subscribe, getSelection, getSelection);
}
