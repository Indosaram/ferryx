import type { ClientRect, DroppableContainer } from "@dnd-kit/core";
import { describe, expect, it } from "vitest";

import { sidebarCollisionDetection } from "./sidebarCollision";
import type { SidebarDragData } from "./sidebarDragData";

function rect(top: number, height: number, left = 0, width = 220): ClientRect {
  return { top, bottom: top + height, left, right: left + width, width, height };
}

function droppable(id: string, data: SidebarDragData, box: ClientRect): DroppableContainer {
  return {
    id,
    key: id,
    disabled: false,
    node: { current: null },
    rect: { current: box },
    data: { current: data },
  };
}

function runCollision(
  activeId: string,
  activeData: SidebarDragData,
  collisionRect: ClientRect,
  pointerY: number,
  containers: DroppableContainer[],
  pointerX = 80,
) {
  const droppableRects = new Map(containers.map((container) => [container.id, container.rect.current!]));
  return sidebarCollisionDetection({
    active: {
      id: activeId,
      data: { current: activeData },
      rect: { current: { initial: collisionRect, translated: collisionRect } },
    },
    collisionRect,
    droppableRects,
    droppableContainers: containers,
    pointerCoordinates: { x: pointerX, y: pointerY },
  });
}

describe("sidebarCollisionDetection", () => {
  const projectAlpha = droppable(
    "sidebar-project:alpha",
    { type: "sidebar-project", workspaceId: "alpha" },
    rect(0, 120),
  );
  const wtAlpha1 = droppable(
    "sidebar-worktree:alpha:/repos/alpha/first",
    { type: "sidebar-worktree", workspaceId: "alpha", worktreePath: "/repos/alpha/first" },
    rect(30, 28),
  );
  const wtAlpha2 = droppable(
    "sidebar-worktree:alpha:/repos/alpha/second",
    { type: "sidebar-worktree", workspaceId: "alpha", worktreePath: "/repos/alpha/second" },
    rect(64, 28),
  );
  const projectBeta = droppable(
    "sidebar-project:beta",
    { type: "sidebar-project", workspaceId: "beta" },
    rect(128, 80),
  );
  const wtBeta1 = droppable(
    "sidebar-worktree:beta:/repos/beta/first",
    { type: "sidebar-worktree", workspaceId: "beta", worktreePath: "/repos/beta/first" },
    rect(158, 28),
  );
  const all = [projectAlpha, wtAlpha1, wtAlpha2, projectBeta, wtBeta1];

  it("never collides a dragged worktree with its enclosing SortableProjectSection or another project", () => {
    const activeData: SidebarDragData = {
      type: "sidebar-worktree",
      workspaceId: "alpha",
      worktreePath: "/repos/alpha/first",
    };

    // Pointer in the gap between alpha's two rows while 100% overlapping projectAlpha.
    const inGap = runCollision(wtAlpha1.id as string, activeData, rect(50, 28), 61, all);
    expect(inGap[0]?.id).toBe(wtAlpha2.id);

    // Pointer dragged below alpha's last row into beta's vertical area still resolves inside alpha.
    const belowAlpha = runCollision(wtAlpha1.id as string, activeData, rect(145, 28), 160, all);
    expect(belowAlpha[0]?.id).toBe(wtAlpha2.id);
    expect(belowAlpha.every((hit) => String(hit.id).startsWith("sidebar-worktree:alpha:"))).toBe(true);

    // Pointer dragged above alpha's first row resolves to alpha's top row, not projectAlpha.
    const aboveAlpha = runCollision(wtAlpha2.id as string, activeData, rect(4, 28), 12, all);
    expect(aboveAlpha[0]?.id).toBe(wtAlpha1.id);
  });

  it("scopes project drags exclusively to project sections", () => {
    const activeData: SidebarDragData = { type: "sidebar-project", workspaceId: "alpha" };
    const overBetaRow = runCollision(projectAlpha.id as string, activeData, rect(145, 28), 165, all);
    expect(overBetaRow[0]?.id).toBe(projectBeta.id);
    expect(overBetaRow.every((hit) => String(hit.id).startsWith("sidebar-project:"))).toBe(true);
  });
});
