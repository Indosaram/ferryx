import { describe, expect, it } from "vitest";

import type { ActivitySummary } from "../../lib/activity";
import type { PairedHostReachabilityView } from "../../lib/pairedHostReachability";
import type { RegisteredProject } from "../../lib/tauri";
import type { Worktree } from "../../lib/types";
import type { RemoteHostState } from "../../state/remoteHostStore";
import { buildSidebarModel, filterSidebarModel, sidebarLiveState, sidebarMachineBlocks, worktreeActivityKey, type SidebarModelInput } from "./sidebarModel";
import { initialCollapsedProjects } from "./sidebarRows";
import { sidebarSessionSignals } from "./sidebarSessionSignals";
import { supervisorTypingIn } from "./sidebarSupervisor";
import { EMPTY_SNAPSHOT, type SupervisorSnapshot } from "../../lib/supervisorModel";
import { worktreeLifecycleIdentity } from "../../lib/sidebarPersistence";

const REMOTE = "git@github.com:indo/ferryx.git";
const local: RegisteredProject = { workspaceId: "ferryx", repoRoot: "/code/ferryx", gitRoot: "/code/ferryx", gitRemote: REMOTE };
const ssh: RegisteredProject = {
  workspaceId: "ssh:ferryx", repoRoot: "/srv/ferryx", gitRoot: "/srv/ferryx",
  gitRemote: "https://github.com/indo/ferryx", target: { kind: "ssh", hostId: "box" },
};
const paired: RegisteredProject = {
  workspaceId: "daemon:site", repoRoot: "/work/site", gitRoot: "/work/site", gitRemote: "git@github.com:indo/site.git",
  target: { kind: "pairedDaemon", hostId: "studio" }, remoteWorkspaceId: "site",
};

const row = (path: string, branch: string | null, extra: Partial<Worktree> = {}): Worktree => ({
  path, head: "abc", branch, bare: false, detached: false, locked: null, prunable: null, ...extra,
});

const offlineHosts: RemoteHostState = {
  hosts: { studio: { hostId: "studio", name: "Studio", address: "", transport: "relay", online: false, authStatus: "paired", grantScope: "machine", machineId: "m-studio" } },
  activeHostId: null, discovering: false, nativeStatus: "ready", machineFeaturesEnabled: true,
};
const unsupported: PairedHostReachabilityView = { supported: false, entry: null };

function fixture(overrides: Partial<SidebarModelInput> = {}): SidebarModelInput {
  return {
    source: "desktop",
    generatedAt: "2026-10-24T00:00:00.000Z",
    projects: [local, ssh, paired],
    activeProjectId: "ferryx",
    worktrees: [row("/code/ferryx", "main"), row("/code/ferryx/.orca-worktrees/relay", "orca/ferryx/relay-latency")],
    inactiveProjectWorktrees: { "daemon:site": [row("/work/site", "main")] },
    hosts: [{ id: "box", label: "Build box" }],
    remoteState: offlineHosts,
    reachability: () => unsupported,
    worktreeOrder: {},
    collapsedGroupIds: new Set(),
    advancedFeatures: true,
    listingFailures: {},
    ...overrides,
  };
}

const activity = (state: "working" | "waiting" | "failed"): ActivitySummary => (state === "failed"
  ? {
      workingCount: 0, waitingCount: 0, doneCount: 0, runningCount: 0,
      hasWorking: false, hasWaiting: false, hasDone: false, hasUnread: false,
      failedCount: 1, hasFailed: true, outcome: "error",
    }
  : {
      workingCount: state === "working" ? 1 : 0, waitingCount: state === "waiting" ? 1 : 0, doneCount: 0,
      runningCount: state === "working" ? 1 : 0, hasWorking: state === "working", hasWaiting: state === "waiting",
      hasDone: false, hasUnread: false,
    });

