import { describe, expect, it } from "vitest";

import type { RegisteredProject, Worktree } from "../lib/types";
import { listShortcutWorktrees } from "./shortcutLadder";
import type { SshHost } from "../lib/sshHosts";
import type { RemoteHostState } from "./remoteHostStore";

function project(workspaceId: string, repoRoot: string, gitRoot: string | null = null): RegisteredProject {
  return { workspaceId, repoRoot, gitRoot, gitRemote: null, gitBranch: null, gitHead: null };
}

function sshProject(
  workspaceId: string,
  repoRoot: string,
  gitRoot: string | null = null,
  gitRemote: string | null = null,
  hostId = "host-b",
): RegisteredProject {
  return {
    workspaceId,
    repoRoot,
    gitRoot,
    gitRemote,
    gitBranch: null,
    gitHead: null,
    target: { kind: "ssh", hostId },
  };
}

function pairedProject(workspaceId: string, repoRoot: string, gitRoot: string | null = null): RegisteredProject {
  return {
    workspaceId,
    repoRoot,
    gitRoot,
    gitRemote: null,
    gitBranch: null,
    gitHead: null,
    target: { kind: "pairedDaemon", hostId: "host-c" },
    remoteWorkspaceId: "remote-1",
  };
}

function worktree(path: string, workspaceId?: string): Worktree {
  return {
    workspaceId,
    path,
    head: "abc123",
    branch: "main",
    bare: false,
    detached: false,
    locked: null,
    prunable: null,
  };
}

const projects = [
  project("ferryx", "/repo/ferryx"),
  project("mahoquot", "/repo/mahoquot"),
  project("noveling", "/repo/noveling"),
];

