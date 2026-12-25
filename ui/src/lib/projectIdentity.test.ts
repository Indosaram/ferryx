import { describe, expect, it } from "vitest";
import { createLayoutState } from "../state/layout";
import type { WorkspaceState } from "../state/workspaceStore";
import { hasValidProjectTarget, projectRootWorktree, sshProjectWorktrees } from "./projectIdentity";
import { serializeWorkspaceState, deserializeWorkspaceState } from "./sessionPersistence";
import { resolveWorktreeOwnerId } from "./worktreeOwnership";
import type { RegisteredProject } from "./types";

const remote: RegisteredProject = { workspaceId: "ssh:opaque", repoRoot: "/repo", gitRoot: "/repo", target: { kind: "ssh", hostId: "build" } };
const local: RegisteredProject = { workspaceId: "local", repoRoot: "/repo", gitRoot: null };
function state(project: RegisteredProject): WorkspaceState {
  return { workspaceId: project.workspaceId, worktrees: [projectRootWorktree(project)], activeWorktreePath: project.repoRoot, layout: createLayoutState(), sessions: {} };
}

describe("project target identity", () => {
  it("accepts complete paired identity and rejects missing or contradictory metadata", () => {
    const paired = { workspaceId: `daemon:${"a".repeat(64)}`, target: { kind: "pairedDaemon", hostId: "relay/machine" }, remoteWorkspaceId: "project-a" };
    expect(hasValidProjectTarget(paired)).toBe(true);
    expect(hasValidProjectTarget({ ...paired, remoteWorkspaceId: undefined })).toBe(false);
    expect(hasValidProjectTarget({ ...paired, remoteWorkspaceId: " " })).toBe(false);
    expect(hasValidProjectTarget({ ...paired, target: undefined })).toBe(false);
    expect(hasValidProjectTarget({ ...paired, target: { kind: "local" } })).toBe(false);
    expect(hasValidProjectTarget({ ...paired, target: { kind: "ssh", hostId: "h" } })).toBe(false);
    expect(hasValidProjectTarget({ ...paired, workspaceId: "local" })).toBe(false);
    expect(hasValidProjectTarget({ ...paired, target: { kind: "pairedDaemon" } })).toBe(false);
  });
  it("keeps absent targets local but rejects missing or malformed targets for reserved remote identities", () => {
    expect(hasValidProjectTarget(local)).toBe(true);
    expect(hasValidProjectTarget(remote)).toBe(true);
    expect(hasValidProjectTarget({ workspaceId: "ssh:opaque" })).toBe(false);
    expect(hasValidProjectTarget({ workspaceId: "alias", target: { kind: "ssh" } })).toBe(false);
    expect(hasValidProjectTarget({ workspaceId: "alias", target: null })).toBe(false);
    expect(hasValidProjectTarget({ workspaceId: "ssh:opaque", target: { kind: "local" } })).toBe(false);
  });

  it("populates gitBranch and gitHead for local projects in projectRootWorktree", () => {
    const gitLocal: RegisteredProject = {
      workspaceId: "local-git",
      repoRoot: "/repo/git",
      gitRoot: "/repo/git",
      gitBranch: "main",
      gitHead: "deadbeef",
    };
    const wt = projectRootWorktree(gitLocal);
    expect(wt.path).toBe("/repo/git");
    expect(wt.branch).toBe("main");
    expect(wt.head).toBe("deadbeef");
    expect(wt.detached).toBe(false);
    expect(wt.workspaceId).toBeUndefined();
  });

  it("never deduces SSH ownership from a path shared with local or another host", () => {
    const otherHost: RegisteredProject = { ...remote, workspaceId: "ssh:other", target: { kind: "ssh", hostId: "other" } };
    const projects = [local, remote, otherHost];
    expect(resolveWorktreeOwnerId(projectRootWorktree(remote), projects)).toBe(remote.workspaceId);
    expect(resolveWorktreeOwnerId(projectRootWorktree(otherHost), projects)).toBe(otherHost.workspaceId);
    expect(resolveWorktreeOwnerId(projectRootWorktree(local), projects, remote.workspaceId)).toBe(local.workspaceId);
  });

  it("keeps an SSH folder under a parent Git repository as its own project root", () => {
    const project: RegisteredProject = {
      workspaceId: "ssh:roblox", repoRoot: "C:\\Users\\sook\\code\\roblox-game-forge",
      gitRoot: "C:/Users/sook", gitBranch: "master", target: { kind: "ssh", hostId: "maho-win" },
    };
    const parent = {
      path: "C:/Users/sook", head: "0000000000000000000000000000000000000000",
      branch: "master", bare: false, detached: false, locked: null, prunable: null,
    };
    const rows = sshProjectWorktrees(project, [parent]);

    expect(rows).toEqual([expect.objectContaining({
      workspaceId: project.workspaceId, path: project.repoRoot, branch: null,
    })]);
    expect(resolveWorktreeOwnerId(rows[0], [local, project], local.workspaceId)).toBe(project.workspaceId);
  });

  it("retains only worktrees within the SSH folder and tags every row with its host-qualified owner", () => {
    const project: RegisteredProject = {
      workspaceId: "ssh:repo", repoRoot: "C:\\work\\repo", gitRoot: "C:/work/repo",
      target: { kind: "ssh", hostId: "maho-win" },
    };
    const row = {
      path: "C:/work/repo", head: "abc", branch: "main",
      bare: false, detached: false, locked: null, prunable: null,
    };
    const rows = sshProjectWorktrees(project, [
      { ...row, path: "C:/work" }, row,
      { ...row, path: "C:/work/repo/.orca-worktrees/wt-feature", branch: "orca/ssh-repo/feature" },
      { ...row, path: "C:/work/repo-sibling" },
    ]);

    expect(rows.map(({ path, workspaceId }) => [path, workspaceId])).toEqual([
      [project.repoRoot, project.workspaceId],
      ["C:/work/repo/.orca-worktrees/wt-feature", project.workspaceId],
    ]);
  });

  it("preserves remote metadata through session serialization, local merges, and restored root ownership", () => {
    const saved = serializeWorkspaceState(remote.workspaceId, remote.repoRoot, state(remote), null, remote);
    const localSaved = serializeWorkspaceState(local.workspaceId, local.repoRoot, state(local), saved, local);
    const resaved = serializeWorkspaceState(remote.workspaceId, remote.repoRoot, state(remote), localSaved);
    expect(resaved.workspaces[remote.workspaceId].target).toEqual(remote.target);
    expect(resaved.workspaces[remote.workspaceId].gitRoot).toBe(remote.gitRoot);
    expect(resaved.workspaces[local.workspaceId].target).toBeUndefined();
    const restored = deserializeWorkspaceState(remote.workspaceId, resaved);
    expect(restored?.worktrees[0]).toMatchObject({ workspaceId: remote.workspaceId, path: remote.repoRoot });
    const hmrSession = serializeWorkspaceState(remote.workspaceId, remote.repoRoot, state(remote));
    expect(deserializeWorkspaceState(remote.workspaceId, hmrSession)?.worktrees[0].workspaceId).toBe(remote.workspaceId);
  });
});
