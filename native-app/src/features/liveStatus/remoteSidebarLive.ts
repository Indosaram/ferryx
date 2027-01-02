export interface SidebarWorktreeNode {
  readonly workspaceId: string;
  readonly worktreeSlug: string | null;
  readonly path: string;
}

export interface SidebarProject {
  readonly repoRoot?: string;
  readonly worktrees: readonly SidebarWorktreeNode[];
}

export interface SidebarSelection {
  readonly workspaceId: string;
  readonly worktreeSlug: string | null;
  readonly worktreePath?: string | null;
}

export interface SessionAttention {
  readonly kind: string;
  readonly [key: string]: unknown;
}

export interface WorktreeActivitySummary {
  readonly count: number;
  readonly [key: string]: unknown;
}

export interface SidebarSignals {
  readonly activeWorkspaceId?: string;
  readonly activePath?: string;
  readonly activityByWorktreePath?: Readonly<Record<string, WorktreeActivitySummary>>;
  readonly activityByWorktreeKey?: Readonly<Record<string, WorktreeActivitySummary>>;
  readonly isSupervisorTyping?: (path: string) => boolean;
}

export interface SidebarModel {
  readonly projects: readonly SidebarProject[];
  readonly signals?: SidebarSignals;
}

export interface InventoryEntry {
  readonly sessionId: string;
  readonly machineId?: string;
  readonly title?: string | null;
  readonly activityState: string | null | undefined;
  readonly agentType: string | null;
  readonly outcome?: string;
}

export interface SidebarInventory {
  readonly entries: readonly InventoryEntry[];
}

export interface TerminalActivity {
  readonly title: string;
  readonly isAgent: boolean;
  readonly activityState: string;
  readonly agentType?: string;
  readonly outcome?: string;
  readonly attention?: SessionAttention;
}

export type WorktreeScope =
  | { readonly worktreePath: string }
  | { readonly repoRoot: string };

export interface PinnedSession {
  readonly sessionId: string;
  readonly [key: string]: unknown;
}

export interface SupervisorSnapshot {
  readonly [key: string]: unknown;
}

export interface SupervisorTypingInput {
  readonly snapshot: SupervisorSnapshot;
  readonly now: number;
}

/**
 * External helpers referenced by the contract whose source is not shown.
 */
export interface SidebarLiveDeps {
  isPathWithinWorktree(candidatePath: string, worktreePath: string): boolean;
  entryMatchesWorktreeScope(
    entry: InventoryEntry,
    workspaceId: string,
    worktreeSlug: string | null,
    scope: WorktreeScope | undefined,
  ): boolean;
  summarizeActivities(activities: readonly TerminalActivity[]): WorktreeActivitySummary;
  attentionBySessionIdOf(
    sessions: readonly PinnedSession[],
  ): Readonly<Record<string, SessionAttention>>;
  worktreeActivityKey(workspaceId: string, worktreePath: string): string;
  supervisorTypingIn(snapshot: SupervisorSnapshot, now: number, path: string): boolean;
}

export interface BuildRemoteSidebarLiveOptions {
  readonly model: SidebarModel;
  readonly selection: SidebarSelection | null;
  readonly inventory: SidebarInventory | null;
  readonly attentionBySessionId?: Readonly<Record<string, SessionAttention>>;
  readonly supervisor?: SupervisorTypingInput;
  readonly deps: SidebarLiveDeps;
}

const DAEMON_WORKSPACE_PREFIX = "daemon:";

/**
 * Computes fleet daemon attention mapping for the pinned host and listed machines.
 *
 * CHECK: Contract maps every machineId in `[pinnedHostId, ...machineIds]` to the same
 * `attentionBySessionIdOf(pinnedSessions)` map. Confirm whether non-pinned machines share
 * session IDs with `pinnedSessions` or should have per-machine session maps.
 */
export function sidebarAttentionByMachine(
  pinnedHostId: string | null | undefined,
  pinnedSessions: readonly PinnedSession[] | null | undefined,
  machineIds: readonly string[],
  deps: Pick<SidebarLiveDeps, "attentionBySessionIdOf">,
): Record<string, Readonly<Record<string, SessionAttention>>> | undefined {
  if (!pinnedHostId || !pinnedSessions) {
    return undefined;
  }
  const attention = deps.attentionBySessionIdOf(pinnedSessions);
  const result: Record<string, Readonly<Record<string, SessionAttention>>> = {};
  for (const machineId of [pinnedHostId, ...machineIds]) {
    result[machineId] = attention;
  }
  return result;
}

interface SelectionCandidate {
  readonly node: SidebarWorktreeNode;
  readonly exactPath: boolean;
  readonly pathLength: number;
}