describe("buildSidebarModel", () => {
  it("stamps each member's platform and connectivity in a mixed-host repository, not the primary machine's", () => {
    const pairedMember = { ...paired, gitRemote: REMOTE };
    const model = buildSidebarModel(fixture({
      projects: [local, ssh, pairedMember],
      hostPlatformFor: (target) => target.kind === "ssh" ? "linux" : target.kind === "pairedDaemon" ? "windows" : "macos",
      // Even polluted local input must not fabricate a local badge.
      worktrees: [row(local.repoRoot, "main", { hostPlatform: "macos", hostConnectivity: "online" })],
      inactiveProjectWorktrees: {
        [ssh.workspaceId]: [row(ssh.repoRoot, "main"), row("/srv/ferryx/stale", "old", { stale: true })],
        [paired.workspaceId]: [row(paired.repoRoot, "main"), row("/work/site/stale", "old", { offline: true })],
      },
      remoteState: { ...offlineHosts, hosts: { studio: { ...offlineHosts.hosts.studio, online: true } } },
    }));
    expect(model.projects).toHaveLength(1);
    const rows = model.projects[0].worktrees;
    expect(rows.find((node) => node.workspaceId === local.workspaceId)).toMatchObject({ hostPlatform: null, hostConnectivity: null });
    expect(rows.find((node) => node.path === ssh.repoRoot)).toMatchObject({ hostPlatform: "linux", hostConnectivity: "ssh" });
    expect(rows.find((node) => node.path === "/srv/ferryx/stale")).toMatchObject({ hostPlatform: "linux", hostConnectivity: "offline" });
    expect(rows.find((node) => node.path === paired.repoRoot)).toMatchObject({ hostPlatform: "windows", hostConnectivity: "online" });
    expect(rows.find((node) => node.path === "/work/site/stale")).toMatchObject({ hostPlatform: "windows", hostConnectivity: "offline" });
  });

  it.each([
    [false, "online", false, "offline"],
    [true, "offline", false, "offline"],
    [true, "checking", false, "checking"],
    [true, "online", false, "online"],
    [true, "online", true, "offline"],
    [undefined, undefined, false, "checking"],
  ] as const)("resolves paired row presence=%s probe=%s stale=%s as %s", (online, state, stale, expected) => {
    const model = buildSidebarModel(fixture({
      projects: [paired], activeProjectId: undefined, worktrees: [],
      inactiveProjectWorktrees: { [paired.workspaceId]: [row(paired.repoRoot, "main", { stale, hostPlatform: "linux" })] },
      remoteState: { ...offlineHosts, hosts: online === undefined ? {} : { studio: { ...offlineHosts.hosts.studio, online } } },
      reachability: () => ({ supported: Boolean(state), entry: state ? {
        hostId: "studio", generation: "1", state, checkedAtMs: 0, lastError: null,
      } : null }),
    }));
    expect(model.projects[0].worktrees[0]).toMatchObject({ hostPlatform: "linux", hostConnectivity: expected });
  });

  it.each([[true, "Offline", "offline"], [false, null, "ssh"]] as const)("marks an SSH project and its rows by whether its host is offline: %s", (isOffline, status, connectivity) => {
    const model = buildSidebarModel(fixture({
      projects: [ssh], activeProjectId: ssh.workspaceId, worktrees: [row(ssh.repoRoot, "main"), row("/srv/ferryx-wt/a", "a")],
      inactiveProjectWorktrees: {}, listingFailures: isOffline ? { [ssh.workspaceId]: "SSH operation timed out" } : {}, sshOffline: () => isOffline,
    }));
    expect(model.projects[0].status?.label ?? null).toBe(status);
    expect(model.projects[0].worktrees.length).toBeGreaterThan(0);
    for (const node of model.projects[0].worktrees) expect(node).toMatchObject({ stale: isOffline, hostConnectivity: connectivity });
  });

  it("keys each row by its machine, merging an SSH host that reaches a paired machine", () => {
    const pairedSame = { ...paired, workspaceId: "daemon:ferryx", repoRoot: "/work/ferryx", gitRoot: "/work/ferryx", gitRemote: REMOTE };
    const model = buildSidebarModel(fixture({
      projects: [local, ssh, pairedSame],
      inactiveProjectWorktrees: {
        [ssh.workspaceId]: [row(ssh.repoRoot, "main"), row("/srv/ferryx-wt/a", "a")],
        [pairedSame.workspaceId]: [row(pairedSame.repoRoot, "main"), row("/work/ferryx-wt/b", "b")],
      },
      remoteState: { ...offlineHosts, hosts: { studio: { ...offlineHosts.hosts.studio, sshHostId: "box" } } },
    }));
    const rows = model.projects[0].worktrees;
    const byPath = (path: string) => rows.find((node) => node.path === path);
    expect(byPath(local.repoRoot)).toMatchObject({ machineKey: "local", root: true });
    expect(byPath("/code/ferryx/.orca-worktrees/relay")).toMatchObject({ machineKey: "local", root: false });
    expect(byPath(pairedSame.repoRoot)).toMatchObject({ machineKey: "machine:m-studio", root: true });
    expect(byPath("/work/ferryx-wt/b")).toMatchObject({ machineKey: "machine:m-studio", root: false });
    expect(byPath("/srv/ferryx-wt/a")).toMatchObject({ machineKey: "machine:m-studio", root: false });
  });

  it("shows each machine's checkout and hides its worktrees unless they are open or pinned", () => {
    const model = buildSidebarModel(fixture({
      projects: [local],
      worktrees: [row("/code/ferryx", "main"), row("/code/ferryx/wt/a", "a"), row("/code/ferryx/wt/b", "b"), row("/code/ferryx/wt/c", "c")],
    }));
    const rows = model.projects[0].worktrees;
    const blocks = sidebarMachineBlocks(rows, (node) => node.path === "/code/ferryx/wt/b");
    expect(blocks).toHaveLength(1);
    expect(blocks[0].shown.map((node) => node.path)).toEqual(["/code/ferryx", "/code/ferryx/wt/b"]);
    expect(blocks[0].hidden.map((node) => node.path)).toEqual(["/code/ferryx/wt/a", "/code/ferryx/wt/c"]);
    // A snapshot from an older desktop carries no machine key: nothing can be told apart, so all show.
    const legacy = rows.map(({ machineKey: _machineKey, root: _root, ...node }) => node);
    expect(sidebarMachineBlocks(legacy, () => false)[0].hidden).toEqual([]);
  });

  it("carries resolved platform and SSH connectivity on a synthesized standalone root", () => {
    const model = buildSidebarModel(fixture({ projects: [ssh], worktrees: [], activeProjectId: ssh.workspaceId,
      hostPlatformFor: () => "windows" }));
    expect(model.projects[0].worktrees[0]).toMatchObject({ hostPlatform: "windows", hostConnectivity: "ssh" });
  });

  it("renders an unmanaged project-root pin under the action and tab-pin identity", () => {
    const root = row(local.repoRoot, "main");
    const identity = worktreeLifecycleIdentity(root, local.workspaceId);
    expect(identity).toEqual({ workspaceId: "ferryx", worktreeKey: "p:ferryx/code/ferryx" });
    const model = buildSidebarModel(fixture({
      projects: [local], worktrees: [root],
      laneLifecycles: { [identity.worktreeKey]: { state: "pinned", pinnedTabs: ["tab"] } },
    }));
    expect(model.projects[0].worktrees[0]).toMatchObject({ lifecycleKey: identity.worktreeKey, lifecycle: "pinned", pinnedTabs: ["tab"] });
  });
  it("carries the hub PR through the shared desktop and published row model", () => {
    const pullRequest = {
      laneKey: "relay-latency", repo: "indo/ferryx", prNumber: 42, state: "merged" as const,
      url: "https://github.com/indo/ferryx/pull/42", title: "Relay latency",
      headBranch: "lane/relay-latency", observedAt: "2026-11-15T00:00:00Z",
    };
    const model = buildSidebarModel(fixture({
      laneLifecycles: { "w:ferryx/relay-latency": { state: "settled", pullRequest } },
    }));
    const rows = model.projects.flatMap((project) => project.worktrees);
    expect(rows.find((node) => node.lifecycleKey === "w:ferryx/relay-latency")?.pullRequest).toEqual(pullRequest);
    expect(rows.find((node) => node.path === "/code/ferryx")).not.toHaveProperty("pullRequest");
    expect(JSON.parse(JSON.stringify(model)).projects[0].worktrees.find((node: { lifecycleKey: string }) => node.lifecycleKey === "w:ferryx/relay-latency").pullRequest).toEqual(pullRequest);
  });

  it("keeps undragged rows in a stable order however the listing arrives", () => {
    const paths = ["/code/ferryx/.orca-worktrees/charlie", "/code/ferryx/.orca-worktrees/alpha", "/code/ferryx/.orca-worktrees/bravo"];
    const listing = (order: string[]) => fixture({
      projects: [local],
      worktrees: [row("/code/ferryx", "main"), ...order.map((path) => row(path, `orca/ferryx/${path.split("/").pop()}`))],
    });
    const labels = (order: string[]) =>
      buildSidebarModel(listing(order)).projects.find((node) => node.groupId === "ferryx")?.worktrees.map((node) => node.label);

    expect(labels([paths[2], paths[0], paths[1]])).toEqual(labels([paths[0], paths[1], paths[2]]));
    expect(labels([paths[1], paths[2], paths[0]])).toEqual(["main", "alpha", "bravo", "charlie"]);
  });

  it("still puts a dragged row first", () => {
    const charlie = "/code/ferryx/.orca-worktrees/charlie";
    const model = buildSidebarModel(fixture({
      projects: [local],
      worktrees: [row("/code/ferryx", "main"), row(charlie, "orca/ferryx/charlie"), row("/code/ferryx/.orca-worktrees/alpha", "orca/ferryx/alpha")],
      worktreeOrder: { ferryx: [`sidebar-worktree:ferryx:${charlie}`] },
    }));

    expect(model.projects.find((node) => node.groupId === "ferryx")?.worktrees.map((node) => node.label))
      .toEqual(["charlie", "main", "alpha"]);
  });

  it("merges an SSH checkout of the same repository into the local project's group", () => {
    const model = buildSidebarModel(fixture());

    const ferryx = model.projects.find((node) => node.groupId === "ferryx");
    expect(model.projects.map((node) => node.groupId)).toEqual(["ferryx", "daemon:site"]);
    expect(ferryx?.members).toEqual([
      { workspaceId: "ferryx", kind: "local", machineId: null },
      { workspaceId: "ssh:ferryx", kind: "ssh", machineId: null },
    ]);
    expect(ferryx?.worktrees.map((node) => [node.label, node.hostLabel])).toEqual([
      ["main", null], ["relay-latency", null], ["ferryx", "Build box"],
    ]);
  });

  it("labels a lone paired project with its machine and reports the machine state", () => {
    const site = buildSidebarModel(fixture()).projects.find((node) => node.groupId === "daemon:site");

    expect(site).toMatchObject({
      label: "site (Studio)",
      hostLabel: "Studio",
      members: [{ workspaceId: "daemon:site", kind: "paired", machineId: "m-studio" }],
      status: { kind: "offline", label: "Offline" },
    });
    expect(site?.worktrees).toEqual([expect.objectContaining({ workspaceId: "daemon:site", hostLabel: "Studio", label: "main" })]);
  });

  it("keeps the desktop project order and the saved worktree order", () => {
    const flipped = buildSidebarModel(fixture({
      projects: [paired, local, ssh],
      worktreeOrder: { ferryx: ["/code/ferryx/.orca-worktrees/relay"] },
    }));

    expect(flipped.projects.map((node) => node.groupId)).toEqual(["daemon:site", "ferryx"]);
    expect(flipped.projects[1]?.worktrees.map((node) => node.label)).toEqual(["relay-latency", "main", "ferryx"]);
  });

  it("reports a listing failure as the project status and the empty hint for a project without rows", () => {
    const model = buildSidebarModel(fixture({
      projects: [paired], activeProjectId: undefined, inactiveProjectWorktrees: {}, listingFailures: { "daemon:site": "reset by peer" },
    }));

    expect(model.projects[0]?.status).toEqual({ kind: "failure", label: "Unavailable", title: "Couldn't load worktrees: reset by peer" });
    expect(buildSidebarModel(fixture({ projects: [] }))).toMatchObject({ projects: [], emptyState: "noProjects" });
  });

  it("publishes only collapsed ids of groups that exist, in render order", () => {
    const collapsed = initialCollapsedProjects({
      stored: null, projects: [local, ssh, paired], activeProjectId: "ferryx", emptyGroupIds: new Set(),
    });

    const model = buildSidebarModel(fixture({ collapsedGroupIds: new Set([...collapsed, "gone"]) }));

    expect(model.collapsedGroupIds).toEqual(["daemon:site"]);
  });

  it("survives the gateway JSON round trip unchanged", () => {
    const model = buildSidebarModel(fixture());

    expect(JSON.parse(JSON.stringify(model))).toEqual(model);
  });
});

