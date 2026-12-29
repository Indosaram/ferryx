// Filing a worktree away on the phone while the supervisor's role panes work in it: nothing stops
// them, and the person is told so in the same toast that offers Undo.
import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

// sonner's toast is a function with methods; a pin writes at once and reports a refusal with toast.error.
const toast = vi.hoisted(() => Object.assign(vi.fn(), { error: vi.fn() }));
vi.mock("sonner", () => ({ toast }));

import type { RemoteSessionInventoryEntry } from "./remoteSessionInventory";
import { sidebarModelFixture } from "./remoteSidebarTestUtils";
import type { RemoteSidebarSection } from "./useRemoteSidebarModel";
import { useRemoteWorktreeActions, type RemoteWorktreeSend } from "./useRemoteWorktreeActions";

function entry(sessionId: string, rolePane?: RemoteSessionInventoryEntry["rolePane"]): RemoteSessionInventoryEntry {
  return {
    machineId: "hub-mac", workspaceId: "ws-ferryx", worktreeSlug: "main", worktreeLabel: "main",
    cwd: "/fixture/ws-ferryx/main", sessionId, daemonEpoch: "epoch-1", title: null, running: true,
    agentType: "claude", providerSessionId: null, activityState: null,
    ...(rolePane ? { rolePane } : {}),
  };
}

function section(sessions: RemoteSessionInventoryEntry[]): RemoteSidebarSection {
  return {
    machineId: "hub-mac", platform: "unknown", label: "hub-mac", state: "ok",
    model: sidebarModelFixture([{ workspaceId: "ws-ferryx", slug: "main", label: "main", projectLabel: "ferryx" }]),
    signals: {}, error: null, sessions,
  };
}

function file(sessions: RemoteSessionInventoryEntry[], action: "archive" | "settle" | "pin") {
  const sections = [section(sessions)];
  const send: RemoteWorktreeSend = async () => ({ status: 200, body: JSON.stringify({ capabilities: [] }) });
  const { result } = renderHook(() => useRemoteWorktreeActions({
    sections, send, onChanged: vi.fn(), onAddWorktree: vi.fn(), supervisorMachineId: "hub-mac",
  }));
  const project = sections[0]!.model!.projects[0]!;
  act(() => result.current.actions.onLaneAction({ machineId: "hub-mac", project, node: project.worktrees[0]! }, action));
  return toast.mock.calls.at(-1)?.[1] as { description?: string; action?: unknown } | undefined;
}

afterEach(() => {
  cleanup();
  toast.mockReset();
});

describe("lane actions with role panes running", () => {
  it("tells the person the worker keeps working when its worktree is archived or settled", () => {
    for (const action of ["archive", "settle"] as const) {
      const options = file([entry("w", { role: "worker", name: "fix login" }), entry("plain")], action);
      expect(options?.description).toContain("fix login");
      expect(options?.action).toBeTruthy();
    }
  });

  it("adds nothing without a role pane, or for a pin", () => {
    expect(file([entry("plain")], "archive")?.description).toBeUndefined();
    expect(file([entry("w", { role: "worker", name: "fix login" })], "pin")?.description).toBeUndefined();
  });
});
