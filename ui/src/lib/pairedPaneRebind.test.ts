import { beforeEach, describe, expect, it, vi } from "vitest";
import { remoteHostStore } from "../state/remoteHostStore";
import { workspaceReducer, type WorkspaceAction, type WorkspaceState } from "../state/workspaceStore";
import { clearPendingAutoResumes, collectAutoResumeCandidates, startAgentAutoResumeWatcher } from "./agentAutoResume";
import { notePaneContinuitySupport, resetPaneContinuitySupport } from "./paneContinuity";
import { followOwnerSession, followUnattachedPanes, isAwaitingOwner, ownerPaneState, settleExitedPairedPane, settleLostPairedPane, type PairedOwnerAdapter, type PairedPaneContext } from "./pairedPaneRebind";
import type { PaneContinuity, TerminalSession } from "./types";

const native = vi.hoisted(() => ({ reattach: vi.fn(), status: vi.fn() }));
vi.mock("./tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./tauri")>()),
  pairedTerminalReattach: native.reattach,
  getTerminalRemoteStatus: native.status,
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
const readPanes = (context: PairedPaneContext, owned: typeof project, _pane: typeof binding) =>
  followUnattachedPanes(context, HOST, () => [owned]);

/** An owner whose list and record both lack the pane. */
const ownerWithoutPane = (completeness: string) => ({ capabilities: async () => ({}),
  sessions: vi.fn(async () => ({ sessions: [], completeness })),
  session: async () => { throw { code: "SESSION_NOT_FOUND", message: "gone" }; } }) as unknown as PairedOwnerAdapter;

async function oldOwnerState() {
  notePaneContinuitySupport(HOST, []);
  const context = { ...workspace(pane({ ownerSessionId: "remote-1" })), ownerFor: () => ownerWithoutPane("complete") };
  await settleLostPairedPane(context, project, binding);
  return context.getState();
}

