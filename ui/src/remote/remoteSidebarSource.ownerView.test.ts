import { describe, expect, it } from "vitest";

import { worktreeActivityKey } from "../components/sidebar/sidebarModel";
import { wireWorktreeKey } from "../state/layoutSync";
import { loadRemoteSidebar } from "./remoteSidebarSource";

const main = { path: "/repos/alpha" };
const side = { path: "/repos/alpha-side" };
// Without these the reader rejects a saved model as malformed and builds the inventory instead.
const published = { hostLabel: null, status: null, filterLabels: [], worktreesEmptyHint: null };

describe("phone sidebar after the last desktop window closed", () => {
  const node = (path: string) => ({
    key: path, workspaceId: "alpha", path, worktreeSlug: null, lifecycleKey: path, lifecycle: null,
    pinnedTabs: [], label: path, hostLabel: null, stale: false, listingFailure: null,
  });
  const saved = {
    schemaVersion: 1, revision: 3, generatedAt: "2026-12-28T00:00:00Z", source: "desktop",
    collapsedGroupIds: [], advancedFeatures: true, emptyState: null,
    projects: [
      {
        groupId: "alpha", primaryWorkspaceId: "alpha", label: "Alpha", ...published,
        members: [{ workspaceId: "alpha", kind: "local", machineId: null }], worktrees: [node(main.path), node(side.path)],
      },
      {
        groupId: "daemon:x", primaryWorkspaceId: "daemon:x", label: "Paired only", ...published,
        members: [{ workspaceId: "daemon:x", kind: "paired", machineId: null }], worktrees: [],
      },
    ],
  };

  it("keeps the saved rows and follows the owner's order and marks", async () => {
    let order = ["main", wireWorktreeKey(side, main.path, "alpha")];
    let readAt: number | undefined;
    const load = () => loadRemoteSidebar(async (path) => {
      const answers: Record<string, unknown> = {
        "/api/v1/workspace/sidebar": { model: saved, live: false },
        "/api/v1/workspace/projects": {
          projects: [{ workspaceId: "alpha", repoRoot: main.path, gitRoot: main.path, availability: "ready" }],
        },
        "/api/v1/workspace/worktrees?workspaceId=alpha": { worktrees: [main, side] },
        "/api/v1/workspace/view?workspaceId=alpha": {
          view: {
            workspaceId: "alpha", revision: 1, worktreeOrder: order,
            marks: [{ leafId: "leaf", state: "unread", episodeId: "done:1", ...(readAt ? { readAt } : {}) }],
          },
        },
        "/api/v1/workspace/layout?workspaceId=alpha&worktreeKey=main": {
          layout: { tabs: [{ paneTree: { type: "leaf", leafId: "leaf" } }] },
        },
      };
      return path in answers ? { status: 200, body: JSON.stringify(answers[path]) } : { status: 404, body: "" };
    });
    const shown = async () => {
      const result = await load();
      if (result.kind !== "ok") throw new Error(result.message);
      return {
        live: result.model.live,
        labels: result.model.projects.map((project) => project.label),
        paths: result.model.projects[0].worktrees.map((row) => row.path),
        unread: result.model.signals?.unreadWorktreeKeys ?? {},
      };
    };

    expect(await shown()).toEqual({
      live: false, labels: ["Alpha", "Paired only"], paths: [main.path, side.path],
      unread: { [worktreeActivityKey("alpha", main.path)]: true },
    });
    order = [wireWorktreeKey(side, main.path, "alpha")!, "main"];
    readAt = 2;
    expect(await shown()).toMatchObject({ paths: [side.path, main.path], unread: {} });
  });
});

