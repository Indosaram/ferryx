import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { isMachineOffline, noteMachineFailure, onMachineReturned, resetMachineContactForTests, sshMachineKey } from "../lib/machineContact";
import { OWNER_ENDED_REASON } from "../lib/paneContinuity";
import { pairedRecoveryStatus } from "../lib/sshRecovery";
import type { PairedSessionStatus, RegisteredProject, TerminalSession } from "../lib/types";
import { watchSshPaneContact } from "./sshPaneContact";
import { clearWorkspaceSnapshot, setWorkspaceSnapshot } from "./workspaceSnapshotCache";
import { createInitialState, workspaceReducer, type WorkspaceAction, type WorkspaceState } from "./workspaceStore";

const project: RegisteredProject = { workspaceId: "ssh:repo", repoRoot: "/srv/repo", gitRoot: "/srv/repo", target: { kind: "ssh", hostId: "build" } };
const noAnswer = { code: "IO_ERROR", message: "SSH operation timed out", details: { stage: "transport" } };
const listWorktrees = vi.fn<(workspaceId: string) => Promise<unknown>>();
let stop = () => {};
beforeEach(() => { listWorktrees.mockReset().mockRejectedValue(noAnswer); });
afterEach(() => { stop(); clearWorkspaceSnapshot(); resetMachineContactForTests(); });

function show(...states: NonNullable<TerminalSession["remoteConnectionState"]>[]) {
  const sessions = Object.fromEntries(states.map((remoteConnectionState, index) =>
    [`pane-${index}`, { id: `pane-${index}`, backendSessionId: `daemon-session:${index}`, lifecycle: "running", remoteConnectionState }]));
  setWorkspaceSnapshot(project.workspaceId, { sessions } as unknown as WorkspaceState);
}

it("takes an SSH machine as offline from the loss of its last connected pane until a pane is back", () => {
  stop = watchSshPaneContact(() => [project], listWorktrees);
  const isOffline = () => isMachineOffline(sshMachineKey("build"));
  show("reconnecting", "reconnecting");
  expect(isOffline()).toBe(false);
  show("connected", "connected");
  show("reconnecting", "connected");
  expect(isOffline()).toBe(false);
  show("reconnecting", "reconnecting");
  expect(isOffline()).toBe(true);
  show("connected", "reconnecting");
  expect(isOffline()).toBe(false);
});

it.each<[string, Partial<TerminalSession>, boolean]>([
  ["its recorded end", { lifecycle: "exited", remoteConnectionState: "disconnected", continuity: { state: "none", owned: true, reason: OWNER_ENDED_REASON } }, false],
  ["the end an older owner tells", { lifecycle: "exited", remoteConnectionState: "expired", backendSessionId: null }, false],
  ["no word of the machine", { remoteConnectionState: "reconnecting" }, true],
  ["a session the local daemon misses", { lifecycle: "exited", remoteConnectionState: undefined, remoteFailure: { kind: "missing", message: "" } }, true],
])("after the only SSH pane lost its connection, %s decides whether the machine is offline", (_name, after, offline) => {
  stop = watchSshPaneContact(() => [project], listWorktrees);
  show("connected");
  show("reconnecting");
  expect(isMachineOffline(sshMachineKey("build"))).toBe(true);
  setWorkspaceSnapshot(project.workspaceId, { sessions: {
    "pane-0": { id: "pane-0", backendSessionId: "daemon-session:0", lifecycle: "running", ...after },
  } } as unknown as WorkspaceState);
  expect(isMachineOffline(sshMachineKey("build"))).toBe(offline);
});

it("takes the machine as offline for a second pane that drops after another one ended", () => {
  stop = watchSshPaneContact(() => [project], listWorktrees);
  const isOffline = () => isMachineOffline(sshMachineKey("build"));
  const ended = { id: "pane-0", backendSessionId: null, lifecycle: "exited", remoteConnectionState: "expired" };
  const other = (remoteConnectionState: string) => setWorkspaceSnapshot(project.workspaceId, { sessions: {
    "pane-0": ended, "pane-1": { id: "pane-1", backendSessionId: "daemon-session:1", lifecycle: "running", remoteConnectionState },
  } } as unknown as WorkspaceState);
  show("connected", "connected");
  show("reconnecting", "disconnected");
  other("disconnected");
  expect(isOffline()).toBe(false);
  other("reconnecting");
  expect(isOffline()).toBe(true);
});

it("takes no pane that was never connected for the loss of the machine after another one ended", () => {
  stop = watchSshPaneContact(() => [project], listWorktrees);
  show("connected");
  setWorkspaceSnapshot(project.workspaceId, { sessions: {
    "pane-0": { id: "pane-0", backendSessionId: null, lifecycle: "exited", remoteConnectionState: "expired" },
    "pane-new": { id: "pane-new", backendSessionId: "daemon-session:new", lifecycle: "starting", remoteConnectionState: "reconnecting" },
  } } as unknown as WorkspaceState);
  expect(isMachineOffline(sshMachineKey("build"))).toBe(false);
});

