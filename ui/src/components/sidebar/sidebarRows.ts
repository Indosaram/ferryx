import type { PairedHostReachabilityView } from "../../lib/pairedHostReachability";
import type { PairedHostRouteView } from "../../lib/pairedHostRoute";
import { projectRootWorktree } from "../../lib/projectIdentity";
import { groupProjects, isProjectGroupActive, type ProjectGroup } from "../../lib/projectGrouping";
import type { CollapseOverride, CollapseOverrides, WorktreeOrder } from "../../lib/sidebarPersistence";
import type { RegisteredProject } from "../../lib/tauri";
import type { HostPlatform } from "../../lib/platform";
import type { RunTarget as ProjectTarget } from "../../lib/scopedContracts";
import type { Worktree } from "../../lib/types";
import { MACHINE_STATE_LABELS } from "../../lib/machineStatus";
import { resolveWorktreeOwnerId } from "../../lib/worktreeOwnership";
import { deduplicateSidebarProjects } from "./sidebarDedup";
import type { SidebarLabelContext } from "./sidebarLabels";
import { pairedSlotStatus } from "./sidebarSlots";

export type SidebarRowsInput = SidebarLabelContext & {
  readonly worktrees: readonly Worktree[];
  readonly projects: RegisteredProject[];
  readonly activeProjectId: string | undefined;
  readonly inactiveProjectWorktrees?: Readonly<Record<string, Worktree[]>>;
  /** Read once per build; the caller rebuilds when reachability changes. */
  readonly reachability: (hostId: string) => PairedHostReachabilityView;
  readonly route?: (hostId: string) => PairedHostRouteView;
  /** Whether an SSH host stopped answering. Read once per build, like `reachability`. */
  readonly sshOffline?: (hostId: string) => boolean;
  readonly hostPlatformFor?: (target: ProjectTarget) => HostPlatform | null;
  readonly protectedWorkspaceIds?: ReadonlySet<string>;
};

export function worktreeSortableId(workspaceId: string, worktreePath: string, rowWorkspaceId?: string) {
  return rowWorkspaceId
    ? `sidebar-worktree:${workspaceId}:${rowWorkspaceId}:${worktreePath}`
    : `sidebar-worktree:${workspaceId}:${worktreePath}`;
}

/** Groups never toggled default to collapsed unless they hold the active project. */
export function seedCollapsedProjects(
  collapsed: Set<string>,
  projects: RegisteredProject[],
  activeProjectId: string | undefined,
) {
  const groups = groupProjects(projects);
  const activeGroup = groups.find((g) => isProjectGroupActive(g, activeProjectId));
  const seeded = groups.filter(
    (group) => group.groupId !== activeGroup?.groupId && !collapsed.has(group.groupId),
  );
  if (seeded.length === 0) return collapsed;
  const next = new Set(collapsed);
  for (const group of seeded) next.add(group.groupId);
  return next;
}

/** Groups whose every member has no worktrees at all; they always start collapsed. */
export function emptyProjectGroupIds(groups: readonly ProjectGroup[], emptyWorkspaceIds: readonly string[] | undefined) {
  return new Set(groups
    .filter((group) => group.memberProjects.every((member) => emptyWorkspaceIds?.includes(member.workspaceId)))
    .map((group) => group.groupId));
}

/**
 * Once the user has toggled anything the persisted set is authoritative; only a first run
 * (nothing persisted) falls back to "everything but the active project starts collapsed".
 */
export function initialCollapsedProjects(input: {
  readonly stored: Iterable<string> | null;
  readonly projects: RegisteredProject[];
  readonly activeProjectId: string | undefined;
  readonly emptyGroupIds: ReadonlySet<string>;
}): Set<string> {
  return new Set([
    ...(input.stored ?? seedCollapsedProjects(new Set<string>(), input.projects, input.activeProjectId)),
    ...input.emptyGroupIds,
  ]);
}

/** The account document's collapsed keys and each shown project's key (`AccountSidebarView`). */
export type AccountCollapse = {
  readonly collapsedKeys: readonly string[];
  keyOf(project: RegisteredProject): string | null;
};

/** Every member's account key: a group's primary differs per viewer, its members do not. */
export function groupAccountKeys(group: ProjectGroup, keyOf: AccountCollapse["keyOf"]): string[] {
  return [...new Set(group.memberProjects.flatMap((member) => keyOf(member) ?? []))];
}

