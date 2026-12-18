import { describe, expect, it } from "vitest";

import type { SidebarModel } from "../components/sidebar/sidebarModel";
import { sidebarRowOption, sshOwnerTarget, type RemoteWorkspaceModel } from "./RemoteSessionList";
import type { RemoteSidebarSection } from "./useRemoteSidebarModel";

function section(machineId: string, state: RemoteSidebarSection["state"], model: unknown): RemoteSidebarSection {
  return { machineId, platform: "macos", label: machineId, state, model: model as SidebarModel, signals: null, error: null };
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
});
