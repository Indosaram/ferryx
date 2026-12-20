import { groupProjects } from "../lib/projectGrouping";
import { projectRootWorktree } from "../lib/projectIdentity";
import { laneOwnerLookup } from "../lib/accountProjectIdentity";
import type { LaneOwner, WorktreeOrder } from "../lib/sidebarPersistence";
import { getCachedSshHosts } from "../lib/sshHosts";
import type { RegisteredProject, Worktree } from "../lib/types";
import { resolveWorktreeOwnerId } from "../lib/worktreeOwnership";
import { deduplicateSidebarProjects } from "../components/sidebar/sidebarDedup";
import type { SidebarHost } from "../components/sidebar/sidebarLabels";
import { laneOrderScope, orderSidebarRows } from "../components/sidebar/sidebarModel";
import { remoteHostStore, type RemoteHostState } from "./remoteHostStore";

export type ShortcutLadderInput = {
  projects: RegisteredProject[];
  activeProjectId: string;
  activeWorktrees: Worktree[];
  inactiveProjectWorktrees?: Record<string, Worktree[]>;
  /** The sidebar's local drag order; digits follow the rendered row order, not arrival order. */
  worktreeOrder?: WorktreeOrder;
  /** The server lane order, which wins over `worktreeOrder` for a workspace it covers. */
  laneOrder?: Readonly<Record<string, readonly string[]>>;
  /** Each project's lane owner once the holder answered with key format 2, as the sidebar keys its rows. */
  laneOwners?: Readonly<Record<string, LaneOwner>>;
  hosts?: readonly SidebarHost[];
  remoteState?: RemoteHostState;
  protectedWorkspaceIds?: ReadonlySet<string>;
};

const LADDER_SIZE = 9;

function hostLabelFor(hostId: string): string {
  return getCachedSshHosts()?.find((host) => host.id === hostId)?.label ?? hostId;
}

function rowKey(row: Worktree): string {
  return `${row.workspaceId ?? ""}\u0000${row.path}`;
}

/** Paths may carry mixed separators or trailing slashes; comparisons must not. Lowercased because
 * macOS (where these paths are recorded) is case-insensitive by default. */
function samePath(left: string, right: string): boolean {
  const normalize = (value: string) => value.replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
  return normalize(left) === normalize(right);
}

function isRemoteProject(project: RegisteredProject): boolean {
  return project.target?.kind === "ssh" || project.target?.kind === "pairedDaemon";
}

/**
 * The ordered worktree rows behind Cmd+1..9.
 *
 * The index space is deliberately independent of sidebar state: a digit means the same
 * worktree whether a project is collapsed, whether its snapshot has loaded yet, and whether
 * the worktree currently owns a tab. Collapse state and tab ownership still govern what the
 * sidebar renders, but they must not renumber navigation — a ladder that shifts under the
 * user is indistinguishable from a broken shortcut. Selecting a tabless row opens a tab.
 *
 * Project order and the row order inside each project match the sidebar (drag order, server
 * lane order, else a stable path order), so the displayed hints, the sidebar and the digits
 * agree. Rows are never taken in arrival order: git, the inactive-project cache and each refresh
 * return them in different orders, which renumbered the digits on every refresh or project switch.
 *
 * Grouping is host-agnostic: two projects that share a git remote merge into one group even
 * when they live on different machines. Each remote (SSH or paired) member therefore keeps its
 * own root row inside the merged group. That row is the only thing a digit can open before a
 * listing arrives, and dropping it left remote worktrees unreachable while local ones stayed.
 */
