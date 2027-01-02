import { describe, expect, it } from "vitest";

import type { SidebarModel } from "../components/sidebar/sidebarModel";
import { sshOwnerTarget } from "./sectionMembers";
import { sidebarRowOption, sidebarSessionOption, type RemoteWorkspaceModel } from "./RemoteSessionList";
import { assignSessionsToWorktrees } from "./worktreeSessions";
import { selectInventorySession, type RemoteSessionInventoryEntry } from "./remoteSessionInventory";
import type { RemoteSidebarSection } from "./useRemoteSidebarModel";

function section(
  machineId: string,
  state: RemoteSidebarSection["state"],
  model: unknown,
  sessions?: readonly RemoteSessionInventoryEntry[],
): RemoteSidebarSection {
  return {
    machineId,
    platform: "macos",
    label: machineId,
    state,
    model: model as SidebarModel,
    signals: null,
    ...(sessions ? { sessions } : {}),
    error: null,
  };
}

const airModel = {
  projects: [{
    groupId: "g-ssh", label: "ferryx", hostLabel: "Indoui-MacBookPro-3.local", primaryWorkspaceId: "ssh:pro-ferryx",
    members: [{ workspaceId: "ssh:pro-ferryx", kind: "ssh", machineId: null, ownerMachineId: "m-pro" }],
    worktrees: [{ workspaceId: "ssh:pro-ferryx", worktreeSlug: null, path: "/Users/indo/ferryx", label: "main" }],
  }],
};
const proModel = {
  projects: [{
    groupId: "g-pro", label: "ferryx", hostLabel: null, primaryWorkspaceId: "ws-pro",
    members: [{ workspaceId: "ws-pro", kind: "local", machineId: null }],
    worktrees: [{ workspaceId: "ws-pro", worktreeSlug: null, path: "/Users/indo/ferryx/", label: "main" }],
  }],
};

describe("sshOwnerTarget (D8)", () => {
  it("routes an SSH member's checkout to the paired machine that hosts it, matched by path", () => {
    const sections = [section("m-air", "ok", airModel), section("m-pro", "ok", proModel)];
    const owned = sshOwnerTarget(sections, "m-air", "ssh:pro-ferryx", null, null);
    expect(owned?.machineId).toBe("m-pro");
    expect(owned?.node.workspaceId).toBe("ws-pro");
    const model = { options: [{ workspaceId: "ws-pro", worktreeSlug: null, worktreeLabel: "main", machineId: "m-pro" }], context: {} } as unknown as RemoteWorkspaceModel;
    expect(sidebarRowOption(model, owned!)).toMatchObject({ workspaceId: "ws-pro", machineId: "m-pro" });
  });

  it("keeps the SSH route when the owner is offline, unknown, or the checkout is not listed there", () => {
    expect(sshOwnerTarget([section("m-air", "ok", airModel), section("m-pro", "offline", proModel)], "m-air", "ssh:pro-ferryx", null, null)).toBeNull();
    expect(sshOwnerTarget([section("m-air", "ok", airModel)], "m-air", "ssh:pro-ferryx", null, null)).toBeNull();
    const elsewhere = { projects: [{ ...proModel.projects[0], worktrees: [{ workspaceId: "ws-pro", worktreeSlug: null, path: "/other", label: "main" }] }] };
    expect(sshOwnerTarget([section("m-air", "ok", airModel), section("m-pro", "ok", elsewhere)], "m-air", "ssh:pro-ferryx", null, null)).toBeNull();
  });

  it("sidebarSessionOption matches the owner machine session instead of carrying over a foreign SSH proxy sessionId/daemonEpoch", () => {
    const ownerSession: RemoteSessionInventoryEntry = {
      machineId: "m-pro",
      workspaceId: "ws-pro",
      worktreeSlug: null,
      worktreeLabel: "main",
      cwd: "/Users/indo/ferryx",
      sessionId: "owner-real-sess-1",
      daemonEpoch: "900",
      title: "claude",
      running: true,
      agentType: "claude",
      providerSessionId: "prov-abc",
      activityState: "working",
    };
    const proxySession: RemoteSessionInventoryEntry = {
      machineId: "m-air",
      workspaceId: "ssh:pro-ferryx",
      worktreeSlug: null,
      worktreeLabel: "main",
      cwd: "/Users/indo/ferryx",
      sessionId: "daemon-session:proxy-deadbeef",
      daemonEpoch: "12",
      title: "claude",
      running: true,
      agentType: "claude",
      providerSessionId: "prov-abc",
      activityState: "working",
    };
    const sections = [
      section("m-air", "ok", airModel, [proxySession]),
      section("m-pro", "ok", proModel, [ownerSession]),
    ];
    const model = {
      options: [{ workspaceId: "ws-pro", worktreeSlug: null, worktreeLabel: "main", machineId: "m-pro" }],
      context: {},
    } as unknown as RemoteWorkspaceModel;
    const picked = sidebarSessionOption(model, sections, {
      machineId: "m-air",
      project: airModel.projects[0] as unknown as SidebarModel["projects"][number],
      node: airModel.projects[0].worktrees[0] as unknown as SidebarModel["projects"][number]["worktrees"][number],
      session: proxySession,
    });
    expect(picked).toMatchObject({
      machineId: "m-pro",
      workspaceId: "ws-pro",
      sessionId: "owner-real-sess-1",
      daemonEpoch: "900",
      agentType: "claude",
    });
    expect(picked.sessionId).not.toContain("daemon-session:");
  });

  it("sidebarSessionOption opens an owner session that moved in from another project by its own scope", () => {
    const moved: RemoteSessionInventoryEntry = {
      machineId: "m-pro", workspaceId: "ws-other", worktreeSlug: null, worktreeLabel: null,
      cwd: "/Users/indo/ferryx/ui", sessionId: "owner-moved", daemonEpoch: "900", title: "claude", running: true,
      agentType: "claude", providerSessionId: "prov-moved", activityState: null,
    };
    const proxy = { ...moved, machineId: "m-air", workspaceId: "ssh:pro-ferryx", sessionId: "daemon-session:moved" };
    const picked = sidebarSessionOption(
      { options: [], context: {} } as unknown as RemoteWorkspaceModel,
      [section("m-air", "ok", airModel, [proxy]), section("m-pro", "ok", proModel, [moved])],
      {
        machineId: "m-air",
        project: airModel.projects[0] as unknown as SidebarModel["projects"][number],
        node: airModel.projects[0].worktrees[0] as unknown as SidebarModel["projects"][number]["worktrees"][number],
        session: proxy,
      },
    );
    expect(picked).toMatchObject({ machineId: "m-pro", workspaceId: "ws-other", worktreeSlug: null, sessionId: "owner-moved" });
    expect(picked.worktreePath).toBeUndefined();
  });

  it("sidebarSessionOption omits foreign proxy sessionId/daemonEpoch when no owner session matches", () => {
    const proxySession: RemoteSessionInventoryEntry = {
      machineId: "m-air",
      workspaceId: "ssh:pro-ferryx",
      worktreeSlug: null,
      worktreeLabel: "main",
      cwd: "/Users/indo/ferryx",
      sessionId: "daemon-session:proxy-unmatched",
      daemonEpoch: "12",
      title: "zsh",
      running: true,
      agentType: null,
      providerSessionId: null,
      activityState: null,
    };
    const sections = [
      section("m-air", "ok", airModel, [proxySession]),
      section("m-pro", "ok", proModel, []),
    ];
    const model = {
      options: [{ workspaceId: "ws-pro", worktreeSlug: null, worktreeLabel: "main", machineId: "m-pro" }],
      context: {},
    } as unknown as RemoteWorkspaceModel;
    const picked = sidebarSessionOption(model, sections, {
      machineId: "m-air",
      project: airModel.projects[0] as unknown as SidebarModel["projects"][number],
      node: airModel.projects[0].worktrees[0] as unknown as SidebarModel["projects"][number]["worktrees"][number],
      session: proxySession,
    });
    expect(picked).toMatchObject({
      machineId: "m-pro",
      workspaceId: "ws-pro",
      preferTerminal: true,
    });
    expect(picked.sessionId).toBeUndefined();
    expect(picked.daemonEpoch).toBeUndefined();
  });
});

