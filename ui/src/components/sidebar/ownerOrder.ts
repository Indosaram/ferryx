// The owner daemon's worktree order applied to sidebar rows, over this desktop's local order and
// over this desktop's hub (`orderRowsByHolder`).
import type { WorktreeOrder } from "../../lib/sidebarPersistence";
import type { RegisteredProject } from "../../lib/tauri";
import { worktreeIdentity, type Worktree } from "../../lib/types";
import { wireWorktreeKey } from "../../lib/worktreeWireKey";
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

/** A project's key in the account document, null for one outside it (`AccountSidebarView.keyOf`). */
export type AccountKeyOf = (project: RegisteredProject) => string | null;

/**
 * A group's machines in the account document's project order, which every signed-in desktop has.
 * Null when the document lists fewer than two of them, so it cannot place them.
 */
export function accountMachines(
  rows: readonly Worktree[],
  groupWorkspaceId: string,
  projects: readonly RegisteredProject[],
  accountKeyOf: AccountKeyOf | undefined,
): { readonly workspaceId: string; readonly key: string }[] | null {
  if (!accountKeyOf) return null;
  const shown = new Set(rows.map((row) => row.workspaceId ?? groupWorkspaceId));
  if (shown.size < 2) return null;
  // While signed in, `projects` is in document order.
  const machines = projects.flatMap((project) => {
    const key = shown.has(project.workspaceId) ? accountKeyOf(project) : null;
    return key ? [{ workspaceId: project.workspaceId, key }] : [];
  });
  return machines.length < 2 ? null : machines;
}

/** Keeps each machine's rows together, in `machines` order; pinned rows lead, other machines follow. */
export function placeByMachine(
  rows: readonly Worktree[],
  groupWorkspaceId: string,
  machines: readonly { readonly workspaceId: string }[],
  isPinned: (row: Worktree) => boolean,
): Worktree[] {
  const ranks = new Map(machines.map(({ workspaceId }, index) => [workspaceId, index]));
  const rankOf = (row: Worktree) => (ranks.get(row.workspaceId ?? groupWorkspaceId) ?? machines.length)
    - (isPinned(row) ? machines.length + 1 : 0);
  return [...rows].sort((left, right) => rankOf(left) - rankOf(right));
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
