import { describe, expect, it, vi } from "vitest";
import { endWorktreePanes } from "./endWorktreePanes";
import type { TerminalLifecycle, TerminalSession, Worktree } from "./types";

const worktree = { path: "/repo/feature", workspaceId: "ssh:host-1" } as Worktree;

function pane(id: string, lifecycle: TerminalLifecycle = "running", path = worktree.path) {
  return {
    id, backendSessionId: `backend-${id}`, cwd: path, worktreePath: path, workspaceId: "ssh:host-1", lifecycle,
  } as TerminalSession;
}

function shown(...sessions: TerminalSession[]): Parameters<typeof endWorktreePanes>[0][number] {
  return {
    sessions: Object.fromEntries(sessions.map((session) => [session.id, session])),
    layout: {
      tabs: sessions.map((session) => ({ id: `tab-${session.id}`, label: `Name ${session.id}`, sessionId: session.id })),
      activeTabId: null,
      layoutsByTabId: {},
    },
  };
}

function refusing(errors: Record<string, string>) {
  return vi.fn(async (id: string) => {
    if (errors[id]) throw { code: errors[id], message: "refused", details: {} };
  });
}

describe("endWorktreePanes", () => {
  it("counts panes that already ended as closed and closes the others", async () => {
    const close = refusing({ "backend-gone": "SESSION_NOT_FOUND", "backend-exited": "INTERNAL_ERROR" });
    const states = [shown(pane("gone"), pane("exited", "exited"), pane("live")), shown(pane("live"), pane("else", "running", "/repo"))];
    await expect(endWorktreePanes(states, worktree, close)).resolves.toBe(true);
    expect(close.mock.calls).toEqual([["backend-gone"], ["backend-exited"], ["backend-live"]]);
  });

  it("names the pane that refused, after closing the others", async () => {
    const close = refusing({ "backend-stuck": "INTERNAL_ERROR" });
    await expect(endWorktreePanes([shown(pane("stuck"), pane("live"))], worktree, close)).rejects.toEqual({
      code: "INTERNAL_ERROR",
      message: 'Could not close "Name stuck": refused',
    });
    expect(close).toHaveBeenCalledWith("backend-live");
  });

  it("answers that this window has no pane there", async () => {
    await expect(endWorktreePanes([shown(pane("else", "running", "/repo"))], worktree, refusing({}))).resolves.toBe(false);
  });
});
