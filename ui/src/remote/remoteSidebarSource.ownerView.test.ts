import { describe, expect, it } from "vitest";

import { worktreeActivityKey } from "../components/sidebar/sidebarModel";
import { wireWorktreeKey } from "../state/layoutSync";
import { loadRemoteSidebar } from "./remoteSidebarSource";

const main = { path: "/repos/alpha" };
const side = { path: "/repos/alpha-side" };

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
