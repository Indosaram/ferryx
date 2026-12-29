import { describe, expect, it } from "vitest";

import type { SidebarModel, SidebarWorktreeNode } from "../../components/sidebar/sidebarModel";
import { checkoutBadges } from "./checkoutBadges";

const node = (patch: Partial<SidebarWorktreeNode>): SidebarWorktreeNode => ({
  key: "k",
  workspaceId: "ws",
  path: "/repo",
  worktreeSlug: null,
  lifecycleKey: "l",
  lifecycle: null,
  pinnedTabs: [],
  label: "main",
  hostLabel: null,
  stale: false,
  listingFailure: null,
  ...patch,
});

const model = (...worktrees: SidebarWorktreeNode[]) => ({ projects: [{ worktrees }] }) as unknown as SidebarModel;

describe("checkoutBadges", () => {
  it("reads the branch and pull request of the open worktree only", () => {
    const rows = model(
      node({ root: true, branch: "main" }),
      node({ worktreeSlug: "fix", branch: "ferryx/ws/fix", pullRequest: { laneKey: "l", repo: "o/r", prNumber: 7, url: "https://example.com/7", state: "open", title: "Fix", headBranch: "ferryx/ws/fix", observedAt: "2026-12-29T00:00:00Z" } }),
    );
    expect(checkoutBadges(rows, { workspaceId: "ws", worktreeSlug: "fix" })).toEqual({
      headerBranch: "ferryx/ws/fix",
      headerPr: { number: 7, label: "#7", url: "https://example.com/7", state: "open" },
    });
    expect(checkoutBadges(rows, { workspaceId: "ws", worktreeSlug: null })).toEqual({ headerBranch: "main", headerPr: null });
  });

  it("shows nothing when two rows claim the open checkout", () => {
    const rows = model(node({ root: true, branch: "a" }), node({ root: true, branch: "b" }));
    expect(checkoutBadges(rows, { workspaceId: "ws", worktreeSlug: null })).toEqual({ headerBranch: null, headerPr: null });
  });
});