describe("paired pane loss and rebind", () => {
  beforeEach(() => {
    resetPaneContinuitySupport();
    remoteHostStore.reset();
    native.reattach.mockReset().mockResolvedValue("proxy-new");
    native.status.mockReset().mockResolvedValue({ type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false });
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

  it("loses a pane of a host that restores nothing only after two complete lists, and drops its continuity", async () => {
    notePaneContinuitySupport(HOST, []);
    const partial = ownerWithoutPane("partial"), complete = ownerWithoutPane("complete");
    const desktop = workspace(pane({ ownerSessionId: "remote-1", continuity: { state: "restoring", owned: true } }));

    await expect(settleLostPairedPane({ ...desktop, ownerFor: () => partial }, project, binding)).resolves.toBe("waiting");
    expect(desktop.session()).toMatchObject({ lifecycle: "working", remoteConnectionState: "reconnecting" });
    expect(isAwaitingOwner(desktop.session())).toBe(true);

    await expect(settleLostPairedPane({ ...desktop, ownerFor: () => complete }, project, binding)).resolves.toBe("lost");
    expect(complete.sessions).toHaveBeenCalledTimes(2);
    expect(desktop.session()).toMatchObject({ backendUnavailableReason: "remote_session_gone", continuity: null });
  });

  const endedShell = { agentType: null, providerSession: null, backendSessionId: "daemon-session:remote-1", ownerSessionId: "remote-1" };

  it.each([
    ["does not keep records", [], true, "exited"],
    ["cannot be asked yet", ["paneContinuityV1"], false, "working"],
  ] as const)("settles a shell that ended when its owner %s", async (_case, capabilities, answers, lifecycle) => {
    // Nothing is known about the owner until it is asked.
    const owner = { capabilities: async () => {
      if (!answers) throw { code: "TIMEOUT", message: "TIMEOUT" };
      notePaneContinuitySupport(HOST, [...capabilities]);
      return {};
    } } as unknown as PairedOwnerAdapter;
    const context = { ...workspace(pane({ ...endedShell })), ownerFor: () => owner };

    await settleExitedPairedPane(context, project, { ...binding, backendSessionId: endedShell.backendSessionId });

    // One that could not be asked keeps its binding, so a later check still closes its tab.
    expect(context.session()).toMatchObject({ lifecycle, backendSessionId: answers ? null : endedShell.backendSessionId });
    expect(isAwaitingOwner(context.session())).toBe(!answers);
  });

  it("asks again about a shell that ended while its owner still lists it as running", async () => {
    const listed = { target: { machineId: "host-a", daemonEpoch: "7", sessionId: "remote-1" }, cwd: "/srv/repo", running: true,
      continuity: { state: "none", owned: true } };
    const owner = { capabilities: async () => ({}), sessions: vi.fn(async () => ({ sessions: [listed], completeness: "complete" })),
      session: async () => ({ status: "exited", session: { ...listed, running: false }, exit: { code: 0, signal: null } }),
    } as unknown as PairedOwnerAdapter;
    const context = { ...workspace(pane({ ...endedShell, daemonEpoch: "7",
      continuity: { state: "none", owned: true } })), ownerFor: () => owner };
    await expect(settleExitedPairedPane(context, project, { ...binding, backendSessionId: endedShell.backendSessionId })).resolves.toBe("waiting");
    expect(isAwaitingOwner(context.session())).toBe(true);

    listed.running = false;
    await followUnattachedPanes(context, HOST, () => [project]);
    expect(context.session()).toBeUndefined();
  });

  it.each([
    ["closed", "working"],
    ["ended by its agent exiting normally", "exited"],
  ] as const)("ends, and never resumes, a pane %s on its owner while this computer was away", async (_how, lifecycle) => {
    notePaneContinuitySupport(HOST, ["paneContinuityV1"]);
    const sessions = vi.fn(async () => ({ sessions: [], completeness: "complete" }));
    const owner = { capabilities: async () => ({}), sessions,
      session: async () => { throw { code: "SESSION_NOT_FOUND", message: "gone",
        details: { paneEnded: lifecycle === "exited" ? "exited" : "closed" } }; } } as unknown as PairedOwnerAdapter;
    const context = { ...workspace(pane({ lifecycle, ownerSessionId: "remote-1", daemonEpoch: "7" })), ownerFor: () => owner };

    await expect(settleLostPairedPane(context, project, binding)).resolves.toBe("lost");

    // The owner's record of the end is the proof, so the first answer settles it.
    expect(sessions).toHaveBeenCalledTimes(1);
    expect(context.session()).toMatchObject({ lifecycle: "exited", backendSessionId: "proxy-old",
      backendUnavailableReason: null, continuity: { state: "none", owned: true, reason: "endedByOwner" } });
    expect(collectAutoResumeCandidates(context.getState())).toEqual([]);
    // The same pane on an owner that restores nothing is a resumable loss.
    expect(collectAutoResumeCandidates(await oldOwnerState())).toEqual(["pane"]);
  });

  const row = { running: true, cwd: "/srv/repo", continuity: { state: "restored", owned: true, recoveredFrom: "remote-1" },
    target: { sessionId: "remote-2", daemonEpoch: "8" } };
  const lost = () => pane({ ownerSessionId: "remote-1", daemonEpoch: "7" });

  it("waits through partial lists and follows the pane once a list names it", async () => {
    notePaneContinuitySupport(HOST, ["paneContinuityV1"]);
    const sessions = vi.fn()
      .mockResolvedValueOnce({ sessions: [], completeness: "partial" })
      .mockResolvedValueOnce({ sessions: [], completeness: "partial" })
      .mockResolvedValue({ sessions: [row], completeness: "complete" });
    const owner = { context: {}, capabilities: async () => ({}), sessions,
      session: async () => { throw { code: "SESSION_NOT_FOUND", message: "gone" }; } } as unknown as PairedOwnerAdapter;
    const context = { ...workspace(lost()), ownerFor: () => owner };

    await expect(settleLostPairedPane(context, project, binding)).resolves.toBe("waiting");
    await expect(settleLostPairedPane(context, project, binding)).resolves.toBe("waiting");
    expect(context.session().backendUnavailableReason).toBeNull();
    expect(context.session().continuity?.reason).not.toBe("endedByOwner");

    await expect(settleLostPairedPane(context, project, binding)).resolves.toBe("rebound");
    expect(context.session()).toMatchObject({ backendSessionId: "proxy-new", ownerSessionId: "remote-2" });
  });

  const target = { machineId: "host-a", daemonEpoch: "7", sessionId: "remote-1" };
  const held = { target, cwd: "/srv/repo", running: false, continuity: { state: "restoring", owned: true } };

  it.each([
    ["running, a pane being restored", { status: "running", session: held }, "complete", "waiting"],
    ["exited", { status: "exited", session: held, exit: { code: 0, signal: null } }, "partial", "lost"],
    ["crashed", { status: "exited", session: held, exit: { code: 1, signal: null } }, "partial", "lost"],
    ["expired", { status: "expired", target }, "complete", "lost"],
    ["expired", { status: "expired", target }, "partial", "waiting"],
    ["not found", null, "complete", "lost"],
    ["not found before the owner's generation is open", null, "partial", "waiting"],
    ["closed", "closed", "partial", "lost"],
  ] as const)("settles a session answer of %s with a %s list", async (kind, detail, completeness, outcome) => {
    notePaneContinuitySupport(HOST, ["paneContinuityV1"]);
    const owner = { capabilities: async () => ({}), sessions: async () => ({ sessions: [], completeness }),
      session: async () => {
        if (detail === "closed") throw { code: "SESSION_NOT_FOUND", message: "gone", details: { paneEnded: detail } };
        if (!detail) throw { code: "SESSION_NOT_FOUND", message: "gone" };
        return detail;
      } } as unknown as PairedOwnerAdapter;
    const context = { ...workspace(lost()), ownerFor: () => owner };

    await expect(settleLostPairedPane(context, project, binding)).resolves.toBe(outcome);

    // Only a recorded end stops a resume; a pane the owner does not know is left to be resumed.
    expect(context.session().continuity?.reason === "endedByOwner").toBe(["exited", "crashed", "closed"].includes(kind));
  });

  it("asks what became of a pane whose row only says that nothing runs", async () => {
    notePaneContinuitySupport(HOST, ["paneContinuityV1"]);
    const row = { target, cwd: "/srv/repo", running: false };
    const owner = { capabilities: async () => ({}), sessions: async () => ({ sessions: [row], completeness: "complete" }),
      session: async () => ({ status: "exited", session: row, exit: { code: 1, signal: null } }) } as unknown as PairedOwnerAdapter;
    const context = { ...workspace(lost()), ownerFor: () => owner };

    await expect(settleLostPairedPane(context, project, binding)).resolves.toBe("lost");
    expect(context.session().continuity?.reason).toBe("endedByOwner");
  });

  it.each([
    ["a clean exit", 0, undefined, "exited"],
    ["a crash of an older owner", 1, undefined, "crashed"],
    ["a signal of an older owner", null, undefined, "crashed"],
    ["an exit its owner may offer again", 0, true, "crashed"],
    ["an exit its owner never offers again", 1, false, "exited"],
  ] as const)("reads %s", async (_, code, mayReturn, expected) => {
    const session = { target, cwd: "/srv/repo", running: false,
      ...(mayReturn === undefined ? {} : { continuity: { state: "none", owned: true, mayReturn } }) };
    const owner = { session: async () => ({ status: "exited", session, exit: { code, signal: null } }) } as unknown as PairedOwnerAdapter;
    await expect(ownerPaneState(owner, "remote-1", "7")).resolves.toBe(expected);
  });

  it("corrects an ended pane only from a complete list that names its replacement", async () => {
    notePaneContinuitySupport(HOST, ["paneContinuityV1"]);
    const sessions = vi.fn(async () => ({ sessions: [] as unknown[], completeness: "complete" }));
    const owner = { context: {}, capabilities: async () => ({}), sessions,
      session: async () => { throw { code: "SESSION_NOT_FOUND", message: "gone", details: { paneEnded: "closed" } }; } } as unknown as PairedOwnerAdapter;
    const context = { ...workspace(lost()), ownerFor: () => owner };
    await expect(settleLostPairedPane(context, project, binding)).resolves.toBe("lost");
    expect(isAwaitingOwner(context.session())).toBe(true);

    sessions.mockResolvedValue({ sessions: [row], completeness: "partial" });
    await readPanes(context, project, binding);
    expect(context.session().continuity?.reason).toBe("endedByOwner");

    sessions.mockResolvedValue({ sessions: [row], completeness: "complete" });
    await readPanes(context, project, binding);
    expect(context.session()).toMatchObject({ backendSessionId: "proxy-new", ownerSessionId: "remote-2",
      continuity: { state: "restored", owned: true } });
    expect(context.session().lifecycle).not.toBe("exited");
  });

  const unrecorded: PaneContinuity = { state: "interrupted", owned: false, reason: "noRecord" };
  const endedOwner = (continuity: PaneContinuity) => ({ context: {}, capabilities: async () => ({}),
    sessions: async () => ({ sessions: [{ target, cwd: "/srv/repo", running: false, continuity }], completeness: "complete" }),
    session: vi.fn() }) as unknown as PairedOwnerAdapter;

  it.each([
    ["settling its loss", lost(), settleLostPairedPane],
    ["following its restore", { ...lost(), lifecycle: "starting" as const, continuity: { state: "restoring" as const, owned: true } }, readPanes],
    ["reading a pane already shown as ended", { ...lost(), lifecycle: "exited" as const, continuity: unrecorded }, readPanes],
  ])("resumes an agent the owner has no record of exactly once, when %s", async (_how, session, read) => {
    vi.useFakeTimers();
    notePaneContinuitySupport(HOST, ["paneContinuityV1"]);
    const context = { ...workspace(session), ownerFor: () => endedOwner(unrecorded) };
    const reconnect = vi.fn(async () => undefined);
    let changed = () => {};
    const stop = startAgentAutoResumeWatcher({
      listWorkspaceIds: () => [WORKSPACE],
      getState: context.getState,
      mountedWorkspaceId: () => "another-workspace",
      subscribe: (listener) => { changed = listener; return () => {}; },
      reconnect,
    });
    try {
      await read(context, project, binding);
      changed();
      await vi.runOnlyPendingTimersAsync();
      changed();
      await vi.runOnlyPendingTimersAsync();

      expect(context.session()).toMatchObject({ lifecycle: "exited", continuity: null,
        backendUnavailableReason: "remote_session_gone", providerSession: { id: "conversation" } });
      expect(reconnect.mock.calls).toEqual([[WORKSPACE, "pane"]]);
    } finally {
      stop();
      clearPendingAutoResumes();
      vi.useRealTimers();
    }
  });

  it.each([
    ["an agent the owner refuses to resume", { agentType: "opencode" }, unrecorded],
    ["an agent the owner says it cannot resume", { agentType: "opencode" }, { ...unrecorded, reason: "agentNotResumable" }],
    ["a conversation the owner holds no proof of", {}, { ...unrecorded, reason: "agentNotResumable" }],
    ["a pane whose process survived", {}, { ...unrecorded, reason: "processSurvived" }],
    ["a plain shell", { agentType: null, providerSession: null }, unrecorded],
  ])("shows %s as ended and resumes nothing", async (_what, overrides, continuity) => {
    notePaneContinuitySupport(HOST, ["paneContinuityV1"]);
    const context = { ...workspace({ ...lost(), ...overrides }), ownerFor: () => endedOwner(continuity as PaneContinuity) };

    await settleLostPairedPane(context, project, binding);
    await readPanes(context, project, binding);

    expect(context.session()).toMatchObject({ lifecycle: "exited", backendSessionId: "proxy-old", continuity });
    expect(collectAutoResumeCandidates(context.getState())).toEqual([]);
  });

  it.each([
    ["the proxy it kept over a restart", "proxy-old"],
    ["a new proxy", "proxy-new"],
  ])("says who controls a pane that is refused under %s", async (_which, proxy) => {
    const failure = { kind: "disconnected", message: "CONTROL_CONFLICT", holder: "Phone", takeover: true };
    native.reattach.mockResolvedValue(proxy);
    native.status.mockResolvedValue({ type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false,
      paired: { state: "disconnected", generation: 0, failure } });
    // The refusal is already shown, or was announced before the pane had the proxy.
    const context = workspace(pane({ recoveryState: { phase: "blocked", reason: "CONTROL_CONFLICT" } }));
    const owner = { context: { hostId: HOST, generation: "1" } };

    await followOwnerSession(context, owner as PairedOwnerAdapter, WORKSPACE, binding, {
      target: { machineId: "host-a", daemonEpoch: "7", sessionId: "remote-1" }, cwd: "/srv/repo", running: true,
    } as Parameters<typeof followOwnerSession>[4]);

    await vi.waitFor(() => expect(context.session()).toMatchObject({ backendSessionId: proxy, remoteConnectionState: "disconnected",
      recoveryState: { phase: "blocked", reason: "CONTROL_CONFLICT" }, remoteFailure: failure }));
    expect(native.status).toHaveBeenCalledWith(proxy);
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
