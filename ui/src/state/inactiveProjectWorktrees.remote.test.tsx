import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { useInactiveProjectWorktrees } from "./inactiveProjectWorktrees";
import type { RegisteredProject, WorktreeChangedPayload } from "../lib/types";
import { isMachineOffline, noteMachineAnswered, resetMachineContactForTests, sshMachineKey } from "../lib/machineContact";
import { worktreeListingFailureStore } from "./worktreeListingFailures";

afterEach(() => { cleanup(); resetMachineContactForTests(); worktreeListingFailureStore.reset(); });

it("uses the selected SSH folder when Git lists a parent worktree", async () => {
  const project: RegisteredProject = {
    workspaceId: "ssh:roblox", repoRoot: "C:\\Users\\sook\\code\\roblox-game-forge",
    gitRoot: "C:/Users/sook", gitBranch: "master", target: { kind: "ssh", hostId: "maho-win" },
  };
  const services = {
    registerProject: vi.fn(),
    listWorktrees: vi.fn(async () => [{
      path: "C:/Users/sook", head: "", branch: "master", bare: false,
      detached: false, locked: null, prunable: null,
    }]),
  };
  const hook = renderHook(() => useInactiveProjectWorktrees([project], "local", [], services));
  await act(async () => {});

  expect(hook.result.current[project.workspaceId]).toEqual([expect.objectContaining({
    workspaceId: project.workspaceId, path: project.repoRoot, branch: null,
  })]);
  expect(services.registerProject).not.toHaveBeenCalled();
});

it("initially lists an inactive git-backed SSH project's worktrees", async () => {
  const project: RegisteredProject = {
    workspaceId: "ssh:build",
    repoRoot: "/srv/repo",
    gitRoot: "/srv/repo",
    target: { kind: "ssh", hostId: "build" },
  };
  const mockWorktrees = [
    {
      workspaceId: "ssh:build",
      path: "/srv/repo",
      head: "abc",
      branch: "refs/heads/main",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    },
    {
      workspaceId: "ssh:build",
      path: "/srv/repo/.orca-worktrees/wt-feat",
      head: "def",
      branch: "refs/heads/orca/ssh-build/feat",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    },
  ];
  const services = {
    registerProject: vi.fn(),
    listWorktrees: vi.fn(async () => mockWorktrees),
  };
  const hook = renderHook(() =>
    useInactiveProjectWorktrees([project], "local", [], services as any),
  );
  await act(async () => {});
  expect(services.registerProject).not.toHaveBeenCalled();
  expect(services.listWorktrees).toHaveBeenCalledWith("ssh:build");
  expect(hook.result.current[project.workspaceId]).toEqual(mockWorktrees);
});

it("never registers an inactive SSH path with local project services and relists on worktree changed", async () => {
  const project: RegisteredProject = { workspaceId: "ssh:build", repoRoot: "/srv/repo", gitRoot: "/srv/repo", target: { kind: "ssh", hostId: "build" } };
  let onChanged!: (payload: WorktreeChangedPayload) => void;
  const services = {
    registerProject: vi.fn(async () => project), listWorktrees: vi.fn(async () => []),
    onWorktreeChanged: vi.fn(async (handler: (payload: WorktreeChangedPayload) => void) => { onChanged = handler; return () => undefined; }),
  };
  const hook = renderHook(({ target }) => useInactiveProjectWorktrees([target], "local", [], services), { initialProps: { target: project } });
  await act(async () => { await services.onWorktreeChanged.mock.results[0].value; });
  expect(services.registerProject).not.toHaveBeenCalled();
  expect(services.listWorktrees).toHaveBeenCalledWith(project.workspaceId);
  services.listWorktrees.mockClear();
  expect(hook.result.current[project.workspaceId]).toEqual([expect.objectContaining({ path: project.repoRoot, workspaceId: project.workspaceId })]);
  act(() => { onChanged({ workspaceId: project.workspaceId, kind: "created", worktree: { wsId: project.workspaceId, slug: "feat" } }); });
  expect(services.listWorktrees).toHaveBeenCalledWith(project.workspaceId);
  expect(services.registerProject).not.toHaveBeenCalled();
  services.listWorktrees.mockClear();
  await act(async () => { hook.rerender({ target: { ...project, repoRoot: "/srv/canonical", target: { kind: "ssh", hostId: "other-host" } } }); });
  expect(hook.result.current[project.workspaceId]).toEqual([expect.objectContaining({ path: "/srv/canonical" })]);
  expect(services.registerProject).not.toHaveBeenCalled();
  expect(services.listWorktrees).toHaveBeenCalledWith(project.workspaceId);
});

it.each([
  ["the machine answers again", { code: "IO_ERROR", message: "SSH operation timed out", details: { stage: "transport" } }, true, () => noteMachineAnswered(sshMachineKey("build"))],
  ["the window is focused", { code: "IO_ERROR", message: "sh: 1: git: not found" }, false, () => window.dispatchEvent(new Event("focus"))],
] as const)("asks for a failed SSH listing again when %s", async (_case, failure, isOffline, wake) => {
  const project: RegisteredProject = { workspaceId: "ssh:build", repoRoot: "/srv/repo", gitRoot: "/srv/repo", target: { kind: "ssh", hostId: "build" } };
  const row = { workspaceId: "ssh:build", path: "/srv/repo", head: "abc", branch: "main", bare: false, detached: false, locked: null, prunable: null };
  const services = { registerProject: vi.fn(), listWorktrees: vi.fn(async () => [row]) };
  services.listWorktrees.mockRejectedValueOnce(failure);
  const hook = renderHook(() => useInactiveProjectWorktrees([project], "local", [], services));
  await act(async () => {});
  expect(isMachineOffline(sshMachineKey("build"))).toBe(isOffline);
  expect(worktreeListingFailureStore.getState()["ssh:build"]).toBe(
    "Couldn't load worktrees. Something went wrong. Try again.",
  );
  expect(worktreeListingFailureStore.getState()["ssh:build"]).not.toContain(failure.message);

  await act(async () => { wake(); });
  expect(services.listWorktrees).toHaveBeenCalledTimes(2);
  expect(hook.result.current["ssh:build"]).toEqual([expect.objectContaining({ path: "/srv/repo" })]);
  expect(worktreeListingFailureStore.getState()).toEqual({});
  expect(isMachineOffline(sshMachineKey("build"))).toBe(false);
});