describe("listShortcutWorktrees", () => {
  it("numbers rows the same whatever order a refresh returns them in", () => {
    const ladderFor = (rows: Worktree[]) => listShortcutWorktrees({
      projects: projects.slice(0, 1),
      activeProjectId: "ferryx",
      activeWorktrees: rows,
    }).map((row) => row.path);
    const a = worktree("/repo/ferryx-wt/a");
    const b = worktree("/repo/ferryx-wt/b");
    const root = worktree("/repo/ferryx");

    expect(ladderFor([b, root, a])).toEqual(ladderFor([root, a, b]));
    expect(ladderFor([a, b, root])).toEqual(["/repo/ferryx", "/repo/ferryx-wt/a", "/repo/ferryx-wt/b"]);
  });

  it("follows the sidebar's drag order and lets the server lane order win", () => {
    const rows = [worktree("/repo/ferryx"), worktree("/repo/ferryx-wt/a"), worktree("/repo/ferryx-wt/b")];
    const dragged = listShortcutWorktrees({
      projects: projects.slice(0, 1),
      activeProjectId: "ferryx",
      activeWorktrees: rows,
      worktreeOrder: { ferryx: ["sidebar-worktree:ferryx:/repo/ferryx-wt/b", "sidebar-worktree:ferryx:/repo/ferryx"] },
    });
    expect(dragged.map((row) => row.path)).toEqual(["/repo/ferryx-wt/b", "/repo/ferryx", "/repo/ferryx-wt/a"]);
  });

  it("keeps collapsed projects on the ladder so digits still reach them", () => {
    const ladder = listShortcutWorktrees({
      projects,
      activeProjectId: "ferryx",
      activeWorktrees: [worktree("/repo/ferryx"), worktree("/repo/ferryx-wt/a")],
      inactiveProjectWorktrees: {
        mahoquot: [worktree("/repo/mahoquot")],
        noveling: [worktree("/repo/noveling")],
      },
    });

    expect(ladder.map((row) => row.path)).toEqual([
      "/repo/ferryx",
      "/repo/ferryx-wt/a",
      "/repo/mahoquot",
      "/repo/noveling",
    ]);
  });

  it("keeps a project on the ladder when no snapshot or listing has loaded", () => {
    const ladder = listShortcutWorktrees({
      projects,
      activeProjectId: "ferryx",
      activeWorktrees: [worktree("/repo/ferryx")],
      inactiveProjectWorktrees: {},
    });

    expect(ladder.map((row) => row.path)).toEqual([
      "/repo/ferryx",
      "/repo/mahoquot",
      "/repo/noveling",
    ]);
  });

  it("gives every worktree a tabless or tabbed state the same slot", () => {
    const withoutTabs = listShortcutWorktrees({
      projects: projects.slice(0, 2),
      activeProjectId: "ferryx",
      activeWorktrees: [worktree("/repo/ferryx")],
      inactiveProjectWorktrees: {},
    });
    const withTabs = listShortcutWorktrees({
      projects: projects.slice(0, 2),
      activeProjectId: "ferryx",
      activeWorktrees: [worktree("/repo/ferryx")],
      inactiveProjectWorktrees: { mahoquot: [worktree("/repo/mahoquot/wt-1")] },
    });

    expect(withoutTabs.map((row) => row.path)).toEqual(["/repo/ferryx", "/repo/mahoquot"]);
    expect(withTabs.map((row) => row.path)).toEqual(["/repo/ferryx", "/repo/mahoquot/wt-1"]);
  });

  it("adds an idle git project only once its listing arrives", () => {
    const gitProjects = [
      project("ferryx", "/repo/ferryx", "/repo/ferryx"),
      project("mahoquot", "/repo/mahoquot", "/repo/mahoquot"),
    ];

    const beforeListing = listShortcutWorktrees({
      projects: gitProjects,
      activeProjectId: "ferryx",
      activeWorktrees: [worktree("/repo/ferryx")],
      inactiveProjectWorktrees: {},
    });

    // No phantom row in front of the active project's first digit.
    expect(beforeListing.map((row) => row.path)).toEqual(["/repo/ferryx"]);

    const afterListing = listShortcutWorktrees({
      projects: gitProjects,
      activeProjectId: "ferryx",
      activeWorktrees: [worktree("/repo/ferryx")],
      inactiveProjectWorktrees: { mahoquot: [worktree("/repo/mahoquot"), worktree("/repo/mahoquot/wt-1")] },
    });

    // Digit 2 means mahoquot's root and never renumbers the active project's rows.
    expect(afterListing.map((row) => row.path)).toEqual([
      "/repo/ferryx",
      "/repo/mahoquot",
      "/repo/mahoquot/wt-1",
    ]);
  });

  it("caps each project's share so one project cannot take every digit", () => {
    const many = Array.from({ length: 12 }, (_, index) => worktree(`/repo/ferryx-wt/wt-${index + 1}`));
    const ladder = listShortcutWorktrees({
      projects: projects.slice(0, 2),
      activeProjectId: "ferryx",
      activeWorktrees: many,
      inactiveProjectWorktrees: { mahoquot: [worktree("/repo/mahoquot")] },
    });

    expect(ladder.length).toBeLessThanOrEqual(9);
    // Two projects share nine digits: four each, so mahoquot is still reachable at digit 5.
    expect(ladder.map((row) => row.path)).toEqual([
      // The sidebar's stable path order, which the digits follow.
      "/repo/ferryx-wt/wt-1",
      "/repo/ferryx-wt/wt-10",
      "/repo/ferryx-wt/wt-11",
      "/repo/ferryx-wt/wt-12",
      "/repo/mahoquot",
    ]);
  });

  it("keeps a merged SSH project's worktrees next to the local checkout", () => {
    const remote = "git@github.com:Indosaram/ferryx.git";
    const local: RegisteredProject = { ...project("ferryx", "/repo/ferryx", "/repo/ferryx"), gitRemote: remote };
    const mac = sshProject("ferryx-mac", "/Users/me/ferryx", "/Users/me/ferryx", remote);
    const ladder = listShortcutWorktrees({
      projects: [local, mac],
      activeProjectId: "ferryx",
      activeWorktrees: [worktree("/repo/ferryx")],
      inactiveProjectWorktrees: { "ferryx-mac": [worktree("/Users/me/ferryx-wt/a", "ferryx-mac")] },
    });

    // Sharing a git remote merges the two checkouts into one group; the SSH side must not be
    // reduced to a single root row while the local side keeps every worktree. A remote root
    // leads its own worktrees, so the machine's checkout is reachable before its child rows.
    expect(ladder.map((row) => `${row.workspaceId ?? "-"}|${row.path}`)).toEqual([
      "-|/repo/ferryx",
      "ferryx-mac|/Users/me/ferryx",
      "ferryx-mac|/Users/me/ferryx-wt/a",
    ]);
  });

  it("pins a remote root when its own cached rows already fill the per-project cap", () => {
    const mac = sshProject("ferryx-mac", "/Users/me/ferryx", "/Users/me/ferryx");
    const cached = Array.from({ length: 5 }, (_, index) =>
      worktree(`/Users/me/ferryx-wt/wt-${index + 1}`, "ferryx-mac"));
    const ladder = listShortcutWorktrees({
      projects: [project("ferryx", "/repo/ferryx"), mac],
      activeProjectId: "ferryx-mac",
      activeWorktrees: [],
      inactiveProjectWorktrees: { "ferryx-mac": cached },
    });

    // The root is appended after the cached rows, so slicing the cap off the end used to drop
    // the only row that can open the host at all.
    const roots = ladder.filter((row) => row.workspaceId === "ferryx-mac" && row.path === "/Users/me/ferryx");
    expect(roots).toHaveLength(1);
    expect(ladder.length).toBeLessThanOrEqual(9);
  });

  it("keeps a paired host project reachable before its listing arrives", () => {
    const pairedId = `daemon:${"a".repeat(64)}`;
    const ladder = listShortcutWorktrees({
      projects: [
        project("ferryx", "/repo/ferryx", "/repo/ferryx"),
        pairedProject(pairedId, "/Users/other/noveling", "/Users/other/noveling"),
      ],
      activeProjectId: "ferryx",
      activeWorktrees: [worktree("/repo/ferryx")],
      inactiveProjectWorktrees: {},
    });

    // The sidebar always renders a remote project's root, so a digit must exist for it too.
    expect(ladder.map((row) => `${row.workspaceId ?? "-"}|${row.path}`)).toEqual([
      "-|/repo/ferryx",
      `${pairedId}|/Users/other/noveling`,
    ]);
  });

  it("adopts a cached remote root row instead of adding a duplicate", () => {
    const mac = sshProject("ferryx-mac", "/Users/me/ferryx", "/Users/me/ferryx");
    const ladder = listShortcutWorktrees({
      projects: [project("ferryx", "/repo/ferryx"), mac],
      activeProjectId: "ferryx",
      activeWorktrees: [worktree("/repo/ferryx")],
      // Backend listings drop the owner, so the root arrives without a workspaceId.
      inactiveProjectWorktrees: { "ferryx-mac": [worktree("/Users/me/ferryx"), worktree("/Users/me/ferryx-wt/a")] },
    });

    expect(ladder.filter((row) => row.path === "/Users/me/ferryx")).toHaveLength(1);
    expect(ladder.map((row) => row.path)).toEqual([
      "/repo/ferryx",
      "/Users/me/ferryx",
      "/Users/me/ferryx-wt/a",
    ]);
  });

  it("deduplicates paired SSH projects so Cmd+1 lands on canonical daemon:* instead of hidden ssh:*", () => {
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
    const hosts: SshHost[] = [
      { id: "ssh-macbook-pro", label: "macbook-pro", hostname: "100.110.225.110", username: "indo", source: "manual", authMethod: "agent" },
      { id: "ssh-omarchy", label: "omarchy", hostname: "100.91.254.71", username: "indo", source: "manual", authMethod: "agent" },
    ];
    const daemon: RegisteredProject = {
      workspaceId: "daemon:5e8f",
      repoRoot: "/Volumes/T9-Mac/project/ferryx",
      gitRoot: "/Volumes/T9-Mac/project/ferryx",
      gitCommonDir: "/Volumes/T9-Mac/project/ferryx/.git",
      gitRemote: "git@github.com:Indosaram/ferryx.git",
      target: { kind: "pairedDaemon", hostId: proHostId },
      remoteWorkspaceId: "remote-ferryx",
    };
    const duplicateSsh: RegisteredProject = {
      workspaceId: "ssh:a2e5",
      repoRoot: "/Volumes/T9-Mac/project/ferryx",
      gitRoot: "/Volumes/T9-Mac/project/ferryx",
      gitCommonDir: "/Volumes/T9-Mac/project/ferryx/.git",
      gitRemote: "git@github.com:Indosaram/ferryx.git",
      target: { kind: "ssh", hostId: "ssh-macbook-pro" },
    };
    const unpairedSsh: RegisteredProject = {
      workspaceId: "ssh:omarchy",
      repoRoot: "/home/indo/other",
      gitRoot: "/home/indo/other",
      gitCommonDir: "/home/indo/other/.git",
      target: { kind: "ssh", hostId: "ssh-omarchy" },
    };

    // Without protectedWorkspaceIds: Cmd+1 selects daemon:5e8f (not hidden ssh:a2e5), unpaired SSH kept
    const dedupedLadder = listShortcutWorktrees({
      projects: [duplicateSsh, daemon, unpairedSsh],
      activeProjectId: "daemon:5e8f",
      activeWorktrees: [worktree("/Volumes/T9-Mac/project/ferryx", { workspaceId: "daemon:5e8f" })],
      inactiveProjectWorktrees: {
        "ssh:a2e5": [worktree("/Volumes/T9-Mac/project/ferryx", { workspaceId: "ssh:a2e5" })],
      },
      worktreeOrder: {
        "ssh:a2e5": ["ssh:a2e5:/Volumes/T9-Mac/project/ferryx"],
      },
      hosts,
      remoteState,
    });
    expect(dedupedLadder.map((r) => r.workspaceId)).toEqual(["daemon:5e8f", "ssh:omarchy"]);

    // With protectedWorkspaceIds (live SSH PTY holdover): ssh:a2e5 remains reachable consistently
    const holdoverLadder = listShortcutWorktrees({
      projects: [daemon, duplicateSsh],
      activeProjectId: "ssh:a2e5",
      activeWorktrees: [worktree("/Volumes/T9-Mac/project/ferryx", { workspaceId: "ssh:a2e5" })],
      inactiveProjectWorktrees: {
        "daemon:5e8f": [worktree("/Volumes/T9-Mac/project/ferryx", { workspaceId: "daemon:5e8f" })],
      },
      hosts,
      remoteState,
      protectedWorkspaceIds: new Set(["ssh:a2e5"]),
    });
    expect(holdoverLadder.map((r) => r.workspaceId)).toEqual(["daemon:5e8f", "ssh:a2e5"]);
  });
});
