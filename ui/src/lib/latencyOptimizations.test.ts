import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { focusedTerminalOf, sameFocusedTerminalPayload } from "../App";
import { applyLaneOrder } from "../components/sidebar/sidebarModel";
import type { TunnelResponse } from "../remote/attachTunnel";
import { loadRemoteSidebar } from "../remote/remoteSidebarSource";
import type { SupervisorHttpResponse } from "../remote/remoteSupervisor";
import { fetchWorkspaceProjects } from "../remote/useAccountWorktrees";
import { createLayoutState } from "../state/layout";
import type { WorkspaceActivityViews, WorkspaceState } from "../state/workspaceStore";
import { getSessionStatusSnapshot } from "./sessionStatusStore";
import {
  actingSessionIds,
  EMPTY_SNAPSHOT,
  setSupervisorSnapshotForTest,
  shouldRefreshSupervisorClock,
  SUPERVISOR_ACTING_MS,
  useSupervisor,
  type SupervisorSnapshot,
} from "./supervisor";
import type { FocusedTerminalPayload } from "./tauri";
import type { Worktree } from "./types";
import { laneLifecycleKey } from "./sidebarPersistence";

function payload(): FocusedTerminalPayload {
  const tabs: NonNullable<FocusedTerminalPayload["tabs"]> = [{
    id: "tab", label: "shell", activityState: "done", agentType: "claude",
    worktreeSlug: "feature", worktreeLabel: "Feature", sessionId: "backend", running: false,
    providerSession: { key: "session_id", id: "provider", transcriptPath: "/history", launcher: "mhc" },
  }];
  return {
    workspaceId: "project", worktreeSlug: "feature", worktreeLabel: "Feature",
    backendSessionId: "backend", activeTabId: "tab", tabId: "tab", tabs, terminalTabs: tabs,
    attentionInventory: [{ workspaceId: "project", worktreeSlug: "feature", worktreeLabel: "Feature", state: "done" }],
    sessionAttention: [{ backendSessionId: "backend", workspaceId: "project", worktreeSlug: "feature", state: "done", agentType: "claude" }],
  };
}

describe("sameFocusedTerminalPayload", () => {
  it("accepts separately allocated equivalent nested payloads", () => {
    const left = payload();
    const right = payload();
    const equal = sameFocusedTerminalPayload(left, right);
    expect(equal).toBe(true);
  });

  it.each([
    { workspaceId: "other" }, { worktreeSlug: null }, { worktreeLabel: null },
    { backendSessionId: null }, { activeTabId: null }, { tabId: null },
    { tabs: [] }, { terminalTabs: [] }, { attentionInventory: [] }, { sessionAttention: [] },
  ] satisfies Partial<FocusedTerminalPayload>[])("detects changed payload fields: %j", (change) => {
    const left = payload();
    const right = { ...payload(), ...change };
    const equal = sameFocusedTerminalPayload(left, right);
    expect(equal).toBe(false);
  });

  it.each([
    { id: "other" }, { label: "other" }, { activityState: "working" }, { agentType: "codex" },
    { worktreeSlug: "other" }, { worktreeLabel: "other" }, { sessionId: "other" }, { running: true },
    { providerSession: { key: "conversation_id", id: "provider", transcriptPath: "/history", launcher: "mhc" } },
    { providerSession: { key: "session_id", id: "other", transcriptPath: "/history", launcher: "mhc" } },
    { providerSession: { key: "session_id", id: "provider", transcriptPath: "/other", launcher: "mhc" } },
    { providerSession: { key: "session_id", id: "provider", transcriptPath: "/history" } },
  ] satisfies Partial<NonNullable<FocusedTerminalPayload["tabs"]>[number]>[])("detects changed terminal pane fields: %j", (change) => {
    const left = payload();
    const right = payload();
    right.terminalTabs = (right.terminalTabs ?? []).map((tab) => ({ ...tab, ...change }));
    const equal = sameFocusedTerminalPayload(left, right);
    expect(equal).toBe(false);
  });

  it("detects changed inventory inside equal-length arrays", () => {
    const left = payload();
    const right = payload();
    right.attentionInventory = (right.attentionInventory ?? []).map((entry) => ({ ...entry, state: "waiting" }));
    const equal = sameFocusedTerminalPayload(left, right);
    expect(equal).toBe(false);
  });

  it("detects changed backend session attention", () => {
    const left = payload();
    const right = payload();
    right.sessionAttention = (right.sessionAttention ?? []).map((entry) => ({ ...entry, backendSessionId: "other" }));
    const equal = sameFocusedTerminalPayload(left, right);
    expect(equal).toBe(false);
  });

  it.each([
    [null, null, true], [null, payload(), false], [payload(), null, false],
    [{ workspaceId: "project" }, { workspaceId: "project", tabs: [] }, false],
  ] satisfies [FocusedTerminalPayload | null, FocusedTerminalPayload | null, boolean][])("compares null and optional arrays", (left, right, expected) => {
    const equal = sameFocusedTerminalPayload(left, right);
    expect(equal).toBe(expected);
  });
});

