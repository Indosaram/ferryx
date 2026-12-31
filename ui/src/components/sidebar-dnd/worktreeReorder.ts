import { arrayMove } from "@dnd-kit/sortable";

import type { LaneLifecycleState } from "../../lib/sidebarPersistence";
import type { SidebarProjectNode, SidebarWorktreeNode } from "../sidebar/sidebarModel";
import { worktreeSortableId } from "../sidebar/sidebarRows";

/**
 * Ordering tiers matching `lanes::lifecycle::model()` in Rust:
 * `pinned` (0) -> `active` / `snoozed` (1) -> `settled` (2) -> `archived` (excluded).
 */
export type WorktreeLifecycleTier = "pinned" | "active" | "settled" | "archived";

export function worktreeLifecycleTier(state: LaneLifecycleState | null | undefined): WorktreeLifecycleTier {
  if (state === "pinned") return "pinned";
  if (state === "settled") return "settled";
  if (state === "archived") return "archived";
  return "active";
}

/**
 * Block-level ordering tier under `showWorktrees === false` (per-machine blocks):
 * a machine block that owns any pinned row always sorts ahead of active-only blocks because the
 * server orders pinned rows first and `sidebarMachineBlocks` orders blocks by first appearance.
 */
export function machineBlockTier(nodes: readonly Pick<SidebarWorktreeNode, "lifecycle">[]): "pinned" | "active" {
  return nodes.some((node) => worktreeLifecycleTier(node.lifecycle) === "pinned") ? "pinned" : "active";
}

export function machineBlockTiersByKey(
  nodes: readonly Pick<SidebarWorktreeNode, "machineKey" | "lifecycle">[],
): Map<string, "pinned" | "active"> {
  const byMachine = new Map<string, Pick<SidebarWorktreeNode, "lifecycle">[]>();
  for (const node of nodes) {
    const key = node.machineKey ?? "";
    const list = byMachine.get(key);
    if (list) list.push(node);
    else byMachine.set(key, [node]);
  }
  const result = new Map<string, "pinned" | "active">();
  for (const [key, group] of byMachine) {
    result.set(key, machineBlockTier(group));
  }
  return result;
}

export type WorktreeDragIdentity = {
  readonly workspaceId: string;
  readonly worktreePath: string;
  readonly rowWorkspaceId?: string;
};

/**
 * Resolves the `SidebarProjectNode` and exact `SidebarWorktreeNode` pair for a completed drag.
 *
 * Checks `active.workspaceId` first; if the group's primary project id shifted mid-drag (e.g. a
 * local checkout appeared alongside a paired project), falls back to locating the group that owns
 * both `(worktreePath, rowWorkspaceId)` endpoints so the drop is never silently discarded.
 */
export function resolveDragTargetGroup(
  projects: readonly SidebarProjectNode[],
  active: WorktreeDragIdentity,
  over: WorktreeDragIdentity,
): {
  readonly project: SidebarProjectNode;
  readonly activeNode: SidebarWorktreeNode;
  readonly overNode: SidebarWorktreeNode;
} | null {
  const matchIn = (project: SidebarProjectNode) => {
    const findNode = (identity: WorktreeDragIdentity) => {
      if (project.groupId === identity.workspaceId) {
        const exactKey = worktreeSortableId(project.groupId, identity.worktreePath, identity.rowWorkspaceId);
        const exact = project.worktrees.find((node) => node.key === exactKey);
        if (exact) return exact;
      }
      const expectedWorkspaceId = identity.rowWorkspaceId ?? identity.workspaceId;
      return project.worktrees.find(
        (node) => node.path === identity.worktreePath && node.workspaceId === expectedWorkspaceId,
      );
    };
    const activeNode = findNode(active);
    const overNode = findNode(over);
    return activeNode && overNode ? { project, activeNode, overNode } : null;
  };

  if (active.workspaceId === over.workspaceId) {
    const direct = projects.find((project) => project.groupId === active.workspaceId);
    if (direct) {
      const matched = matchIn(direct);
      if (matched) return matched;
    }
  }

  for (const project of projects) {
    const matched = matchIn(project);
    if (matched) return matched;
  }
  return null;
}

export type ComputeWorktreeReorderInput = {
  readonly nodes: readonly SidebarWorktreeNode[];
  readonly activeKey: string;
  readonly overKey: string;
  readonly mode: "flat" | "machineBlocks";
};

