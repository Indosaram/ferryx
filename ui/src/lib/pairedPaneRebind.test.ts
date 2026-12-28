import { beforeEach, describe, expect, it, vi } from "vitest";
import { remoteHostStore } from "../state/remoteHostStore";
import { workspaceReducer, type WorkspaceAction, type WorkspaceState } from "../state/workspaceStore";
import { collectAutoResumeCandidates } from "./agentAutoResume";
import { notePaneContinuitySupport, resetPaneContinuitySupport } from "./paneContinuity";
import { followOwnerSession, settleLostPairedPane, type PairedOwnerAdapter } from "./pairedPaneRebind";
import type { TerminalSession } from "./types";

vi.mock("./tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./tauri")>()),
  pairedTerminalReattach: async () => "proxy-new",
  describeTerminal: async () => null,
}));

const HOST = "https://relay.example.com/host/host-a";
const WORKSPACE = `daemon:${"c".repeat(64)}`;
const project = { workspaceId: WORKSPACE, target: { kind: "pairedDaemon", hostId: HOST }, remoteWorkspaceId: "remote-project" };

function pane(overrides: Partial<TerminalSession> = {}): TerminalSession {
  return { id: "pane", workspaceId: WORKSPACE, backendSessionId: "proxy-old", worktreePath: "/srv/repo", cwd: "/srv/repo",
    worktree: null, lifecycle: "working", agentType: "claude", providerSession: { key: "session_id", id: "conversation" }, ...overrides };
}

function workspace(session: TerminalSession) {
  let state = { workspaceId: WORKSPACE, sessions: { [session.id]: session },
    layout: { splitMode: "none", primaryTabId: null, secondaryTabId: null, activeTabId: null, tabs: [] },
    worktrees: [], activeWorktreePath: "/srv/repo" } as unknown as WorkspaceState;
  return {
    getState: () => state,
    dispatch: (_workspaceId: string, action: WorkspaceAction) => { state = workspaceReducer(state, action); },
    session: () => state.sessions[session.id]!,
  };
}

const binding = { sessionId: "pane", backendSessionId: "proxy-old" };

function oldOwnerState() {
  notePaneContinuitySupport(HOST, []);
  const context = workspace(pane());
  settleLostPairedPane(context, project, binding);
  return context.getState();
}

describe("paired pane loss and rebind", () => {
  beforeEach(() => {
    resetPaneContinuitySupport();
    remoteHostStore.reset();
  });

  it("waits, not loses, while the host has not said whether it restores panes", async () => {
    const context = workspace(pane());

    await expect(settleLostPairedPane(context, project, binding)).resolves.toBe("waiting");

    expect(context.session()).toMatchObject({ backendSessionId: "proxy-old", remoteConnectionState: "reconnecting" });
  });

  it("waits on a host that restores panes when the owner's id is unknown", async () => {
    notePaneContinuitySupport(HOST, ["paneContinuityV1"]);
    const owner = { capabilities: async () => ({}), sessions: vi.fn(), session: vi.fn() } as unknown as PairedOwnerAdapter;
    const context = { ...workspace(pane()), ownerFor: () => owner };

    await expect(settleLostPairedPane(context, project, binding)).resolves.toBe("waiting");

    expect(context.session().backendUnavailableReason).toBeNull();
  });

  it("loses at once on a host that confirmed it restores nothing, and drops its continuity", () => {
    notePaneContinuitySupport(HOST, []);
    const context = workspace(pane({ continuity: { state: "restoring", owned: true } }));

    expect(settleLostPairedPane(context, project, binding)).toBe("lost");

    expect(context.session()).toMatchObject({ backendUnavailableReason: "remote_session_gone", continuity: null });
  });

  it.each([
    ["closed", "working"],
    ["ended by its agent exiting normally", "exited"],
  ] as const)("ends, and never resumes, a pane %s on its owner while this computer was away", async (_how, lifecycle) => {
    notePaneContinuitySupport(HOST, ["paneContinuityV1"]);
    const sessions = vi.fn(async () => ({ sessions: [] }));
    const owner = { capabilities: async () => ({}), sessions,
      session: async () => ({ status: "expired" }) } as unknown as PairedOwnerAdapter;
    const context = { ...workspace(pane({ lifecycle, ownerSessionId: "remote-1", daemonEpoch: "7" })), ownerFor: () => owner };

    await expect(settleLostPairedPane(context, project, binding)).resolves.toBe("lost");

    expect(sessions).toHaveBeenCalledTimes(2);
    expect(context.session()).toMatchObject({ lifecycle: "exited", backendSessionId: "proxy-old",
      backendUnavailableReason: null, continuity: { state: "none", owned: true, reason: "endedByOwner" } });
    expect(collectAutoResumeCandidates(context.getState())).toEqual([]);
    // The same pane on an owner that restores nothing is a resumable loss.
    expect(collectAutoResumeCandidates(oldOwnerState())).toEqual(["pane"]);
  });

  it("drops the agent identity of a pane reopened as a plain shell", async () => {
    const context = workspace(pane());
    const owner = { context: { hostId: HOST, generation: "1" } };

    await followOwnerSession(context, owner as PairedOwnerAdapter, WORKSPACE, binding, {
      target: { machineId: "host-a", daemonEpoch: "epoch-new", sessionId: "host-new" },
      cwd: "/srv/repo", running: true, agentType: "claude",
      continuity: { state: "interrupted", owned: true },
    } as Parameters<typeof followOwnerSession>[4]);

    expect(context.session()).toMatchObject({ backendSessionId: "proxy-new", ownerSessionId: "host-new" });
    expect(context.session().agentType).toBeNull();
    expect(context.session().providerSession).toBeNull();
  });
});
