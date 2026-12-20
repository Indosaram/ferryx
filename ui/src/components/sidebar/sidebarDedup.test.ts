import { describe, expect, it } from "vitest";
import type { RegisteredProject } from "../../lib/tauri";
import type { SshHost } from "../../lib/sshHosts";
import type { Worktree } from "../../lib/types";
import type { RemoteHostState } from "../../state/remoteHostStore";
import { deduplicateSidebarProjects, normalizeMachineToken, resolveSshHostToPairedHost } from "./sidebarDedup";
import { buildSidebarModel } from "./sidebarModel";
import { groupWorktreesByProject } from "./sidebarRows";

const proHostId = "https://relay.ferryx.dev/host/machine-pro";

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
    },
  },
  activeHostId: proHostId,
  discovering: false,
  nativeStatus: "ready",
  machineFeaturesEnabled: true,
};

const sshHosts: SshHost[] = [
  { id: "tailscale:nYr", label: "indoui-macbookpro-3.taila0cef2.ts.net", hostname: "100.110.225.110", source: "tailscale", authMethod: "agent" },
  { id: "ssh-macbook-pro", label: "macbook-pro", hostname: "100.110.225.110", username: "indo", source: "manual", authMethod: "agent" },
  { id: "ssh-omarchy", label: "omarchy", hostname: "100.91.254.71", username: "indo", source: "manual", authMethod: "agent" },
];

// The pairedDaemon variant requires a sibling remoteWorkspaceId, so this helper builds only the
// target shapes that stand on their own; pairedProject() below adds the remote id.
type StandaloneTarget = Extract<RegisteredProject, { remoteWorkspaceId?: never }>["target"];

const project = (workspaceId: string, repoRoot: string, target: StandaloneTarget): RegisteredProject => ({
  workspaceId,
  repoRoot,
  gitRoot: repoRoot,
  gitCommonDir: `${repoRoot}/.git`,
  target,
});

const mainWorktree = (path: string, workspaceId: string): Worktree => ({
  workspaceId,
  path,
  head: "abc123",
  branch: "main",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
});

