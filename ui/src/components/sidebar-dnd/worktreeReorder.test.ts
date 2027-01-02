import { describe, expect, it } from "vitest";

import type { SidebarProjectNode, SidebarWorktreeNode } from "../sidebar/sidebarModel";
import { worktreeSortableId } from "../sidebar/sidebarRows";
import {
  computeWorktreeReorder,
  machineBlockTier,
  machineBlockTiersByKey,
  resolveDragTargetGroup,
  worktreeLifecycleTier,
} from "./worktreeReorder";

function makeNode(
  groupId: string,
  path: string,
  opts: {
    workspaceId?: string;
    machineKey?: string;
    lifecycle?: SidebarWorktreeNode["lifecycle"];
  } = {},
): SidebarWorktreeNode {
  return {
    key: worktreeSortableId(groupId, path, opts.workspaceId),
    workspaceId: opts.workspaceId ?? groupId,
    path,
    worktreeSlug: null,
    lifecycleKey: `p:${opts.workspaceId ?? groupId}${path}`,
    lifecycle: opts.lifecycle ?? "active",
    pinnedTabs: [],
    pullRequest: null,
    label: path.split("/").pop() ?? path,
    hostLabel: null,
    machineKey: opts.machineKey ?? "",
    stale: false,
    listingFailure: null,
  };
}

function makeProject(groupId: string, worktrees: SidebarWorktreeNode[]): SidebarProjectNode {
  return {
    groupId,
    label: groupId,
    hostLabel: null,
    primaryWorkspaceId: groupId,
    status: null,
    members: [{ workspaceId: groupId, kind: "local", machineId: null }],
    filterLabels: [groupId],
    worktreesEmptyHint: null,
    worktrees,
  };
}

describe("worktreeLifecycleTier & machineBlockTier", () => {
  it("maps snoozed and null to active while keeping pinned, settled, and archived distinct", () => {
    expect(worktreeLifecycleTier("pinned")).toBe("pinned");
    expect(worktreeLifecycleTier("active")).toBe("active");
    expect(worktreeLifecycleTier("snoozed")).toBe("active");
    expect(worktreeLifecycleTier(null)).toBe("active");
    expect(worktreeLifecycleTier(undefined)).toBe("active");
    expect(worktreeLifecycleTier("settled")).toBe("settled");
    expect(worktreeLifecycleTier("archived")).toBe("archived");
  });

  it("marks a machine block as pinned whenever any row in that block is pinned", () => {
    const a1 = makeNode("g", "/a/root", { machineKey: "mach-a", lifecycle: "active" });
    const a2 = makeNode("g", "/a/wt1", { machineKey: "mach-a", lifecycle: "pinned" });
    const b1 = makeNode("g", "/b/root", { machineKey: "mach-b", lifecycle: "active" });
    expect(machineBlockTier([a1, a2])).toBe("pinned");
    expect(machineBlockTier([b1])).toBe("active");
    expect(machineBlockTiersByKey([a1, a2, b1])).toEqual(new Map([
      ["mach-a", "pinned"],
      ["mach-b", "active"],
    ]));
  });
});

describe("resolveDragTargetGroup", () => {
  it("resolves directly when the group id matches", () => {
    const n1 = makeNode("alpha", "/repos/alpha/a");
    const n2 = makeNode("alpha", "/repos/alpha/b");
    const project = makeProject("alpha", [n1, n2]);
    const hit = resolveDragTargetGroup(
      [project],
      { workspaceId: "alpha", worktreePath: n1.path },
      { workspaceId: "alpha", worktreePath: n2.path },
    );
    expect(hit).toEqual({ project, activeNode: n1, overNode: n2 });
  });

  it("recovers when the group primary id shifts mid-drag (e.g. paired -> local primary)", () => {
    // At drag start the group id was "daemon:pro"; before drag end a local checkout arrived and
    // became primary ("local-alpha"), while both rows still live in the same project group.
    const proRow = makeNode("local-alpha", "/pro/alpha/a", { workspaceId: "daemon:pro" });
    const airRow = makeNode("local-alpha", "/air/alpha/b", { workspaceId: "local-alpha" });
    const shiftedProject = makeProject("local-alpha", [proRow, airRow]);

    const hit = resolveDragTargetGroup(
      [shiftedProject],
      { workspaceId: "daemon:pro", worktreePath: proRow.path, rowWorkspaceId: "daemon:pro" },
      { workspaceId: "daemon:pro", worktreePath: airRow.path, rowWorkspaceId: "local-alpha" },
    );
    expect(hit).toEqual({ project: shiftedProject, activeNode: proRow, overNode: airRow });
  });

  it("returns null when active and over belong to different project groups", () => {
    const a1 = makeNode("alpha", "/repos/alpha/a");
    const b1 = makeNode("beta", "/repos/beta/a");
    const hit = resolveDragTargetGroup(
      [makeProject("alpha", [a1]), makeProject("beta", [b1])],
      { workspaceId: "alpha", worktreePath: a1.path },
      { workspaceId: "beta", worktreePath: b1.path },
    );
    expect(hit).toBeNull();
  });

  it("matches the original machine when two machines share the same path and group primary shifts mid-drag", () => {
    // At drag start groupId was "local-a" and local-a row had rowWorkspaceId === undefined.
    // Mid-drag "local-b" became group primary while paired "daemon:h1:app" shares "/code/app".
    const pairedRow = makeNode("local-b", "/code/app", { workspaceId: "daemon:h1:app" });
    const localARow = makeNode("local-b", "/code/app", { workspaceId: "local-a" });
    const localBRow = makeNode("local-b", "/code/other", { workspaceId: "local-b" });
    const shifted = makeProject("local-b", [pairedRow, localARow, localBRow]);

    const hit = resolveDragTargetGroup(
      [shifted],
      { workspaceId: "local-a", worktreePath: "/code/app" },
      { workspaceId: "local-a", worktreePath: "/code/other", rowWorkspaceId: "local-b" },
    );
    expect(hit?.activeNode).toBe(localARow);
    expect(hit?.overNode).toBe(localBRow);
  });
});

