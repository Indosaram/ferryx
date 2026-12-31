import type { WorktreeOrder } from "../../lib/sidebarPersistence";
import type { Worktree } from "../../lib/types";
import { worktreeSortableId } from "../sidebar/sidebarRows";
import type { WorktreeLifecycleTier } from "./worktreeReorder";

type SidebarProjectDragData = {
  type: "sidebar-project";
  workspaceId: string;
};

type SidebarWorktreeDragData = {
  type: "sidebar-worktree";
  workspaceId: string;
  worktreePath: string;
  rowWorkspaceId?: string;
  lifecycleTier?: WorktreeLifecycleTier;
  machineKey?: string;
  blockTier?: "pinned" | "active";
  blockMode?: boolean;
};

export type SidebarDragData = SidebarProjectDragData | SidebarWorktreeDragData;

export function pruneWorktreeOrder(order: WorktreeOrder, grouped: Map<string, Worktree[]>) {
  const pruned: WorktreeOrder = {};
  for (const [workspaceId, storedPaths] of Object.entries(order)) {
    const rows = grouped.get(workspaceId) ?? [];
    const seen = new Set<string>();
    const next = storedPaths.flatMap((path) => {
      const row = rows.find((row) => worktreeSortableId(workspaceId, row.path, row.workspaceId) === path)
        ?? rows.find((row) => (row.path === path || (row.workspaceId && `${row.workspaceId}:${row.path}` === path)) &&
          !seen.has(worktreeSortableId(workspaceId, row.path, row.workspaceId)));
      if (!row) return [];
      const id = worktreeSortableId(workspaceId, row.path, row.workspaceId);
      if (seen.has(id)) return [];
      seen.add(id);
      return [id];
    });
    if (next.length > 0) pruned[workspaceId] = next;
  }
  return pruned;
}

export function worktreeOrdersEqual(left: WorktreeOrder, right: WorktreeOrder) {
  const leftEntries = Object.entries(left);
  const rightEntries = Object.entries(right);
  if (leftEntries.length !== rightEntries.length) return false;
  return leftEntries.every(([workspaceId, paths]) => {
    const other = right[workspaceId];
    return other?.length === paths.length && paths.every((path, index) => path === other[index]);
  });
}

export function readSidebarDragData(value: unknown): SidebarDragData | null {
  if (!value || typeof value !== "object" || !("type" in value)) return null;
  if (value.type === "sidebar-project") {
    return "workspaceId" in value && typeof value.workspaceId === "string"
      ? { type: value.type, workspaceId: value.workspaceId }
      : null;
  }
  if (value.type === "sidebar-worktree") {
    const raw = value as Record<string, unknown>;
    if (typeof raw.workspaceId !== "string" || typeof raw.worktreePath !== "string") return null;
    const tier = raw.lifecycleTier;
    const lifecycleTier: WorktreeLifecycleTier | undefined =
      tier === "pinned" || tier === "active" || tier === "settled" || tier === "archived" ? tier : undefined;
    const blockTier = raw.blockTier === "pinned" || raw.blockTier === "active" ? raw.blockTier : undefined;
    return {
      type: "sidebar-worktree",
      workspaceId: raw.workspaceId,
      worktreePath: raw.worktreePath,
      rowWorkspaceId: typeof raw.rowWorkspaceId === "string" ? raw.rowWorkspaceId : undefined,
      ...(lifecycleTier ? { lifecycleTier } : {}),
      ...(typeof raw.machineKey === "string" ? { machineKey: raw.machineKey } : {}),
      ...(blockTier ? { blockTier } : {}),
      ...(typeof raw.blockMode === "boolean" ? { blockMode: raw.blockMode } : {}),
    };
  }
  return null;
}
