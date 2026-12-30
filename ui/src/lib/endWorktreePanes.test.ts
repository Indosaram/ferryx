import { describe, expect, it, vi } from "vitest";
import { countWorktreePanes, endWorktreePanes } from "./endWorktreePanes";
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

  it.each([
    ["closes nothing under another desktop's lock", { ownerSessionId: "owner-1" }, false],
    ["closes nothing when only a plain SSH pane is here", { backendSessionId: "ssh-1" }, false],
    ["closes its panes under its own lock", { ownerSessionId: "owner-other" }, true],
    ["closes its panes when an owner id is not known yet", {}, true],
  ])("%s", async (_name, known, ended) => {
    const close = refusing({});
    const here = { ...pane("here"), backendSessionId: "daemon-session:unresolved", ...known };
    await expect(endWorktreePanes([shown(here)], worktree, close, "owner-other")).resolves.toBe(ended);
    expect(close).toHaveBeenCalledTimes(ended ? 1 : 0);
  });

  it("counts the live terminals and running agents once each", () => {
    const state = {
      ...shown(pane("agent"), pane("shell"), pane("exited", "exited"), pane("else", "running", "/repo")),
      activityBySessionId: { agent: { state: "working", title: "", isAgent: true }, else: { state: "working", title: "", isAgent: true } },
    } as Parameters<typeof countWorktreePanes>[0][number];
    expect(countWorktreePanes([state, state], worktree)).toEqual({ terminals: 2, agents: 1, elsewhere: 0 });
  });

  it("counts the panes another device is known to control", () => {
    const held = { ...pane("held"), remoteConnectionState: "disconnected", remoteFailure: { kind: "disconnected", message: "CONTROL_CONFLICT", holder: "Studio" } } as TerminalSession;
    const lost = { ...pane("lost"), remoteConnectionState: "reconnecting" } as TerminalSession;
    const state = { ...shown(pane("mine"), held, lost), activityBySessionId: {} } as Parameters<typeof countWorktreePanes>[0][number];
    expect(countWorktreePanes([state, state], worktree)).toEqual({ terminals: 3, agents: 0, elsewhere: 1 });
  });

  it("leaves a role pane running and out of the count", async () => {
    const supervisor = { ...pane("supervisor"), rolePane: { role: "supervisor" } } as TerminalSession;
    const close = refusing({});
    const state = { ...shown(supervisor, pane("live")), activityBySessionId: {} } as Parameters<typeof countWorktreePanes>[0][number];
    expect(countWorktreePanes([state], worktree)).toEqual({ terminals: 1, agents: 0, elsewhere: 0 });
    await expect(endWorktreePanes([state], worktree, close)).resolves.toBe(true);
    expect(close.mock.calls).toEqual([["backend-live"]]);
  });

  it("answers that this window has no pane there", async () => {
    await expect(endWorktreePanes([shown(pane("else", "running", "/repo"))], worktree, refusing({}))).resolves.toBe(false);
  });
});
