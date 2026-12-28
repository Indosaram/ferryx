import { act, cleanup, renderHook } from "@testing-library/react";
import { useReducer } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const listTerminalSessions = vi.hoisted(() => vi.fn());
vi.mock("../lib/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/tauri")>()),
  listTerminalSessions,
}));

import type { PairedDaemonProjectAdapter } from "../lib/pairedDaemonProject";
import type { PaneContinuity, RegisteredProject, TerminalSession } from "../lib/types";
import { createLayoutState } from "./layout";
import { UNSAVED_PANE_CHECK_MS, useUnsavedPanes } from "./useUnsavedPanes";
import { workspaceReducer, type WorkspaceState } from "./workspaceStore";

const UNSAVED: PaneContinuity = { state: "none", owned: false, reason: "notSaved" };
const SAVED: PaneContinuity = { state: "none", owned: true };

function mount(project: RegisteredProject, pane: Partial<TerminalSession>, adapter: PairedDaemonProjectAdapter | null = null) {
  const session: TerminalSession = { id: "pane", cwd: "/repo", workspaceId: project.workspaceId, worktree: null,
    lifecycle: "working", processState: "running", backendSessionId: "backend", ...pane };
  const initial: WorkspaceState = { workspaceId: project.workspaceId, worktrees: [], activeWorktreePath: null,
    sessions: { pane: session }, layout: createLayoutState([]) };
  return renderHook(() => {
    const [state, dispatch] = useReducer(workspaceReducer, initial);
    useUnsavedPanes({ project, state, getState: () => state, dispatch, enabled: true, adapter });
    return state.sessions.pane.continuity;
  });
}

// The interval is what is tested here, so the clock is driven by hand.
beforeEach(() => { vi.useFakeTimers(); });
afterEach(() => { cleanup(); vi.useRealTimers(); vi.clearAllMocks(); });
const settle = (ms = 0) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });

describe("useUnsavedPanes", () => {
  it("marks a new local pane its daemon could not save and clears it once saved", async () => {
    listTerminalSessions.mockResolvedValue([{ sessionId: "backend", worktreePath: null, running: true, continuity: UNSAVED }]);
    const { result } = mount({ workspaceId: "ws", repoRoot: "/repo" }, {});
    await settle();
    expect(result.current).toEqual(UNSAVED);

    listTerminalSessions.mockResolvedValue([{ sessionId: "backend", worktreePath: null, running: true, continuity: SAVED }]);
    await settle(UNSAVED_PANE_CHECK_MS);
    expect(result.current).toEqual(SAVED);

    // One read confirms the change; nothing asks again after it.
    await settle();
    const reads = listTerminalSessions.mock.calls.length;
    await settle(UNSAVED_PANE_CHECK_MS * 3);
    expect(listTerminalSessions).toHaveBeenCalledTimes(reads);
  });

  it("follows a paired pane by its owner's id and keeps the mark over a failed read", async () => {
    let answer: () => Promise<unknown> = async () => ({ completeness: "complete", sessions: [
      { target: { machineId: "m", sessionId: "owner-1", daemonEpoch: "1" }, running: true, continuity: UNSAVED }] });
    const adapter = { sessions: vi.fn(() => answer()) } as unknown as PairedDaemonProjectAdapter;
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const workspaceId = `daemon:${"a".repeat(64)}`;
    const { result } = mount({ workspaceId, repoRoot: "/repo", remoteWorkspaceId: "ws-a",
      target: { kind: "pairedDaemon", hostId: "host-1" } },
      { backendSessionId: "daemon-session:proxy", ownerSessionId: "owner-1" }, adapter);
    await settle();
    expect(result.current).toEqual(UNSAVED);

    answer = async () => { throw new Error("offline"); };
    await settle(UNSAVED_PANE_CHECK_MS);
    expect(result.current).toEqual(UNSAVED);
    expect(warn).toHaveBeenCalled();
    warn.mockRestore();

    answer = async () => ({ completeness: "complete", sessions: [
      { target: { machineId: "m", sessionId: "owner-1", daemonEpoch: "1" }, running: true, continuity: SAVED }] });
    await settle(UNSAVED_PANE_CHECK_MS);
    expect(result.current).toEqual(SAVED);
    expect(listTerminalSessions).not.toHaveBeenCalled();
  });
});
