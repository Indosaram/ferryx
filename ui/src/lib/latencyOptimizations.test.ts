import { describe, expect, it } from "vitest";

import { focusedTerminalOf, sameFocusedTerminalPayload } from "../App";
import { applyLaneOrder } from "../components/sidebar/sidebarModel";
import { createLayoutState } from "../state/layout";
import type { WorkspaceActivityViews, WorkspaceState } from "../state/workspaceStore";
import { getSessionStatusSnapshot } from "./sessionStatusStore";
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
  it.each([undefined, {}, { project: [] }])("reuses rows when the server has no lane order: %j", (order) => {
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