/**
 * Builds merged live sidebar signals for mobile:
 * - Resolves local `selection` with specificity ranking (exact path > longest nested path)
 *   and ensures local selection overrides desktop's `model.signals.activeWorkspaceId/activePath`.
 * - Rebuilds missing activity summaries (and paired `daemon:` worktrees missing keyed entries)
 *   into both `activityByWorktreePath` and `activityByWorktreeKey`.
 * - Exposes `isSupervisorTyping(path)` backed by injected `supervisor.now`.
 */
export function buildRemoteSidebarLiveSignals(
  options: BuildRemoteSidebarLiveOptions,
): SidebarSignals {
  const { model, selection, inventory, attentionBySessionId, supervisor, deps } = options;

  const publishedByPath = model.signals?.activityByWorktreePath;
  const publishedByKey = model.signals?.activityByWorktreeKey;

  const rebuiltByPath: Record<string, WorktreeActivitySummary> = {
    ...(publishedByPath ?? {}),
  };
  const rebuiltByKey: Record<string, WorktreeActivitySummary> = {
    ...(publishedByKey ?? {}),
  };

  let bestSelection: SelectionCandidate | null = null;

  for (const project of model.projects) {
    const projectRepoRoot = project.repoRoot;
    for (const node of project.worktrees) {
      // CHECK: Contract does not show `sidebarModel`; assuming a null-slug worktree is
      // non-root when `project.repoRoot` is defined and differs from `node.path`.
      const isNonRootNullSlug =
        node.worktreeSlug === null &&
        projectRepoRoot !== undefined &&
        node.path !== projectRepoRoot;

      if (selection !== null) {
        const idsMatch =
          node.workspaceId === selection.workspaceId &&
          node.worktreeSlug === selection.worktreeSlug;
        const pathMatches =
          node.worktreeSlug !== null ||
          (selection.worktreePath !== undefined && selection.worktreePath !== null
            ? deps.isPathWithinWorktree(selection.worktreePath, node.path)
            : !isNonRootNullSlug);

        if (idsMatch && pathMatches) {
          const exactPath =
            selection.worktreePath !== undefined &&
            selection.worktreePath !== null &&
            selection.worktreePath === node.path;
          const candidate: SelectionCandidate = {
            node,
            exactPath,
            pathLength: node.path.length,
          };
          if (
            bestSelection === null ||
            (candidate.exactPath && !bestSelection.exactPath) ||
            (candidate.exactPath === bestSelection.exactPath &&
              candidate.pathLength > bestSelection.pathLength)
          ) {
            bestSelection = candidate;
          }
        }
      }

      const key = deps.worktreeActivityKey(node.workspaceId, node.path);
      const published = publishedByPath?.[node.path];
      const pairedMissingPublished =
        node.workspaceId.startsWith(DAEMON_WORKSPACE_PREFIX) &&
        publishedByKey?.[key] === undefined;

      if (published !== undefined && !pairedMissingPublished) {
        continue;
      }

      if (inventory === null) {
        continue;
      }

      const scope: WorktreeScope | undefined =
        node.worktreeSlug === null
          ? isNonRootNullSlug
            ? { worktreePath: node.path }
            : projectRepoRoot !== undefined
              ? { repoRoot: projectRepoRoot }
              : undefined
          : undefined;

      const activities: TerminalActivity[] = [];
      for (const entry of inventory.entries) {
        if (!entry.activityState) {
          continue;
        }
        if (!deps.entryMatchesWorktreeScope(entry, node.workspaceId, node.worktreeSlug, scope)) {
          continue;
        }
        const attention = attentionBySessionId?.[entry.sessionId];
        activities.push({
          title: entry.title ?? "",
          isAgent: entry.agentType !== null,
          activityState: entry.activityState,
          ...(entry.agentType !== null ? { agentType: entry.agentType } : {}),
          ...(entry.outcome !== undefined ? { outcome: entry.outcome } : {}),
          ...(attention !== undefined ? { attention } : {}),
        });
      }

      if (activities.length > 0) {
        const summary = deps.summarizeActivities(activities);
        rebuiltByKey[key] = summary;
        // Fixes contract defect: update activityByWorktreePath as well when pairedMissingPublished.
        rebuiltByPath[node.path] = summary;
      }
    }
  }

  return {
    ...(model.signals ?? {}),
    activityByWorktreePath: rebuiltByPath,
    activityByWorktreeKey: rebuiltByKey,
    ...(bestSelection !== null
      ? {
          activeWorkspaceId: bestSelection.node.workspaceId,
          activePath: bestSelection.node.path,
        }
      : {}),
    ...(supervisor !== undefined
      ? {
          isSupervisorTyping: (path: string) =>
            deps.supervisorTypingIn(supervisor.snapshot, supervisor.now, path),
        }
      : {}),
  };
}
