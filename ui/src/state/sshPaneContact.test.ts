import { afterEach, expect, it, vi } from "vitest";
import { isMachineOffline, noteMachineFailure, onMachineReturned, resetMachineContactForTests, sshMachineKey } from "../lib/machineContact";
import { OWNER_ENDED_REASON } from "../lib/paneContinuity";
import type { RegisteredProject, TerminalSession } from "../lib/types";
import { watchSshPaneContact } from "./sshPaneContact";
import { clearWorkspaceSnapshot, setWorkspaceSnapshot } from "./workspaceSnapshotCache";
import type { WorkspaceState } from "./workspaceStore";

const project: RegisteredProject = { workspaceId: "ssh:repo", repoRoot: "/srv/repo", gitRoot: "/srv/repo", target: { kind: "ssh", hostId: "build" } };
let stop = () => {};
afterEach(() => { stop(); clearWorkspaceSnapshot(); resetMachineContactForTests(); });

function show(...states: NonNullable<TerminalSession["remoteConnectionState"]>[]) {
  const sessions = Object.fromEntries(states.map((remoteConnectionState, index) =>
    [`pane-${index}`, { id: `pane-${index}`, backendSessionId: `daemon-session:${index}`, lifecycle: "running", remoteConnectionState }]));
  setWorkspaceSnapshot(project.workspaceId, { sessions } as unknown as WorkspaceState);
}

it("takes an SSH machine as offline from the loss of its last connected pane until a pane is back", () => {
  stop = watchSshPaneContact(() => [project]);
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
  stop = watchSshPaneContact(() => [project]);
  show("connected");
  show("reconnecting");
  expect(isMachineOffline(sshMachineKey("build"))).toBe(true);
  setWorkspaceSnapshot(project.workspaceId, { sessions: {
    "pane-0": { id: "pane-0", backendSessionId: "daemon-session:0", lifecycle: "running", ...after },
  } } as unknown as WorkspaceState);
  expect(isMachineOffline(sshMachineKey("build"))).toBe(offline);
});

it("takes the machine as offline for a second pane that drops after another one ended", () => {
  stop = watchSshPaneContact(() => [project]);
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
  stop = watchSshPaneContact(() => [project]);
  show("connected");
  setWorkspaceSnapshot(project.workspaceId, { sessions: {
    "pane-0": { id: "pane-0", backendSessionId: null, lifecycle: "exited", remoteConnectionState: "expired" },
    "pane-new": { id: "pane-new", backendSessionId: "daemon-session:new", lifecycle: "starting", remoteConnectionState: "reconnecting" },
  } } as unknown as WorkspaceState);
  expect(isMachineOffline(sshMachineKey("build"))).toBe(false);
});

it("keeps a machine with a connected pane online when a listing there runs out of time", () => {
  stop = watchSshPaneContact(() => [project]);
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