const row = (path: string): Worktree => ({ path, head: "abc", branch: null, bare: false, detached: false, locked: null, prunable: null });
const key = (path: string) => laneLifecycleKey({ workspaceId: "project", path });

describe("applyLaneOrder", () => {
  const emptyOrders: Array<Readonly<Record<string, readonly string[]>> | undefined> = [undefined, {}, { project: [] }];
  it.each(emptyOrders)("reuses rows when the server has no lane order: %j", (order) => {
    const rows = [row("/b"), row("/a")];
    const ordered = applyLaneOrder(rows, "project", order);
    expect(ordered).toBe(rows);
  });

  it("reuses rows already in server order with stable unknown rows", () => {
    const rows = [row("/b"), row("/a"), row("/unknown-2"), row("/unknown-1")];
    const ordered = applyLaneOrder(rows, "project", { project: [key("/b"), key("/a")] });
    expect(ordered).toBe(rows);
  });

  it("applies server rank without mutating the input or reordering unknown rows", () => {
    const rows = [row("/unknown-2"), row("/a"), row("/unknown-1"), row("/b")];
    const ordered = applyLaneOrder(rows, "project", { project: [key("/b"), key("/a")] });
    expect(ordered.map((entry) => entry.path)).toEqual(["/b", "/a", "/unknown-2", "/unknown-1"]);
    expect(rows.map((entry) => entry.path)).toEqual(["/unknown-2", "/a", "/unknown-1", "/b"]);
  });
});

describe("focusedTerminalOf", () => {
  it("reuses the derived payload across wrappers with unchanged slices", () => {
    const state: WorkspaceState = {
      workspaceId: "project", worktrees: [], activeWorktreePath: null, sessions: {},
      layout: createLayoutState([{ id: "tab", label: "shell", sessionId: "session" }]),
      unreadTabIds: {}, unreadWorktreePaths: {},
    };
    const views: WorkspaceActivityViews = {
      state, parkedSnapshots: [], attentionBySessionId: {}, sessionStatus: getSessionStatusSnapshot(),
      agents: [], tabActivity: {}, worktreeActivity: {}, worktreeActivityByKey: {},
      unreadBadgeCount: 0, activityNotificationTargets: [], paneActivityBySessionId: undefined,
    };
    const initial = focusedTerminalOf(views, "project", state);
    const cached = focusedTerminalOf({ ...views }, "project", state);
    expect(initial).not.toBeNull();
    expect(cached).toBe(initial);
  });
});

function supervisorSnapshotWithAction(atMs: number): SupervisorSnapshot {
  return {
    hub: { available: true, running: true },
    lanes: [{
      key: "lane-1", title: "Lane", status: "working", sessionId: "s1",
      cwd: "/repo/main", goal: null, paused: false, lastActivityAt: "",
    }],
    watched: [],
    actions: [{
      deviceId: "owner", op: "send", sessionId: "s1", requestId: "r1",
      code: "OK", atMs, text: "run tests",
    }],
  };
}

