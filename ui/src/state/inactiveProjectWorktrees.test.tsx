import { act, renderHook, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import type { RegisteredProject, Worktree, WorktreeChangedPayload } from "../lib/types";
import { clearWorkspaceSnapshot, setWorkspaceSnapshot } from "./workspaceSnapshotCache";
import { createLayoutState } from "./layout";
import type { WorkspaceState } from "./workspaceStore";
import {
  useInactiveProjectWorktrees,
  type InactiveProjectWorktreeServices,
} from "./inactiveProjectWorktrees";
import { worktreeListingFailureStore } from "./worktreeListingFailures";

type WorktreeChangedHandler = (payload: WorktreeChangedPayload) => void;
let worktreeChangedHandlerRef: WorktreeChangedHandler | null = null;

const gitProject: RegisteredProject = {
  workspaceId: "orca-lite",
  repoRoot: "/Users/dev/orca-lite",
  gitRoot: "/Users/dev/orca-lite",
};

const plainProject: RegisteredProject = {
  workspaceId: "superwiki-mail-otp",
  repoRoot: "/Users/dev/superwiki-mail-otp",
  gitRoot: null,
};

const mainWorktree: Worktree = {
  path: "/Users/dev/orca-lite",
  head: "abc123",
  branch: "refs/heads/main",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

function createServices(overrides?: Partial<InactiveProjectWorktreeServices>) {
  return {
    registerProject: vi.fn(async (request: { workspaceId: string; repoPath: string }) => ({
      workspaceId: request.workspaceId,
      repoRoot: request.repoPath,
      gitRoot: request.workspaceId === "orca-lite" ? request.repoPath : null,
    })),
    listWorktrees: vi.fn(async (workspaceId: string) => (workspaceId === "orca-lite" ? [mainWorktree] : [])),
    ...overrides,
  } satisfies InactiveProjectWorktreeServices;
}

async function settleServices(services: InactiveProjectWorktreeServices) {
  await act(async () => {
    await Promise.allSettled(vi.mocked(services.registerProject).mock.results.map((result) => result.value));
    await Promise.allSettled(vi.mocked(services.listWorktrees).mock.results.map((result) => result.value));
  });
}

describe("useInactiveProjectWorktrees", () => {
  beforeEach(() => {
    clearWorkspaceSnapshot();
    worktreeListingFailureStore.reset();
  });

  it("pre-seeds inactive project worktrees synchronously from cached workspace snapshots", () => {
    const cachedWorktree: Worktree = {
      path: "/Users/dev/orca-lite/.orca-worktrees/wt-cached",
      branch: "refs/heads/orca/orca-lite/cached",
      head: "cafebabe",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };
    setWorkspaceSnapshot(gitProject.workspaceId, {
      workspaceId: gitProject.workspaceId,
      worktrees: [mainWorktree, cachedWorktree],
      activeWorktreePath: mainWorktree.path,
    } as WorkspaceState);

    const services = createServices();
    const { result } = renderHook(() =>
      useInactiveProjectWorktrees([gitProject, plainProject], plainProject.workspaceId, [], services),
    );

    // Initial synchronous render must already contain the cached worktrees
    expect(result.current[gitProject.workspaceId]).toEqual([mainWorktree, cachedWorktree]);
  });
  it("publishes freshly registered Git metadata for inactive project grouping", async () => {
    const onRegistered = vi.fn();
    const registered = {
      ...gitProject,
      gitRemote: "https://github.com/team/app.git",
      gitCommonDir: "/Users/dev/orca-lite/.git",
    };
    const services = createServices({ registerProject: vi.fn(async () => registered) });
    renderHook(() =>
      useInactiveProjectWorktrees([gitProject], "other", [], services, onRegistered),
    );
    await settleServices(services);
    expect(onRegistered).toHaveBeenCalledWith(registered);
  });

  it("registers then lists worktrees for inactive projects only", async () => {
    const services = createServices();
    const { result } = renderHook(() =>
      useInactiveProjectWorktrees([gitProject, plainProject], plainProject.workspaceId, [], services),
    );

    await settleServices(services);
    expect(result.current[gitProject.workspaceId]).toEqual([mainWorktree]);

    // Nobody adds the project here: one that another window removed has to stay away.
    expect(services.registerProject).toHaveBeenCalledWith({
      workspaceId: gitProject.workspaceId,
      repoPath: gitProject.repoRoot,
      isListed: true,
    });
    expect(services.listWorktrees).toHaveBeenCalledTimes(1);
    expect(services.listWorktrees).toHaveBeenCalledWith(gitProject.workspaceId);
    expect(result.current[plainProject.workspaceId]).toBeUndefined();
  });

  it.each(["local", "ssh"] as const)("keeps the known worktrees of a %s project whose git state is not known", async (kind) => {
    const project: RegisteredProject = kind === "local" ? plainProject
      : { ...plainProject, workspaceId: "ssh:plain", target: { kind: "ssh", hostId: "host" } };
    const known = [project.repoRoot, `${project.repoRoot}/.ferryx-worktrees/ws/feature`].map((path) => ({ ...mainWorktree, path }));
    setWorkspaceSnapshot(project.workspaceId, { workspaceId: project.workspaceId, worktrees: known, activeWorktreePath: known[0].path } as WorkspaceState);
    const marker: RegisteredProject = { ...gitProject, workspaceId: "marker" };
    const services = createServices({ listWorktrees: vi.fn(async (workspaceId: string) => workspaceId === "marker" ? [mainWorktree] : []) });
    const { result } = renderHook(() =>
      useInactiveProjectWorktrees([gitProject, project, marker], gitProject.workspaceId, [], services),
    );
    // Both projects land in one update, so the marker's rows prove that this one was decided.
    await waitFor(() => expect(result.current.marker).toEqual([mainWorktree]));
    expect(result.current[project.workspaceId].map((row) => row.path)).toEqual(known.map((row) => row.path));
  });

  it.each(["running", "ended"])("lists the row of an unlisted worktree while its pane is not ended (%s)", async (end) => {
    const held: Worktree = { ...mainWorktree, path: `${gitProject.repoRoot}/.ferryx-worktrees/ws/held` };
    setWorkspaceSnapshot(gitProject.workspaceId, {
      workspaceId: gitProject.workspaceId, worktrees: [mainWorktree, held], activeWorktreePath: mainWorktree.path,
      layout: createLayoutState(),
      worktreeLayouts: { [held.path]: createLayoutState([{ id: "tab-held", label: "held", sessionId: "held" }]) },
      sessions: { held: { id: "held", cwd: held.path, worktreePath: held.path, backendSessionId: "backend-held", lifecycle: "running",
        ...(end === "ended" ? { continuity: { state: "interrupted", owned: false, reason: "endedByOwner" } } : {}) } },
    } as unknown as WorkspaceState);
    const listed: Worktree = { ...mainWorktree, head: "listed" };
    const services = createServices({ listWorktrees: vi.fn(async () => [listed]) });
    const { result } = renderHook(() =>
      useInactiveProjectWorktrees([gitProject, plainProject], plainProject.workspaceId, [], services),
    );
    await waitFor(() => expect(result.current[gitProject.workspaceId][0]).toEqual(listed));
    expect(result.current[gitProject.workspaceId]).toEqual(end === "ended" ? [listed] : [listed, held]);
  });

  it("keeps the known worktrees when a change event is answered with no git state", async () => {
    const known = [plainProject.repoRoot, `${plainProject.repoRoot}/.ferryx-worktrees/ws/feature`].map((path) => ({ ...mainWorktree, path }));
    setWorkspaceSnapshot(plainProject.workspaceId, { workspaceId: plainProject.workspaceId, worktrees: known, activeWorktreePath: known[0].path } as WorkspaceState);
    const services = createServices({
      onWorktreeChanged: vi.fn(async (handler: WorktreeChangedHandler) => { worktreeChangedHandlerRef = handler; return () => undefined; }),
    });
    const { result } = renderHook(() =>
      useInactiveProjectWorktrees([gitProject, plainProject], gitProject.workspaceId, [], services),
    );
    await settleServices(services);
    const listWorktrees = vi.mocked(services.listWorktrees);
    const callsBefore = listWorktrees.mock.calls.length;
    act(() => { worktreeChangedHandlerRef?.({ workspaceId: plainProject.workspaceId, kind: "deleted", worktree: { wsId: "ws", slug: "other" } }); });
    expect(listWorktrees.mock.calls.length).toBe(callsBefore + 1);
    await settleServices(services);
    expect(result.current[plainProject.workspaceId]).toEqual(known);
  });

  it("falls back to the folder root for inactive plain projects", async () => {
    const services = createServices();
    const { result } = renderHook(() =>
      useInactiveProjectWorktrees([gitProject, plainProject], gitProject.workspaceId, [], services),
    );

    await settleServices(services);
    expect(result.current[plainProject.workspaceId]).toEqual([
        {
          path: plainProject.repoRoot,
          head: "",
          branch: null,
          bare: false,
          detached: false,
          locked: null,
          prunable: null,
        },
      ]);
  });

  it("does not list worktrees for a project whose registration reports a root conflict", async () => {
    const services = createServices({
      registerProject: vi.fn(async () => {
        throw { code: "WORKSPACE_ALREADY_REGISTERED", message: "already registered" };
      }),
    });

    const { result } = renderHook(() =>
      useInactiveProjectWorktrees([gitProject, plainProject], "superwiki-mail-otp", [], services),
    );

    await settleServices(services);
    expect(services.registerProject).toHaveBeenCalled();
    expect(services.listWorktrees).not.toHaveBeenCalledWith("orca-lite");
    expect(result.current["orca-lite"] ?? []).toEqual([]);
    expect(worktreeListingFailureStore.getState()).toEqual({});
  });

  it("keeps other projects usable when one listing fails", async () => {
    const services = createServices({
      listWorktrees: vi.fn(async (workspaceId: string) => {
        if (workspaceId === "orca-lite") throw new Error("WORKSPACE_NOT_FOUND");
        return [];
      }),
    });
    const { result } = renderHook(() =>
      useInactiveProjectWorktrees([gitProject, plainProject], "other", [], services),
    );

    await settleServices(services);
    expect(result.current[gitProject.workspaceId]).toEqual([]);
    expect(result.current[plainProject.workspaceId]).toHaveLength(1);
  });

  it("marks a failed listing as unavailable and clears it once a later listing succeeds", async () => {
    let failListing = true;
    const services = createServices({
      listWorktrees: vi.fn(async (workspaceId: string) => {
        if (workspaceId === "orca-lite" && failListing) {
          throw { code: "GIT_FAILED", message: "git worktree list failed" };
        }
        return workspaceId === "orca-lite" ? [mainWorktree] : [];
      }),
    });
    const { result, rerender } = renderHook(
      ({ activeId }) => useInactiveProjectWorktrees([gitProject, plainProject], activeId, [], services),
      { initialProps: { activeId: "other" } },
    );

    await settleServices(services);
    expect(worktreeListingFailureStore.getState()).toEqual({
      "orca-lite": "Couldn't load worktrees. Something went wrong. Try again.",
    });

    failListing = false;
    rerender({ activeId: plainProject.workspaceId });
    await settleServices(services);
    expect(result.current["orca-lite"]).toEqual([mainWorktree]);
    expect(worktreeListingFailureStore.getState()).toEqual({});
  });

  it("drops the unavailable mark when the failing project becomes active", async () => {
    const services = createServices({
      listWorktrees: vi.fn(async (workspaceId: string) => {
        if (workspaceId === "orca-lite") throw { code: "GIT_FAILED", message: "connection reset" };
        return [];
      }),
    });
    const { rerender } = renderHook(
      ({ activeId }) => useInactiveProjectWorktrees([gitProject, plainProject], activeId, [], services),
      { initialProps: { activeId: "other" } },
    );
    await settleServices(services);
    expect(worktreeListingFailureStore.getState()).toEqual({
      "orca-lite": "Couldn't load worktrees. Something went wrong. Try again.",
    });

    rerender({ activeId: gitProject.workspaceId });
    await settleServices(services);
    expect(worktreeListingFailureStore.getState()).toEqual({});
  });

  it("retains outgoing active project rows in cache immediately after active project changes before async listing resolves", async () => {
    let resolveGitProjectListing: (value: Worktree[]) => void = () => {
      throw new Error("resolveGitProjectListing not initialized");
    };
    const gitProjectListingPromise = new Promise<Worktree[]>((resolve) => {
      resolveGitProjectListing = resolve;
    });

    const services = createServices({
      listWorktrees: vi.fn(async (workspaceId: string) => {
        if (workspaceId === gitProject.workspaceId) {
          return gitProjectListingPromise;
        }
        return [];
      }),
    });

    const { result, rerender } = renderHook(
      ({ activeId, activeWorktrees }) =>
        useInactiveProjectWorktrees([gitProject, plainProject], activeId, activeWorktrees, services),
      {
        initialProps: {
          activeId: gitProject.workspaceId,
          activeWorktrees: [mainWorktree],
        },
      },
    );

    rerender({
      activeId: plainProject.workspaceId,
      activeWorktrees: [],
    });

    expect(result.current[gitProject.workspaceId]).toEqual([mainWorktree]);

    await act(async () => { resolveGitProjectListing([mainWorktree]); await gitProjectListingPromise; });
    expect(result.current[gitProject.workspaceId]).toEqual([mainWorktree]);
  });

  it("re-lists an inactive project when the backend reports one of its worktrees deleted", async () => {
    let worktreeChangedHandler: WorktreeChangedHandler | null = null;
    const services = createServices({
      onWorktreeChanged: vi.fn(async (handler: WorktreeChangedHandler) => {
        worktreeChangedHandler = handler;
        return () => undefined;
      }),
      listWorktrees: vi.fn(async (workspaceId: string) => {
        if (workspaceId === gitProject.workspaceId) {
          return [mainWorktree];
        }
        return [];
      }),
    });

    const { result } = renderHook(() =>
      useInactiveProjectWorktrees([gitProject, plainProject], plainProject.workspaceId, [], services),
    );

    await settleServices(services);
    expect(result.current[gitProject.workspaceId]).toEqual([mainWorktree]);

    expect(worktreeChangedHandler).not.toBeNull();
    services.listWorktrees = vi.fn(async () => []);
    act(() => { worktreeChangedHandler!({
      workspaceId: gitProject.workspaceId,
      kind: "deleted",
      worktree: { wsId: gitProject.workspaceId, slug: "main" },
    }); });

    await settleServices(services);
    expect(result.current[gitProject.workspaceId]).toEqual([]);
  });

  it("re-lists an inactive project when the rescan reports an externally created worktree", async () => {
    const externalWorktree: Worktree = {
      path: "/Users/dev/orca-lite/.orca-worktrees/wt-agent-task",
      head: "def456",
      branch: "refs/heads/orca/orca-lite/agent-task",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };
    let worktreeChangedHandler: WorktreeChangedHandler | null = null;
    const services = createServices({
      onWorktreeChanged: vi.fn(async (handler: WorktreeChangedHandler) => {
        worktreeChangedHandler = handler;
        return () => undefined;
      }),
      listWorktrees: vi.fn(async () => [mainWorktree]),
    });

    const { result } = renderHook(() =>
      useInactiveProjectWorktrees([gitProject, plainProject], plainProject.workspaceId, [], services),
    );

    await settleServices(services);
    expect(result.current[gitProject.workspaceId]).toEqual([mainWorktree]);

    services.listWorktrees = vi.fn(async () => [mainWorktree, externalWorktree]);
    act(() => { worktreeChangedHandler!({
      workspaceId: gitProject.workspaceId,
      kind: "created",
      worktree: { wsId: "orca-lite", slug: "agent-task" },
    }); });

    await settleServices(services);
    expect(result.current[gitProject.workspaceId]).toEqual([mainWorktree, externalWorktree]);
  });

  it("re-lists an inactive project when the rescan reports updated worktree metadata", async () => {
    let worktreeChangedHandler: WorktreeChangedHandler | null = null;
    const services = createServices({
      onWorktreeChanged: vi.fn(async (handler: WorktreeChangedHandler) => {
        worktreeChangedHandler = handler;
        return () => undefined;
      }),
      listWorktrees: vi.fn(async () => [mainWorktree]),
    });

    const { result } = renderHook(() =>
      useInactiveProjectWorktrees([gitProject, plainProject], plainProject.workspaceId, [], services),
    );

    await settleServices(services);
    expect(result.current[gitProject.workspaceId]).toEqual([mainWorktree]);

    const movedWorktree: Worktree = { ...mainWorktree, head: "fed987" };
    services.listWorktrees = vi.fn(async () => [movedWorktree]);
    act(() => { worktreeChangedHandler!({
      workspaceId: gitProject.workspaceId,
      kind: "updated",
      worktree: { wsId: "orca-lite", slug: "main" },
    }); });

    await settleServices(services);
    expect(result.current[gitProject.workspaceId]).toEqual([movedWorktree]);
  });

  it("ignores dirtyChanged events for local projects", async () => {
    const services = createServices({
      onWorktreeChanged: vi.fn(async (handler: WorktreeChangedHandler) => {
        worktreeChangedHandlerRef = handler;
        return () => undefined;
      }),
    });

    const { result } = renderHook(() =>
      useInactiveProjectWorktrees([gitProject, plainProject], plainProject.workspaceId, [], services),
    );

    await settleServices(services);
    expect(result.current[gitProject.workspaceId]).toEqual([mainWorktree]);
    const listWorktrees = services.listWorktrees as ReturnType<typeof vi.fn>;
    const callsBefore = listWorktrees.mock.calls.length;

    act(() => { worktreeChangedHandlerRef?.({
      workspaceId: gitProject.workspaceId,
      kind: "dirtyChanged",
      worktree: { wsId: "orca-lite", slug: "main" },
    }); });

    await settleServices(services);
    expect(listWorktrees.mock.calls.length).toBe(callsBefore);
  });

  it("ignores worktree change events for projects it does not track", async () => {
    const onWorktreeChanged = vi.fn(async (handler: WorktreeChangedHandler) => {
      worktreeChangedHandlerRef = handler;
      return () => undefined;
    });
    const services = createServices({ onWorktreeChanged });
    const { result } = renderHook(() =>
      useInactiveProjectWorktrees([gitProject, plainProject], gitProject.workspaceId, [], services),
    );

    await settleServices(services);
    expect(result.current[plainProject.workspaceId]).toHaveLength(1);
    const callsBefore = (services.listWorktrees as ReturnType<typeof vi.fn>).mock.calls.length;

    act(() => { worktreeChangedHandlerRef?.({
      workspaceId: "untracked-ws",
      kind: "deleted",
      worktree: { wsId: "untracked-ws", slug: "main" },
    }); });

    const callsAfter = (services.listWorktrees as ReturnType<typeof vi.fn>).mock.calls.length;
    expect(callsAfter).toBe(callsBefore);
  });
});
