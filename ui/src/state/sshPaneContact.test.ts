import { afterEach, expect, it } from "vitest";
import { isMachineOffline, resetMachineContactForTests, sshMachineKey } from "../lib/machineContact";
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
