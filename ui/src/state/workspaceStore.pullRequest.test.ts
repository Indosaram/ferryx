import { describe, expect, it } from "vitest";
import type { LanePullRequestView } from "../lib/sidebarPersistence";
import { createLayoutState } from "./layout";
import { workspaceReducer, type WorkspaceState } from "./workspaceStore";

const key = "w:repo/review";
const pr: LanePullRequestView = {
  laneKey: "review", repo: "owner/repo", prNumber: 42, state: "open",
  url: "https://github.com/owner/repo/pull/42", title: "Review lane",
  headBranch: "lane/review", observedAt: "2026-11-15T00:00:00Z",
};
function initial(): WorkspaceState {
  return { worktrees: [], activeWorktreePath: null, sessions: {}, layout: createLayoutState([]) };
}

describe("server-owned PR observations in workspace state", () => {
  it("keeps the read model's PR and removes it when a later read has none", () => {
    const loaded = workspaceReducer(initial(), {
      type: "SET_LANE_LIFECYCLE_MODEL", rows: { [key]: "active" }, pinnedTabs: {}, order: { repo: [key] }, pullRequests: { [key]: pr },
    });
    expect(loaded.lanePullRequests?.[key]).toEqual(pr);
    const cleared = workspaceReducer(loaded, {
      type: "SET_LANE_LIFECYCLE_MODEL", rows: { [key]: "active" }, pinnedTabs: {}, order: { repo: [key] }, pullRequests: { [key]: null },
    });
    expect(cleared.lanePullRequests?.[key]).toBeNull();
  });

  // Deleting this loses ordering coverage across read/frame/write folds, including unversioned reads.
  it("retains newer row fields and order while accepting equal-revision frames", () => {
    const merged = { ...pr, state: "merged" as const };
    const loaded = workspaceReducer(initial(), {
      type: "SET_LANE_LIFECYCLE_MODEL", rows: { [key]: "pinned" }, pinnedTabs: { [key]: ["tab"] },
      order: { repo: [key] }, pullRequests: { [key]: merged }, revisions: { [key]: 2 },
    });
    for (const revisions of [{ [key]: 1 }, {} as Record<string, number>]) {
      const stale = workspaceReducer(loaded, {
        type: "SET_LANE_LIFECYCLE_MODEL", rows: { [key]: "active" }, pinnedTabs: {},
        order: { repo: [] }, pullRequests: { [key]: pr }, revisions,
      });
      expect(stale.laneLifecycle).toEqual(loaded.laneLifecycle);
      expect(stale.lanePinnedTabs).toEqual(loaded.lanePinnedTabs);
      expect(stale.lanePullRequests).toEqual(loaded.lanePullRequests);
      expect(stale.laneRevisions).toEqual(loaded.laneRevisions);
      expect(stale.laneOrder).toEqual(loaded.laneOrder);
    }
    const read = { type: "SET_LANE_LIFECYCLE_MODEL" as const, rows: { [key]: "active" as const }, pinnedTabs: {},
      order: { repo: [key] }, pullRequests: { [key]: pr }, revisions: { [key]: 2 } };
    expect(workspaceReducer(loaded, { ...read, frameRevisions: { [key]: 2 } }).lanePullRequests?.[key]).toEqual(merged);
    expect(workspaceReducer(loaded, read).lanePullRequests?.[key]).toEqual(pr);
  });

  it("uses the PR observation returned with a lifecycle write, including absence", () => {
    const merged = { ...pr, state: "merged" as const };
    const committed = workspaceReducer(initial(), {
      type: "COMMIT_LANE_LIFECYCLE", worktreeKey: key, state: "settled", revision: 2, pullRequest: merged,
    });
    expect(committed.lanePullRequests?.[key]).toEqual(merged);
    const cleared = workspaceReducer(committed, {
      type: "COMMIT_LANE_LIFECYCLE", worktreeKey: key, state: "active", revision: 3, pullRequest: null,
    });
    expect(cleared.lanePullRequests?.[key]).toBeNull();
  });

  it("preserves all app-global lane* and localWorktreeOrder fields across RESTORE_WORKSPACE switches", () => {
    const withLanes = workspaceReducer(initial(), {
      type: "SET_LANE_LIFECYCLE_MODEL",
      rows: { [key]: "pinned", "w:repo/arch": "archived" },
      pinnedTabs: { [key]: ["tab-1"] },
      order: { repo: [key] },
      pullRequests: { [key]: pr },
      revisions: { [key]: 3, "w:repo/arch": 2 },
      archivedRevisions: { "w:repo/arch": 2 },
      keyFormat: 2,
    });
    const withOutbox = workspaceReducer(
      workspaceReducer(withLanes, {
        type: "SET_WORKTREE_ORDER_OUTBOX",
        outbox: {
          repo: {
            writeId: "w-1", groupId: "repo", sectionId: "repo", rows: [],
            keys: [key], sortableIds: [], updatedAtMs: 1, status: "retrying",
          },
        },
      }),
      { type: "SET_LOCAL_WORKTREE_ORDER", order: { repo: ["/code/repo"] } },
    );

    const switched = workspaceReducer(withOutbox, {
      type: "RESTORE_WORKSPACE",
      state: {
        worktrees: [],
        activeWorktreePath: "/code/other",
        sessions: {},
        layout: createLayoutState([]),
      },
    });

    expect(switched.activeWorktreePath).toBe("/code/other");
    expect(switched.laneOrder).toEqual(withOutbox.laneOrder);
    expect(switched.laneLifecycle).toEqual(withOutbox.laneLifecycle);
    expect(switched.lanePinnedTabs).toEqual(withOutbox.lanePinnedTabs);
    expect(switched.lanePullRequests).toEqual(withOutbox.lanePullRequests);
    expect(switched.laneRevisions).toEqual(withOutbox.laneRevisions);
    expect(switched.laneArchivedRevisions).toEqual(withOutbox.laneArchivedRevisions);
    expect(switched.laneKeyFormat).toBe(2);
    expect(switched.laneOrderOutbox).toEqual(withOutbox.laneOrderOutbox);
    expect(switched.localWorktreeOrder).toEqual({ repo: ["/code/repo"] });
  });

  it("accepts a 3-row reorder even when 1 unmoved row kept an equal frameRevision", () => {
    const a = "w:repo/a";
    const b = "w:repo/b";
    const c = "w:repo/c";
    // Frame previously reported [a, b, c] all at revision 5.
    const seeded = workspaceReducer(initial(), {
      type: "SET_LANE_LIFECYCLE_MODEL",
      rows: { [a]: "active", [b]: "active", [c]: "active" },
      pinnedTabs: {},
      order: { repo: [a, b, c] },
      revisions: { [a]: 5, [b]: 5, [c]: 5 },
    });
    // User reorders b before a; c did not move so c stays at revision 5 while a & b advance to 6.
    // A subsequent read (with frameRevisions at 5 for all 3 rows) must adopt [b, a, c].
    const afterReorder = workspaceReducer(seeded, {
      type: "SET_LANE_LIFECYCLE_MODEL",
      rows: { [a]: "active", [b]: "active", [c]: "active" },
      pinnedTabs: {},
      order: { repo: [b, a, c] },
      revisions: { [a]: 6, [b]: 6, [c]: 5 },
      frameRevisions: { [a]: 5, [b]: 5, [c]: 5 },
    });
    expect(afterReorder.laneOrder?.repo).toEqual([b, a, c]);
    expect(afterReorder.laneRevisions).toEqual({ [a]: 6, [b]: 6, [c]: 5 });
  });

  it("tracks model.archived tombstones without freezing section order and blocks stale active resurrection", () => {
    const a = "w:repo/a";
    const b = "w:repo/b";
    const arch = "w:repo/arch";

    // Live sections have [a, b], while `arch` was archived at revision 4.
    const afterArchive = workspaceReducer(initial(), {
      type: "SET_LANE_LIFECYCLE_MODEL",
      rows: { [a]: "active", [b]: "active", [arch]: "archived" },
      pinnedTabs: {},
      order: { repo: [a, b] },
      revisions: { [a]: 1, [b]: 1, [arch]: 4 },
      archivedRevisions: { [arch]: 4 },
    });
    expect(afterArchive.laneLifecycle?.[arch]).toBe("archived");
    expect(afterArchive.laneArchivedRevisions?.[arch]).toBe(4);

    // A stale active read for `arch` at revision 3 cannot resurrect it or revert a newer reorder of [b, a].
    const staleResurrect = workspaceReducer(afterArchive, {
      type: "SET_LANE_LIFECYCLE_MODEL",
      rows: { [a]: "active", [b]: "active", [arch]: "active" },
      pinnedTabs: {},
      order: { repo: [a, b, arch] },
      revisions: { [a]: 1, [b]: 1, [arch]: 3 },
    });
    expect(staleResurrect.laneLifecycle?.[arch]).toBe("archived");
    expect(staleResurrect.laneOrder?.repo).toEqual([a, b]);

    // Meanwhile a reorder of [b, a] (where `arch` is still archived at rev 4) succeeds freely!
    const reordered = workspaceReducer(afterArchive, {
      type: "SET_LANE_LIFECYCLE_MODEL",
      rows: { [a]: "active", [b]: "active", [arch]: "archived" },
      pinnedTabs: {},
      order: { repo: [b, a] },
      revisions: { [a]: 2, [b]: 2, [arch]: 4 },
      archivedRevisions: { [arch]: 4 },
    });
    expect(reordered.laneOrder?.repo).toEqual([b, a]);

    // Reactivating `arch` at revision 5 clears the tombstone cleanly.
    const reactivated = workspaceReducer(reordered, {
      type: "COMMIT_LANE_LIFECYCLE",
      worktreeKey: arch,
      state: "active",
      revision: 5,
    });
    expect(reactivated.laneLifecycle?.[arch]).toBe("active");
    expect(reactivated.laneArchivedRevisions?.[arch]).toBeUndefined();
  });

  it("handles cross-section moves, newly inserted rows, and advances open 5s lanePending.previousRevision on order-only bumps", () => {
    const a = "w:repo/a";
    const b = "w:repo/b";
    const moved = "w:repo/moved";

    const seeded = workspaceReducer(initial(), {
      type: "SET_LANE_LIFECYCLE_MODEL",
      rows: { [a]: "active", [b]: "active" },
      pinnedTabs: { [a]: ["t1"] },
      order: { repo: [a, b], other: [moved] },
      revisions: { [a]: 2, [b]: 2, [moved]: 1 },
    });

    // Open a 5s undo window on `a` (previousRevision = 2, previous = "active").
    const withPending = workspaceReducer(seeded, {
      type: "BEGIN_LANE_LIFECYCLE",
      pending: {
        worktreeKey: a, workspaceId: "repo", path: "/code/a",
        action: "settle", previous: "active", previousRevision: 2, expiresAt: Date.now() + 5000,
      },
    });

    // User drags `moved` from `other` into `repo`, bumping `a`'s revision from 2 -> 3 (order-only,
    // state & pinnedTabs unchanged) and moving `moved` out of `other`.
    const afterDrag = workspaceReducer(withPending, {
      type: "SET_LANE_LIFECYCLE_MODEL",
      rows: { [a]: "active", [b]: "active", [moved]: "active" },
      pinnedTabs: { [a]: ["t1"] },
      order: { repo: [moved, a, b] },
      revisions: { [a]: 3, [b]: 2, [moved]: 2 },
    });

    expect(afterDrag.laneOrder?.repo).toEqual([moved, a, b]);
    expect(afterDrag.laneOrder?.other).toBeUndefined();
    // Open undo window's previousRevision advanced so committing after 5s won't hit 409!
    expect(afterDrag.lanePending?.[a]?.previousRevision).toBe(3);
  });

  it("does not deadlock section order when p: converges to w: on a complete reconcile snapshot", () => {
    const provA = "p:repo/code/a";
    const provB = "p:repo/code/b";
    const managedA = "w:repo/a";

    // Initial boot import returns provisional p: keys.
    const seeded = workspaceReducer(initial(), {
      type: "SET_LANE_LIFECYCLE_MODEL",
      rows: { [provA]: "active", [provB]: "active" },
      pinnedTabs: {},
      order: { repo: [provA, provB] },
      revisions: { [provA]: 1, [provB]: 1 },
      modelRevision: 2,
      completeSnapshot: true,
      hasArchivedList: true,
    });

    // reconcileIdentities converges p:repo/code/a -> w:repo/a (deleting provA).
    const converged = workspaceReducer(seeded, {
      type: "SET_LANE_LIFECYCLE_MODEL",
      rows: { [managedA]: "active", [provB]: "active" },
      pinnedTabs: {},
      order: { repo: [managedA, provB] },
      revisions: { [managedA]: 1, [provB]: 1 },
      modelRevision: 2,
      completeSnapshot: true,
      fromReconcile: true,
      hasArchivedList: true,
    });
    expect(converged.laneOrder?.repo).toEqual([managedA, provB]);
    expect(converged.laneRevisions?.[provA]).toBeUndefined();

    // Subsequent reorder succeeds instead of deadlocking on the deleted provA key.
    const reordered = workspaceReducer(converged, {
      type: "SET_LANE_LIFECYCLE_MODEL",
      rows: { [managedA]: "active", [provB]: "active" },
      pinnedTabs: {},
      order: { repo: [provB, managedA] },
      revisions: { [managedA]: 2, [provB]: 2 },
      modelRevision: 4,
      completeSnapshot: true,
      hasArchivedList: true,
    });
    expect(reordered.laneOrder?.repo).toEqual([provB, managedA]);
  });

  it("clears laneArchivedRevisions when the last archived row is reactivated via model and does not resurrect cleared flags in RESTORE_WORKSPACE", () => {
    const arch = "w:repo/arch";
    const withArchived = workspaceReducer(initial(), {
      type: "SET_LANE_LIFECYCLE_MODEL",
      rows: { [arch]: "archived" },
      pinnedTabs: {},
      order: {},
      revisions: {},
      archivedRevisions: { [arch]: 3 },
      modelRevision: 3,
      completeSnapshot: true,
      hasArchivedList: true,
    });
    expect(withArchived.laneArchivedRevisions).toEqual({ [arch]: 3 });

    // Reactivating via SET_LANE_LIFECYCLE_MODEL drops laneArchivedRevisions completely.
    const reactivated = workspaceReducer(withArchived, {
      type: "SET_LANE_LIFECYCLE_MODEL",
      rows: { [arch]: "active" },
      pinnedTabs: {},
      order: { repo: [arch] },
      revisions: { [arch]: 4 },
      modelRevision: 4,
      completeSnapshot: true,
      hasArchivedList: true,
    });
    expect(reactivated.laneArchivedRevisions).toBeUndefined();

    // Switching back to a parked snapshot carrying old unreachable/archived/owners flags must NOT resurrect them.
    const afterRestore = workspaceReducer(reactivated, {
      type: "RESTORE_WORKSPACE",
      state: {
        worktrees: [],
        activeWorktreePath: "/code/parked",
        sessions: {},
        layout: createLayoutState([]),
        laneHolderUnreachable: true,
        laneArchivedRevisions: { [arch]: 3 },
        laneOwners: { stale: { machineId: "old", workspaceId: "stale" } },
      },
    });
    expect(afterRestore.laneHolderUnreachable).toBeUndefined();
    expect(afterRestore.laneArchivedRevisions).toBeUndefined();
    expect(afterRestore.laneOwners).toBeUndefined();
  });

  it("only clears rejected outbox entries for sections actually accepted in SET_LANE_LIFECYCLE_MODEL", () => {
    const base = workspaceReducer(
      workspaceReducer(initial(), {
        type: "SET_LANE_LIFECYCLE_MODEL",
        rows: { "w:alpha/a": "active", "w:beta/b": "active" },
        pinnedTabs: {},
        order: { alpha: ["w:alpha/a"], beta: ["w:beta/b"] },
        revisions: { "w:alpha/a": 2, "w:beta/b": 2 },
      }),
      {
        type: "SET_WORKTREE_ORDER_OUTBOX",
        outbox: {
          alpha: {
            writeId: "w-rej", groupId: "alpha", sectionId: "alpha", rows: [],
            keys: ["w:alpha/a"], sortableIds: [], updatedAtMs: 1, status: "rejected", lastError: "bad",
          },
        },
      },
    );

    // Update only for `beta` (leaving `alpha` absent from action.order) must NOT clear alpha's rejected entry.
    const afterBetaOnly = workspaceReducer(base, {
      type: "SET_LANE_LIFECYCLE_MODEL",
      rows: { "w:alpha/a": "active", "w:beta/b": "active" },
      pinnedTabs: {},
      order: { beta: ["w:beta/b"] },
      revisions: { "w:alpha/a": 2, "w:beta/b": 3 },
      clearRejectedSections: true,
    });
    expect(afterBetaOnly.laneOrderOutbox?.alpha?.status).toBe("rejected");

    // Accepted update naming `alpha` clears alpha's rejected entry.
    const afterAlpha = workspaceReducer(afterBetaOnly, {
      type: "SET_LANE_LIFECYCLE_MODEL",
      rows: { "w:alpha/a": "active", "w:beta/b": "active" },
      pinnedTabs: {},
      order: { alpha: ["w:alpha/a"], beta: ["w:beta/b"] },
      revisions: { "w:alpha/a": 3, "w:beta/b": 3 },
      clearRejectedSections: true,
    });
    expect(afterAlpha.laneOrderOutbox?.alpha).toBeUndefined();
  });
});
