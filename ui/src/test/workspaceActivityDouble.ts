import {
  createWorkspaceActivitySource,
  type WorkspaceActivitySource,
  type WorkspaceActivityViews,
  type WorkspaceState,
} from "../state/workspaceStore";
import type { RolePaneMenu } from "../state/useRolePanes";

/**
 * The role-pane slice for a `useWorkspaceStore` double: no hub-launched pane is live. The real store
 * always returns it (`useRolePanes`), so every double that App renders must too.
 */
export const NO_ROLE_PANES: RolePaneMenu = {
  hidden: [],
  reopen: async () => undefined,
  stopSupervisor: async () => null,
  startSupervisor: async () => ({ ok: true }),
  runningIn: () => [],
};

function sameShallow(a: Partial<WorkspaceActivityViews>, b: Partial<WorkspaceActivityViews>): boolean {
  const left = a as Record<string, unknown>;
  const right = b as Record<string, unknown>;
  const keys = Object.keys(left);
  return keys.length === Object.keys(right).length && keys.every((key) => Object.is(left[key], right[key]));
}

/**
 * The volatile slice for a `useWorkspaceStore` double: views derived from the double's state, with
 * any field a test pins read from `pinned` on every access. `getState` must return the same object
 * until the double's state changes, as a real store does.
 */
export function workspaceActivityDouble(
  getState: () => WorkspaceState,
  pinned: () => Partial<WorkspaceActivityViews> = () => ({}),
): WorkspaceActivitySource {
  const source = createWorkspaceActivitySource({ getState, subscribe: () => () => undefined });
  let last: { base: WorkspaceActivityViews; pins: Partial<WorkspaceActivityViews>; views: WorkspaceActivityViews } | null = null;
  return {
    ...source,
    getViews: () => {
      const base = source.getViews();
      const pins = pinned();
      if (last && last.base === base && sameShallow(last.pins, pins)) return last.views;
      last = { base, pins, views: { ...base, ...pins } };
      return last.views;
    },
  };
}
