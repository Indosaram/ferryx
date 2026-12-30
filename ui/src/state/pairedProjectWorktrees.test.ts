import { afterEach, describe, expect, it, vi } from "vitest";
import { listPairedProjectWorktrees } from "./pairedProjectWorktrees";
import { PairedOperationError } from "../lib/pairedDaemonProject";
import { remoteHostStore } from "./remoteHostStore";
import type { RegisteredProject } from "../lib/types";

const adapter = vi.hoisted(() => ({
  projects: vi.fn(),
  worktrees: vi.fn(),
}));

vi.mock("../lib/pairedDaemonProject", () => ({
  createPairedDaemonProjectAdapter: vi.fn(() => adapter),
  PairedOperationError: class PairedOperationError extends Error {
    code: string;
    constructor(message: string, code?: string) {
      super(message);
      this.name = "PairedOperationError";
      this.code = code ?? message;
    }
  },
}));

afterEach(() => {
  remoteHostStore.reset();
  vi.clearAllMocks();
});

const project: RegisteredProject = {
  workspaceId: `daemon:${"a".repeat(64)}`,
  remoteWorkspaceId: "repo",
  repoRoot: "/srv/repo",
  gitRoot: "/srv/repo",
  target: { kind: "pairedDaemon", hostId: "a" },
};

describe("listPairedProjectWorktrees", () => {
  it("throws if project is not a paired daemon target or lacks remoteWorkspaceId", async () => {
    await expect(
      listPairedProjectWorktrees({ ...project, target: { kind: "local" } as any }),
    ).rejects.toThrow("PAIRED_OWNER_REQUIRED");

    await expect(
      listPairedProjectWorktrees({ ...project, remoteWorkspaceId: undefined } as any),
    ).rejects.toThrow("PAIRED_OWNER_REQUIRED");
  });

  it("returns null when remote state is not ready or host is offline", async () => {
    remoteHostStore.setState((s) => ({
      ...s,
      nativeStatus: "ready",
      machineFeaturesEnabled: true,
      hosts: {
        a: {
          hostId: "a",
          machineId: "machine-a",
          generation: "1",
          name: "Alpha",
          address: "",
          transport: "relay",
          authStatus: "paired",
          grantScope: "machine",
          online: false,
        },
      },
    }));

    const result = await listPairedProjectWorktrees(project);
    expect(result).toBeNull();
  });

  it("returns null when host generation changed mid-flight", async () => {
    remoteHostStore.setState((s) => ({
      ...s,
      nativeStatus: "ready",
      machineFeaturesEnabled: true,
      hosts: {
        a: {
          hostId: "a",
          machineId: "machine-a",
          generation: "1",
          name: "Alpha",
          address: "",
          transport: "relay",
          authStatus: "paired",
          grantScope: "machine",
          online: true,
        },
      },
    }));

    adapter.projects.mockResolvedValue({
      completeness: "complete",
      unavailableWorkspaceIds: [],
      projects: [{ ...project, availability: "ready" }],
    });
    adapter.worktrees.mockImplementation(async () => {
      // Simulate generation bump mid-flight
      remoteHostStore.setState((s) => ({
        ...s,
        hosts: {
          a: {
            ...s.hosts.a,
            generation: "2",
          },
        },
      }));
      return { worktrees: [{ workspaceId: "repo", path: "/srv/repo" }] };
    });

    const result = await listPairedProjectWorktrees(project);
    expect(result).toBeNull();
  });

  it("maps worktrees to the local workspaceId upon authoritative success", async () => {
    remoteHostStore.setState((s) => ({
      ...s,
      nativeStatus: "ready",
      machineFeaturesEnabled: true,
      hosts: {
        a: {
          hostId: "a",
          machineId: "machine-a",
          generation: "1",
          name: "Alpha",
          address: "",
          transport: "relay",
          authStatus: "paired",
          grantScope: "machine",
          online: true,
        },
      },
    }));

    adapter.projects.mockResolvedValue({
      completeness: "complete",
      unavailableWorkspaceIds: [],
      projects: [{ ...project, availability: "ready" }],
    });
    adapter.worktrees.mockResolvedValue({
      worktrees: [{ workspaceId: "repo", path: "/srv/repo" }],
    });

    const result = await listPairedProjectWorktrees(project);
    expect(result).toEqual([{ workspaceId: project.workspaceId, path: "/srv/repo" }]);
  });
});


