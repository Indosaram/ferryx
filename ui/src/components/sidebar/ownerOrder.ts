// The owner daemon's worktree order applied to sidebar rows, over this desktop's local order and
// over this desktop's hub (`orderRowsByHolder`).
import type { WorktreeOrder } from "../../lib/sidebarPersistence";
import type { RegisteredProject } from "../../lib/tauri";
import { worktreeIdentity, type Worktree } from "../../lib/types";
import { wireWorktreeKey } from "../../state/layoutSync";
import { applyWorktreeOrder, worktreeSortableId } from "./sidebarRows";

export type OwnerOrders = Readonly<Record<string, readonly string[]>>;

/** The machine-independent key of a row, the one the owner stores. */
export function ownerRowKey(row: Worktree, repoRoot: string | undefined): string {
  return wireWorktreeKey({ identity: worktreeIdentity(row), path: row.path }, repoRoot) ?? "";
}

/**
 * Orders each member workspace's rows by its owner's keys, within the slots those rows already
 * hold, so a group spanning machines keeps its interleaving. Unknown rows follow the known ones,
 * and rows this desktop pinned lead, in the owner's order among themselves.
 */
export function applyOwnerOrder(
  rows: readonly Worktree[],
  groupWorkspaceId: string,
  projects: readonly RegisteredProject[],
  orders: OwnerOrders | undefined,
  isPinned: (row: Worktree) => boolean = () => false,
): Worktree[] {
  const next = [...rows];
  if (!orders) return next;
  const memberOf = (row: Worktree) => row.workspaceId ?? groupWorkspaceId;
  for (const workspaceId of new Set(rows.map(memberOf))) {
    const keys = orders[workspaceId];
    if (!keys?.length) continue;
    const repoRoot = projects.find((project) => project.workspaceId === workspaceId)?.repoRoot;
    const rank = new Map(keys.map((key, index) => [key, index]));
    const rankOf = (row: Worktree) => (rank.get(ownerRowKey(row, repoRoot)) ?? keys.length) - (isPinned(row) ? keys.length + 1 : 0);
    const members = rows.filter((row) => memberOf(row) === workspaceId).sort((a, b) => rankOf(a) - rankOf(b));
    let at = 0;
    for (let index = 0; index < rows.length; index += 1) {
      if (memberOf(rows[index]) === workspaceId) next[index] = members[at++];
    }
  }
  return next;
}

/**
 * This desktop's stored order as owner keys, per member workspace whose listing has arrived and
 * that has at least one row the user ordered.
 */
export function localOrdersByOwner(
  localOrder: WorktreeOrder,
  grouped: ReadonlyMap<string, Worktree[]>,
  projects: readonly RegisteredProject[],
  listed: (workspaceId: string) => boolean,
): Record<string, string[]> {
  const orders: Record<string, string[]> = {};
  for (const [groupWorkspaceId, rows] of grouped) {
    const stored = localOrder[groupWorkspaceId];
    if (!stored?.length) continue;
    const ordered = applyWorktreeOrder(new Map([[groupWorkspaceId, rows]]), localOrder).get(groupWorkspaceId) ?? [];
    const memberOf = (row: Worktree) => row.workspaceId ?? groupWorkspaceId;
    const wasOrdered = (row: Worktree) => stored.some((id) =>
      id === worktreeSortableId(groupWorkspaceId, row.path, row.workspaceId)
      || id === row.path || id === `${row.workspaceId}:${row.path}`);
    for (const workspaceId of new Set(ordered.filter(wasOrdered).map(memberOf))) {
      if (!listed(workspaceId)) continue;
      const repoRoot = projects.find((project) => project.workspaceId === workspaceId)?.repoRoot;
      orders[workspaceId] = ordered.filter((row) => memberOf(row) === workspaceId).map((row) => ownerRowKey(row, repoRoot));
    }
  }
  return orders;
}
