import { rolePaneKey, rolePaneLabel, type RolePane } from "../lib/rolePanes";
import { isTerminalTab, type Worktree } from "../lib/types";
import { attachedBackendSessionIds } from "./orphanAdoption";
import { canonicalWorktreeKey, type PreSpawnedBackend, type WorkspaceState } from "./workspaceStore";

/** One live pane the daemon names a role pane (`rolePane` in its session listing). */
export type RolePaneCandidate = {
  readonly backendSessionId: string;
  readonly rolePane: RolePane;
  /** The pane's directory, which places it under its project's worktree. */
  readonly path: string | null;
  readonly daemonEpoch: string | null;
  readonly incarnation: string | null;
};

export type RolePanePlan = {
  readonly worktree: Worktree;
  readonly backend: PreSpawnedBackend;
  readonly label: string;
  /** The supervisor's tab is pinned. */
  readonly pinned: boolean;
  /** Tabs of the same role pane whose process is gone: the new pane replaces them. */
  readonly replaceTabIds: readonly string[];
};

function within(path: string, root: string): boolean {
  return path === root || path.startsWith(root.endsWith("/") ? root : `${root}/`);
}

/** The deepest worktree of this window whose directory holds `path`. */
export function owningWorktree(worktrees: readonly Worktree[], path: string | null): Worktree | null {
  const key = canonicalWorktreeKey(path ?? "");
  if (!key) return null;
  let best: Worktree | null = null;
  for (const worktree of worktrees) {
    const root = canonicalWorktreeKey(worktree.path);
    if (root && within(key, root) && (!best || root.length > canonicalWorktreeKey(best.path).length)) best = worktree;
  }
  return best;
}

/**
 * Roles the hub runs in its own folder (the home folder, the owner's memory home), which no project
 * holds. Workers and jobs run in a project's worktree and open only there.
 */
const HUB_FOLDER_ROLES: ReadonlySet<RolePane["role"]> = new Set(["supervisor", "channel"]);

/**
 * The worktree a role pane opens under: the one holding its folder, else, for a pane in the hub's
 * own folder, this window's main worktree (the first one git lists), so the supervisor always has a tab.
 */
export function rolePaneWorktree(worktrees: readonly Worktree[], candidate: Pick<RolePaneCandidate, "rolePane" | "path">): Worktree | null {
  const owner = owningWorktree(worktrees, candidate.path);
  if (owner) return owner;
  if (!HUB_FOLDER_ROLES.has(candidate.rolePane.role)) return null;
  return worktrees.find((worktree) => !worktree.bare) ?? null;
}

/** Each tab of the active layout with the role panes its leaves show. */
function roleTabs(state: WorkspaceState): { tabId: string; key: string; backendSessionId: string | null }[] {
  const rows: { tabId: string; key: string; backendSessionId: string | null }[] = [];
  for (const tab of state.layout.tabs) {
    if (!isTerminalTab(tab)) continue;
    const leafSessions = Object.values(state.layout.layoutsByTabId?.[tab.id]?.sessionIdsByLeafId ?? {});
    for (const sessionId of new Set([tab.sessionId, ...leafSessions])) {
      const session = sessionId ? state.sessions[sessionId] : undefined;
      if (session?.rolePane) rows.push({ tabId: tab.id, key: rolePaneKey(session.rolePane), backendSessionId: session.backendSessionId });
    }
  }
  return rows;
}

/**
 * Where a role pane opens in this window, or `null` when it is not opened here: a pane some tab
 * already shows (it appears exactly once), a pane the user hid, another live pane of the same role
 * that is already shown, or a worker or job outside this window's worktrees. A pane whose earlier process
 * ended (a resumed or restarted supervisor) replaces that tab. Nothing is spawned or closed here.
 */
export function planRolePaneAdoption(
  state: WorkspaceState,
  candidate: RolePaneCandidate,
  options: {
    readonly hidden: ReadonlySet<string>;
    readonly liveBackendIds: ReadonlySet<string>;
    /** Panes another project of this window already shows: a pane in the hub's folder fits every project. */
    readonly shownElsewhere?: ReadonlySet<string>;
  },
): RolePanePlan | null {
  const key = rolePaneKey(candidate.rolePane);
  if (options.hidden.has(key)) return null;
  if (attachedBackendSessionIds(state).has(candidate.backendSessionId)) return null;
  if (options.shownElsewhere?.has(candidate.backendSessionId)) return null;
  const sameRole = roleTabs(state).filter((row) => row.key === key);
  if (sameRole.some((row) => row.backendSessionId !== null && options.liveBackendIds.has(row.backendSessionId))) return null;
  const worktree = rolePaneWorktree(state.worktrees, candidate);
  if (!worktree) return null;
  return {
    worktree,
    backend: {
      sessionId: candidate.backendSessionId,
      daemonEpoch: candidate.daemonEpoch,
      incarnation: candidate.incarnation,
      rolePane: candidate.rolePane,
    },
    label: rolePaneLabel(candidate.rolePane),
    pinned: candidate.rolePane.role === "supervisor",
    replaceTabIds: [...new Set(sameRole.map((row) => row.tabId))],
  };
}