export function listShortcutWorktrees({
  projects: rawProjects,
  activeProjectId,
  activeWorktrees,
  inactiveProjectWorktrees = {},
  worktreeOrder,
  laneOrder,
  laneOwners,
  hosts,
  remoteState,
  protectedWorkspaceIds,
}: ShortcutLadderInput): Worktree[] {
  const projects = deduplicateSidebarProjects(
    rawProjects,
    hosts ?? getCachedSshHosts() ?? [],
    remoteState ?? remoteHostStore.getState(),
    protectedWorkspaceIds,
  );
  const ownerOf = laneOwnerLookup(laneOwners);
  const selected: Array<{ row: Worktree; pinned: boolean }> = [];
  const groups = groupProjects(projects);
  // Digits 1..9 are one fixed budget shared by every project. Without a per-project cap a single
  // project with enough worktrees took all nine slots, and no other project could be reached from
  // the keyboard at all. Each project keeps an equal share of the ladder so its first rows stay
  // reachable; rows past the ninth are still listed in the sidebar.
  const perProjectCap = Math.max(1, Math.floor(LADDER_SIZE / Math.max(1, groups.length)));

  for (const group of groups) {
    const project = group.primaryProject;
    const owned = activeWorktrees.filter(
      (worktree) => resolveWorktreeOwnerId(worktree, projects, activeProjectId) === project.workspaceId,
    );
    const cached = inactiveProjectWorktrees[project.workspaceId] ?? [];
    // Copied: `rootFirst` may re-own a listed row, and the sources are store-owned.
    const primaryRows: Worktree[] = project.workspaceId === activeProjectId
      ? [...(owned.length > 0 ? owned : cached)]
      : [...cached, ...owned];
    const pinned = new Set<string>();
    // A re-owned root sorts as the row the sidebar renders, not as the copy the ladder made.
    const sortAs = new Map<Worktree, Worktree>();

    /**
     * A remote (SSH or paired) member always contributes its root row first, so it survives
     * merging, an empty cache and the per-project cap. That row is the only thing a digit can
     * open before a listing arrives; without it a remote host silently left the ladder while
     * local checkouts kept every slot.
     */
    const rootFirst = (member: RegisteredProject, ownRows: Worktree[]): Worktree[] => {
      const target = member.target;
      if (target?.kind !== "ssh" && target?.kind !== "pairedDaemon") return ownRows;
      const index = ownRows.findIndex((row) => samePath(row.path, member.repoRoot));
      const root = index < 0
        ? projectRootWorktree(member, target.kind === "ssh" ? hostLabelFor(target.hostId) : undefined)
        // Listings drop desktop ownership, so the root is re-owned by the host it came from.
        : ownRows[index].workspaceId === member.workspaceId
          ? ownRows[index]
          : { ...ownRows[index], workspaceId: member.workspaceId };
      if (index >= 0 && root !== ownRows[index]) sortAs.set(root, ownRows[index]);
      pinned.add(rowKey(root));
      return [root, ...ownRows.filter((row) => row !== ownRows[index])];
    };

    const rows = rootFirst(project, primaryRows);
    // A local folder that is not a Git repository, or the project the user is already in,
    // always owns a root row: otherwise its digit would be silent until a listing arrives. An
    // idle Git project with no cached rows contributes nothing yet, because inventing a row for
    // it would push a phantom entry in front of the active project's first digit. Remote
    // projects skip this: their root row carries host identity and comes from `rootFirst`.
    if (!isRemoteProject(project) && rows.length === 0 &&
      (project.gitRoot === null || project.workspaceId === activeProjectId)) {
      rows.push(projectRootWorktree(project));
    }

    for (const member of group.memberProjects) {
      if (member.workspaceId === project.workspaceId) continue;
      const memberRows = member.workspaceId === activeProjectId
        ? activeWorktrees.filter((row) => resolveWorktreeOwnerId(row, projects, activeProjectId) === member.workspaceId)
        : inactiveProjectWorktrees[member.workspaceId] ?? [];
      const ownedRows = memberRows.map((row) => ({ ...row, workspaceId: row.workspaceId ?? member.workspaceId }));
      rows.push(...rootFirst(member, ownedRows));
    }

    // The same row can arrive from both the cache and the active store; counting it twice would
    // spend two of the project's digits on one worktree.
    const unique = rows.filter((row, index) =>
      rows.findIndex((other) => other.path === row.path && other.workspaceId === row.workspaceId) === index);
    const sortedBy = new Map(unique.map((row) => [sortAs.get(row) ?? row, row] as const));
    const ordered = orderSidebarRows([...sortedBy.keys()], project.workspaceId, { worktreeOrder, laneOrder, scope: laneOrderScope(group, ownerOf) })
      .map((row) => sortedBy.get(row) ?? row);

    // The cap shares the nine digits between projects so no single project takes every slot,
    // but a pinned remote root is never the row it gives up: reachability beats the budget.
    let taken = 0;
    for (const row of ordered) {
      if (pinned.has(rowKey(row))) {
        selected.push({ row, pinned: true });
        continue;
      }
      if (taken >= perProjectCap) continue;
      taken += 1;
      selected.push({ row, pinned: false });
    }
  }

  // Nine digits stay the hard budget: when pinned remote roots push the total past it, the
  // rows that lose their digit are the unpinned ones at the end of the ladder, never a remote
  // root - a worktree past the cap is still one sidebar click away, a skipped host is not.
  let overflow = selected.length - LADDER_SIZE;
  for (let index = selected.length - 1; index >= 0 && overflow > 0; index -= 1) {
    if (selected[index].pinned) continue;
    selected.splice(index, 1);
    overflow -= 1;
  }

  const ladder: Worktree[] = [];
  for (const { row } of selected) {
    if (ladder.some((candidate) => candidate.path === row.path && candidate.workspaceId === row.workspaceId)) continue;
    ladder.push(row);
  }

  // Only reachable with more than nine remote projects, where some root must lose its digit
  // regardless; the first nine still win so a digit always means the same worktree.
  return ladder.slice(0, LADDER_SIZE);
}

/** Stable identity for debug receipts; never used for navigation. */
export function describeLadderRow(row: Worktree | undefined): string | null {
  return row ? `${row.workspaceId ?? "local"}:${row.path}` : null;
}