describe("listPairedProjectWorktrees transport retry", () => {
  function readyHost() {
    remoteHostStore.setState((s) => ({
      ...s,
      nativeStatus: "ready",
      machineFeaturesEnabled: true,
      hosts: {
        a: {
          hostId: "a",
          machineId: "machine-a",
          generation: "1",
          name: "Alpha",
          address: "",
          transport: "relay",
          authStatus: "paired",
          grantScope: "machine",
          online: true,
        },
      },
    }));
  }

  function readyProjects() {
    return {
      completeness: "complete",
      unavailableWorkspaceIds: [],
      projects: [{ ...project, availability: "ready" }],
    };
  }

  it("retries PAIRED_HOST_INVALID_RESPONSE and lists rows once the tunnel recovers", async () => {
    readyHost();
    let projectsCalls = 0;
    adapter.projects.mockImplementation(() => {
      projectsCalls += 1;
      if (projectsCalls <= 2) return Promise.reject(new PairedOperationError("PAIRED_HOST_INVALID_RESPONSE"));
      return Promise.resolve(readyProjects());
    });
    adapter.worktrees.mockResolvedValue({ worktrees: [{ workspaceId: "repo", path: "/srv/repo" }] });

    const result = await listPairedProjectWorktrees(project);
    expect(projectsCalls).toBe(3);
    expect(result).toEqual([{ workspaceId: project.workspaceId, path: "/srv/repo" }]);
  });

  it("does not retry definitive host verdicts", async () => {
    readyHost();
    adapter.projects.mockRejectedValue(new PairedOperationError("INVALID_REQUEST"));
    await expect(listPairedProjectWorktrees(project)).rejects.toThrow("INVALID_REQUEST");
    expect(adapter.projects).toHaveBeenCalledTimes(1);
  });

  it("rejects a project missing from a complete inventory and says which machine lacks it", async () => {
    readyHost();
    adapter.projects.mockResolvedValue({ ...readyProjects(), projects: [] });
    await expect(listPairedProjectWorktrees(project)).rejects.toMatchObject({
      code: "PROJECT_NOT_FOUND", message: expect.stringContaining('Alpha has no project "repo"'),
    });
    expect(adapter.projects).toHaveBeenCalledTimes(1);
  });

  it.each([{ completeness: "partial" }, { unavailableWorkspaceIds: [project.workspaceId] }])(
    "keeps the rows when the inventory does not prove the project is gone: %o", async (answer) => {
      readyHost();
      adapter.projects.mockResolvedValue({ ...readyProjects(), projects: [], ...answer });
      await expect(listPairedProjectWorktrees(project)).resolves.toBeNull();
    });

  it("caps retry attempts at 2 resubmits", async () => {
    readyHost();
    adapter.projects.mockRejectedValue(new PairedOperationError("PAIRED_HOST_INVALID_RESPONSE"));
    await expect(listPairedProjectWorktrees(project)).rejects.toThrow("PAIRED_HOST_INVALID_RESPONSE");
    expect(adapter.projects).toHaveBeenCalledTimes(3);
  });

  it("does not retry TIMEOUT after the backend already exhausted its establishment budget", async () => {
    readyHost();
    adapter.projects.mockRejectedValue(new PairedOperationError("TIMEOUT"));
    await expect(listPairedProjectWorktrees(project)).rejects.toThrow("TIMEOUT");
    expect(adapter.projects).toHaveBeenCalledTimes(1);
  });

  it("retries STALE_REVISION against older hosts and succeeds once catalog settles", async () => {
    readyHost();
    let projectsCalls = 0;
    adapter.projects.mockImplementation(() => {
      projectsCalls += 1;
      if (projectsCalls <= 2) return Promise.reject(new PairedOperationError("STALE_REVISION"));
      return Promise.resolve(readyProjects());
    });
    adapter.worktrees.mockResolvedValue({ worktrees: [{ workspaceId: "repo", path: "/srv/repo" }] });

    const result = await listPairedProjectWorktrees(project);
    expect(projectsCalls).toBe(3);
    expect(result).toEqual([{ workspaceId: project.workspaceId, path: "/srv/repo" }]);
  });

  it("coalesces concurrent projects probes for projects on the same host and generation", async () => {
    readyHost();
    const projectB: RegisteredProject = {
      workspaceId: `daemon:${"b".repeat(64)}`,
      remoteWorkspaceId: "repo-b",
      repoRoot: "/srv/repo-b",
      gitRoot: "/srv/repo-b",
      target: { kind: "pairedDaemon", hostId: "a" },
    };
    const projectC: RegisteredProject = {
      workspaceId: `daemon:${"c".repeat(64)}`,
      remoteWorkspaceId: "repo-c",
      repoRoot: "/srv/repo-c",
      gitRoot: "/srv/repo-c",
      target: { kind: "pairedDaemon", hostId: "a" },
    };
    let resolveProjects!: (value: unknown) => void;
    const projectsGate = new Promise((resolve) => {
      resolveProjects = resolve;
    });
    adapter.projects.mockReturnValue(projectsGate);
    adapter.worktrees.mockImplementation(async (remoteId: string) => ({
      worktrees: [{ workspaceId: remoteId, path: `/srv/${remoteId}` }],
    }));

    const calls = Promise.all([
      listPairedProjectWorktrees(project),
      listPairedProjectWorktrees(project),
      listPairedProjectWorktrees(projectB),
      listPairedProjectWorktrees(projectC),
    ]);
    await Promise.resolve();
    resolveProjects({
      completeness: "complete",
      unavailableWorkspaceIds: [],
      projects: [
        { ...project, availability: "ready" },
        { ...projectB, availability: "ready" },
        { ...projectC, availability: "ready" },
      ],
    });
    const [a1, a2, b, c] = await calls;

    expect(adapter.projects).toHaveBeenCalledTimes(1);
    expect(adapter.worktrees).toHaveBeenCalledTimes(3);
    expect(a1).toEqual([{ workspaceId: project.workspaceId, path: "/srv/repo" }]);
    expect(a2).toEqual([{ workspaceId: project.workspaceId, path: "/srv/repo" }]);
    expect(b).toEqual([{ workspaceId: projectB.workspaceId, path: "/srv/repo-b" }]);
    expect(c).toEqual([{ workspaceId: projectC.workspaceId, path: "/srv/repo-c" }]);
  });

  it("returns null instead of retrying when host generation advances or host goes offline during backoff", async () => {
    vi.useFakeTimers();
    try {
      for (const transition of ["generation", "offline"] as const) {
        vi.clearAllMocks();
        readyHost();
        adapter.projects.mockRejectedValueOnce(new PairedOperationError("STALE_REVISION"));
        const pending = listPairedProjectWorktrees(project);
        await Promise.resolve();
        await Promise.resolve();

        remoteHostStore.setState((s) => ({
          ...s,
          hosts: {
            a: {
              ...s.hosts.a,
              ...(transition === "generation" ? { generation: "2" } : { online: false }),
            },
          },
        }));

        await vi.advanceTimersByTimeAsync(350);
        const result = await pending;
        expect(result).toBeNull();
        expect(adapter.projects).toHaveBeenCalledTimes(1);
      }
    } finally {
      vi.useRealTimers();
    }
  });

  it("returns null instead of throwing STALE_HOST_GENERATION when generation bumps mid-flight", async () => {
    readyHost();
    adapter.projects.mockImplementationOnce(async () => {
      remoteHostStore.setState((s) => ({
        ...s,
        hosts: { a: { ...s.hosts.a, generation: "2" } },
      }));
      throw new PairedOperationError("STALE_HOST_GENERATION");
    });

    await expect(listPairedProjectWorktrees(project)).resolves.toBeNull();
    expect(adapter.projects).toHaveBeenCalledTimes(1);
  });
});
