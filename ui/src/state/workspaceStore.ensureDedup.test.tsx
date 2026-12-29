import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { SharedLayout } from "./layoutSync";
import { useWorkspaceStore, type WorkspaceServices } from "./workspaceStore";
import { replaceExitedShellSession } from "../lib/shellReplacement";
import { resetWorkspaceRestore } from "./workspaceRestore";
import { clearHmrWorkspaceState } from "./hmrWorkspaceState";
import { clearWorkspaceSnapshot } from "./workspaceSnapshotCache";
import type { Worktree } from "../lib/types";

const worktree: Worktree = {
  path: "/repo/feature",
  head: "abc",
  branch: "refs/heads/feature",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((done, fail) => { resolve = done; reject = fail; });
  return { promise, resolve, reject };
}

function gatedServices() {
  const spawns: Array<ReturnType<typeof deferred<string>>> = [];
  const spawnTerminal = vi.fn((_request: { workspaceId: string }) => {
    const gate = deferred<string>();
    spawns.push(gate);
    return gate.promise;
  });
  const services = {
    ensureTerminalEvents: vi.fn(async () => undefined),
    listWorktrees: vi.fn(async () => [worktree]),
    onWorktreeChanged: vi.fn(async () => () => undefined),
    isTauriRuntime: vi.fn(() => true),
    spawnTerminal,
    closeTerminal: vi.fn(async () => undefined),
    waitForTerminalExit: vi.fn(async () => undefined),
    getTerminalCwd: vi.fn(async () => worktree.path),
  };
  return { services, spawns, spawnTerminal };
}

async function spawnStarted(spawns: unknown[], count: number) {
  for (let i = 0; i < 20 && spawns.length < count; i += 1) await Promise.resolve();
  expect(spawns).toHaveLength(count);
}