describe("initialCollapsedProjects", () => {
  it("collapses every group but the active one on first run, and empty groups always", () => {
    const seeded = initialCollapsedProjects({
      stored: null, projects: [local, ssh, paired], activeProjectId: "ssh:ferryx", emptyGroupIds: new Set(["x"]),
    });

    expect([...seeded].sort()).toEqual(["daemon:site", "x"]);
  });

  it("treats a persisted set as authoritative", () => {
    const restored = initialCollapsedProjects({
      stored: ["ferryx"], projects: [local, ssh, paired], activeProjectId: "ferryx", emptyGroupIds: new Set(),
    });

    expect([...restored]).toEqual(["ferryx"]);
  });
});

describe("filterSidebarModel", () => {
  it("keeps only matching rows and forces their project open", () => {
    const visible = filterSidebarModel(buildSidebarModel(fixture()), "RELAY");

    expect(visible.map((entry) => [entry.group.groupId, entry.forceExpanded, entry.rows.map((r) => r.label)]))
      .toEqual([["ferryx", true, ["relay-latency"]]]);
  });

  it("keeps every row of a project whose host label matches", () => {
    const visible = filterSidebarModel(buildSidebarModel(fixture()), "studio");

    expect(visible.map((entry) => [entry.group.groupId, entry.forceExpanded, entry.rows.length])).toEqual([["daemon:site", false, 1]]);
  });

  it("hides settled, snoozed, and archived rows until a search query is typed", () => {
    const input = fixture();
    const model = buildSidebarModel({
      ...input,
      projects: [local],
      worktrees: [
        { workspaceId: "ferryx", path: "/code/ferryx", head: "a", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null },
        { workspaceId: "ferryx", path: "/code/ferryx/.ferryx-worktrees/pinned", identity: { wsId: "ferryx", slug: "pinned" }, head: "b", branch: "refs/heads/pinned", bare: false, detached: false, locked: null, prunable: null },
        { workspaceId: "ferryx", path: "/code/ferryx/.ferryx-worktrees/settled", identity: { wsId: "ferryx", slug: "settled" }, head: "c", branch: "refs/heads/settled", bare: false, detached: false, locked: null, prunable: null },
        { workspaceId: "ferryx", path: "/code/ferryx/.ferryx-worktrees/snoozed", identity: { wsId: "ferryx", slug: "snoozed" }, head: "d", branch: "refs/heads/snoozed", bare: false, detached: false, locked: null, prunable: null },
        { workspaceId: "ferryx", path: "/code/ferryx/.ferryx-worktrees/archived", identity: { wsId: "ferryx", slug: "archived" }, head: "e", branch: "refs/heads/archived", bare: false, detached: false, locked: null, prunable: null },
      ],
      laneLifecycles: {
        "w:ferryx/pinned": { state: "pinned", pinnedTabs: [] },
        "w:ferryx/settled": { state: "settled", pinnedTabs: [] },
        "w:ferryx/snoozed": { state: "snoozed", pinnedTabs: [] },
        "w:ferryx/archived": { state: "archived", pinnedTabs: [] },
      },
    });

    const unfiltered = filterSidebarModel(model, "").find((entry) => entry.group.groupId === "ferryx");
    expect(unfiltered?.rows.map((r) => r.label)).toEqual(["main", "pinned"]);

    expect(filterSidebarModel(model, "snoozed").flatMap((e) => e.rows.map((r) => r.label))).toEqual(["snoozed"]);
    expect(filterSidebarModel(model, "archived").flatMap((e) => e.rows.map((r) => r.label))).toEqual(["archived"]);
    expect(filterSidebarModel(model, "settled").flatMap((e) => e.rows.map((r) => r.label))).toEqual(["settled"]);
  });
});

