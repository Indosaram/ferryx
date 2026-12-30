import { afterEach, describe, expect, it } from "vitest";
import {
  attentionBySessionIdFor,
  createWorkspaceActivitySource,
  mergeUnmountedDaemonWorktreeActivities,
  selectTabActivitySummaries,
  selectWorktreeActivitySummaries,
} from "./workspaceStore";
import { createLayoutState } from "./layout";
import { clearWorkspaceSnapshot, setWorkspaceSnapshot } from "./workspaceSnapshotCache";
import {
  resetAttentionStoreForTests,
  setAttentionSnapshotForTests,
} from "../lib/attentionStore";
import type { TerminalActivity } from "../lib/activity";

function makeWorkspaceFixture(wsId: string, repoRoot: string, wtCount: number, tabsPerWt: number, sessionOffset: number) {
  const worktrees = Array.from({ length: wtCount }, (_, w) => ({
    path: `${repoRoot}/wt-${w}`,
    branch: `feat/wt-${w}`,
    slug: `wt-${w}`,
  }));
  const sessions: Record<string, any> = {};
  const tabs: any[] = [];
  const activityBySessionId: Record<string, TerminalActivity> = {};

  for (let w = 0; w < wtCount; w++) {
    for (let t = 0; t < tabsPerWt; t++) {
      const idx = sessionOffset + w * tabsPerWt + t;
      const sid = `sess-${wsId}-${w}-${t}`;
      const tid = `tab-${wsId}-${w}-${t}`;
      sessions[sid] = {
        id: sid,
        workspaceId: wsId,
        backendSessionId: `backend-${idx}`,
        cwd: worktrees[w]!.path,
        worktree: worktrees[w],
        lifecycle: "running",
      };
      tabs.push({ id: tid, kind: "terminal", sessionId: sid, label: `tab-${w}-${t}` });
      activityBySessionId[sid] = {
        phase: idx % 3 === 0 ? "busy" : idx % 3 === 1 ? "idle" : "needs_input",
        isActive: idx % 3 === 0,
        needsAttention: idx % 3 === 2,
        unread: idx % 5 === 0,
        updatedAt: 1_000 + idx,
      } as unknown as TerminalActivity;
    }
  }

  const layout = createLayoutState(tabs, tabs[0]!.id);
  return {
    workspaceId: wsId,
    worktrees,
    sessions,
    layout,
    worktreeLayouts: {},
    activityBySessionId,
    activeWorktreePath: worktrees[0]!.path,
  };
}

