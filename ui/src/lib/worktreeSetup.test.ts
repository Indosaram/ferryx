import { afterEach, describe, expect, it, vi } from "vitest";

import { openCreatedWorktree, setupStartup, type CreatedWorktreeStep, type WorktreeSetupIo } from "./worktreeSetup";
import type { RegisteredProject } from "./tauri";
import type { Worktree } from "./types";

const local: RegisteredProject = { workspaceId: "app", repoRoot: "/repos/app", gitRoot: "/repos/app" };
const ssh = { ...local, workspaceId: "ssh:box:app", target: { kind: "ssh", hostId: "box" } } as RegisteredProject;
const paired = { ...local, target: { kind: "pairedDaemon", hostId: "h" }, remoteWorkspaceId: "app" } as RegisteredProject;
const worktree: Worktree = {
  path: "/repos/app/.ferryx-worktrees/app/feat",
  head: "abc",
  branch: "refs/heads/ferryx/app/feat",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

function io(setupCommand: string | null) {
  return {
    getWorktreeSettings: vi.fn(async () => ({ setupCommand })),
    writeTerminal: vi.fn(async () => undefined),
  } satisfies WorktreeSetupIo;
}

function step(owner: RegisteredProject, overrides: Partial<CreatedWorktreeStep> = {}) {
  return {
    owner,
    worktree,
    ensureTab: vi.fn(async () => "tab-plain"),
    ensureNewTab: vi.fn(async () => ({ tabId: "tab-new", createdBackendSessionId: "pty-1", typeSetupCommand: false })),
    ...overrides,
  } satisfies CreatedWorktreeStep;
}

afterEach(() => vi.restoreAllMocks());

describe("setupStartup", () => {
  it("runs the command as the pane's startup program on every platform", () => {
    expect(setupStartup("bun install", false)).toEqual({ kind: "agentLaunch", command: "/bin/sh", args: ["-c", "bun install"] });
    expect(setupStartup("bun install", true)).toEqual({
      kind: "agentLaunch",
      command: "powershell.exe",
      args: ["-NoLogo", "-Command", "bun install"],
    });
  });
});

describe("openCreatedWorktree", () => {
  it("starts the new tab with the setup command as its startup and types nothing", async () => {
    const setup = io("bun install");
    const created = step(local);
    await openCreatedWorktree(created, setup);
    expect(created.ensureNewTab).toHaveBeenCalledExactlyOnceWith(worktree, { command: "bun install", startup: setupStartup("bun install") });
    expect(created.ensureTab).not.toHaveBeenCalled();
    expect(setup.writeTerminal).not.toHaveBeenCalled();
  });

  it("types the command once into the new shell when the daemon refused the startup", async () => {
    const setup = io("bun install");
    const created = step(local, {
      ensureNewTab: vi.fn(async () => ({ tabId: "tab-new", createdBackendSessionId: "pty-1", typeSetupCommand: true })),
    });
    await openCreatedWorktree(created, setup);
    expect(setup.writeTerminal).toHaveBeenCalledExactlyOnceWith({ sessionId: "pty-1", data: "bun install\r" });
  });

  it("opens a plain tab when no command is set", async () => {
    const setup = io(null);
    const created = step(local);
    await openCreatedWorktree(created, setup);
    expect(created.ensureTab).toHaveBeenCalledOnce();
    expect(created.ensureNewTab).not.toHaveBeenCalled();
    expect(setup.writeTerminal).not.toHaveBeenCalled();
  });

  it("never reads settings for SSH or paired projects and still launches the agent", async () => {
    for (const owner of [ssh, paired]) {
      const setup = io("bun install");
      const launchAgent = vi.fn(async () => undefined);
      const created = step(owner, { launchAgent });
      await openCreatedWorktree(created, setup);
      expect(setup.getWorktreeSettings).not.toHaveBeenCalled();
      expect(created.ensureNewTab).not.toHaveBeenCalled();
      expect(setup.writeTerminal).not.toHaveBeenCalled();
      expect(launchAgent).toHaveBeenCalledOnce();
    }
  });

  it("still opens the tab and launches the agent when the settings read fails", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const setup = io(null);
    setup.getWorktreeSettings.mockRejectedValue(new Error("offline"));
    const launchAgent = vi.fn(async () => undefined);
    const created = step(local, { launchAgent });
    await openCreatedWorktree(created, setup);
    expect(created.ensureTab).toHaveBeenCalledOnce();
    expect(launchAgent).toHaveBeenCalledOnce();
    expect(warn).toHaveBeenCalledOnce();
  });

  it("launches the agent after the setup tab opens, without waiting on the command", async () => {
    const order: string[] = [];
    const created = step(local, {
      ensureNewTab: vi.fn(async () => {
        order.push("setup-tab");
        return { tabId: "tab-new", createdBackendSessionId: "pty-1", typeSetupCommand: false };
      }),
      launchAgent: async () => { order.push("agent"); },
    });
    await openCreatedWorktree(created, io("bun install"));
    expect(order).toEqual(["setup-tab", "agent"]);
  });
});