describe("sidebarLiveState", () => {
  it("computes project slots for local rows and keeps paired rows independent of path-only activity", () => {
    const model = buildSidebarModel(fixture());

    const live = sidebarLiveState(model, {
      activityByWorktreePath: {
        "/code/ferryx": activity("working"),
        "/code/ferryx/.orca-worktrees/relay": activity("waiting"),
        "/work/site": activity("working"),
      },
      activeWorkspaceId: "ferryx",
      activePath: "/code/ferryx",
    }, "");

    expect(live.projects.ferryx).toMatchObject({ kind: "attention", state: "waiting" });
    expect(live.projects["daemon:site"]).toMatchObject({ kind: "paired", label: "Offline", connected: false });
  });

  it("marks the active row and lets needs input outrank supervisor typing", () => {
    const model = buildSidebarModel(fixture());
    const [root, relay] = model.projects[0]?.worktrees ?? [];

    const live = sidebarLiveState(model, {
      activityByWorktreePath: { "/code/ferryx/.orca-worktrees/relay": activity("waiting") },
      activeWorkspaceId: "ferryx",
      activePath: "/code/ferryx",
      isSupervisorTyping: () => true,
    }, "");

    expect(root && live.rows[root.key]).toEqual({ active: true, slot: null, supervisorTyping: true });
    expect(relay && live.rows[relay.key]).toEqual({ active: false, slot: "waiting", supervisorTyping: false });
  });

  it("does not leak a local supervisor lane onto a remote row sharing the same path", () => {
    const now = 10_000;
    const snapshot: SupervisorSnapshot = {
      ...EMPTY_SNAPSHOT,
      hub: { available: true, running: true },
      lanes: [{ key: "l1", title: "site", status: "running", sessionId: "s1", cwd: "/work/site", goal: null, paused: false, lastActivityAt: "" }],
      actions: [{ deviceId: "hub", op: "type", sessionId: "s1", requestId: null, code: "OK", atMs: now, text: "go" }],
    };
    const model = buildSidebarModel(fixture());
    const pairedRow = model.projects.find((p) => p.groupId === "daemon:site")?.worktrees[0];
    const live = sidebarLiveState(model, {
      activityByWorktreeKey: { [worktreeActivityKey("daemon:site", "/work/site")]: activity("working") },
      isSupervisorTyping: (path) => supervisorTypingIn(snapshot, now, path),
    }, "");
    expect(pairedRow && live.rows[pairedRow.key]).toEqual({ active: false, slot: "working", supervisorTyping: false });
  });

  it("gives a failed row its own slot and flags the collapsed project header", () => {
    const model = buildSidebarModel(fixture());
    const [root] = model.projects[0]?.worktrees ?? [];

    const live = sidebarLiveState(model, {
      activityByWorktreePath: { "/code/ferryx": activity("failed") },
      activeWorkspaceId: "ferryx",
      activePath: "/code/ferryx/.orca-worktrees/relay",
    }, "");

    expect(root && live.rows[root.key]).toEqual({ active: false, slot: "failed", supervisorTyping: false, outcome: "error" });
    expect(live.projects.ferryx).toMatchObject({ kind: "attention", state: "failed" });
  });

  it("lets a failure outrank another row's live work in the project slot", () => {
    const model = buildSidebarModel(fixture());
    const live = sidebarLiveState(model, {
      activityByWorktreePath: {
        "/code/ferryx": activity("failed"),
        "/code/ferryx/.orca-worktrees/relay": activity("working"),
      },
    }, "");

    expect(live.projects.ferryx).toMatchObject({ kind: "attention", state: "failed" });
  });

  it("lights up a paired row from its workspace-scoped activity without leaking path-only local data", () => {
    const model = buildSidebarModel(fixture());
    const pairedRow = model.projects.find((p) => p.groupId === "daemon:site")?.worktrees[0];
    const live = sidebarLiveState(model, {
      activityByWorktreePath: { "/work/site": activity("waiting") },
      activityByWorktreeKey: {
        [worktreeActivityKey("daemon:site", "/work/site")]: activity("working"),
      },
      activeWorkspaceId: "ferryx",
      activePath: "/code/ferryx",
    }, "");

    expect(pairedRow && live.rows[pairedRow.key]).toMatchObject({ active: false, slot: "working" });
  });

  it("carries a stale paired row through the published signals as a stale slot, not running", () => {
    const model = buildSidebarModel(fixture());
    const pairedRow = model.projects.find((p) => p.groupId === "daemon:site")!.worktrees[0]!;
    const key = worktreeActivityKey("daemon:site", "/work/site");
    const stale: ActivitySummary = { ...activity("working"), workingCount: 0, runningCount: 0, hasWorking: false, hasStale: true };
    const signals = sidebarSessionSignals(model, { activityByWorktreeKey: { [key]: stale } });
    const live = sidebarLiveState(model, JSON.parse(JSON.stringify(signals)), "");

    expect(live.rows[pairedRow.key]).toMatchObject({ slot: "stale" });
    const fresh = sidebarLiveState(model, sidebarSessionSignals(model, { activityByWorktreeKey: { [key]: activity("working") } }), "");
    expect(fresh.rows[pairedRow.key]).toMatchObject({ slot: "working" });
  });
});