describe("phone sidebar rows with no desktop window", () => {
  const node = (workspaceId: string, path: string) => ({
    key: `${workspaceId}:${path}`, workspaceId, path, worktreeSlug: null, lifecycleKey: path, lifecycle: null,
    pinnedTabs: [], label: `saved ${path}`, hostLabel: null, stale: false, listingFailure: null,
  });
  const group = (id: string, paths: string[], kind = "local") => ({
    groupId: id, primaryWorkspaceId: id, label: `Saved ${id}`, ...published,
    members: [{ workspaceId: id, kind, machineId: null }], worktrees: paths.map((path) => node(id, path)),
  });
  const saved = {
    schemaVersion: 1, revision: 3, generatedAt: "2026-12-28T00:00:00Z", source: "desktop",
    collapsedGroupIds: ["alpha"], advancedFeatures: true, emptyState: null,
    projects: [
      group("alpha", [main.path, side.path]),
      group("daemon:x", ["/paired/repo"], "paired"),
      group("ssh:box", ["/ssh/repo"], "ssh"),
      group("removed", ["/repos/removed"]),
    ],
  };
  const load = async (worktrees: unknown, overrides: Record<string, unknown> = {}) => {
    const answers: Record<string, unknown> = {
      "/api/v1/workspace/sidebar": { model: saved, live: false },
      "/api/v1/workspace/projects": {
        projects: ["alpha", "beta"].map((id) => ({
          workspaceId: id, repoRoot: id === "alpha" ? main.path : "/repos/beta", availability: "ready",
        })),
      },
      "/api/v1/workspace/worktrees?workspaceId=beta": { worktrees: [{ path: "/repos/beta" }] },
      ...(worktrees ? { "/api/v1/workspace/worktrees?workspaceId=alpha": { worktrees } } : {}),
      ...overrides,
    };
    const result = await loadRemoteSidebar(async (path) => (path in answers
      ? { status: 200, body: JSON.stringify(answers[path]) }
      : { status: 404, body: "" }));
    if (result.kind !== "ok") throw new Error(result.message);
    return result.model;
  };
  const paths = (model: Awaited<ReturnType<typeof load>>) =>
    model.projects.map((project) => [project.groupId, project.worktrees.map((row) => row.path)]);

  it("adds created worktrees and projects and drops deleted ones", async () => {
    const model = await load([main, { path: "/repos/alpha-new" }]);

    expect(paths(model)).toEqual([
      ["alpha", [main.path, "/repos/alpha-new"]],
      ["daemon:x", ["/paired/repo"]],
      ["ssh:box", ["/ssh/repo"]],
      ["beta", ["/repos/beta"]],
    ]);
    expect(model.projects[0].label).toBe("Saved alpha");
    expect(model.projects[0].worktrees[0].label).toBe(`saved ${main.path}`);
    expect(model.collapsedGroupIds).toEqual(["alpha"]);
  });

  it("keeps a local project only the last window's list still names", async () => {
    const model = await load([main], {
      "/api/v1/workspace/projects": {
        desktopLocalSnapshotExists: true,
        projects: [{ workspaceId: "alpha", repoRoot: main.path, availability: "ready" }],
      },
      "/api/v1/workspace/projects?scope=desktopLocal": {
        projects: [{ workspaceId: "removed", repoRoot: "/repos/removed", availability: "invalid" }],
      },
    });

    expect(model.projects.map((project) => project.groupId)).toContain("removed");
  });

  it("leaves out a project removed from the sidebar whose registry row remains", async () => {
    const model = await load([main], {
      "/api/v1/workspace/sidebar": { model: saved, live: false, removedProjects: ["beta"] },
    });

    expect(model.projects.map((project) => project.groupId)).toEqual(["alpha", "daemon:x", "ssh:box"]);
  });

  it("removes nothing when a listing fails or is only partly readable", async () => {
    for (const worktrees of [null, [main, { broken: true }]]) {
      expect(paths(await load(worktrees))[0]).toEqual(["alpha", [main.path, side.path]]);
    }
  });
});

describe("phone inventory sidebar", () => {
  it("shows the owner's order and unread marks", async () => {
    const answers: Record<string, unknown> = {
      "/api/v1/workspace/sidebar": { model: null },
      "/api/v1/workspace/projects?scope=auto": {
        projects: [{ workspaceId: "alpha", repoRoot: main.path, gitRoot: main.path, availability: "ready" }],
      },
      "/api/v1/workspace/worktrees?workspaceId=alpha": { worktrees: [main, side] },
      "/api/v1/workspace/view?workspaceId=alpha": {
        view: {
          workspaceId: "alpha",
          revision: 1,
          worktreeOrder: [wireWorktreeKey(side, main.path, "alpha"), "main"],
          marks: [{ leafId: "leaf", state: "unread", episodeId: "done:1" }],
        },
      },
      "/api/v1/workspace/layout?workspaceId=alpha&worktreeKey=main": {
        layout: { tabs: [{ paneTree: { type: "leaf", leafId: "leaf" } }] },
      },
    };
    const result = await loadRemoteSidebar(async (path) => (path in answers
      ? { status: 200, body: JSON.stringify(answers[path]) }
      : { status: 404, body: "" }));

    if (result.kind !== "ok") throw new Error(result.message);
    expect(result.model.projects[0].worktrees.map((row) => row.path)).toEqual([side.path, main.path]);
    expect(result.model.signals?.unreadWorktreeKeys).toEqual({ [worktreeActivityKey("alpha", main.path)]: true });
  });
});