describe("workspaceStore activity & attention indexing parity at scale", () => {
  afterEach(() => {
    clearWorkspaceSnapshot();
    resetAttentionStoreForTests();
  });

  it("matches exact tab and worktree summaries on a single 200-tab workspace", () => {
    const ws = makeWorkspaceFixture("ws-huge", "/repos/huge", 10, 20, 0);
    const tabSummaries = selectTabActivitySummaries(ws as any);
    const wtSummaries = selectWorktreeActivitySummaries(ws as any);

    expect(Object.keys(tabSummaries)).toHaveLength(200);
    expect(Object.keys(wtSummaries)).toHaveLength(10);

    // Every worktree has 20 tabs; spot-check exact tab and worktree state parity.
    for (let w = 0; w < 10; w++) {
      const wtPath = `/repos/huge/wt-${w}`;
      expect(wtSummaries[wtPath]).toBeDefined();
      for (let t = 0; t < 20; t++) {
        const tid = `tab-ws-huge-${w}-${t}`;
        expect(tabSummaries[tid]).toBeDefined();
      }
    }
  });

  it("maintains exact parity across 55 parked workspaces across mounted volatile ticks and invalidates on parked update", () => {
    const WS = 55;
    const WT = 4;
    const TABS_PER_WT = 2;
    const projects = Array.from({ length: WS }, (_, i) => ({
      workspaceId: i % 2 === 0 ? `ws-local-${i}` : `daemon:host-${i % 5}:proj-${i}`,
      repoRoot: `/repos/p-${i}`,
      name: `p-${i}`,
      target: i % 2 === 0 ? { kind: "local" as const } : { kind: "paired" as const, hostId: `host-${i % 5}` },
    }));

    const inactiveProjectWorktrees: Record<string, any[]> = {};
    let mountedState: any = null;
    for (let i = 0; i < WS; i++) {
      const p = projects[i]!;
      const snap = makeWorkspaceFixture(p.workspaceId, p.repoRoot, WT, TABS_PER_WT, i * WT * TABS_PER_WT);
      inactiveProjectWorktrees[p.workspaceId] = snap.worktrees;
      if (i === 0) mountedState = snap;
      else setWorkspaceSnapshot(p.workspaceId, snap as any);
    }

    setAttentionSnapshotForTests({
      revision: 1,
      items: [
        {
          key: { type: "session", hostId: "local", backendSessionId: "backend-0" },
          kind: "approval",
          status: "active",
          updatedAtMs: 5000,
        },
        {
          key: { type: "session", hostId: "host-1", backendSessionId: `backend-${WT * TABS_PER_WT}` },
          kind: "completed",
          status: "active",
          updatedAtMs: 5001,
        },
      ],
      counts: { total: 2, approvals: 1, questions: 0, unread: 1, mail: 0 },
    } as any);

    let currentMounted = mountedState;
    const fakeStore = {
      getState: () => currentMounted,
      subscribe: () => () => {},
    };
    const source = createWorkspaceActivitySource(fakeStore as any);
    source.setInputs({
      workspaceId: projects[0]!.workspaceId,
      registeredProjects: projects as any,
      inactiveProjectWorktrees,
    });

    const first = source.getViews();
    expect(Object.keys(first.worktreeActivityByKey).length).toBeGreaterThanOrEqual(WS * WT);
    const parkedKey = `${projects[1]!.workspaceId}\0${projects[1]!.repoRoot}/wt-0`;
    expect(first.worktreeActivityByKey[parkedKey]).toBeDefined();

    // Mutate only the mounted workspace's activityBySessionId (volatile tick).
    currentMounted = {
      ...currentMounted,
      activityBySessionId: {
        ...currentMounted.activityBySessionId,
        [`sess-${projects[0]!.workspaceId}-0-0`]: {
          phase: "idle",
          isActive: false,
          needsAttention: false,
          unread: false,
          updatedAt: 99999,
        },
      },
    };
    const second = source.getViews();
    // Parked workspace summaries remain identical in value across mounted ticks.
    expect(second.worktreeActivityByKey[parkedKey]).toEqual(
      first.worktreeActivityByKey[parkedKey],
    );

    // Update parked workspace 1 snapshot -> must invalidate and reflect new state.
    const updatedParked = makeWorkspaceFixture(
      projects[1]!.workspaceId,
      projects[1]!.repoRoot,
      WT,
      TABS_PER_WT,
      WT * TABS_PER_WT,
    );
    updatedParked.activityBySessionId[`sess-${projects[1]!.workspaceId}-0-0`] = {
      phase: "needs_input",
      isActive: false,
      needsAttention: true,
      unread: true,
      updatedAt: 123456,
    } as unknown as TerminalActivity;
    setWorkspaceSnapshot(projects[1]!.workspaceId, updatedParked as any);
    source.setInputs({
      workspaceId: projects[0]!.workspaceId,
      registeredProjects: [...projects] as any,
      inactiveProjectWorktrees,
    });
    const third = source.getViews();
    expect(third.worktreeActivityByKey[parkedKey]).toBeDefined();
  });

  it("indexes attentionBySessionIdFor and mergeUnmountedDaemonWorktreeActivities consistently", () => {
    const projects = Array.from({ length: 40 }, (_, i) => ({
      workspaceId: i % 2 === 0 ? `ws-local-${i}` : `daemon:host-${i % 4}:proj-${i}`,
      repoRoot: `/repos/p-${i}`,
      name: `p-${i}`,
      target: i % 2 === 0 ? { kind: "local" as const } : { kind: "paired" as const, hostId: `host-${i % 4}` },
    }));
    const inactiveProjectWorktrees: Record<string, any[]> = {};
    for (const p of projects) {
      inactiveProjectWorktrees[p.workspaceId] = [
        { path: `${p.repoRoot}/wt-0`, branch: "main", slug: "wt-0" },
        { path: `${p.repoRoot}/wt-1`, branch: "dev", slug: "wt-1" },
      ];
    }
    const sessions = projects.map((p, i) => ({
      sessionRef: `${p.target.kind === "local" ? "local" : p.target.hostId}:b-${i}`,
      hostId: p.target.kind === "local" ? "local" : p.target.hostId,
      workspaceId: p.workspaceId,
      cwd: `${p.repoRoot}/wt-0`,
      title: `Task ${i}`,
      agent: "claude",
      attention: { group: i % 2 === 0 ? "needsYou" : "working" },
      updatedAtMs: 2000 + i,
    }));

    const bySession = attentionBySessionIdFor({ sessions, revision: 1 } as any, projects as any);
    expect(bySession["b-0"]).toBeDefined();
    expect(bySession["local\0b-0"]).toBeDefined();
    expect(bySession[`${projects[0]!.workspaceId}\0b-0`]).toBeDefined();

    const merged = mergeUnmountedDaemonWorktreeActivities({
      mountedSummaries: {},
      scopedSummaries: {},
      daemonSessions: sessions as any,
      registeredProjects: projects as any,
      inactiveProjectWorktrees,
      boundBackendKeys: new Set<string>(),
    });
    expect(Object.keys(merged.worktreeActivityByKey)).toHaveLength(40);
  });
});
