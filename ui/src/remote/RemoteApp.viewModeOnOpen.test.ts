import { describe, expect, it } from "vitest";

import { machineTabsFromInventory, sameRemoteWorktree, SelectionFailure, selectionErrorMessage, viewModeAfterOpen } from "./RemoteApp";
import type { RemoteSessionInventoryEntry } from "./remoteSessionInventory";

function entry(sessionId: string, running: boolean): RemoteSessionInventoryEntry {
  return {
    machineId: "mach-1",
    workspaceId: "ferryx",
    worktreeSlug: "feature",
    worktreeLabel: "feature",
    sessionId,
    daemonEpoch: "7",
    title: sessionId,
    running,
    agentType: null,
    providerSessionId: null,
    activityState: null,
  };
}

describe("viewModeAfterOpen", () => {
  it("lands another worktree in chat whatever view was showing", () => {
    for (const current of ["chat", "terminal", "browser", "mail"] as const) {
      expect(viewModeAfterOpen(current, { sameWorktree: false, createTerminal: false })).toBe("chat");
    }
  });

  it("lands a terminal the user asked to create in the terminal", () => {
    expect(viewModeAfterOpen("chat", { sameWorktree: false, createTerminal: true })).toBe("terminal");
    expect(viewModeAfterOpen("browser", { sameWorktree: true, createTerminal: true })).toBe("terminal");
  });

  it("keeps the user's chat or terminal switch within the same worktree", () => {
    expect(viewModeAfterOpen("terminal", { sameWorktree: true, createTerminal: false })).toBe("terminal");
    expect(viewModeAfterOpen("chat", { sameWorktree: true, createTerminal: true })).toBe("chat");
  });

  it("lands on terminal when preferTerminal is set, even from chat in the same or another worktree", () => {
    for (const current of ["chat", "terminal", "browser", "mail"] as const) {
      expect(viewModeAfterOpen(current, { sameWorktree: false, createTerminal: false, preferTerminal: true })).toBe("terminal");
      expect(viewModeAfterOpen(current, { sameWorktree: true, createTerminal: false, preferTerminal: true })).toBe("terminal");
    }
  });

  it("never carries a browser or mail view onto a picked session", () => {
    expect(viewModeAfterOpen("browser", { sameWorktree: true, createTerminal: false })).toBe("chat");
    expect(viewModeAfterOpen("mail", { sameWorktree: true, createTerminal: false })).toBe("chat");
  });
});

describe("sameRemoteWorktree", () => {
  it("compares workspace and slug, and a root checkout by its path", () => {
    expect(sameRemoteWorktree({ workspaceId: "ws", worktreeSlug: "a" }, { workspaceId: "ws", worktreeSlug: "a" })).toBe(true);
    expect(sameRemoteWorktree({ workspaceId: "ws", worktreeSlug: "a" }, { workspaceId: "ws", worktreeSlug: "b" })).toBe(false);
    expect(sameRemoteWorktree({ workspaceId: "ws", worktreeSlug: "a" }, { workspaceId: "other", worktreeSlug: "a" })).toBe(false);
    expect(sameRemoteWorktree({ workspaceId: "ws", worktreeSlug: null }, { workspaceId: "ws" })).toBe(true);
    expect(
      sameRemoteWorktree(
        { workspaceId: "ws", worktreeSlug: null, worktreePath: "/repo/ext-a" },
        { workspaceId: "ws", worktreeSlug: null, worktreePath: "/repo/ext-b" },
      ),
    ).toBe(false);
  });
});

describe("machineTabsFromInventory", () => {
  it("offers only sessions whose terminal is still running", () => {
    const tabs = machineTabsFromInventory([entry("live", true), entry("exited", false)], "ferryx", "feature", "feature");
    expect(tabs.map((tab) => tab.sessionId)).toEqual(["live"]);
  });

  it("shows the name a person gave the tab before the session's own title", () => {
    const [tab] = machineTabsFromInventory([{ ...entry("live", true), title: "Fix the login bug", givenName: "release" }], "ferryx", "feature", "feature");
    expect(tab).toMatchObject({ label: "release", givenName: "release" });
  });
});

describe("selectionErrorMessage", () => {
  it("names the computer that cannot start a terminal on an SSH project", () => {
    expect(selectionErrorMessage(new SelectionFailure("SSH_NO_TERMINAL"), "Indo MacBook Air")).toMatch(/^Indo MacBook Air reaches this project over SSH/);
    expect(selectionErrorMessage(new SelectionFailure("SSH_NO_TERMINAL"), null)).toBe("No terminal is running in this SSH project. Open one on your computer first.");
  });
});