it("keeps a machine with a connected pane online when a listing there runs out of time", () => {
  stop = watchSshPaneContact(() => [project], listWorktrees);
  const returned = vi.fn();
  const stopReturned = onMachineReturned(returned);
  const key = sshMachineKey("build");
  const timeOut = () => noteMachineFailure(key, { code: "IO_ERROR", message: "SSH operation timed out", details: { stage: "transport" } });
  show("connected");
  timeOut();
  expect(isMachineOffline(key)).toBe(false);
  // Nothing came back, so the slow listing is not sent again at once.
  expect(returned).not.toHaveBeenCalled();
  show("reconnecting");
  expect(isMachineOffline(key)).toBe(true);
  stopReturned();
});

const pane = { sessionId: "pane-0", backendSessionId: "daemon-session:0" };
const status = (paired: Partial<PairedSessionStatus>): WorkspaceAction => ({
  type: "SESSION_REMOTE_STATUS",
  status: pairedRecoveryStatus(pane.backendSessionId, { state: "expired", generation: 1, failure: null, ...paired }),
});
const refused = (message: string) => ({ kind: "disconnected" as const, message });

/** Shows the only pane of the project as the real store leaves it after each action. */
function openOnlyPane() {
  let state: WorkspaceState = { ...createInitialState([], project.workspaceId), sessions: {
    "pane-0": { id: "pane-0", workspaceId: project.workspaceId, cwd: "/srv/repo", backendSessionId: pane.backendSessionId, lifecycle: "running" } as TerminalSession,
  } };
  const apply = (action: WorkspaceAction) => {
    state = workspaceReducer(state, action);
    setWorkspaceSnapshot(project.workspaceId, state);
  };
  apply(status({ state: "connected" }));
  return { apply, session: () => state.sessions["pane-0"] };
}

it.each<[string, WorkspaceAction]>([
  ["the exit its machine tells", status({})],
  ["an attach its machine refuses because the session is over", status({ failure: { kind: "expired", message: "SESSION_EXPIRED" } })],
  ["an end its machine recorded", status({ failure: refused("SESSION_NOT_FOUND"), endedOnTarget: "ended" })],
  ["a restore that failed", status({ failure: refused("SESSION_NOT_FOUND"), continuity: { state: "failed", owned: true } })],
  ["the exit of an older owner", { type: "REMOTE_SESSION_EXITED", ...pane }],
  ["the recorded end in the machine's list", { type: "REMOTE_SESSION_GONE", ...pane, endRecorded: true }],
  ["another desktop that controls it", status({ state: "disconnected", failure: refused("CONTROL_CONFLICT") })],
])("shows the machine as reachable after %s", (_name, end) => {
  stop = watchSshPaneContact(() => [project], listWorktrees);
  const only = openOnlyPane();
  only.apply(status({ state: "reconnecting" }));
  expect(isMachineOffline(sshMachineKey("build"))).toBe(true);
  only.apply(end);
  expect(isMachineOffline(sshMachineKey("build"))).toBe(false);
  expect(listWorktrees).not.toHaveBeenCalled();
});

it("keeps the machine offline when the way to it fails for good", () => {
  stop = watchSshPaneContact(() => [project], listWorktrees);
  const only = openOnlyPane();
  only.apply(status({ state: "reconnecting" }));
  only.apply(status({ state: "disconnected", failure: { kind: "network", message: "No route to host" } }));
  expect(isMachineOffline(sshMachineKey("build"))).toBe(true);
});

it("takes an ended pane for the machine's answer while another one still waits", () => {
  stop = watchSshPaneContact(() => [project], listWorktrees);
  show("connected", "connected");
  show("reconnecting", "reconnecting");
  show("expired", "reconnecting");
  expect(isMachineOffline(sshMachineKey("build"))).toBe(false);
});

it.each([["answers", true], ["does not answer", false]] as const)(
  "asks a machine whose last lost pane was closed, and it %s", async (_name, isThere) => {
    const answer = isThere ? Promise.resolve([]) : Promise.reject(noAnswer);
    listWorktrees.mockReturnValue(answer);
    stop = watchSshPaneContact(() => [project], listWorktrees);
    show("connected");
    show("reconnecting");
    show();
    expect(listWorktrees).toHaveBeenCalledExactlyOnceWith(project.workspaceId);
    expect(isMachineOffline(sshMachineKey("build"))).toBe(true);
    await answer.catch(() => undefined);
    expect(isMachineOffline(sshMachineKey("build"))).toBe(!isThere);
  });

it("says nothing about a machine whose pane had ended before the first contact", () => {
  stop = watchSshPaneContact(() => [project], listWorktrees);
  show("reconnecting");
  show("expired");
  expect(isMachineOffline(sshMachineKey("build"))).toBe(false);
  expect(listWorktrees).not.toHaveBeenCalled();
});