function documentCollapsed(group: ProjectGroup, account: AccountCollapse, collapsedKeys: ReadonlySet<string>): boolean {
  return groupAccountKeys(group, account.keyOf).some((key) => collapsedKeys.has(key));
}

/**
 * The groups shown collapsed while the account document is the source: a group is collapsed when
 * any member key is, unless this desktop changed it by itself since (`CollapseOverride`).
 */
export function effectiveCollapsedGroupIds(
  groups: readonly ProjectGroup[],
  account: AccountCollapse,
  overrides: CollapseOverrides,
): Set<string> {
  const collapsedKeys = new Set(account.collapsedKeys);
  return new Set(groups.filter((group) => {
    const base = documentCollapsed(group, account, collapsedKeys);
    const override = overrides[group.groupId];
    return override?.base === base ? override.collapsed : base;
  }).map((group) => group.groupId));
}

/**
 * The overrides once this desktop's own change made `next` the shown set: a listed group that
 * differs from the document is recorded against the document's state, one that matches has none.
 * A group not listed (its projects not resolved yet) keeps its override.
 */
export function recordCollapseOverrides(
  groups: readonly ProjectGroup[],
  account: AccountCollapse,
  overrides: CollapseOverrides,
  next: ReadonlySet<string>,
): CollapseOverrides {
  const collapsedKeys = new Set(account.collapsedKeys);
  const listed = new Set(groups.map((group) => group.groupId));
  const result: Record<string, CollapseOverride> = Object.fromEntries(
    Object.entries(overrides).filter(([groupId]) => !listed.has(groupId)),
  );
  for (const group of groups) {
    const base = documentCollapsed(group, account, collapsedKeys);
    const collapsed = next.has(group.groupId);
    if (collapsed !== base) result[group.groupId] = { collapsed, base };
  }
  return result;
}

/** Drops the overrides of listed groups whose document state changed since; `overrides` when none did. */
export function pruneCollapseOverrides(
  groups: readonly ProjectGroup[],
  account: AccountCollapse,
  overrides: CollapseOverrides,
): CollapseOverrides {
  const collapsedKeys = new Set(account.collapsedKeys);
  const stale = groups.filter((group) => {
    const override = overrides[group.groupId];
    return override !== undefined && override.base !== documentCollapsed(group, account, collapsedKeys);
  });
  if (stale.length === 0) return overrides;
  const result = { ...overrides };
  for (const group of stale) delete result[group.groupId];
  return result;
}

export function applyWorktreeOrder(grouped: Map<string, Worktree[]>, order: WorktreeOrder) {
  const ordered = new Map<string, Worktree[]>();
  for (const [workspaceId, rows] of grouped) {
    type RowEntry = { row: Worktree; key: string };
    const rowEntries: RowEntry[] = new Array(rows.length);
    const byKey = new Map<string, RowEntry>();
    const byFallback = new Map<string, RowEntry[]>();
    for (let i = 0; i < rows.length; i++) {
      const row = rows[i];
      const key = worktreeSortableId(workspaceId, row.path, row.workspaceId);
      const entry: RowEntry = { row, key };
      rowEntries[i] = entry;
      byKey.set(key, entry);
      let pathBucket = byFallback.get(row.path);
      if (!pathBucket) {
        pathBucket = [];
        byFallback.set(row.path, pathBucket);
      }
      pathBucket.push(entry);
      if (row.workspaceId) {
        const memberKey = `${row.workspaceId}:${row.path}`;
        if (memberKey !== row.path) {
          let memberBucket = byFallback.get(memberKey);
          if (!memberBucket) {
            memberBucket = [];
            byFallback.set(memberKey, memberBucket);
          }
          memberBucket.push(entry);
        }
      }
    }

    const seen = new Set<string>();
    const next: Worktree[] = [];
    for (const path of order[workspaceId] ?? []) {
      // Prefer the qualified ID, then accept previously stored member keys or paths.
      let matched: RowEntry | undefined = byKey.get(path);
      if (!matched) {
        const candidates = byFallback.get(path);
        if (candidates) {
          for (let i = 0; i < candidates.length; i++) {
            if (!seen.has(candidates[i].key)) {
              matched = candidates[i];
              break;
            }
          }
        }
      }
      if (!matched || seen.has(matched.key)) continue;
      seen.add(matched.key);
      next.push(matched.row);
    }
    // Rows the user never dragged follow in a stable order of their own. Git, the inactive-project
    // cache and each refresh return them in different orders, so appending them in arrival order
    // made every select-triggered refresh look like the list had re-sorted itself.
    const rest: Worktree[] = [];
    for (let i = 0; i < rowEntries.length; i++) {
      if (!seen.has(rowEntries[i].key)) rest.push(rowEntries[i].row);
    }
    rest.sort((left, right) => {
      const leftId = left.workspaceId ?? "";
      const rightId = right.workspaceId ?? "";
      if (leftId !== rightId) return leftId < rightId ? -1 : 1;
      const leftPath = left.path.toLowerCase();
      const rightPath = right.path.toLowerCase();
      if (leftPath === rightPath) return 0;
      return leftPath < rightPath ? -1 : 1;
    });
    next.push(...rest);
    ordered.set(workspaceId, next);
  }
  return ordered;
}

