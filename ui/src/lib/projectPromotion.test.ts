import { describe, expect, it } from "vitest";
import type { RegisteredProject } from "./tauri";
import type { TerminalLifecycle, TerminalSession } from "./types";
import type { SshHost } from "./sshHosts";
import type { RemoteHostState } from "../state/remoteHostStore";
import {
  applyProjectPromotion,
  findPromotableSshProjects,
  hasLiveWorkspaceSessions,
} from "./projectPromotion";

const proHostId = "79b83fa8-1111-2222-3333-444455556666";

const remoteState: RemoteHostState = {
  hosts: {
    [proHostId]: {
      hostId: proHostId,
      name: "Indoui-MacBookPro-3",
      displayName: "Indoui-MacBookPro-3",
      address: "https://relay.ferryx.dev",
      relayOrigin: "https://relay.ferryx.dev",
      machineId: "machine-pro",
      transport: "relay",
      authStatus: "paired",
      grantScope: "machine",
      generation: "1",
      online: true,
      sshHostId: "ssh-macbook-pro",
    },
  },
  activeHostId: proHostId,
  discovering: false,
  nativeStatus: "ready",
  machineFeaturesEnabled: true,
};

const sshHosts: SshHost[] = [
  {
    id: "ssh-macbook-pro",
    label: "macbook-pro",
    hostname: "100.110.225.110",
    username: "indo",
    source: "manual",
    authMethod: "agent",
  },
  {
    id: "ssh-omarchy",
    label: "omarchy",
    hostname: "100.91.254.71",
    username: "indo",
    source: "manual",
    authMethod: "agent",
  },
];

const pairedProject = (
  workspaceId: string,
  repoRoot: string,
  remoteWorkspaceId = "remote-ferryx",
): RegisteredProject => ({
  workspaceId,
  repoRoot,
  gitRoot: repoRoot,
  gitCommonDir: `${repoRoot}/.git`,
  target: { kind: "pairedDaemon", hostId: proHostId },
  remoteWorkspaceId,
});

const sshProject = (
  workspaceId: string,
  repoRoot: string,
  hostId: string,
): RegisteredProject => ({
  workspaceId,
  repoRoot,
  gitRoot: repoRoot,
  gitCommonDir: `${repoRoot}/.git`,
  target: { kind: "ssh", hostId },
});

const sessionWithLifecycle = (id: string, lifecycle: TerminalLifecycle): TerminalSession => ({
  id,
  cwd: "/Volumes/T9-Mac/project/ferryx",
  workspaceId: "ssh:a2e5",
  worktree: null,
  backendSessionId: null,
  lifecycle,
});

describe("hasLiveWorkspaceSessions", () => {
  it("returns false for undefined or empty sessions", () => {
    expect(hasLiveWorkspaceSessions(undefined)).toBe(false);
    expect(hasLiveWorkspaceSessions({})).toBe(false);
  });

  it("treats both exited and failed as non-live terminal states", () => {
    expect(
      hasLiveWorkspaceSessions({
        s1: sessionWithLifecycle("s1", "exited"),
        s2: sessionWithLifecycle("s2", "failed"),
      }),
    ).toBe(false);
  });

  it.each<TerminalLifecycle>(["starting", "working", "waiting", "running"])(
    "treats %s as a live session",
    (lifecycle) => {
      expect(
        hasLiveWorkspaceSessions({
          dead: sessionWithLifecycle("dead", "failed"),
          live: sessionWithLifecycle("live", lifecycle),
        }),
      ).toBe(true);
    },
  );
});