describe("shouldRefreshSupervisorClock and useSupervisor", () => {
  afterEach(() => {
    cleanup();
    setSupervisorSnapshotForTest(EMPTY_SNAPSHOT);
    vi.useRealTimers();
  });

  it("refreshes a stale clock when a snapshot arrives with an already-expired recent action", () => {
    const expiredActionSnapshot = supervisorSnapshotWithAction(1_045_000);
    // Mounted at 1_000_000; action at 1_045_000 expired at 1_053_000 (before currentNow 1_060_000),
    // but would still look active under the stale rendered clock 1_000_000.
    expect(shouldRefreshSupervisorClock(expiredActionSnapshot, 1_000_000, 1_060_000, false)).toBe(true);
    // Exact expiry boundary under renderedNow (now - atMs === SUPERVISOR_ACTING_MS) also looks active.
    expect(
      shouldRefreshSupervisorClock(expiredActionSnapshot, 1_045_000 + SUPERVISOR_ACTING_MS, 1_060_000, false),
    ).toBe(true);
    // Once renderedNow has caught up to 1_060_000, subsequent idle snapshots skip redundant clock ticks.
    expect(shouldRefreshSupervisorClock(expiredActionSnapshot, 1_060_000, 1_070_000, false)).toBe(false);
  });

  it("advances useSupervisor now once for a late expired action and skips redundant ticks after", () => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000_000);
    setSupervisorSnapshotForTest(EMPTY_SNAPSHOT);

    const { result } = renderHook(() => useSupervisor());
    expect(result.current.now).toBe(1_000_000);

    vi.setSystemTime(1_060_000);
    act(() => {
      setSupervisorSnapshotForTest(supervisorSnapshotWithAction(1_045_000));
    });
    expect(result.current.now).toBe(1_060_000);
    expect(actingSessionIds(result.current.snapshot, result.current.now).size).toBe(0);

    vi.setSystemTime(1_070_000);
    act(() => {
      setSupervisorSnapshotForTest(supervisorSnapshotWithAction(1_045_000));
    });
    expect(result.current.now).toBe(1_060_000);
  });
});

function tunnelJson(status: number, value: unknown): TunnelResponse {
  return { status, headers: {}, body: new TextEncoder().encode(JSON.stringify(value)) };
}

function sidebarJson(status: number, value: unknown): SupervisorHttpResponse {
  return { status, body: new TextEncoder().encode(JSON.stringify(value)) };
}