describe("sidebarSessionOption for a session that changed folder", () => {
  const nodes = [
    { key: "home", workspaceId: "ws-home", worktreeSlug: null, path: "/home/u", label: "main" },
    { key: "app", workspaceId: "ws-app", worktreeSlug: null, path: "/home/u/code/app", label: "main" },
    { key: "feat", workspaceId: "ws-app", worktreeSlug: "feat", path: "/home/u/code/app/.ferryx-worktrees/ws-app/feat", label: "feat" },
  ] as unknown as SidebarModel["projects"][number]["worktrees"];
  const projects = [
    { groupId: "g-home", members: [{ workspaceId: "ws-home", kind: "local", machineId: null }], worktrees: [nodes[0]] },
    { groupId: "g-app", members: [{ workspaceId: "ws-app", kind: "local", machineId: null }], worktrees: [nodes[1], nodes[2]] },
  ] as unknown as SidebarModel["projects"];

  it.each([
    { name: "another project", workspaceId: "ws-home", cwd: "/home/u/code/app/src", row: "app" },
    { name: "a managed worktree of its own project", workspaceId: "ws-app", cwd: "/home/u/code/app/.ferryx-worktrees/ws-app/feat/ui", row: "feat" },
  ])("opens a session that moved to $name", ({ workspaceId, cwd, row }) => {
    const session: RemoteSessionInventoryEntry = {
      machineId: "m-pro",
      workspaceId,
      worktreeSlug: null,
      worktreeLabel: null,
      cwd,
      sessionId: "moved",
      daemonEpoch: "7",
      title: "zsh",
      running: true,
      agentType: null,
      providerSessionId: null,
      activityState: null,
    };
    expect(assignSessionsToWorktrees([session], nodes).get(row)).toEqual([session]);
    const node = nodes.find((candidate) => candidate.key === row)!;
    const project = projects.find((candidate) => candidate.worktrees.includes(node))!;
    const model = {
      options: nodes.map(({ workspaceId: id, worktreeSlug, label, path }) => ({
        workspaceId: id, worktreeSlug, worktreeLabel: label, worktreePath: path, machineId: "m-pro",
      })),
      context: {},
    } as unknown as RemoteWorkspaceModel;

    const picked = sidebarSessionOption(model, [section("m-pro", "ok", { projects }, [session])], {
      machineId: "m-pro", project, node, session,
    });

    expect(picked).toMatchObject({ machineId: "m-pro", workspaceId, worktreeSlug: null, sessionId: "moved" });
    const inventory = {
      machineId: "m-pro", revision: "1", completeness: "complete" as const, entries: [session],
      unavailableWorkspaceIds: [], fetchedAt: 0,
    };
    expect(selectInventorySession(inventory, {
      workspaceId: picked.workspaceId,
      worktreeSlug: picked.worktreeSlug,
      worktreePath: picked.worktreePath,
      sessionId: "moved",
      daemonEpoch: "7",
    })?.entry).toBe(session);
  });
});