describe("findPromotableSshProjects & applyProjectPromotion", () => {
  it("promotes duplicate ssh:* immediately when no live sessions exist and migrates state", () => {
    const daemon = pairedProject("daemon:5e8f", "/Volumes/T9-Mac/project/ferryx");
    const ssh = sshProject("ssh:a2e5", "/Volumes/T9-Mac/project/ferryx/", "ssh-macbook-pro");
    const unpaired = sshProject("ssh:omarchy", "/home/indo/ferryx", "ssh-omarchy");

    const plan = findPromotableSshProjects(
      [daemon, ssh, unpaired],
      [daemon, ssh, unpaired],
      sshHosts,
      remoteState,
      new Set(),
    );
    expect([...plan.remaps]).toEqual([["ssh:a2e5", "daemon:5e8f"]]);
    expect(plan.holdoverSshIds.size).toBe(0);

    const applied = applyProjectPromotion(
      {
        localProjects: [daemon, ssh, unpaired],
        activeProjectId: "ssh:a2e5",
        worktreeOrder: {
          "ssh:a2e5": ["ssh:a2e5:/Volumes/T9-Mac/project/ferryx", "ssh:a2e5:/wt/a"],
        },
        collapsedGroupIds: new Set(["ssh:a2e5", "ssh:omarchy"]),
      },
      plan.remaps,
    );

    expect(applied.changed).toBe(true);
    expect(applied.localProjects.map((p) => p.workspaceId)).toEqual(["daemon:5e8f", "ssh:omarchy"]);
    expect(applied.activeProjectId).toBe("daemon:5e8f");
    expect(applied.worktreeOrder).toEqual({
      "daemon:5e8f": ["daemon:5e8f:/Volumes/T9-Mac/project/ferryx", "daemon:5e8f:/wt/a"],
    });
    expect([...applied.collapsedGroupIds]).toEqual(["daemon:5e8f", "ssh:omarchy"]);

    // Idempotency on second run
    const plan2 = findPromotableSshProjects(
      applied.localProjects,
      applied.localProjects,
      sshHosts,
      remoteState,
      new Set(),
    );
    expect(plan2.remaps.size).toBe(0);
    const applied2 = applyProjectPromotion(applied, plan2.remaps);
    expect(applied2.changed).toBe(false);
  });

  it("holds over ssh:* with live PTYs without mutating state", () => {
    const daemon = pairedProject("daemon:5e8f", "/Volumes/T9-Mac/project/ferryx");
    const ssh = sshProject("ssh:a2e5", "/Volumes/T9-Mac/project/ferryx", "ssh-macbook-pro");

    const plan = findPromotableSshProjects(
      [daemon, ssh],
      [daemon, ssh],
      sshHosts,
      remoteState,
      new Set(["ssh:a2e5"]),
    );
    expect(plan.remaps.size).toBe(0);
    expect([...plan.holdoverSshIds]).toEqual(["ssh:a2e5"]);

    const applied = applyProjectPromotion(
      {
        localProjects: [daemon, ssh],
        activeProjectId: "ssh:a2e5",
        worktreeOrder: { "ssh:a2e5": ["ssh:a2e5:/Volumes/T9-Mac/project/ferryx"] },
        collapsedGroupIds: new Set(),
      },
      plan.remaps,
    );
    expect(applied.changed).toBe(false);
    expect(applied.localProjects.map((p) => p.workspaceId)).toEqual(["daemon:5e8f", "ssh:a2e5"]);
    expect(applied.activeProjectId).toBe("ssh:a2e5");
  });

  it("matches local ssh:* against account-only daemon:* in targetProjects", () => {
    const accountOnlyDaemon = pairedProject("daemon:5e8f", "/Volumes/T9-Mac/project/ferryx");
    const localSsh = sshProject("ssh:a2e5", "/Volumes/T9-Mac/project/ferryx", "ssh-macbook-pro");

    const plan = findPromotableSshProjects(
      [localSsh],
      [accountOnlyDaemon, localSsh],
      sshHosts,
      remoteState,
      new Set(),
    );
    expect([...plan.remaps]).toEqual([["ssh:a2e5", "daemon:5e8f"]]);

    const applied = applyProjectPromotion(
      {
        localProjects: [localSsh],
        activeProjectId: "ssh:a2e5",
        worktreeOrder: {},
        collapsedGroupIds: new Set(),
      },
      plan.remaps,
    );
    expect(applied.changed).toBe(true);
    expect(applied.localProjects).toEqual([]);
    expect(applied.activeProjectId).toBe("daemon:5e8f");
  });

  it("preserves existing non-empty worktreeOrder[daemonId] and deduplicates merged entries & collapsedGroupIds", () => {
    const remaps = new Map([["ssh:a2e5", "daemon:5e8f"]]);
    const applied = applyProjectPromotion(
      {
        localProjects: [],
        activeProjectId: "daemon:5e8f",
        worktreeOrder: {
          "daemon:5e8f": ["daemon:5e8f:/wt/primary", "daemon:5e8f:/wt/shared"],
          "ssh:a2e5": ["ssh:a2e5:/wt/shared", "ssh:a2e5:/wt/extra"],
          "group:ferryx": ["ssh:a2e5:/wt/primary", "daemon:5e8f:/wt/primary"],
        },
        collapsedGroupIds: new Set(["daemon:5e8f", "ssh:a2e5"]),
      },
      remaps,
    );

    expect(applied.changed).toBe(true);
    expect(applied.worktreeOrder).toEqual({
      "daemon:5e8f": [
        "daemon:5e8f:/wt/primary",
        "daemon:5e8f:/wt/shared",
        "daemon:5e8f:/wt/extra",
      ],
      "group:ferryx": ["daemon:5e8f:/wt/primary"],
    });
    expect([...applied.collapsedGroupIds]).toEqual(["daemon:5e8f"]);
  });

  it("leaves unpaired SSH projects untouched", () => {
    const unpaired = sshProject("ssh:omarchy", "/home/indo/ferryx", "ssh-omarchy");
    const plan = findPromotableSshProjects([unpaired], [unpaired], sshHosts, remoteState, new Set());
    expect(plan.remaps.size).toBe(0);
    expect(plan.holdoverSshIds.size).toBe(0);
  });
});