describe("computeWorktreeReorder", () => {
  it("reorders rows inside the same tier in flat mode and rejects cross-tier or archived drops", () => {
    const p1 = makeNode("g", "/p1", { lifecycle: "pinned" });
    const p2 = makeNode("g", "/p2", { lifecycle: "pinned" });
    const a1 = makeNode("g", "/a1", { lifecycle: "active" });
    const a2 = makeNode("g", "/a2", { lifecycle: "snoozed" });
    const arch = makeNode("g", "/arch", { lifecycle: "archived" });
    const nodes = [p1, p2, a1, a2, arch];

    // Same tier (pinned -> pinned)
    const pinnedMoved = computeWorktreeReorder({ nodes, activeKey: p1.key, overKey: p2.key, mode: "flat" });
    expect(pinnedMoved?.map((n) => n.path)).toEqual(["/p2", "/p1", "/a1", "/a2", "/arch"]);

    // Same tier (active <-> snoozed share the active tier)
    const activeMoved = computeWorktreeReorder({ nodes, activeKey: a2.key, overKey: a1.key, mode: "flat" });
    expect(activeMoved?.map((n) => n.path)).toEqual(["/p1", "/p2", "/a2", "/a1", "/arch"]);

    // Cross-tier (pinned -> active) blocked so server state-rank never snaps it back
    expect(computeWorktreeReorder({ nodes, activeKey: p1.key, overKey: a1.key, mode: "flat" })).toBeNull();
    expect(computeWorktreeReorder({ nodes, activeKey: a1.key, overKey: p2.key, mode: "flat" })).toBeNull();

    // Archived row blocked in either direction
    expect(computeWorktreeReorder({ nodes, activeKey: arch.key, overKey: a1.key, mode: "flat" })).toBeNull();
    expect(computeWorktreeReorder({ nodes, activeKey: a1.key, overKey: arch.key, mode: "flat" })).toBeNull();
  });

  it("reorders rows within the same machine in machineBlocks mode while keeping other machines' slots intact", () => {
    // Interleaved layout from previous flat mode: A1, B1, A2, A3
    const a1 = makeNode("g", "/a/1", { machineKey: "mach-a" });
    const b1 = makeNode("g", "/b/1", { machineKey: "mach-b" });
    const a2 = makeNode("g", "/a/2", { machineKey: "mach-a" });
    const a3 = makeNode("g", "/a/3", { machineKey: "mach-a" });
    const nodes = [a1, b1, a2, a3];

    const moved = computeWorktreeReorder({ nodes, activeKey: a3.key, overKey: a1.key, mode: "machineBlocks" });
    expect(moved?.map((n) => n.path)).toEqual(["/a/3", "/b/1", "/a/1", "/a/2"]);
  });

  it("moves an entire machine block (including hidden child worktrees) across another block without direction inversion", () => {
    // Interleaved rows where B's second hidden worktree sits before A's root:
    // Visible blocks (by first appearance): B (primary B1), A (primary A1).
    // Even if raw array indices of A1 and B1 are interleaved with hidden rows, block-level
    // arrayMove moves all of B after all of A.
    const b1 = makeNode("g", "/b/root", { machineKey: "mach-b" });
    const a1 = makeNode("g", "/a/root", { machineKey: "mach-a" });
    const b2 = makeNode("g", "/b/wt1", { machineKey: "mach-b" });
    const a2 = makeNode("g", "/a/wt1", { machineKey: "mach-a" });
    const nodes = [b1, a1, b2, a2];

    const moved = computeWorktreeReorder({ nodes, activeKey: b1.key, overKey: a1.key, mode: "machineBlocks" });
    expect(moved?.map((n) => n.path)).toEqual(["/a/root", "/a/wt1", "/b/root", "/b/wt1"]);
  });

  it("moves a block to the exact target slot across 3 machine blocks without jumping over a third block", () => {
    const a1 = makeNode("g", "/a/root", { machineKey: "mach-a" });
    const a2 = makeNode("g", "/a/wt1", { machineKey: "mach-a" });
    const b1 = makeNode("g", "/b/root", { machineKey: "mach-b" });
    const b2 = makeNode("g", "/b/wt1", { machineKey: "mach-b" });
    const c1 = makeNode("g", "/c/root", { machineKey: "mach-c" });
    const nodes = [a1, a2, b1, b2, c1];

    // Drag block A onto block B -> [B, A, C] (never jumps past C)
    const movedDown = computeWorktreeReorder({ nodes, activeKey: a1.key, overKey: b1.key, mode: "machineBlocks" });
    expect(movedDown?.map((n) => n.path)).toEqual(["/b/root", "/b/wt1", "/a/root", "/a/wt1", "/c/root"]);

    // Drag block C onto block B -> [A, C, B]
    const movedUp = computeWorktreeReorder({ nodes, activeKey: c1.key, overKey: b1.key, mode: "machineBlocks" });
    expect(movedUp?.map((n) => n.path)).toEqual(["/a/root", "/a/wt1", "/c/root", "/b/root", "/b/wt1"]);
  });

  it("blocks cross-machine moves when one block holds a pinned row and the other is active-only", () => {
    const a1 = makeNode("g", "/a/root", { machineKey: "mach-a", lifecycle: "active" });
    const a2 = makeNode("g", "/a/pinned", { machineKey: "mach-a", lifecycle: "pinned" });
    const b1 = makeNode("g", "/b/root", { machineKey: "mach-b", lifecycle: "active" });
    const c1 = makeNode("g", "/c/root", { machineKey: "mach-c", lifecycle: "pinned" });
    const nodes = [a1, a2, c1, b1];

    // Pinned block A <-> active block B blocked
    expect(computeWorktreeReorder({ nodes, activeKey: a1.key, overKey: b1.key, mode: "machineBlocks" })).toBeNull();
    expect(computeWorktreeReorder({ nodes, activeKey: b1.key, overKey: a1.key, mode: "machineBlocks" })).toBeNull();

    // Pinned block A <-> pinned block C allowed
    const allowed = computeWorktreeReorder({ nodes, activeKey: c1.key, overKey: a1.key, mode: "machineBlocks" });
    expect(allowed?.map((n) => n.path)).toEqual(["/c/root", "/a/root", "/a/pinned", "/b/root"]);
  });

  it("keeps hidden rows preserved when reordering visible rows during an active filter (flat mode)", () => {
    // Full group has [a, hidden, b]; user filters to [a, b] and drags b onto a.
    // computeWorktreeReorder operates on the full group list so hidden stays intact.
    const a = makeNode("g", "/a");
    const hidden = makeNode("g", "/hidden");
    const b = makeNode("g", "/b");
    const moved = computeWorktreeReorder({ nodes: [a, hidden, b], activeKey: b.key, overKey: a.key, mode: "flat" });
    expect(moved?.map((n) => n.path)).toEqual(["/b", "/a", "/hidden"]);
  });

  it("orders machineBlocks by visible rows so an earlier snoozed/settled row never makes block drags a no-op", () => {
    // Server order: [A_snoozed, B_root, A_root].
    // Visible blocks on screen: Block 0 = B (B_root), Block 1 = A (A_root).
    const aSnoozed = makeNode("g", "/a/snoozed", { machineKey: "mach-a", lifecycle: "snoozed" });
    const bRoot = makeNode("g", "/b/root", { machineKey: "mach-b", lifecycle: "active" });
    const aRoot = makeNode("g", "/a/root", { machineKey: "mach-a", lifecycle: "active" });
    const nodes = [aSnoozed, bRoot, aRoot];

    // Dragging A (block 1) onto B (block 0) moves all of A ahead of B.
    const moved = computeWorktreeReorder({ nodes, activeKey: aRoot.key, overKey: bRoot.key, mode: "machineBlocks" });
    expect(moved?.map((n) => n.path)).toEqual(["/a/snoozed", "/a/root", "/b/root"]);
    // Visible rows after move: [A_root, B_root] (actually swapped!).
    expect(moved?.filter((n) => n.lifecycle === "active").map((n) => n.path)).toEqual(["/a/root", "/b/root"]);
  });
});
