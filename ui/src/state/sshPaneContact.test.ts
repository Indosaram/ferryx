import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { canAskMachine, isMachineOffline, machineLossCount, machineRefusalCount, noteMachineAnswered, noteMachineFailure, onMachineReturned, resetMachineContactForTests, sshMachineKey } from "../lib/machineContact";
import { OWNER_ENDED_REASON } from "../lib/paneContinuity";
import { pairedRecoveryStatus } from "../lib/sshRecovery";
import type { PairedSessionStatus, RegisteredProject, TerminalSession } from "../lib/types";
import { deferred } from "../mail/app/test/deferred";
import { STILL_WAITING_MS, watchSshPaneContact } from "./sshPaneContact";
import { clearWorkspaceSnapshot, setWorkspaceSnapshot } from "./workspaceSnapshotCache";
import { createInitialState, workspaceReducer, type WorkspaceAction, type WorkspaceState } from "./workspaceStore";

const project: RegisteredProject = { workspaceId: "ssh:repo", repoRoot: "/srv/repo", gitRoot: "/srv/repo", target: { kind: "ssh", hostId: "build" } };
const noAnswer = { code: "IO_ERROR", message: "SSH operation timed out", details: { stage: "transport" } };
const listWorktrees = vi.fn<(workspaceId: string) => Promise<unknown>>();
let stop = () => {};
beforeEach(() => { listWorktrees.mockReset().mockRejectedValue(noAnswer); });
afterEach(() => { stop(); vi.useRealTimers(); clearWorkspaceSnapshot(); resetMachineContactForTests(); });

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

it.each([
  "OWNER_UNAVAILABLE", "PAIRED_HOST_STALE_GENERATION", "STALE_GENERATION", "PAIRED_HOST_UNAUTHORIZED",
  "PAIRED_HOST_WRONG_MACHINE", "A_CODE_OF_A_LATER_VERSION",
])("keeps an unreachable machine offline, without flicker, when the local daemon reports %s", (code) => {
  const returned = vi.fn();
  const stopReturned = onMachineReturned(returned);
  stop = watchSshPaneContact(() => [project], listWorktrees);
  const only = openOnlyPane();
  for (let attempt = 0; attempt < 3; attempt += 1) {
    only.apply(status({ state: "reconnecting" }));
    expect(isMachineOffline(sshMachineKey("build"))).toBe(true);
    only.apply(status({ state: "disconnected", failure: refused(code) }));
    expect(isMachineOffline(sshMachineKey("build"))).toBe(true);
  }
  expect(returned).not.toHaveBeenCalled();
  // One question per loss, or every attempt would be another login.
  expect(listWorktrees).toHaveBeenCalledTimes(1);
  stopReturned();
});

it("clears the sign when the machine answers the question a local failure left open", async () => {
  const answer = Promise.resolve([]);
  listWorktrees.mockReturnValue(answer);
  stop = watchSshPaneContact(() => [project], listWorktrees);
  const only = openOnlyPane();
  only.apply(status({ state: "reconnecting" }));
  only.apply(status({ state: "disconnected", failure: refused("PAIRED_HOST_STALE_GENERATION") }));
  await answer;
  expect(isMachineOffline(sshMachineKey("build"))).toBe(false);
});

it("counts a pane as lost again when it still waits a while after another one's end", () => {
  vi.useFakeTimers();
  stop = watchSshPaneContact(() => [project], listWorktrees);
  const isOffline = () => isMachineOffline(sshMachineKey("build"));
  show("connected", "connected");
  show("reconnecting", "reconnecting");
  show("expired", "reconnecting");
  vi.advanceTimersByTime(STILL_WAITING_MS - 1);
  expect(isOffline()).toBe(false);
  vi.advanceTimersByTime(1);
  expect(isOffline()).toBe(true);
  show("expired", "connected");
  expect(isOffline()).toBe(false);
});

it("does not count a pane that reconnected after another one's end", () => {
  vi.useFakeTimers();
  stop = watchSshPaneContact(() => [project], listWorktrees);
  show("connected", "connected");
  show("reconnecting", "reconnecting");
  show("expired", "reconnecting");
  show("expired", "connected");
  vi.advanceTimersByTime(STILL_WAITING_MS);
  expect(isMachineOffline(sshMachineKey("build"))).toBe(false);
});

const other: RegisteredProject = { ...project, workspaceId: "ssh:other", repoRoot: "/srv/other", gitRoot: "/srv/other" };
const showOther = (remoteConnectionState: NonNullable<TerminalSession["remoteConnectionState"]>) =>
  setWorkspaceSnapshot(other.workspaceId, { sessions: {
    "pane-0": { id: "pane-0", backendSessionId: "daemon-session:other", lifecycle: "running", remoteConnectionState },
  } } as unknown as WorkspaceState);

