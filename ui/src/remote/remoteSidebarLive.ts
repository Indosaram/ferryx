// Live signals for one machine's sidebar (sidebarLiveState, called by RemoteSidebar with its
// filter). A desktop-published snapshot carries the desktop's own reduced signals, activity
// included, and those are used as-is so both apps draw from identical inputs. Only a snapshot
// without published activity (the inventory fallback, or a desktop older than that field) has its
// activity rebuilt from the session inventory, matched to model rows by workspace id and slug.
import { worktreeActivityKey, type SidebarLiveSignals, type SidebarModel } from "../components/sidebar/sidebarModel";
import { supervisorTypingIn } from "../components/sidebar/sidebarSupervisor";
import type { SupervisorSnapshot } from "../lib/supervisorModel";
import { summarizeActivities, type ActivitySummary, type TerminalActivity } from "../lib/activity";
import { attentionBySessionIdOf, type AttentionBySessionId } from "../lib/supervisorPanel/sessionAttention";
import type { FleetSession } from "../lib/supervisorPanel/contract";
import {
  entryMatchesWorktreeScope,
  isPathWithinWorktree,
  normalizeRemotePath,
  type RemoteSessionInventory,
} from "./remoteSessionInventory";

/** The worktree the remote is attached to, as the inventory names it. */
export type RemoteSidebarSelection = {
  readonly workspaceId: string;
  readonly worktreeSlug: string | null;
  readonly worktreePath?: string | null;
};

/** A machine's hub supervisor snapshot and the clock that expires its acting window. */
export type RemoteSidebarSupervisor = { readonly snapshot: SupervisorSnapshot; readonly now: number };

/**
 * The daemon attention groups every sidebar machine draws. The pinned hub's panel snapshot lists
 * its own sessions and every paired machine's (the hub merges the paired fleet), keyed here by
 * backend session id, which daemons mint as uuids, so one map serves every machine: a machine
 * whose desktop publishes nothing still draws the hub's judgment, not its inventory state.
 */
export function sidebarAttentionByMachine(
  machineIds: readonly string[],
  pinnedHostId: string | null,
  pinnedSessions: readonly FleetSession[] | null,
): Readonly<Record<string, AttentionBySessionId>> | undefined {
  if (!pinnedHostId || !pinnedSessions) return undefined;
  const attention = attentionBySessionIdOf(pinnedSessions);
  return Object.fromEntries([pinnedHostId, ...machineIds].map((machineId) => [machineId, attention]));
}

export function remoteSidebarSignals(
  model: SidebarModel,
  inventory: RemoteSessionInventory | null,
  selection: RemoteSidebarSelection | null,
  supervisor: RemoteSidebarSupervisor | null = null,
  /** The machine's daemon attention groups (its panel snapshot), by backend session id. */
  attentionBySessionId: AttentionBySessionId = {},
): SidebarLiveSignals {
  const published = model.signals?.activityByWorktreePath;
  const publishedByKey = model.signals?.activityByWorktreeKey;
  const activityByWorktreePath: Record<string, ActivitySummary> = {};
  const activityByWorktreeKey: Record<string, ActivitySummary> = { ...(publishedByKey ?? {}) };
  let activeWorkspaceId: string | undefined;
  let activePath: string | undefined;
  for (const project of model.projects) {
    const rootNode = project.worktrees.find(
      (w) => w.workspaceId === project.primaryWorkspaceId && w.worktreeSlug === null,
    );
    const projectRepoRoot = rootNode?.path ?? null;
    for (const node of project.worktrees) {
      const nodePath = normalizeRemotePath(node.path);
      const isNonRootNullSlug =
        node.worktreeSlug === null &&
        nodePath !== null &&
        projectRepoRoot !== null &&
        nodePath !== normalizeRemotePath(projectRepoRoot);
      const selectionMatchesNode =
        selection !== null &&
        node.workspaceId === selection.workspaceId &&
        node.worktreeSlug === selection.worktreeSlug &&
        (node.worktreeSlug !== null ||
          (selection.worktreePath
            ? isPathWithinWorktree(selection.worktreePath, node.path)
            : !isNonRootNullSlug));
      if (selectionMatchesNode) {
        activeWorkspaceId = node.workspaceId;
        activePath = node.path;
      }
      const key = worktreeActivityKey(node.workspaceId, node.path);
      const pairedMissingPublished = node.workspaceId.startsWith("daemon:") && publishedByKey?.[key] === undefined;
      if (published && !pairedMissingPublished) continue;
      const scope = isNonRootNullSlug
        ? { worktreePath: node.path }
        : projectRepoRoot
          ? { repoRoot: projectRepoRoot }
          : undefined;
      const activities: TerminalActivity[] = (inventory?.entries ?? []).flatMap((entry) =>
        entry.activityState && entryMatchesWorktreeScope(entry, node.workspaceId, node.worktreeSlug, scope)
          ? [{
              state: entry.activityState,
              title: entry.title ?? "",
              isAgent: entry.agentType !== null,
              ...(entry.agentType ? { agentType: entry.agentType } : {}),
              ...(entry.activityOutcome ? { outcome: entry.activityOutcome } : {}),
              ...(attentionBySessionId[entry.sessionId] ? { attention: attentionBySessionId[entry.sessionId] } : {}),
            }]
          : []);
      if (activities.length > 0) {
        const summary = summarizeActivities(activities);
        activityByWorktreeKey[key] = summary;
        if (!published) activityByWorktreePath[node.path] = summary;
      }
    }
  }
  return {
    activityByWorktreePath,
    ...(activeWorkspaceId === undefined ? {} : { activeWorkspaceId }),
    ...(activePath === undefined ? {} : { activePath }),
    // The desktop's activity, bell marks and bare agent states, published with the snapshot; its
    // activity replaces the inventory reconstruction above whenever it is present.
    ...(model.signals ?? {}),
    ...(Object.keys(activityByWorktreeKey).length > 0 ? { activityByWorktreeKey } : {}),
    ...(supervisor ? { isSupervisorTyping: (path: string) => supervisorTypingIn(supervisor.snapshot, supervisor.now, path) } : {}),
  };
}