const sameRoot = (a: string, b: string) =>
  a.replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase() === b.replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();

/**
 * Worktrees carry their owning project inside their `orca/<wsId>/<slug>` branch name. Anything
 * without that identity is attributed by path - a project root, or a path nested under one - so a
 * plain-folder project's root row never lands under whichever project happens to be active.
 */
export function groupWorktreesByProject(input: SidebarRowsInput) {
  const { worktrees, activeProjectId, inactiveProjectWorktrees, hosts, remoteState } = input;
  const projects = deduplicateSidebarProjects(input.projects, hosts, remoteState, input.protectedWorkspaceIds);
  const rowSummaryCache = new Map<string, string>();
  const rowSummary = (hostId: string) => {
    let label = rowSummaryCache.get(hostId);
    if (label === undefined) {
      label = pairedSlotStatus(hostId, remoteState, input.reachability(hostId), input.route?.(hostId)).label;
      rowSummaryCache.set(hostId, label);
    }
    return label;
  };
  const groups = groupProjects(projects);

  const projectById = new Map<string, RegisteredProject>();
  for (const project of projects) {
    if (!projectById.has(project.workspaceId)) projectById.set(project.workspaceId, project);
  }
  const groupByWorkspaceId = new Map<string, ProjectGroup>();
  const memberByWorkspaceId = new Map<string, RegisteredProject>();
  for (const group of groups) {
    for (const member of group.memberProjects) {
      if (!groupByWorkspaceId.has(member.workspaceId)) groupByWorkspaceId.set(member.workspaceId, group);
      if (!memberByWorkspaceId.has(member.workspaceId)) memberByWorkspaceId.set(member.workspaceId, member);
    }
  }
  const hostById = new Map<string, SidebarLabelContext["hosts"][number]>();
  for (const host of hosts) {
    if (!hostById.has(host.id)) hostById.set(host.id, host);
  }

  const fallbackIsPairedDaemon = Boolean(
    activeProjectId && projectById.get(activeProjectId)?.target?.kind === "pairedDaemon",
  );
  const worktreeOwners: (string | undefined)[] = new Array(worktrees.length);
  const activeOwnerIds = new Set<string>();
  for (let i = 0; i < worktrees.length; i++) {
    const worktree = worktrees[i];
    let owner: string | undefined;
    if (worktree.workspaceId && projectById.has(worktree.workspaceId)) {
      owner = worktree.workspaceId;
    } else if (worktree.workspaceId?.startsWith("daemon:")) {
      owner = undefined;
    } else if (fallbackIsPairedDaemon) {
      owner = activeProjectId;
    } else {
      owner = resolveWorktreeOwnerId(worktree, projects, activeProjectId);
    }
    worktreeOwners[i] = owner;
    if (owner) activeOwnerIds.add(owner);
  }

  const grouped = new Map<string, Worktree[]>();
  const indexByKeyByPrimary = new Map<string, Map<string, number>>();
  for (const group of groups) {
    const primaryId = group.primaryProject.workspaceId;
    const listed: Worktree[] = [];
    const indexByKey = new Map<string, number>();
    for (const member of group.memberProjects) {
      if (member.workspaceId === activeProjectId && activeOwnerIds.has(member.workspaceId)) continue;
      const cachedRows = inactiveProjectWorktrees?.[member.workspaceId];
      if (!cachedRows) continue;
      const keepBarePrimary = member.workspaceId === primaryId && member.target?.kind !== "pairedDaemon";
      for (let i = 0; i < cachedRows.length; i++) {
        const raw = cachedRows[i];
        const row = keepBarePrimary || raw.workspaceId ? raw : { ...raw, workspaceId: member.workspaceId };
        const key = `${row.workspaceId ?? primaryId}\0${row.path}`;
        if (!indexByKey.has(key)) indexByKey.set(key, listed.length);
        listed.push(row);
      }
    }
    grouped.set(primaryId, listed);
    indexByKeyByPrimary.set(primaryId, indexByKey);
  }

  for (let i = 0; i < worktrees.length; i++) {
    const worktree = worktrees[i];
    const owner = worktreeOwners[i];
    if (!owner) continue;
    const targetGroup = groupByWorkspaceId.get(owner);
    const targetId = targetGroup ? targetGroup.primaryProject.workspaceId : owner;
    const bucket = grouped.get(targetId);
    const indexByKey = indexByKeyByPrimary.get(targetId);
    const resolvedWorkspaceId = worktree.workspaceId ?? owner;
    const key = `${resolvedWorkspaceId}\0${worktree.path}`;
    if (!bucket || !indexByKey || indexByKey.has(key)) {
      continue;
    }
    const member = targetGroup && groupByWorkspaceId.get(resolvedWorkspaceId) === targetGroup
      ? memberByWorkspaceId.get(resolvedWorkspaceId)
      : undefined;
    let resolvedWorktree = owner !== targetId && !worktree.workspaceId
      ? { ...worktree, workspaceId: owner }
      : worktree;
    const memberTarget = member?.target;
    if (!resolvedWorktree.hostLabel && memberTarget?.kind === "ssh") {
      const hostLabel = hostById.get(memberTarget.hostId)?.label ?? memberTarget.hostId;
      resolvedWorktree = { ...resolvedWorktree, hostLabel, ...(worktree.workspaceId ? {} : { workspaceId: owner }) };
    }
    indexByKey.set(key, bucket.length);
    bucket.push(resolvedWorktree);
  }

  if (activeProjectId) {
    const activeGroup = groupByWorkspaceId.get(activeProjectId);
    const activePrimaryId = activeGroup ? activeGroup.primaryProject.workspaceId : activeProjectId;
    const activeBucket = grouped.get(activePrimaryId);
    const activeIndexByKey = indexByKeyByPrimary.get(activePrimaryId);
    if (activeBucket && activeIndexByKey) {
      const activeProj = projectById.get(activeProjectId);
      const isLocalActive = activeProj?.target?.kind !== "ssh";
      const hasLocalActiveWorktree = activeBucket.some(
        (candidate) => (candidate.workspaceId ?? activePrimaryId) === activeProjectId && !candidate.hostLabel,
      );
      if (isLocalActive && !hasLocalActiveWorktree) {
        const cached = inactiveProjectWorktrees?.[activeProjectId] ?? inactiveProjectWorktrees?.[activePrimaryId];
        for (const row of cached ?? []) {
          const key = `${row.workspaceId ?? activePrimaryId}\0${row.path}`;
          if (!activeIndexByKey.has(key)) {
            activeIndexByKey.set(key, activeBucket.length);
            activeBucket.push(row);
          }
        }
      }
    }
  }

  // A non-Git project has no git worktrees at all, so without a synthesized
  // folder row its group would render empty and the folder would be
  // unselectable - including while it is the active project.
  for (const group of groups) {
    const project = group.primaryProject;
    const bucket = grouped.get(project.workspaceId);
    const indexByKey = indexByKeyByPrimary.get(project.workspaceId);
    if (!bucket || !indexByKey) continue;
    if (project.gitRoot === null && project.target?.kind !== "ssh" && bucket.length === 0) {
      const rootRow = projectRootWorktree(project);
      const key = `${rootRow.workspaceId ?? project.workspaceId}\0${rootRow.path}`;
      if (!indexByKey.has(key)) indexByKey.set(key, bucket.length);
      bucket.push(rootRow);
    }

    let indicesByMember: Map<string, number[]> | null = null;
    for (const member of group.memberProjects) {
      const target = member.target;
      if (target?.kind !== "ssh" && target?.kind !== "pairedDaemon") continue;
      const existingIndex = indexByKey.get(`${member.workspaceId}\0${member.repoRoot}`) ?? -1;
      const hostLabel = (target.kind === "pairedDaemon"
        ? remoteState.hosts[target.hostId]?.name
        : hostById.get(target.hostId)?.label) ?? member.hostLabel ?? target.hostId;
      if (target.kind === "pairedDaemon") {
        if (!indicesByMember) {
          indicesByMember = new Map<string, number[]>();
          for (let i = 0; i < bucket.length; i++) {
            const wsId = bucket[i].workspaceId ?? project.workspaceId;
            let list = indicesByMember.get(wsId);
            if (!list) {
              list = [];
              indicesByMember.set(wsId, list);
            }
            list.push(i);
          }
        }
        const memberIndices = indicesByMember.get(member.workspaceId);
        if (memberIndices) {
          const summaryForHost = rowSummary(target.hostId);
          for (let k = 0; k < memberIndices.length; k++) {
            const idx = memberIndices[k];
            const row = bucket[idx];
            const isStale = Boolean(row.stale || row.freshness?.stale);
            const summary = isStale && row.hostSummary ? row.hostSummary : summaryForHost;
            bucket[idx] = { ...row, workspaceId: member.workspaceId, hostLabel, hostSummary: summary };
          }
        }
      }
      if (existingIndex === -1) {
        const added = {
          ...projectRootWorktree(member, hostLabel),
          ...(target.kind === "pairedDaemon" ? { hostSummary: rowSummary(target.hostId) } : {}),
        };
        const addedIndex = bucket.length;
        const addedKey = `${added.workspaceId ?? project.workspaceId}\0${added.path}`;
        if (!indexByKey.has(addedKey)) indexByKey.set(addedKey, addedIndex);
        if (indicesByMember) {
          const wsId = added.workspaceId ?? project.workspaceId;
          let list = indicesByMember.get(wsId);
          if (!list) {
            list = [];
            indicesByMember.set(wsId, list);
          }
          list.push(addedIndex);
        }
        bucket.push(added);
      } else {
        const row = bucket[existingIndex];
        const remoteFolder = target.kind === "ssh" && member.gitRoot !== null && member.gitRoot !== undefined &&
          !sameRoot(member.gitRoot, member.repoRoot);
        const newBranch = remoteFolder ? null : member.gitBranch !== undefined ? member.gitBranch : row.branch;
        const newHead = remoteFolder ? "" : member.gitHead !== undefined ? (member.gitHead ?? "") : row.head;
        bucket[existingIndex] = {
          ...row,
          hostLabel: hostLabel ?? row.hostLabel,
          branch: newBranch,
          head: newHead,
          detached: Boolean(newHead && !newBranch),
        };
      }
    }
  }

  // Resolve each row's member, not the primary target of a mixed-machine repository.
  for (const group of groups) {
    const primaryId = group.primaryProject.workspaceId;
    const bucket = grouped.get(primaryId);
    if (!bucket) continue;
    for (let i = 0; i < bucket.length; i++) {
      const row = bucket[i];
      const rowWorkspaceId = row.workspaceId ?? primaryId;
      const member = groupByWorkspaceId.get(rowWorkspaceId) === group
        ? memberByWorkspaceId.get(rowWorkspaceId)
        : undefined;
      const target = member?.target;
      const isStale = Boolean(row.stale || row.freshness?.stale);
      if (target?.kind === "pairedDaemon") {
        const host = remoteState.hosts[target.hostId];
        const state = input.reachability(target.hostId).entry?.state;
        bucket[i] = {
          ...row,
          hostPlatform: input.hostPlatformFor?.(target) ?? row.hostPlatform ?? null,
          hostConnectivity: isStale || row.offline || host?.online === false || state === "offline"
            ? "offline" : state === "checking" ? "checking"
              : state === "online" || host?.online === true ? "online" : "checking",
        };
      } else if (target?.kind === "ssh") {
        const isOffline = input.sshOffline?.(target.hostId) === true;
        bucket[i] = {
          ...row,
          ...(isOffline ? { stale: true, offline: true, opensWhileOffline: true, hostSummary: MACHINE_STATE_LABELS.offline } : {}),
          hostPlatform: input.hostPlatformFor?.(target) ?? row.hostPlatform ?? null,
          hostConnectivity: isOffline || isStale || row.offline ? "offline" : "ssh",
        };
      } else {
        if (row.hostPlatform !== undefined || row.hostConnectivity !== undefined) {
          const clean = { ...row };
          delete clean.hostPlatform;
          delete clean.hostConnectivity;
          bucket[i] = clean;
        }
      }
    }
  }

  return grouped;
}
