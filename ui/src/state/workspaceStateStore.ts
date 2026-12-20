import { useRef, useSyncExternalStore } from "react";
import type { TerminalSession } from "../lib/types";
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

/**
 * The per-session fields a remote status report rewrites: the transport's connection state,
 * generation, failure and replay gap. A report that changes only these leaves the pane's identity,
 * backend and lifecycle alone, so it is not a structural change; one that also moves the backend or
 * the lifecycle (a confirmed loss, an exit) still is.
 */
const VOLATILE_SESSION_KEYS: ReadonlySet<string> = new Set<keyof TerminalSession>([
  "remoteConnectionState",
  "remoteGeneration",
  "remoteFailure",
  "remoteReplayGap",
]);

function sameExcept(a: object, b: object, volatile: ReadonlySet<string>, nested?: (key: string, left: unknown, right: unknown) => boolean): boolean {
  const left = a as Record<string, unknown>;
  const right = b as Record<string, unknown>;
  for (const key of Object.keys(left)) {
    if (volatile.has(key) || Object.is(left[key], right[key])) continue;
    if (!nested?.(key, left[key], right[key])) return false;
  }
  for (const key of Object.keys(right)) {
    if (!volatile.has(key) && !(key in left)) return false;
  }
  return true;
}

function sameSessionsStructure(a: WorkspaceState["sessions"], b: WorkspaceState["sessions"]): boolean {
  const ids = Object.keys(a);
  if (ids.length !== Object.keys(b).length) return false;
  for (const id of ids) {
    const left = a[id];
    const right = b[id];
    if (left === right) continue;
    if (!left || !right || !sameExcept(left, right, VOLATILE_SESSION_KEYS)) return false;
  }
  return true;
}

function sameStructure(a: WorkspaceState, b: WorkspaceState): boolean {
  return sameExcept(a, b, VOLATILE_KEYS, (key, left, right) =>
    key === "sessions" && sameSessionsStructure(left as WorkspaceState["sessions"], right as WorkspaceState["sessions"]));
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
   * its volatile fields, including each session's remote transport fields, may be stale and must
   * be read through `getState` or a selector instead.
   */
  getStructure: () => WorkspaceState;
  setState: (next: WorkspaceState) => void;
  subscribe: (listener: () => void) => () => void;
};

export function createWorkspaceStateStore(initial: WorkspaceState): WorkspaceStateStore {
  let state = initial;
  let structure = initial;
  // The state `structure` was last checked against: every `getSnapshot` call reads the structure,
  // and the comparison walks the sessions, so it runs once per published state.
  let checked = initial;
  const listeners = new Set<() => void>();
  return {
    getState: () => state,
    getStructure: () => {
      if (checked !== state) {
        if (!sameStructure(structure, state)) structure = state;
        checked = state;
      }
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