it("ignores an old listing of one project once a pane of another project on the same machine is lost", async () => {
  const listing = deferred<unknown>();
  listWorktrees.mockReturnValue(listing.promise);
  stop = watchSshPaneContact(() => [project, other], listWorktrees);
  show("connected");
  show("reconnecting");
  show();
  expect(listWorktrees).toHaveBeenCalledExactlyOnceWith(project.workspaceId);
  showOther("connected");
  showOther("reconnecting");
  listing.resolve([]);
  await listing.promise;
  expect(isMachineOffline(sshMachineKey("build"))).toBe(true);
});

it("ignores a listing that failed after the machine had answered something else", async () => {
  const listing = deferred<unknown>();
  listWorktrees.mockReturnValue(listing.promise);
  stop = watchSshPaneContact(() => [project], listWorktrees);
  show("connected");
  show("reconnecting");
  show();
  noteMachineAnswered(sshMachineKey("build"));
  listing.reject(noAnswer);
  await listing.promise.catch(() => undefined);
  expect(isMachineOffline(sshMachineKey("build"))).toBe(false);
});

it("does not log in by itself after a refused login until a request of the person gets through", () => {
  stop = watchSshPaneContact(() => [project], listWorktrees);
  const key = sshMachineKey("build");
  const closeLostPane = () => { show("connected"); show("reconnecting"); show(); };
  noteMachineFailure(key, { code: "IO_ERROR", message: "failed", details: { exitCode: 255, stderr: "Permission denied (publickey)." } });
  closeLostPane();
  expect(listWorktrees).not.toHaveBeenCalled();
  noteMachineAnswered(key);
  closeLostPane();
  expect(listWorktrees).toHaveBeenCalledTimes(1);
});

it("keeps a refused login when a request sent before it succeeds late", () => {
  const key = sshMachineKey("build");
  const [lossCount, refusalCount] = [machineLossCount(key), machineRefusalCount(key)];
  noteMachineFailure(key, { code: "IO_ERROR", message: "failed", details: { exitCode: 255, stderr: "Permission denied (publickey)." } });
  noteMachineAnswered(key, lossCount, refusalCount);
  expect(canAskMachine(key)).toBe(false);
  noteMachineAnswered(key, lossCount, machineRefusalCount(key));
  expect(canAskMachine(key)).toBe(true);
});

it("keeps a login refused while the machine was being asked", async () => {
  const listing = deferred<unknown>();
  listWorktrees.mockReturnValue(listing.promise);
  stop = watchSshPaneContact(() => [project], listWorktrees);
  const key = sshMachineKey("build");
  show("connected");
  show("reconnecting");
  show();
  expect(listWorktrees).toHaveBeenCalledTimes(1);
  noteMachineFailure(key, { code: "IO_ERROR", message: "failed", details: { exitCode: 255, stderr: "Permission denied (publickey)." } });
  listing.resolve([]);
  await listing.promise;
  expect(canAskMachine(key)).toBe(false);
});

it("remembers a refused login that is told only after a newer loss", async () => {
  const listing = deferred<unknown>();
  listWorktrees.mockReturnValue(listing.promise);
  stop = watchSshPaneContact(() => [project], listWorktrees);
  const losePane = () => { show("connected"); show("reconnecting"); };
  losePane();
  show();
  expect(listWorktrees).toHaveBeenCalledTimes(1);
  losePane();
  listing.reject({ code: "IO_ERROR", message: "failed", details: { exitCode: 255, stderr: "Permission denied (publickey)." } });
  await listing.promise.catch(() => undefined);
  show();
  expect(isMachineOffline(sshMachineKey("build"))).toBe(true);
  expect(listWorktrees).toHaveBeenCalledTimes(1);
});

it("keeps the sign when an ordinary listing sent before the loss answers late", () => {
  stop = watchSshPaneContact(() => [project], listWorktrees);
  const key = sshMachineKey("build");
  show("connected");
  const lossCount = machineLossCount(key);
  show("reconnecting");
  noteMachineAnswered(key, lossCount);
  expect(isMachineOffline(key)).toBe(true);
  noteMachineFailure(key, { code: "NOT_FOUND", message: "no such repository" }, lossCount);
  expect(isMachineOffline(key)).toBe(true);
});

it("raises the sign again for a pane that still waits after an ordinary listing cleared it", () => {
  vi.useFakeTimers();
  stop = watchSshPaneContact(() => [project], listWorktrees);
  const key = sshMachineKey("build");
  show("connected");
  show("reconnecting");
  noteMachineAnswered(key);
  expect(isMachineOffline(key)).toBe(false);
  vi.advanceTimersByTime(STILL_WAITING_MS);
  expect(isMachineOffline(key)).toBe(true);
});