describe("sidebarDedup", () => {
  const pairedProject = (workspaceId: string, repoRoot: string, remoteWorkspaceId: string): RegisteredProject => ({
    workspaceId,
    repoRoot,
    gitRoot: repoRoot,
    gitCommonDir: `${repoRoot}/.git`,
    target: { kind: "pairedDaemon", hostId: proHostId },
    remoteWorkspaceId,
  });

  it("normalizes .local and Tailscale DNS suffixes", () => {
    expect(normalizeMachineToken("Indoui-MacBookPro-3.local")).toBe("indoui-macbookpro-3");
    expect(normalizeMachineToken("indoui-macbookpro-3.taila0cef2.ts.net")).toBe("indoui-macbookpro-3");
  });

  it("links sibling SSH hosts sharing the matched Tailscale IP to the paired host", () => {
    const map = resolveSshHostToPairedHost(sshHosts, remoteState);
    expect(map.get("tailscale:nYr")).toBe(proHostId);
    expect(map.get("ssh-macbook-pro")).toBe(proHostId);
    expect(map.get("ssh-omarchy")).toBeUndefined();
  });

  it("drops duplicate SSH projects that match a paired project on the same host and path", () => {
    const projects: RegisteredProject[] = [
      pairedProject("daemon:noveling", "/Volumes/T9-Mac/Noveling/noveling", "w1"),
      project("ssh:noveling", "/Volumes/T9-Mac/Noveling/noveling/", { kind: "ssh", hostId: "ssh-macbook-pro" }),
      project("ssh:only-on-ssh", "/Volumes/T9-Mac/only-ssh", { kind: "ssh", hostId: "ssh-macbook-pro" }),
      project("ssh:omarchy", "/home/indo/ferryx", { kind: "ssh", hostId: "ssh-omarchy" }),
    ];
    const deduped = deduplicateSidebarProjects(projects, sshHosts, remoteState);
    expect(deduped.map((p) => p.workspaceId)).toEqual([
      "daemon:noveling",
      "ssh:only-on-ssh",
      "ssh:omarchy",
    ]);
  });

  it("respects an explicit sshHostId on the paired host", () => {
    const explicitState: RemoteHostState = {
      ...remoteState,
      hosts: {
        [proHostId]: { ...remoteState.hosts[proHostId], name: "Custom Name", displayName: "Custom Name", sshHostId: "ssh-macbook-pro" },
      },
    };
    const projects: RegisteredProject[] = [
      pairedProject("daemon:ferryx", "/Volumes/T9-Mac/project/ferryx", "w2"),
      project("ssh:ferryx", "/Volumes/T9-Mac/project/ferryx", { kind: "ssh", hostId: "ssh-macbook-pro" }),
    ];
    expect(deduplicateSidebarProjects(projects, sshHosts, explicitState).map((p) => p.workspaceId)).toEqual(["daemon:ferryx"]);
  });

  it("maps only the linked tunnel, not another port on the same address", () => {
    const tunnelHostId = "https://relay.ferryx.dev/host/machine-a";
    const tunnelState: RemoteHostState = {
      ...remoteState,
      hosts: {
        [tunnelHostId]: { ...remoteState.hosts[proHostId], hostId: tunnelHostId, machineId: "machine-a", name: "host-a", displayName: "host-a", sshHostId: "t1" },
      },
    };
    const tunnels: SshHost[] = [
      { id: "t1", label: "tunnel-a", hostname: "127.0.0.1", port: 2201, source: "manual", authMethod: "agent" },
      { id: "t2", label: "tunnel-b", hostname: "127.0.0.1", port: 2202, source: "manual", authMethod: "agent" },
    ];
    expect([...resolveSshHostToPairedHost(tunnels, tunnelState)]).toEqual([["t1", tunnelHostId]]);
    const projects: RegisteredProject[] = [
      {
        workspaceId: "daemon:app",
        repoRoot: "/srv/app",
        gitRoot: "/srv/app",
        gitCommonDir: "/srv/app/.git",
        target: { kind: "pairedDaemon", hostId: tunnelHostId },
        remoteWorkspaceId: "w3",
      },
      project("ssh:t1-app", "/srv/app", { kind: "ssh", hostId: "t1" }),
      project("ssh:t2-app", "/srv/app", { kind: "ssh", hostId: "t2" }),
    ];
    expect(deduplicateSidebarProjects(projects, tunnels, tunnelState).map((p) => p.workspaceId)).toEqual(["daemon:app", "ssh:t2-app"]);
  });

  it("buildSidebarModel renders one merged row and displays the active route badge (SSH/Direct/Relay)", () => {
    const projects: RegisteredProject[] = [
      pairedProject("daemon:ferryx", "/Volumes/T9-Mac/project/ferryx", "w2"),
      project("ssh:ferryx", "/Volumes/T9-Mac/project/ferryx", { kind: "ssh", hostId: "ssh-macbook-pro" }),
    ];
    const model = buildSidebarModel({
      source: "desktop",
      generatedAt: "",
      projects,
      activeProjectId: "daemon:ferryx",
      worktrees: [],
      inactiveProjectWorktrees: {},
      hosts: sshHosts,
      remoteState,
      reachability: () => ({ supported: true, entry: { hostId: proHostId, generation: "1", state: "online", checkedAtMs: 1, lastError: null } }),
      route: () => ({ supported: true, entry: { hostId: proHostId, state: "ssh" } }),
      worktreeOrder: {},
      collapsedGroupIds: new Set(),
      advancedFeatures: false,
      listingFailures: {},
    });
    expect(model.projects).toHaveLength(1);
    expect(model.projects[0].primaryWorkspaceId).toBe("daemon:ferryx");
    expect(model.projects[0].status?.label).toBe("SSH");
    expect(model.projects[0].worktrees).toHaveLength(1);
  });

  it("preserves protectedWorkspaceIds (live SSH PTY holdover) consistently across dedup, buildSidebarModel, and groupWorktreesByProject", () => {
    const projects: RegisteredProject[] = [
      pairedProject("daemon:5e8f", "/Volumes/T9-Mac/project/ferryx", "w2"),
      project("ssh:a2e5", "/Volumes/T9-Mac/project/ferryx", { kind: "ssh", hostId: "ssh-macbook-pro" }),
    ];
    const protectedIds = new Set(["ssh:a2e5"]);

    expect(
      deduplicateSidebarProjects(projects, sshHosts, remoteState, protectedIds).map((p) => p.workspaceId),
    ).toEqual(["daemon:5e8f", "ssh:a2e5"]);

    const rowsInput = {
      projects,
      activeProjectId: "ssh:a2e5",
      worktrees: [],
      inactiveProjectWorktrees: {
        "daemon:5e8f": [mainWorktree("/Volumes/T9-Mac/project/ferryx", "daemon:5e8f")],
        "ssh:a2e5": [mainWorktree("/Volumes/T9-Mac/project/ferryx", "ssh:a2e5")],
      },
      hosts: sshHosts,
      remoteState,
      reachability: () => ({ supported: true, entry: { hostId: proHostId, generation: "1", state: "online" as const, checkedAtMs: 1, lastError: null } }),
      protectedWorkspaceIds: protectedIds,
    };

    const grouped = groupWorktreesByProject(rowsInput);
    expect([...grouped.values()].flat().map((w) => w.workspaceId)).toEqual(["daemon:5e8f", "ssh:a2e5"]);

    const model = buildSidebarModel({
      ...rowsInput,
      source: "desktop",
      generatedAt: "",
      worktreeOrder: {},
      collapsedGroupIds: new Set(),
      advancedFeatures: false,
      listingFailures: {},
    });
    expect(model.projects.flatMap((p) => p.worktrees.map((w) => w.workspaceId))).toEqual(["daemon:5e8f", "ssh:a2e5"]);
  });
});
