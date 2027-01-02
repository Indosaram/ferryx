import { closestCenter, pointerWithin, type CollisionDetection } from "@dnd-kit/core";

import { readSidebarDragData } from "./sidebarDragData";

/**
 * Keeps sidebar drag targets within the active drag's own kind (and project group for worktrees)
 * so a worktree row nested inside a `SortableProjectSection` never collides with its enclosing
 * project wrapper or with another project's rows.
 */
export const sidebarCollisionDetection: CollisionDetection = (args) => {
  const active = readSidebarDragData(args.active.data.current);
  if (!active) return closestCenter(args);

  const matchingContainers = args.droppableContainers.filter((container) => {
    const candidate = readSidebarDragData(container.data.current);
    if (!candidate || candidate.type !== active.type) return false;
    if (active.type === "sidebar-worktree" && candidate.type === "sidebar-worktree") {
      if (candidate.workspaceId !== active.workspaceId) return false;
      const activeTier = active.lifecycleTier ?? "active";
      const candidateTier = candidate.lifecycleTier ?? "active";
      if (activeTier === "archived" || candidateTier === "archived") return false;
      if (active.blockMode && active.machineKey !== undefined && candidate.machineKey !== undefined && active.machineKey !== candidate.machineKey) {
        return (candidate.blockTier ?? "active") === (active.blockTier ?? "active");
      }
      return candidateTier === activeTier;
    }
    return true;
  });

  if (matchingContainers.length === 0) return [];
  const scoped = { ...args, droppableContainers: matchingContainers };
  const within = pointerWithin(scoped);
  return within.length > 0 ? within : closestCenter(scoped);
};