describe.each([
  ["an SSH", "ssh:host:repo"],
  ["a paired", `daemon:${"a".repeat(64)}`],
])("opening %s worktree another desktop may already use", (_kind, workspaceId) => {
  const documentWith = (...sessionIds: string[]): SharedLayout => ({
    workspaceId,
    revision: 3,
    tabs: sessionIds.map((id) => ({
      id: `tab:${id}`, kind: "terminal", label: "main", pinned: false, paneTree: { type: "leaf", leafId: id, backendSessionId: id },
    })),
  });
  function open(services: ReturnType<typeof gatedServices>["services"], readSharedLayout: NonNullable<WorkspaceServices["readSharedLayout"]>) {
    return renderHook(() => useWorkspaceStore({ workspaceId, services: { ...services, readSharedLayout } })).result;
  }
  const clear = () => {
    resetWorkspaceRestore();
    clearHmrWorkspaceState();
    clearWorkspaceSnapshot();
  };
  beforeEach(clear);
  afterEach(() => {
    vi.useRealTimers();
    cleanup();
    clear();
  });

  it("starts no shell where the shared layout already has terminals", async () => {
    const { services, spawnTerminal } = gatedServices();
    const read = vi.fn(async () => documentWith("theirs"));
    const result = open(services, read);
    let opened!: string | null;
    await act(async () => { opened = await result.current.ensureTabForWorktree(worktree); });
    expect(opened).toBeNull();
    expect(read).toHaveBeenCalledWith(workspaceId, {
      worktreeKey: expect.stringMatching(/^ext:/), worktreePath: worktree.path, worktreePaths: [worktree.path],
    });
    expect(spawnTerminal).not.toHaveBeenCalled();
    expect(result.current.state.activeWorktreePath).toBe(worktree.path);
  });

  it("starts one only once the machine has said that there is none", async () => {
    const { services, spawns } = gatedServices();
    const listing = deferred<SharedLayout | null>();
    const result = open(services, () => listing.promise);
    let opening!: Promise<string | null>;
    await act(async () => { opening = result.current.ensureTabForWorktree(worktree); });
    expect(spawns).toHaveLength(0);
    await act(async () => { listing.resolve(documentWith()); await vi.waitFor(() => expect(spawns).toHaveLength(1)); });
    await act(async () => { spawns[0].resolve("backend-1"); await opening; });
    expect(result.current.state.layout.tabs).toHaveLength(1);
  });

  it("starts none, and says so, when the machine fails to answer", async () => {
    const { services, spawnTerminal } = gatedServices();
    const result = open(services, async () => { throw { code: "MACHINE_SERVICE_UNAVAILABLE", message: "x", details: {} }; });
    await act(async () => {
      await expect(result.current.ensureTabForWorktree(worktree)).rejects.toMatchObject({
        code: "WORKTREE_PANES_UNKNOWN", message: expect.stringContaining("didn't start another one"),
      });
    });
    expect(spawnTerminal).not.toHaveBeenCalled();
  });

  it("stops waiting for a silent machine after 10 seconds, and asks again on the next try", async () => {
    vi.useFakeTimers();
    const { services, spawns, spawnTerminal } = gatedServices();
    const read = vi.fn<NonNullable<WorkspaceServices["readSharedLayout"]>>(() => new Promise(() => {}));
    const result = open(services, read);
    let failure: unknown;
    await act(async () => {
      void result.current.ensureTabForWorktree(worktree).catch((error: unknown) => { failure = error; });
      await vi.advanceTimersByTimeAsync(9_999);
    });
    expect(failure).toBeUndefined();
    await act(async () => { await vi.advanceTimersByTimeAsync(1); });
    expect(failure).toMatchObject({ code: "WORKTREE_PANES_UNKNOWN" });
    expect(spawnTerminal).not.toHaveBeenCalled();

    read.mockResolvedValue(documentWith());
    let opening!: Promise<string | null>;
    await act(async () => {
      opening = result.current.ensureTabForWorktree(worktree);
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(spawns).toHaveLength(1);
    await act(async () => { spawns[0].resolve("backend-1"); await opening; });
  });

  it("still opens a shell under an older local daemon that cannot vouch for the layout", async () => {
    const { services, spawns } = gatedServices();
    const result = open(services, async () => { throw { code: "DAEMON_UPGRADE_REQUIRED", message: "x", details: {} }; });
    let opening!: Promise<string | null>;
    await act(async () => { opening = result.current.ensureTabForWorktree(worktree); await vi.waitFor(() => expect(spawns).toHaveLength(1)); });
    await act(async () => { spawns[0].resolve("backend-1"); await opening; });
    expect(result.current.state.layout.tabs).toHaveLength(1);
  });
});

describe("ensureTabForWorktree in-flight dedup", () => {
  beforeEach(() => {
    resetWorkspaceRestore();
    clearHmrWorkspaceState();
    clearWorkspaceSnapshot();
  });
  afterEach(() => {
    cleanup();
    resetWorkspaceRestore();
    clearHmrWorkspaceState();
    clearWorkspaceSnapshot();
  });

  it("shares one spawn and one tab across concurrent ensures of the same worktree", async () => {
    const { services, spawns, spawnTerminal } = gatedServices();
    const { result } = renderHook(() => useWorkspaceStore({ workspaceId: "ws-a", services }));

    let first!: Promise<string | null>;
    let second!: Promise<string | null>;
    act(() => {
      first = result.current.ensureTabForWorktree(worktree);
      second = result.current.ensureTabForWorktree(worktree);
    });
    expect(second).toBe(first);
    await act(async () => { await spawnStarted(spawns, 1); });

    await act(async () => {
      spawns[0].resolve("backend-1");
      await first;
    });

    expect(spawnTerminal).toHaveBeenCalledTimes(1);
    expect(result.current.state.layout.tabs).toHaveLength(1);
    expect(await second).toBe(result.current.state.layout.tabs[0].id);
  });

  it("releases a rejected ensure so the next click can retry", async () => {
    const { services, spawns, spawnTerminal } = gatedServices();
    const { result } = renderHook(() => useWorkspaceStore({ workspaceId: "ws-a", services }));

    let first!: Promise<string | null>;
    let joined!: Promise<string | null>;
    act(() => {
      first = result.current.ensureTabForWorktree(worktree);
      joined = result.current.ensureTabForWorktree(worktree);
    });
    await act(async () => { await spawnStarted(spawns, 1); });
    const failure = { code: "PAIRED_HOST_UNAVAILABLE", message: "offline" };
    await act(async () => {
      spawns[0].reject(failure);
      await expect(first).rejects.toBe(failure);
    });
    await expect(joined).rejects.toBe(failure);

    // The failed pane stays: the next click is a new ensure that shows it, and its Retry starts a shell.
    let retry!: Promise<string | null>;
    act(() => { retry = result.current.ensureTabForWorktree(worktree); });
    expect(retry).not.toBe(first);
    const [tab] = result.current.state.layout.tabs;
    await act(async () => { await expect(retry).resolves.toBe(tab.id); });
    expect(spawnTerminal).toHaveBeenCalledTimes(1);

    const paneId = Object.keys(result.current.state.sessions)[0];
    let replaced!: Promise<unknown>;
    act(() => {
      replaced = replaceExitedShellSession(paneId, {
        getSessions: () => result.current.state.sessions,
        dispatch: result.current.dispatchWorkspaceAction,
        spawn: async (request) => {
          const sessionId = await spawnTerminal(request);
          return { sessionId, daemonEpoch: "1", session: { sessionId, incarnation: "life:2", cwd: worktree.path, cols: 80, rows: 24, running: true } };
        },
      });
    });
    await act(async () => { await spawnStarted(spawns, 2); });
    await act(async () => {
      spawns[1].resolve("backend-2");
      await replaced;
    });

    expect(spawnTerminal).toHaveBeenCalledTimes(2);
    expect(result.current.state.layout.tabs).toHaveLength(1);
    expect(result.current.state.sessions[paneId].backendSessionId).toBe("backend-2");
  });

  it("never hands a previous workspace's in-flight ensure to the new workspace", async () => {
    const { services, spawns, spawnTerminal } = gatedServices();
    const { result, rerender } = renderHook(
      ({ workspaceId }: { workspaceId: string }) => useWorkspaceStore({ workspaceId, services }),
      { initialProps: { workspaceId: "ws-a" } },
    );

    let stale!: Promise<string | null>;
    act(() => { stale = result.current.ensureTabForWorktree(worktree); });
    await act(async () => { await spawnStarted(spawns, 1); });

    rerender({ workspaceId: "ws-b" });
    let fresh!: Promise<string | null>;
    act(() => { fresh = result.current.ensureTabForWorktree(worktree); });
    expect(fresh).not.toBe(stale);
    await act(async () => { await spawnStarted(spawns, 2); });

    expect(spawnTerminal).toHaveBeenCalledTimes(2);
    expect(spawnTerminal.mock.calls[0][0].workspaceId).toBe("ws-a");
    expect(spawnTerminal.mock.calls[1][0].workspaceId).toBe("ws-b");

    await act(async () => {
      spawns[0].resolve("backend-stale");
      spawns[1].resolve("backend-fresh");
      await Promise.all([stale, fresh]);
    });
    // The ws-a spawn landed after the switch, so openTab discards it and closes its PTY.
    expect(await stale).toBeNull();
    expect(services.closeTerminal).toHaveBeenCalledWith("backend-stale");
  });
});
