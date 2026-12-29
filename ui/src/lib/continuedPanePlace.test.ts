import { describe, expect, it } from "vitest";

import { placePane } from "./continuedPanePlace";
import type { RegisteredProject } from "./tauri";

const local = (workspaceId: string, repoRoot: string): RegisteredProject => ({ workspaceId, repoRoot });
const ssh = { workspaceId: "ssh-app", repoRoot: "/srv/app", target: { kind: "ssh", hostId: "box" } } as unknown as RegisteredProject;

describe("placePane", () => {
  it("keeps the open local project, whatever the pane's folder", () => {
    const app = local("app", "/work/app");
    const home = { workspaceId: "home", repoRoot: "/home/me", gitRoot: null } as RegisteredProject;
    expect(placePane({ projects: [app, home], active: app, cwd: "/home/me" })).toEqual({ kind: "here" });
    expect(placePane({ projects: [app, home], active: home, cwd: "/work/app/src" })).toEqual({ kind: "here" });
  });

  it("opens the local project that holds the pane's folder when an SSH project is open", () => {
    const projects = [local("other", "/work/other"), local("app", "/work/app"), local("nested", "/work/app/sub"), ssh];
    expect(placePane({ projects, active: ssh, cwd: "/work/app/sub/src" })).toEqual({
      kind: "switch",
      workspaceId: "nested",
    });
  });

  it("opens the first local project when none holds the folder", () => {
    const projects = [ssh, local("other", "/work/other")];
    expect(placePane({ projects, active: ssh, cwd: "/home/me" })).toEqual({
      kind: "switch",
      workspaceId: "other",
    });
    expect(placePane({ projects, active: null, cwd: null })).toEqual({
      kind: "switch",
      workspaceId: "other",
    });
  });

  it("adds the pane's folder, a plain one such as home too, when this computer has no project", () => {
    expect(placePane({ projects: [], active: null, cwd: "/home/me" })).toEqual({ kind: "register", repoPath: "/home/me" });
    expect(placePane({ projects: [ssh], active: ssh, cwd: "/work/app" })).toEqual({
      kind: "register",
      repoPath: "/work/app",
    });
    expect(placePane({ projects: [], active: null, cwd: "/work/app" })).toEqual({
      kind: "register",
      repoPath: "/work/app",
    });
    expect(placePane({ projects: [], active: null, cwd: null })).toEqual({ kind: "none" });
  });

  it("does not match a sibling folder that shares a prefix", () => {
    const projects = [local("app", "/work/app"), local("apps", "/work/apps")];
    expect(placePane({ projects, active: null, cwd: "/work/apps/x" })).toEqual({
      kind: "switch",
      workspaceId: "apps",
    });
  });
});
