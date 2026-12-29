import { describe, expect, it } from "vitest";

import { placePane } from "./continuedPanePlace";
import type { RegisteredProject } from "./tauri";

const local = (workspaceId: string, repoRoot: string): RegisteredProject => ({ workspaceId, repoRoot });
const ssh = { workspaceId: "ssh-app", repoRoot: "/srv/app", target: { kind: "ssh", hostId: "box" } } as unknown as RegisteredProject;

describe("placePane", () => {
  it("keeps a local project with worktrees", () => {
    const app = local("app", "/work/app");
    expect(placePane({ projects: [app], active: app, activeHasWorktrees: true, cwd: "/elsewhere" })).toEqual({ kind: "here" });
  });

  it("opens the local project that holds the pane's folder when an SSH project is open", () => {
    const projects = [local("other", "/work/other"), local("app", "/work/app"), local("nested", "/work/app/sub"), ssh];
    expect(placePane({ projects, active: ssh, activeHasWorktrees: true, cwd: "/work/app/sub/src" })).toEqual({
      kind: "switch",
      workspaceId: "nested",
    });
  });

  it("opens the first local project when none holds the folder", () => {
    const projects = [ssh, local("other", "/work/other")];
    expect(placePane({ projects, active: ssh, activeHasWorktrees: true, cwd: "/home/me" })).toEqual({
      kind: "switch",
      workspaceId: "other",
    });
    expect(placePane({ projects, active: null, activeHasWorktrees: false, cwd: null })).toEqual({
      kind: "switch",
      workspaceId: "other",
    });
  });

  it("adds the pane's folder when this computer has no project", () => {
    expect(placePane({ projects: [ssh], active: ssh, activeHasWorktrees: true, cwd: "/work/app" })).toEqual({
      kind: "register",
      repoPath: "/work/app",
    });
    expect(placePane({ projects: [], active: null, activeHasWorktrees: false, cwd: "/work/app" })).toEqual({
      kind: "register",
      repoPath: "/work/app",
    });
    expect(placePane({ projects: [], active: null, activeHasWorktrees: false, cwd: null })).toEqual({ kind: "none" });
  });

  it("does not match a sibling folder that shares a prefix", () => {
    const projects = [local("app", "/work/app"), local("apps", "/work/apps")];
    expect(placePane({ projects, active: null, activeHasWorktrees: false, cwd: "/work/apps/x" })).toEqual({
      kind: "switch",
      workspaceId: "apps",
    });
  });
});
