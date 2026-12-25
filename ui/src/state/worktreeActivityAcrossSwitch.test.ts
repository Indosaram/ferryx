import { describe, expect, it } from "vitest";

import { resolveActivityIndicator, summarizeActivities } from "../lib/activity";
import { attentionBySessionIdOf } from "../lib/supervisorPanel/sessionAttention";
import type { FleetSession } from "../lib/supervisorPanel/contract";
import type { RegisteredProject, Worktree } from "../lib/types";
import { worktreeActivityKey } from "../components/sidebar/sidebarModel";
import { worktreeRowSlot } from "../components/sidebar/sidebarSlots";
import {
  selectTabActivitySummaries,
  selectWorktreeActivitySummaries,
  selectWorktreeActivitySummariesAcrossWorkspaces,
  selectScopedWorktreeActivitySummaries,
  selectScopedWorktreeActivitySummariesAcrossWorkspaces,
  mergeUnmountedDaemonWorktreeActivities,
  workspaceReducer,
  type WorkspaceState,
} from "./workspaceStore";
import { clearWorkspaceSnapshot, setWorkspaceSnapshot } from "./workspaceSnapshotCache";

const alpha: Worktree = {
  path: "/repo/alpha",
  head: "aaa",
  branch: "refs/heads/orca/ws/alpha",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

const beta: Worktree = {
  path: "/repo/beta",
  head: "bbb",
  branch: "refs/heads/orca/ws/beta",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

function stateWithAgentInAlpha(): WorkspaceState {
  return {
    worktrees: [alpha, beta],
    activeWorktreePath: alpha.path,
    sessions: {
      "session-alpha": {
        id: "session-alpha",
        cwd: alpha.path,
        worktreePath: alpha.path,
        workspaceId: "default",
        worktree: { wsId: "ws", slug: "alpha" },
        backendSessionId: "backend-alpha",
        lifecycle: "running",
      },
    },
    layout: {
      tabs: [{ id: "tab-alpha", label: "alpha", sessionId: "session-alpha" }],
      activeTabId: "tab-alpha",
      layoutsByTabId: {
        "tab-alpha": {
          root: { type: "leaf", leafId: "leaf-alpha" },
          activeLeafId: "leaf-alpha",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-alpha": "session-alpha" },
        },
      },
    },
    worktreeLayouts: {},
    unreadTabIds: {},
    unreadWorktreePaths: {},
    activityBySessionId: {},
  } as unknown as WorkspaceState;
}

describe("worktree activity survives a worktree switch", () => {
  it("joins trailing slashes without merging distinct POSIX case", () => {
    const base = stateWithAgentInAlpha();
    const state: WorkspaceState = {
      ...base,
      worktrees: [{ ...alpha, path: "/repo/A" }, { ...beta, path: "/repo/a/" }],
      sessions: { "session-alpha": { ...base.sessions["session-alpha"], worktreePath: "/repo/A/" } },
      activityBySessionId: { "session-alpha": { state: "working", title: "", isAgent: true } },
    };
    const summary = selectWorktreeActivitySummaries(state);
    expect(summary["/repo/A"].workingCount).toBe(1);
    expect(summary["/repo/a/"].workingCount).toBe(0);
  });

  it("joins Windows drive casing and separator variants", () => {
    const base = stateWithAgentInAlpha();
    const state: WorkspaceState = {
      ...base, worktrees: [{ ...alpha, path: "C:/Repo/Alpha/" }],
      sessions: { "session-alpha": { ...base.sessions["session-alpha"], worktreePath: "c:\\repo\\alpha" } },
      activityBySessionId: { "session-alpha": { state: "working", title: "", isAgent: true } },
    };
    expect(selectWorktreeActivitySummaries(state)["C:/Repo/Alpha/"].workingCount).toBe(1);
  });

  it("isolates identical paths and backend ids across local, SSH and paired workspaces", () => {
    const base = stateWithAgentInAlpha();
    const entries = {
      "local\0backend-alpha": { group: "working" as const },
      "ssh:host-a\0backend-alpha": { group: "unread" as const },
      "daemon:host-b\0backend-alpha": { group: "needsYou" as const },
    };
    const local = selectScopedWorktreeActivitySummaries({ ...base, workspaceId: "project-a" }, entries);
    const ssh = selectScopedWorktreeActivitySummaries({ ...base, workspaceId: "ssh:host-a" }, entries);
    const paired = selectScopedWorktreeActivitySummaries({ ...base, workspaceId: "daemon:host-b" }, entries);
    expect(local[worktreeActivityKey("project-a", alpha.path)]).toMatchObject({ workingCount: 1, doneCount: 0, waitingCount: 0 });
    expect(ssh[worktreeActivityKey("ssh:host-a", alpha.path)]).toMatchObject({ workingCount: 0, doneCount: 1, waitingCount: 0 });
    expect(paired[worktreeActivityKey("daemon:host-b", alpha.path)]).toMatchObject({ workingCount: 0, doneCount: 0, waitingCount: 1 });
  });

  it("keeps the working spinner on the row of a worktree the user switched away from", () => {
    let state = stateWithAgentInAlpha();
    state = workspaceReducer(state, {
      type: "SESSION_SCREEN_ACTIVITY",
      tabId: "tab-alpha",
      sessionId: "session-alpha",
      state: "working",
      ruleId: "spinner_working",
      manifestId: "omo",
    });

    expect(resolveActivityIndicator(selectTabActivitySummaries(state)["tab-alpha"])).toBe("working");
    expect(resolveActivityIndicator(selectWorktreeActivitySummaries(state)[alpha.path])).toBe("working");

    state = workspaceReducer(state, { type: "SELECT_WORKTREE", path: beta.path });

    expect(resolveActivityIndicator(selectWorktreeActivitySummaries(state)[alpha.path])).toBe("working");
  });

  it("exposes a working agent from a project the user switched away from", () => {
    clearWorkspaceSnapshot();

    let parked = stateWithAgentInAlpha();
    parked = { ...parked, workspaceId: "project-a" } as WorkspaceState;
    parked = workspaceReducer(parked, {
      type: "SESSION_SCREEN_ACTIVITY",
      tabId: "tab-alpha",
      sessionId: "session-alpha",
      state: "working",
      ruleId: "spinner_working",
      manifestId: "omo",
    });
    setWorkspaceSnapshot("project-a", parked);

    const summaries = selectWorktreeActivitySummariesAcrossWorkspaces("project-b");
    expect(resolveActivityIndicator(summaries[alpha.path])).toBe("working");
  });

  it("lets a parked workspace advance so its row does not spin forever", () => {
    clearWorkspaceSnapshot();

    let parked = stateWithAgentInAlpha();
    parked = { ...parked, workspaceId: "project-a" } as WorkspaceState;
    parked = workspaceReducer(parked, {
      type: "SESSION_SCREEN_ACTIVITY",
      tabId: "tab-alpha",
      sessionId: "session-alpha",
      state: "working",
      ruleId: "spinner_working",
      manifestId: "omo",
    });
    setWorkspaceSnapshot("project-a", parked);
    expect(
      resolveActivityIndicator(selectWorktreeActivitySummariesAcrossWorkspaces("project-b")[alpha.path]),
    ).toBe("working");

    const finished = workspaceReducer(parked, {
      type: "SESSION_SCREEN_ACTIVITY",
      tabId: "tab-alpha",
      sessionId: "session-alpha",
      state: "idle",
      ruleId: "prompt_idle",
      manifestId: "omo",
    });
    setWorkspaceSnapshot("project-a", finished);

    // tab-alpha is that workspace's active tab, so the completion is acknowledged on arrival and
    // the row goes quiet rather than spinning forever.
    expect(
      resolveActivityIndicator(selectWorktreeActivitySummariesAcrossWorkspaces("project-b")[alpha.path]),
    ).toBeNull();
  });

  it("prefers the live state over a stale snapshot of the same workspace", () => {
    clearWorkspaceSnapshot();

    let stale = stateWithAgentInAlpha();
    stale = { ...stale, workspaceId: "project-a" } as WorkspaceState;
    stale = workspaceReducer(stale, {
      type: "SESSION_SCREEN_ACTIVITY",
      tabId: "tab-alpha",
      sessionId: "session-alpha",
      state: "working",
      ruleId: "spinner_working",
      manifestId: "omo",
    });
    setWorkspaceSnapshot("project-a", stale);

    const summaries = selectWorktreeActivitySummariesAcrossWorkspaces("project-a");
    expect(summaries[alpha.path]).toBeUndefined();
  });
});

function daemonSession(overrides: Partial<FleetSession> = {}): FleetSession {
  return {
    sessionRef: "local:backend-cli", hostId: "local", hostLabel: "Local", title: "CLI agent",
    cwd: `${alpha.path}/`, agent: "omo", state: "working", stateSource: "daemon",
    stateSinceMs: 1, screenChangedAtMs: 1, pendingPrompt: null, lastAssistantLine: null,
    updatedAtMs: 1, stale: false, workspaceId: "unopened", ...overrides,
  };
}

describe("tab-bound paired sessions", () => {
  it.each(["mounted", "parked"] as const)("draws a stale %s paired tab as stale and live again on a fresh frame", (where) => {
    const owner = "daemon:paired-project";
    const state = { ...stateWithAgentInAlpha(), workspaceId: owner };
    const working = { axes: { demand: "none", activity: "working", completion: "none", read: "read", ownership: "owner" } as const, group: "working" as const };
    const slot = (stale: boolean) => {
      const attention = attentionBySessionIdOf([daemonSession({
        hostId: "host-a", sessionRef: "host-a:backend-alpha", stale, attention: working,
      })]);
      const summaries = where === "mounted"
        ? selectScopedWorktreeActivitySummaries(state, attention, owner)
        : selectScopedWorktreeActivitySummariesAcrossWorkspaces("other", attention);
      // Other tests may leave parked snapshots behind: read only this workspace's rows.
      const own = Object.entries(summaries).find(([key]) => key.startsWith(`${owner}\0`))?.[1];
      return worktreeRowSlot({ activitySummary: own, unread: false, agentState: undefined });
    };
    if (where === "parked") setWorkspaceSnapshot(owner, state);
    try {
      expect(slot(true)).toBe("stale");
      expect(slot(false)).toBe("working");
    } finally {
      if (where === "parked") clearWorkspaceSnapshot(owner);
    }
  });
});

describe("unmounted daemon worktree projection", () => {
  const local: RegisteredProject = { workspaceId: "unopened", repoRoot: "/repo", target: { kind: "local" } };
  const paired: RegisteredProject = {
    workspaceId: "daemon:paired-project", remoteWorkspaceId: "remote-project", repoRoot: "/repo",
    target: { kind: "pairedDaemon", hostId: "host-a" },
  };
  const input = {
    mountedSummaries: {}, scopedSummaries: {}, registeredProjects: [local, paired],
    inactiveProjectWorktrees: { unopened: [alpha], [paired.workspaceId]: [alpha] }, boundBackendKeys: new Set<string>(),
  };

  it("lights up an unopened project's worktree row for a working CLI session", () => {
    const result = mergeUnmountedDaemonWorktreeActivities({ ...input, daemonSessions: [daemonSession()] });
    expect(resolveActivityIndicator(result.worktreeActivity[alpha.path])).toBe("working");
    expect(result.worktreeActivityByKey[worktreeActivityKey("unopened", alpha.path)].workingCount).toBe(1);
  });

  it("projects paired sessions only into their host's owning workspace", () => {
    const session = daemonSession({ hostId: "host-a", sessionRef: "host-a:backend-cli", workspaceId: "remote-project" });
    const result = mergeUnmountedDaemonWorktreeActivities({ ...input, daemonSessions: [session] });
    expect(result.worktreeActivityByKey[worktreeActivityKey(paired.workspaceId, alpha.path)].workingCount).toBe(1);
    expect(result.worktreeActivityByKey[worktreeActivityKey("unopened", alpha.path)]).toBeUndefined();
  });

  it("combines unbound sessions without double-counting mounted or parked backend bindings", () => {
    const summary = summarizeActivities([{ state: "working", title: "", isAgent: true }]);
    const key = worktreeActivityKey("unopened", alpha.path);
    const session = daemonSession();
    const result = mergeUnmountedDaemonWorktreeActivities({ ...input,
      mountedSummaries: { [alpha.path]: summary }, scopedSummaries: { [key]: summary },
      boundBackendKeys: new Set(["local\0already-bound", "host-a\0backend-cli"]),
      daemonSessions: [session, session, daemonSession({ sessionRef: "local:already-bound" })],
    });
    expect(result.worktreeActivity[alpha.path].workingCount).toBe(2);
    expect(result.worktreeActivityByKey[key].workingCount).toBe(2);
  });

  it("draws an unreachable paired session as stale and live again on its next fresh frame", () => {
    const key = worktreeActivityKey(paired.workspaceId, alpha.path);
    const pairedSession = daemonSession({
      hostId: "host-a", sessionRef: "host-a:backend-cli", workspaceId: "remote-project", leaseExpiresAtMs: 0,
    });
    const slot = (session: FleetSession) => worktreeRowSlot({
      activitySummary: mergeUnmountedDaemonWorktreeActivities({ ...input, daemonSessions: [session] }).worktreeActivityByKey[key],
      unread: false, agentState: undefined,
    });

    const stale = mergeUnmountedDaemonWorktreeActivities({ ...input, daemonSessions: [{ ...pairedSession, stale: true }] });
    expect(stale.worktreeActivityByKey[key]).toMatchObject({ hasStale: true, workingCount: 0, hasUnread: false });
    expect(slot({ ...pairedSession, stale: true })).toBe("stale");
    // A question on an unreachable host is drawn stale too, never as needing input.
    const asking: FleetSession = {
      ...pairedSession, stale: true, state: "blocked",
      attention: { axes: { demand: "question", activity: "stopped", completion: "none", read: "unread", ownership: "owner" }, group: "needsYou" },
      pendingPrompt: { promptId: "p1", kind: "question", question: "Proceed?", command: null, options: [], screenRevision: null },
    };
    expect(mergeUnmountedDaemonWorktreeActivities({ ...input, daemonSessions: [asking] }).worktreeActivityByKey[key])
      .toMatchObject({ hasStale: true, waitingCount: 0, workingCount: 0, hasUnread: false });
    expect(slot(asking)).toBe("stale");
    // An expired lease on a paired host is not evidence: the flag alone decides.
    expect(slot(pairedSession)).toBe("working");
    // Fresh work elsewhere on the row outranks the stale claim.
    const live = summarizeActivities([{ state: "working", title: "", isAgent: true }]);
    const mixed = mergeUnmountedDaemonWorktreeActivities({ ...input, scopedSummaries: { [key]: live },
      daemonSessions: [{ ...pairedSession, stale: true }] });
    expect(worktreeRowSlot({ activitySummary: mixed.worktreeActivityByKey[key], unread: false, agentState: undefined })).toBe("working");
    // Local sessions keep the lease rule and ignore the flag.
    expect(mergeUnmountedDaemonWorktreeActivities({ ...input,
      daemonSessions: [daemonSession({ leaseExpiresAtMs: 0, stale: true })] }).worktreeActivity).toEqual({});
    expect(resolveActivityIndicator(mergeUnmountedDaemonWorktreeActivities({ ...input,
      daemonSessions: [daemonSession({ stale: true })] }).worktreeActivity[alpha.path])).toBe("working");
  });

  it("does not project stale leases or match a differently cased POSIX worktree", () => {
    const result = mergeUnmountedDaemonWorktreeActivities({ ...input, daemonSessions: [
      daemonSession({ leaseExpiresAtMs: 0 }),
      daemonSession({ sessionRef: "local:other", cwd: "/repo/Alpha" }),
      daemonSession({ hostId: "unknown-host", sessionRef: "unknown-host:backend-cli" }),
    ] });
    expect(result.worktreeActivity).toEqual({});
    expect(result.worktreeActivityByKey).toEqual({});
  });
});