/**
 * Computes the next ordered `SidebarWorktreeNode[]` for one project group.
 *
 * Returns `null` when the drop is a no-op or crosses an incompatible lifecycle/block tier
 * (preventing client drops that the server's state-rank sort would immediately snap back).
 */
export function computeWorktreeReorder({
  nodes,
  activeKey,
  overKey,
  mode,
}: ComputeWorktreeReorderInput): SidebarWorktreeNode[] | null {
  if (activeKey === overKey || nodes.length < 2) return null;
  const fromIndex = nodes.findIndex((node) => node.key === activeKey);
  const toIndex = nodes.findIndex((node) => node.key === overKey);
  if (fromIndex < 0 || toIndex < 0 || fromIndex === toIndex) return null;

  const activeNode = nodes[fromIndex]!;
  const overNode = nodes[toIndex]!;
  const activeTier = worktreeLifecycleTier(activeNode.lifecycle);
  const overTier = worktreeLifecycleTier(overNode.lifecycle);
  if (activeTier === "archived" || overTier === "archived") return null;

  if (mode === "flat") {
    if (activeTier !== overTier) return null;
    return arrayMove([...nodes], fromIndex, toIndex);
  }

  // `machineBlocks` mode (`showWorktrees === false && !searching`):
  // Group rows by `machineKey` in first-appearance order, matching `sidebarMachineBlocks`.
  const activeMachine = activeNode.machineKey ?? "";
  const overMachine = overNode.machineKey ?? "";

  if (activeMachine === overMachine) {
    if (activeTier !== overTier) return null;
    const slots: number[] = [];
    const machineRows: SidebarWorktreeNode[] = [];
    for (let index = 0; index < nodes.length; index += 1) {
      if ((nodes[index]!.machineKey ?? "") === activeMachine) {
        slots.push(index);
        machineRows.push(nodes[index]!);
      }
    }
    const localFrom = machineRows.findIndex((node) => node.key === activeKey);
    const localTo = machineRows.findIndex((node) => node.key === overKey);
    if (localFrom < 0 || localTo < 0 || localFrom === localTo) return null;
    const movedMachineRows = arrayMove(machineRows, localFrom, localTo);
    const next = [...nodes];
    for (let i = 0; i < slots.length; i += 1) {
      next[slots[i]!] = movedMachineRows[i]!;
    }
    return next;
  }

  // Cross-machine block move: move every row belonging to `activeMachine` (including hidden
  // child worktrees) as one block via `arrayMove` on the visible machine block order matching
  // `SidebarView` (visible rows determine block order; hidden-only machines trail at the end)
  // so hidden snoozed/settled/archived rows can never invert or nullify a visible block drag.
  const isHiddenLifecycle = (node: SidebarWorktreeNode) =>
    node.lifecycle === "settled" || node.lifecycle === "snoozed" || node.lifecycle === "archived";
  const rowsByMachine = new Map<string, SidebarWorktreeNode[]>();
  const visibleMachineOrder: string[] = [];
  const visibleSeen = new Set<string>();
  for (const node of nodes) {
    const key = node.machineKey ?? "";
    const existing = rowsByMachine.get(key);
    if (existing) existing.push(node);
    else rowsByMachine.set(key, [node]);
    if (!isHiddenLifecycle(node) && !visibleSeen.has(key)) {
      visibleSeen.add(key);
      visibleMachineOrder.push(key);
    }
  }
  const orderedMachines = [...visibleMachineOrder];
  for (const key of rowsByMachine.keys()) {
    if (!visibleSeen.has(key)) orderedMachines.push(key);
  }
  const blocks = orderedMachines.map((machineKey) => ({
    machineKey,
    rows: rowsByMachine.get(machineKey)!,
  }));
  const activeBlockIndex = blocks.findIndex((block) => block.machineKey === activeMachine);
  const overBlockIndex = blocks.findIndex((block) => block.machineKey === overMachine);
  if (activeBlockIndex < 0 || overBlockIndex < 0 || activeBlockIndex === overBlockIndex) {
    return null;
  }
  if (machineBlockTier(blocks[activeBlockIndex]!.rows) !== machineBlockTier(blocks[overBlockIndex]!.rows)) {
    return null;
  }
  return arrayMove(blocks, activeBlockIndex, overBlockIndex).flatMap((block) => block.rows);
}
