import { act, cleanup, renderHook, waitFor } from "@testing-library/react";
import { useReducer } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

const listTerminalSessions = vi.hoisted(() => vi.fn());
const announce = vi.hoisted(() => ({
  local: null as null | (() => void),
  paired: null as null | ((hostId: string) => void),
}));
vi.mock("../lib/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/tauri")>()),
  listTerminalSessions,
  onLocalPanesChanged: async (handler: () => void) => {
    announce.local = handler;
    return () => { if (announce.local === handler) announce.local = null; };
  },
  onPairedHostPanesChanged: async (handler: (hostId: string) => void) => {
    announce.paired = handler;
    return () => { if (announce.paired === handler) announce.paired = null; };
  },
}));

import type { PairedDaemonProjectAdapter } from "../lib/pairedDaemonProject";
import type { PaneContinuity, RegisteredProject, TerminalSession } from "../lib/types";
import { deferred } from "../mail/app/test/deferred";
import { createLayoutState } from "./layout";
import { useUnsavedPanes } from "./useUnsavedPanes";
import { workspaceReducer, type WorkspaceState } from "./workspaceStore";

const UNSAVED: PaneContinuity = { state: "none", owned: false, reason: "notSaved" };
const SAVED: PaneContinuity = { state: "none", owned: true };
const SSH_PROJECT: RegisteredProject = { workspaceId: "ssh:project", repoRoot: "/repo" };
const PAIRED_PROJECT: RegisteredProject = { workspaceId: `daemon:${"a".repeat(64)}`, repoRoot: "/repo",
  remoteWorkspaceId: "ws-a", target: { kind: "pairedDaemon", hostId: "host-1" } };
const PAIRED_PANE = { backendSessionId: "daemon-session:proxy", ownerSessionId: "owner-1" };

function mount(project: RegisteredProject, pane: Partial<TerminalSession>, adapter: PairedDaemonProjectAdapter | null = null) {
  const session: TerminalSession = { id: "pane", cwd: "/repo", workspaceId: project.workspaceId, worktree: null,
    lifecycle: "working", processState: "running", backendSessionId: "backend", ...pane };
  const initial: WorkspaceState = { workspaceId: project.workspaceId, worktrees: [], activeWorktreePath: null,
    sessions: { pane: session }, layout: createLayoutState([]) };
  return renderHook(() => {
    const [state, dispatch] = useReducer(workspaceReducer, initial);
    useUnsavedPanes({ project, state, getState: () => state, dispatch, enabled: true, adapter });
    return { continuity: state.sessions.pane.continuity, dispatch };
  });
}

const listed = (continuity: PaneContinuity) => [{ sessionId: "backend", worktreePath: null, running: true, continuity }];
const owned = (continuity: PaneContinuity) => ({ completeness: "complete", sessions: [
  { target: { machineId: "m", sessionId: "owner-1", daemonEpoch: "1" }, running: true, continuity }] });
const pairedAdapter = (sessions: () => Promise<unknown>) => ({ sessions }) as unknown as PairedDaemonProjectAdapter;

afterEach(() => { cleanup(); vi.clearAllMocks(); });

describe("useUnsavedPanes", () => {
  it("marks a new local pane its daemon could not save", async () => {
    listTerminalSessions.mockResolvedValue(listed(UNSAVED));
    const { result } = mount({ workspaceId: "ws", repoRoot: "/repo" }, {});
    await waitFor(() => expect(result.current.continuity).toEqual(UNSAVED));
    expect(listTerminalSessions).toHaveBeenCalledTimes(1);
  });

  it("marks an SSH pane from its target's row and clears it on the announced change", async () => {
    listTerminalSessions.mockResolvedValue(listed(UNSAVED));
    const { result } = mount(SSH_PROJECT, {});
    await waitFor(() => expect(result.current.continuity).toEqual(UNSAVED));

    listTerminalSessions.mockResolvedValue(listed(SAVED));
    act(() => { announce.local?.(); });
    await waitFor(() => expect(result.current.continuity).toEqual(SAVED));
    expect(listTerminalSessions).toHaveBeenCalledTimes(2);
  });

  it("reads again when a lost connection returns", async () => {
    listTerminalSessions.mockResolvedValue(listed(UNSAVED));
    const { result } = mount(SSH_PROJECT, {});
    await waitFor(() => expect(result.current.continuity).toEqual(UNSAVED));

    listTerminalSessions.mockResolvedValue(listed(SAVED));
    const status = (state: "disconnected" | "connected", generation: number) => act(() => {
      result.current.dispatch({ type: "SESSION_REMOTE_STATUS",
        status: { sessionId: "backend", state, generation, failure: null, replayGap: null } });
    });
    status("disconnected", 1);
    expect(result.current.continuity).toEqual(UNSAVED);
    status("connected", 2);
    await waitFor(() => expect(result.current.continuity).toEqual(SAVED));
  });

  it("follows a paired pane by its owner's id, on its own host's change only, and keeps the mark over a failed read", async () => {
    const sessions = vi.fn(async (): Promise<unknown> => owned(UNSAVED));
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const { result } = mount(PAIRED_PROJECT, PAIRED_PANE, pairedAdapter(sessions));
    await waitFor(() => expect(result.current.continuity).toEqual(UNSAVED));

    act(() => { announce.paired?.("host-2"); });
    expect(sessions).toHaveBeenCalledTimes(1);

    sessions.mockRejectedValueOnce(new Error("offline"));
    act(() => { announce.paired?.("host-1"); });
    await waitFor(() => expect(warn).toHaveBeenCalled());
    expect(result.current.continuity).toEqual(UNSAVED);
    warn.mockRestore();

    sessions.mockResolvedValue(owned(SAVED));
    act(() => { announce.paired?.("host-1"); });
    await waitFor(() => expect(result.current.continuity).toEqual(SAVED));
    expect(listTerminalSessions).not.toHaveBeenCalled();
  });

  it("ignores an older answer that arrives after a newer one", async () => {
    const first = deferred<unknown>();
    const sessions = vi.fn((): Promise<unknown> => first.promise);
    const { result } = mount(PAIRED_PROJECT, { ...PAIRED_PANE, continuity: UNSAVED }, pairedAdapter(sessions));
    await waitFor(() => expect(sessions).toHaveBeenCalledTimes(1));

    sessions.mockResolvedValue(owned(SAVED));
    act(() => { announce.paired?.("host-1"); });
    await waitFor(() => expect(result.current.continuity).toEqual(SAVED));
    await act(async () => { first.resolve(owned(UNSAVED)); await first.promise; });
    expect(result.current.continuity).toEqual(SAVED);
  });
});
