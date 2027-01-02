import {
  buildRemoteSidebarLiveSignals,
  sidebarAttentionByMachine,
  type SidebarLiveDeps,
  type SidebarModel,
} from "./remoteSidebarLive";

function createFakeDeps(): SidebarLiveDeps {
  return {
    isPathWithinWorktree: (candidate, wt) =>
      candidate === wt || candidate.startsWith(`${wt}/`),
    entryMatchesWorktreeScope: (entry, workspaceId, _slug, scope) => {
      if (scope && "worktreePath" in scope) {
        return entry.sessionId.startsWith(`${workspaceId}:${scope.worktreePath}`);
      }
      return entry.sessionId.startsWith(`${workspaceId}:`);
    },
    summarizeActivities: (activities) => ({ count: activities.length }),
    attentionBySessionIdOf: (sessions) =>
      Object.fromEntries(sessions.map((s) => [s.sessionId, { kind: "needs_input" }])),
    worktreeActivityKey: (wsId, path) => `${wsId}::${path}`,
    supervisorTypingIn: (_snapshot, now, path) => path === "/repo" && now < 5_000,
  };
}

describe("remoteSidebarLive", () => {
  test("phone selection overrides desktop model.signals and picks most specific nested worktree", () => {
    const deps = createFakeDeps();
    const model: SidebarModel = {
      projects: [
        {
          repoRoot: "/repo",
          worktrees: [
            { workspaceId: "ws1", worktreeSlug: null, path: "/repo" },
            { workspaceId: "ws1", worktreeSlug: null, path: "/repo/nested" },
            { workspaceId: "ws1", worktreeSlug: null, path: "/repo" },
          ],
        },
      ],
      signals: {
        activeWorkspaceId: "desktop-ws",
        activePath: "/desktop/other",
      },
    };

    const result = buildRemoteSidebarLiveSignals({
      model,
      selection: {
        workspaceId: "ws1",
        worktreeSlug: null,
        worktreePath: "/repo/nested/subfile",
      },
      inventory: null,
      deps,
    });

    expect(result.activeWorkspaceId).toBe("ws1");
    expect(result.activePath).toBe("/repo/nested");
  });

  test("rebuilds paired daemon worktree activity into both path and key maps when keyed entry missing", () => {
    const deps = createFakeDeps();
    const model: SidebarModel = {
      projects: [
        {
          repoRoot: "/repo",
          worktrees: [{ workspaceId: "daemon:host1", worktreeSlug: "feat", path: "/repo/feat" }],
        },
      ],
      signals: {
        activityByWorktreePath: { "/repo/feat": { count: 99 } },
        activityByWorktreeKey: {},
      },
    };

    const result = buildRemoteSidebarLiveSignals({
      model,
      selection: null,
      inventory: {
        entries: [
          {
            sessionId: "daemon:host1:s1",
            title: "Agent",
            activityState: "running",
            agentType: "claude",
          },
          {
            sessionId: "daemon:host1:s2",
            title: "Idle",
            activityState: null,
            agentType: null,
          },
        ],
      },
      deps,
    });

    expect(result.activityByWorktreeKey?.["daemon:host1::/repo/feat"]).toEqual({ count: 1 });
    expect(result.activityByWorktreePath?.["/repo/feat"]).toEqual({ count: 1 });
  });

  test("sidebarAttentionByMachine returns undefined without pinned host/sessions and maps all machines", () => {
    const deps = createFakeDeps();
    expect(sidebarAttentionByMachine(null, [], ["m2"], deps)).toBeUndefined();
    expect(sidebarAttentionByMachine("m1", null, ["m2"], deps)).toBeUndefined();

    const mapped = sidebarAttentionByMachine("m1", [{ sessionId: "s1" }], ["m2", "m3"], deps);
    expect(mapped?.m1).toEqual({ s1: { kind: "needs_input" } });
    expect(mapped?.m2).toBe(mapped?.m1);
    expect(mapped?.m3).toBe(mapped?.m1);
  });

  test("exposes isSupervisorTyping bound to injected supervisor.now", () => {
    const deps = createFakeDeps();
    const signals = buildRemoteSidebarLiveSignals({
      model: { projects: [] },
      selection: null,
      inventory: null,
      supervisor: { snapshot: {}, now: 4_000 },
      deps,
    });

    expect(signals.isSupervisorTyping?.("/repo")).toBe(true);
    expect(signals.isSupervisorTyping?.("/other")).toBe(false);
  });
});
