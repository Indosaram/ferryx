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

  it("isolates pinned vs active worktree tiers and excludes archived rows", () => {
    const pinned1 = droppable(
      "sidebar-worktree:alpha:/repos/alpha/p1",
      { type: "sidebar-worktree", workspaceId: "alpha", worktreePath: "/repos/alpha/p1", lifecycleTier: "pinned" },
      rect(30, 28),
    );
    const pinned2 = droppable(
      "sidebar-worktree:alpha:/repos/alpha/p2",
      { type: "sidebar-worktree", workspaceId: "alpha", worktreePath: "/repos/alpha/p2", lifecycleTier: "pinned" },
      rect(60, 28),
    );
    const active1 = droppable(
      "sidebar-worktree:alpha:/repos/alpha/a1",
      { type: "sidebar-worktree", workspaceId: "alpha", worktreePath: "/repos/alpha/a1", lifecycleTier: "active" },
      rect(90, 28),
    );
    const archived1 = droppable(
      "sidebar-worktree:alpha:/repos/alpha/arch",
      { type: "sidebar-worktree", workspaceId: "alpha", worktreePath: "/repos/alpha/arch", lifecycleTier: "archived" },
      rect(120, 28),
    );
    const tiered = [projectAlpha, pinned1, pinned2, active1, archived1];

    // Dragging pinned1 straight over active1/archived1 only returns pinned targets.
    const hits = runCollision(
      pinned1.id as string,
      pinned1.data.current as SidebarDragData,
      rect(90, 28),
      104,
      tiered,
    );
    expect(hits.map((h) => h.id)).not.toContain(active1.id);
    expect(hits.map((h) => h.id)).not.toContain(archived1.id);
    expect(hits[0]?.id).toBe(pinned2.id);

    // Dragging archived1 yields zero targets.
    expect(
      runCollision(archived1.id as string, archived1.data.current as SidebarDragData, rect(90, 28), 104, tiered),
    ).toEqual([]);
  });

  it("scopes cross-machine block drops by blockTier in machineBlocks mode while allowing same-machine tier matches", () => {
    // Machine A has an active root + a hidden pinned child -> blockTier = "pinned".
    // Machine B is active-only -> blockTier = "active".
    // Machine C has a pinned root -> blockTier = "pinned".
    const machARoot = droppable(
      "sidebar-worktree:alpha:/a/root",
      {
        type: "sidebar-worktree", workspaceId: "alpha", worktreePath: "/a/root",
        lifecycleTier: "active", machineKey: "mach-a", blockTier: "pinned", blockMode: true,
      },
      rect(30, 28),
    );
    const machAChild = droppable(
      "sidebar-worktree:alpha:/a/wt1",
      {
        type: "sidebar-worktree", workspaceId: "alpha", worktreePath: "/a/wt1",
        lifecycleTier: "active", machineKey: "mach-a", blockTier: "pinned", blockMode: true,
      },
      rect(60, 28),
    );
    const machBRoot = droppable(
      "sidebar-worktree:alpha:/b/root",
      {
        type: "sidebar-worktree", workspaceId: "alpha", worktreePath: "/b/root",
        lifecycleTier: "active", machineKey: "mach-b", blockTier: "active", blockMode: true,
      },
      rect(90, 28),
    );
    const machCRoot = droppable(
      "sidebar-worktree:alpha:/c/root",
      {
        type: "sidebar-worktree", workspaceId: "alpha", worktreePath: "/c/root",
        lifecycleTier: "pinned", machineKey: "mach-c", blockTier: "pinned", blockMode: true,
      },
      rect(120, 28),
    );
    const rows = [machARoot, machAChild, machBRoot, machCRoot];

    // Dragging machARoot over machBRoot skips machBRoot (blockTier mismatch) and still sees machAChild & machCRoot.
    const hits = runCollision(
      machARoot.id as string,
      machARoot.data.current as SidebarDragData,
      rect(90, 28),
      104,
      rows,
    );
    expect(hits.map((h) => h.id)).not.toContain(machBRoot.id);
    expect(hits.map((h) => h.id)).toContain(machCRoot.id);
    expect(hits.map((h) => h.id)).toContain(machAChild.id);
  });
});