describe("workspace projects auto-scope fetch", () => {
  it("uses /api/v1/workspace/projects?scope=auto in one round trip when supported", async () => {
    const fetchLike = vi.fn(async (path: string) => {
      if (path === "/api/v1/workspace/projects?scope=auto") {
        return tunnelJson(200, {
          desktopLocalSnapshotExists: true,
          projects: [{ workspaceId: "ws-1", availability: "ready" }],
        });
      }
      throw new Error(`Unexpected request ${path}`);
    });
    const outcome = await fetchWorkspaceProjects({ fetchLike }, { Authorization: "Bearer tok" });
    expect(outcome.autoScoped).toBe(true);
    expect(outcome.response.status).toBe(200);
    expect(fetchLike).toHaveBeenCalledTimes(1);
    expect(fetchLike).toHaveBeenCalledWith("/api/v1/workspace/projects?scope=auto", {
      headers: { Authorization: "Bearer tok" },
    });
  });

  it("falls back to /api/v1/workspace/projects when an older daemon rejects scope=auto with 400", async () => {
    const fetchLike = vi.fn(async (path: string) => {
      if (path === "/api/v1/workspace/projects?scope=auto") {
        return tunnelJson(400, { error: { code: "INVALID_REQUEST" } });
      }
      if (path === "/api/v1/workspace/projects") {
        return tunnelJson(200, {
          desktopLocalSnapshotExists: true,
          projects: [{ workspaceId: "legacy", availability: "ready" }],
        });
      }
      throw new Error(`Unexpected request ${path}`);
    });
    const outcome = await fetchWorkspaceProjects({ fetchLike }, { Authorization: "Bearer tok" });
    expect(outcome.autoScoped).toBe(false);
    expect(outcome.response.status).toBe(200);
    expect(fetchLike.mock.calls.map(([path]) => path)).toEqual([
      "/api/v1/workspace/projects?scope=auto",
      "/api/v1/workspace/projects",
    ]);

    // Subsequent calls on the same legacy transport skip the unsupported ?scope=auto probe.
    const second = await fetchWorkspaceProjects({ fetchLike }, { Authorization: "Bearer tok" });
    expect(second.autoScoped).toBe(false);
    expect(second.response.status).toBe(200);
    expect(fetchLike.mock.calls.map(([path]) => path)).toEqual([
      "/api/v1/workspace/projects?scope=auto",
      "/api/v1/workspace/projects",
      "/api/v1/workspace/projects",
    ]);
  });

  it("does not fall back when scope=auto fails authentication with 401", async () => {
    const fetchLike = vi.fn(async () => tunnelJson(401, { code: "UNAUTHORIZED" }));
    const outcome = await fetchWorkspaceProjects({ fetchLike }, { Authorization: "Bearer expired" });
    expect(outcome.autoScoped).toBe(false);
    expect(outcome.response.status).toBe(401);
    expect(fetchLike).toHaveBeenCalledTimes(1);
  });

  it("loadRemoteSidebar uses single scope=auto catalog fetch when supported and falls back on 400", async () => {
    const autoFetch = vi.fn(async (path: string) => {
      if (path === "/api/v1/workspace/sidebar") return sidebarJson(404, { code: "NOT_FOUND" });
      if (path === "/api/v1/workspace/projects?scope=auto") {
        return sidebarJson(200, {
          desktopLocalSnapshotExists: true,
          projects: [{ workspaceId: "ws-1", repoRoot: "/code/ws-1", availability: "ready" }],
        });
      }
      if (path === "/api/v1/workspace/worktrees?workspaceId=ws-1") {
        return sidebarJson(200, { worktrees: [{ workspaceId: "ws-1", identity: null, path: "/code/ws-1", head: "a", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null, managed: false }] });
      }
      if (path === "/api/v1/workspace/state") return sidebarJson(200, { projects: [] });
      throw new Error(`Unexpected request ${path}`);
    });
    const autoResult = await loadRemoteSidebar(autoFetch);
    expect(autoResult.kind).toBe("ok");
    expect(autoFetch.mock.calls.map(([path]) => path)).not.toContain("/api/v1/workspace/projects?scope=desktopLocal");

    const legacyFetch = vi.fn(async (path: string) => {
      if (path === "/api/v1/workspace/sidebar") return sidebarJson(404, { code: "NOT_FOUND" });
      if (path === "/api/v1/workspace/projects?scope=auto") return sidebarJson(400, { error: { code: "INVALID_REQUEST" } });
      if (path === "/api/v1/workspace/projects") return sidebarJson(200, { desktopLocalSnapshotExists: true, projects: [] });
      if (path === "/api/v1/workspace/projects?scope=desktopLocal") {
        return sidebarJson(200, {
          desktopLocalSnapshotExists: true,
          projects: [{ workspaceId: "ws-1", repoRoot: "/code/ws-1", availability: "ready" }],
        });
      }
      if (path === "/api/v1/workspace/worktrees?workspaceId=ws-1") {
        return sidebarJson(200, { worktrees: [{ workspaceId: "ws-1", identity: null, path: "/code/ws-1", head: "a", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null, managed: false }] });
      }
      if (path === "/api/v1/workspace/state") return sidebarJson(200, { projects: [] });
      throw new Error(`Unexpected request ${path}`);
    });
    const legacyResult = await loadRemoteSidebar(legacyFetch);
    expect(legacyResult.kind).toBe("ok");
    expect(legacyFetch.mock.calls.map(([path]) => path)).toContain("/api/v1/workspace/projects?scope=desktopLocal");
  });

  it("loadRemoteSidebar does not retry unscoped projects on transient 5xx/429 errors", async () => {
    for (const status of [500, 503, 429, 504]) {
      const fetchLike = vi.fn(async (path: string) => {
        if (path === "/api/v1/workspace/sidebar") return sidebarJson(404, { code: "NOT_FOUND" });
        if (path === "/api/v1/workspace/projects?scope=auto") return sidebarJson(status, { error: { code: "OVERLOADED" } });
        throw new Error(`Unexpected fallback request ${path} after status ${status}`);
      });
      const result = await loadRemoteSidebar(fetchLike);
      expect(result).toEqual({
        kind: "error",
        code: "HTTP_ERROR",
        message: `Sidebar inventory request failed (${status})`,
      });
      expect(fetchLike.mock.calls.map(([path]) => path)).toEqual([
        "/api/v1/workspace/sidebar",
        "/api/v1/workspace/projects?scope=auto",
      ]);
    }
  });
});
