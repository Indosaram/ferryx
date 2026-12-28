import { describe, expect, it } from "vitest";

import { worktreeActivityKey } from "../components/sidebar/sidebarModel";
import { wireWorktreeKey } from "../state/layoutSync";
import { loadRemoteSidebar } from "./remoteSidebarSource";

const main = { path: "/repos/alpha" };
const side = { path: "/repos/alpha-side" };

describe("phone sidebar after the last desktop window closed", () => {
  const node = (path: string) => ({
    key: path, workspaceId: "alpha", path, worktreeSlug: null, lifecycleKey: path, lifecycle: null,
    pinnedTabs: [], label: path, hostLabel: null, stale: false, listingFailure: null,
  });
  const saved = {
    schemaVersion: 1, revision: 3, generatedAt: "2026-12-28T00:00:00Z", source: "desktop",
    collapsedGroupIds: [], advancedFeatures: true, emptyState: null,
    projects: [
      { groupId: "alpha", label: "Alpha", worktrees: [node(main.path), node(side.path)] },
      { groupId: "daemon:x", label: "Paired only", worktrees: [] },
    ],
  };

  it("keeps the saved rows and follows the owner's order and marks", async () => {
    let order = ["main", wireWorktreeKey(side, main.path)];
    let readAt: number | undefined;
    const load = () => loadRemoteSidebar(async (path) => {
      const answers: Record<string, unknown> = {
        "/api/v1/workspace/sidebar": { model: saved, live: false },
        "/api/v1/workspace/projects?scope=auto": {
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
    order = [wireWorktreeKey(side, main.path)!, "main"];
    readAt = 2;
    expect(await shown()).toMatchObject({ paths: [side.path, main.path], unread: {} });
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
          worktreeOrder: [wireWorktreeKey(side, main.path), "main"],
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
