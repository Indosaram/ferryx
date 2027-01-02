import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { toast } from "../components/ui/sonner";
import {
  LANE_LIFECYCLE_IMPORT_STORAGE_KEY,
  LaneLifecycleError,
  setLaneLifecycleTransport,
  type LaneLifecycleModel,
  type LaneLifecycleTransport,
  type LaneLifecycleView,
} from "../lib/sidebarPersistence";
import { createLayoutState } from "./layout";
import { pendingLaneLifecycleState, useWorkspaceStore, workspaceReducer, type WorkspaceServices, type WorkspaceState } from "./workspaceStore";

const root = { path: "/code/ferryx", head: "abc", branch: "main", bare: false, detached: false, locked: null, prunable: null };
const saved: LaneLifecycleView = {
  worktreeKey: "p:ferryx/code/ferryx", workspaceId: "ferryx", worktreePath: root.path,
  state: "pinned", effectiveState: "pinned", pinnedTabs: [], snoozedUntil: null,
  position: 0, revision: 1, updatedAt: "2026-11-15T00:00:00Z",
};
const services: WorkspaceServices = {
  ensureTerminalEvents: vi.fn(async () => undefined), spawnTerminal: vi.fn(async () => "unused"),
  getTerminalCwd: vi.fn(async () => null), closeTerminal: vi.fn(async () => undefined),
  waitForTerminalExit: vi.fn(async () => undefined),
};
function transport(): LaneLifecycleTransport {
  return {
    read: vi.fn(async () => ({ sections: [], revision: 0 })),
    write: vi.fn(async () => saved), writePinTabs: vi.fn(async () => saved),
    importOrder: vi.fn(async () => true), reorder: vi.fn(async () => undefined),
  };
}
afterEach(() => { setLaneLifecycleTransport(null); vi.restoreAllMocks(); });

describe("project-root lifecycle persistence", () => {
  it("commits the real Pin Row payload, including the existing wire boolean", async () => {
    const api = transport();
    setLaneLifecycleTransport(api);
    const { result, unmount } = renderHook(() => useWorkspaceStore({ workspaceId: "ferryx", initialWorktrees: [root], services }));
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    act(() => result.current.beginLaneLifecycle({ worktreeKey: saved.worktreeKey, workspaceId: "ferryx", path: root.path, action: "pin" }));
    await act(async () => { await result.current.commitLaneLifecycle(saved.worktreeKey); });
    expect(api.write).toHaveBeenCalledWith({
      worktreeKey: saved.worktreeKey, workspaceId: "ferryx", path: root.path,
      action: "pin", pinned: true, until: null, expectedRevision: 0,
    });
    expect(result.current.state.laneLifecycle?.[saved.worktreeKey]).toBe("pinned");
    unmount();
  });

  it.each([
    ["saves a pin whose row was dragged inside the undo window", "active", 1, "pinned"],
    ["leaves a row alone that was settled elsewhere inside the undo window", "settled", 0, "settled"],
  ] as const)("%s", async (_name, meanwhile, expectedRevision, shown) => {
    const api = transport();
    setLaneLifecycleTransport(api);
    vi.spyOn(toast, "error").mockReturnValue("");
    vi.spyOn(console, "error").mockImplementation(() => {});
    const { result, unmount } = renderHook(() => useWorkspaceStore({ workspaceId: "ferryx", initialWorktrees: [root], services }));
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    act(() => result.current.beginLaneLifecycle({ worktreeKey: saved.worktreeKey, workspaceId: "ferryx", path: root.path, action: "pin" }));
    // The hub stores the row for the first time, and refuses a write that names another revision.
    const row = { ...saved, state: meanwhile, effectiveState: meanwhile, revision: 1 };
    api.read = vi.fn(async () => ({ sections: [{ workspaceId: "ferryx", rows: [row] }], revision: 1 }));
    api.write = vi.fn(async (request) => {
      if (request.expectedRevision !== row.revision) throw new Error("the row moved on");
      return { ...saved, revision: 2 };
    });
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    await act(async () => { await result.current.commitLaneLifecycle(saved.worktreeKey); });
    expect(api.write).toHaveBeenCalledWith(expect.objectContaining({ action: "pin", expectedRevision }));
    expect(result.current.state.laneLifecycle?.[saved.worktreeKey]).toBe(shown);
    expect(result.current.state.lanePending?.[saved.worktreeKey]).toBeUndefined();
    unmount();
  });

  it("pins an unmanaged project's tab under the same key the sidebar renders", async () => {
    const api = transport();
    setLaneLifecycleTransport(api);
    const { result, unmount } = renderHook(() => useWorkspaceStore({ workspaceId: "ferryx", initialWorktrees: [root], services }));
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    // Finish the listing-triggered lifecycle read before exercising the pin.
    await act(async () => { result.current.restoreWorkspace({
      workspaceId: "ferryx", worktrees: [root], activeWorktreePath: root.path, sessions: {},
      layout: createLayoutState([{ id: "tab", kind: "browser", label: "Browser", browserId: "browser", url: "about:blank", worktreePath: root.path }]),

    }); });
    await act(async () => { result.current.setTabPinned("tab", true); });
    expect(api.writePinTabs).toHaveBeenCalledWith({ worktreeKey: saved.worktreeKey, workspaceId: "ferryx", path: root.path, pinnedTabs: ["tab"] });
    expect(result.current.state.lanePinnedTabs?.[saved.worktreeKey]).toEqual(["tab"]);
    unmount();
  });

  it("reconciles imported paths with the listed managed identity before folding state", async () => {
    const api = transport();
    const managed = { ...root, path: "/code/managed", branch: "ferryx/ferryx/managed" };
    const canonical = { ...saved, worktreeKey: "w:ferryx/managed", worktreePath: managed.path };
    api.reconcileIdentities = vi.fn(async () => ({ sections: [{ workspaceId: "ferryx", rows: [canonical] }], revision: 1 }));
    setLaneLifecycleTransport(api);
    const { result, unmount } = renderHook(() => useWorkspaceStore({ workspaceId: "ferryx", initialWorktrees: [managed], services }));
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    expect(api.reconcileIdentities).toHaveBeenCalledWith([{ worktreeKey: "w:ferryx/managed", workspaceId: "ferryx", path: managed.path }]);
    expect(api.read).not.toHaveBeenCalled();
    expect(result.current.state.laneLifecycle?.[canonical.worktreeKey]).toBe("pinned");
    expect(result.current.state.laneLifecycle?.["p:ferryx/code/managed"]).toBeUndefined();
    unmount();
  });

  it("surfaces a failed lifecycle read instead of silently pretending success", async () => {
    const api = transport();
    api.read = vi.fn(async () => { throw new Error("hub unavailable"); });
    setLaneLifecycleTransport(api);
    const errorToast = vi.spyOn(toast, "error");
    vi.spyOn(console, "error").mockImplementation(() => {});
    const { result, unmount } = renderHook(() => useWorkspaceStore({ workspaceId: "ferryx", initialWorktrees: [root], services }));
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    expect(errorToast).toHaveBeenCalledTimes(1);
    // Repeated reads while still failing do not spam duplicate toasts.
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    expect(errorToast).toHaveBeenCalledTimes(1);
    // Once a read succeeds, a subsequent failure notifies again.
    api.read = vi.fn(async () => ({ sections: [], revision: 0 }));
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    api.read = vi.fn(async () => { throw new Error("transient failure"); });
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    expect(errorToast).toHaveBeenCalledTimes(2);
    unmount();
  });

  it("keeps local sidebar order quietly on SUPERVISOR_STANDBY and SUPERVISOR_UNAVAILABLE", async () => {
    const api = transport();
    api.read = vi.fn(async () => {
      throw { code: "SUPERVISOR_STANDBY", message: "another machine runs the supervisor" };
    });
    setLaneLifecycleTransport(api);
    const errorToast = vi.spyOn(toast, "error");
    const { result, unmount } = renderHook(() => useWorkspaceStore({ workspaceId: "ferryx", initialWorktrees: [root], services }));
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    expect(api.read).toHaveBeenCalled();
    expect(errorToast).not.toHaveBeenCalled();

    api.read = vi.fn(async () => {
      throw { code: "SUPERVISOR_UNAVAILABLE", message: "the supervisor hub is not open" };
    });
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    expect(api.read).toHaveBeenCalled();
    expect(errorToast).not.toHaveBeenCalled();
    unmount();
  });
});

describe("lane lifecycle undo window", () => {
  const pendingRequest = { worktreeKey: saved.worktreeKey, workspaceId: "ferryx", path: root.path, action: "archive" as const };

  it("overlays a pending action onto the rendered sidebar rows without touching the store", () => {
    const pending = { ...pendingRequest, previous: "pinned" as const, previousRevision: 0, expiresAt: 0 };
    expect(pendingLaneLifecycleState(pending)).toBe("archived");
    expect(pendingLaneLifecycleState({ ...pending, action: "settle" })).toBe("settled");
    expect(pendingLaneLifecycleState({ ...pending, action: "snooze" })).toBe("snoozed");
  });

  it("cancel drops only the pending entry and keeps a newer server frame", () => {
    const pending = { ...pendingRequest, previous: "active" as const, previousRevision: 0, expiresAt: 0 };
    const base = { laneLifecycle: { [saved.worktreeKey]: "pinned" }, lanePending: { [saved.worktreeKey]: pending } } as unknown as WorkspaceState;
    const next = workspaceReducer(base, { type: "CANCEL_LANE_LIFECYCLE", worktreeKey: saved.worktreeKey });
    expect(next.lanePending?.[saved.worktreeKey]).toBeUndefined();
    expect(next.laneLifecycle?.[saved.worktreeKey]).toBe("pinned");
  });

  it("does not leak a pending entry when no transport is declared at commit", async () => {
    const { result, unmount } = renderHook(() => useWorkspaceStore({ workspaceId: "ferryx", initialWorktrees: [root], services }));
    act(() => result.current.beginLaneLifecycle(pendingRequest));
    expect(result.current.state.lanePending?.[saved.worktreeKey]).toBeDefined();
    await act(async () => { await result.current.commitLaneLifecycle(saved.worktreeKey); });
    expect(result.current.state.lanePending?.[saved.worktreeKey]).toBeUndefined();
    unmount();
  });
});

describe("durable worktree reorder outbox & archived reactivation in workspaceStore", () => {
  const second = { ...root, path: "/code/ferryx/wt-b", branch: "ferryx/ferryx/wt-b" };
  const keyA = "p:ferryx/code/ferryx";
  const keyB = "w:ferryx/wt-b";

  afterEach(() => {
    window.localStorage.clear();
  });

  it("commits a LaneLifecycleModel returned directly from reorder() without an extra read()", async () => {
    window.localStorage.clear();
    window.localStorage.setItem(LANE_LIFECYCLE_IMPORT_STORAGE_KEY, "imported");
    const rowA: LaneLifecycleView = { ...saved, worktreeKey: keyA, worktreePath: root.path, state: "active", effectiveState: "active", position: 0, revision: 1 };
    const rowB: LaneLifecycleView = { ...saved, worktreeKey: keyB, worktreePath: second.path, state: "active", effectiveState: "active", position: 1, revision: 1 };
    const updatedModel: LaneLifecycleModel = {
      sections: [{ workspaceId: "ferryx", rows: [{ ...rowB, position: 0, revision: 2 }, { ...rowA, position: 1, revision: 2 }] }],
      revision: 2,
    };
    const api = transport();
    api.read = vi.fn(async () => ({ sections: [{ workspaceId: "ferryx", rows: [rowA, rowB] }], revision: 1 }));
    api.reorder = vi.fn(async () => updatedModel);
    setLaneLifecycleTransport(api);

    const { result, unmount } = renderHook(() => useWorkspaceStore({ workspaceId: "ferryx", initialWorktrees: [root, second], services }));
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    const readsBefore = vi.mocked(api.read).mock.calls.length;

    await act(async () => {
      result.current.reorderWorktrees({
        groupId: "ferryx",
        sectionId: "ferryx",
        rows: [
          { worktreePath: second.path, rowWorkspaceId: "ferryx", branch: second.branch, fallbackKey: keyB },
          { worktreePath: root.path, rowWorkspaceId: "ferryx", branch: root.branch, fallbackKey: keyA },
        ],
        keys: [keyB, keyA],
        sortableIds: [`sidebar-worktree:ferryx:${second.path}`, `sidebar-worktree:ferryx:${root.path}`],
      });
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(api.reorder).toHaveBeenCalledExactlyOnceWith("ferryx", [keyB, keyA]);
    // Direct model return avoids an extra read() round-trip and removes the outbox entry atomically.
    expect(vi.mocked(api.read).mock.calls.length).toBe(readsBefore);
    expect(result.current.state.laneOrder?.ferryx).toEqual([keyB, keyA]);
    expect(result.current.state.laneOrderOutbox ?? {}).toEqual({});
    unmount();
  });

  it("queues a SUPERVISOR_STANDBY reorder in localStorage outbox across remounts and flushes on reconnect", async () => {
    window.localStorage.clear();
    window.localStorage.setItem(LANE_LIFECYCLE_IMPORT_STORAGE_KEY, "imported");
    let online = false;
    const rowA: LaneLifecycleView = { ...saved, worktreeKey: keyA, worktreePath: root.path, state: "active", effectiveState: "active", position: 0, revision: 1 };
    const rowB: LaneLifecycleView = { ...saved, worktreeKey: keyB, worktreePath: second.path, state: "active", effectiveState: "active", position: 1, revision: 1 };
    const api = transport();
    api.read = vi.fn(async () => ({ sections: [{ workspaceId: "ferryx", rows: [rowA, rowB] }], revision: 1 }));
    api.reorder = vi.fn(async () => {
      if (!online) throw new LaneLifecycleError("standby", { code: "SUPERVISOR_STANDBY" });
      return {
        sections: [{ workspaceId: "ferryx", rows: [{ ...rowB, position: 0, revision: 2 }, { ...rowA, position: 1, revision: 2 }] }],
        revision: 2,
      };
    });
    setLaneLifecycleTransport(api);

    const firstMount = renderHook(() => useWorkspaceStore({ workspaceId: "ferryx", initialWorktrees: [root, second], services }));
    await act(async () => { await firstMount.result.current.refreshLaneLifecycles(); });
    await act(async () => {
      firstMount.result.current.reorderWorktrees({
        groupId: "ferryx",
        sectionId: "ferryx",
        rows: [
          { worktreePath: second.path, rowWorkspaceId: "ferryx", branch: second.branch, fallbackKey: keyB },
          { worktreePath: root.path, rowWorkspaceId: "ferryx", branch: root.branch, fallbackKey: keyA },
        ],
        keys: [keyB, keyA],
        sortableIds: [`sidebar-worktree:ferryx:${second.path}`, `sidebar-worktree:ferryx:${root.path}`],
      });
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(firstMount.result.current.state.laneOrderOutbox?.ferryx?.status).toBe("retrying");
    firstMount.unmount();

    // Fresh store mount restores the persisted outbox entry and flushes once the holder comes back.
    online = true;
    const secondMount = renderHook(() => useWorkspaceStore({ workspaceId: "ferryx", initialWorktrees: [root, second], services }));
    expect(secondMount.result.current.state.laneOrderOutbox?.ferryx?.keys).toEqual([keyB, keyA]);
    await act(async () => {
      await secondMount.result.current.refreshLaneLifecycles();
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(secondMount.result.current.state.laneOrder?.ferryx).toEqual([keyB, keyA]);
    expect(secondMount.result.current.state.laneOrderOutbox ?? {}).toEqual({});
    secondMount.unmount();
  });

  it("sends the archived row's revision as expectedRevision when reactivating a row from model.archived", async () => {
    window.localStorage.clear();
    window.localStorage.setItem(LANE_LIFECYCLE_IMPORT_STORAGE_KEY, "imported");
    const archivedRow: LaneLifecycleView = {
      ...saved,
      worktreeKey: keyB,
      worktreePath: second.path,
      state: "archived",
      effectiveState: "archived",
      position: 0,
      revision: 7,
    };
    const api = transport();
    api.read = vi.fn(async () => ({
      sections: [{ workspaceId: "ferryx", rows: [{ ...saved, worktreeKey: keyA, state: "active" as const, effectiveState: "active" as const, revision: 1 }] }],
      archived: [archivedRow],
      revision: 7,
    }));
    api.write = vi.fn(async () => ({ ...archivedRow, state: "active" as const, effectiveState: "active" as const, revision: 8 }));
    setLaneLifecycleTransport(api);

    const { result, unmount } = renderHook(() => useWorkspaceStore({ workspaceId: "ferryx", initialWorktrees: [root, second], services }));
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    expect(result.current.state.laneLifecycle?.[keyB]).toBe("archived");
    expect(result.current.state.laneArchivedRevisions?.[keyB]).toBe(7);

    act(() => result.current.beginLaneLifecycle({ worktreeKey: keyB, workspaceId: "ferryx", path: second.path, action: "activate" }));
    await act(async () => { await result.current.commitLaneLifecycle(keyB); });

    expect(api.write).toHaveBeenCalledWith({
      worktreeKey: keyB,
      workspaceId: "ferryx",
      path: second.path,
      action: "activate",
      until: null,
      expectedRevision: 7,
    });
    expect(result.current.state.laneLifecycle?.[keyB]).toBe("active");
    expect(result.current.state.laneArchivedRevisions?.[keyB]).toBeUndefined();
    unmount();
  });

  it("waits for initial listing/owners on startup drags even after prior localStorage import, and keeps outbox until void reorder refresh completes", async () => {
    window.localStorage.clear();
    window.localStorage.setItem(LANE_LIFECYCLE_IMPORT_STORAGE_KEY, "imported");
    let finishInitialRead!: (model: LaneLifecycleModel) => void;
    const initialRead = new Promise<LaneLifecycleModel>((resolve) => { finishInitialRead = resolve; });
    let finishSecondRead!: (model: LaneLifecycleModel) => void;
    const secondRead = new Promise<LaneLifecycleModel>((resolve) => { finishSecondRead = resolve; });

    const rowA: LaneLifecycleView = { ...saved, worktreeKey: "p:mach-air~ferryx/code/ferryx", workspaceId: "mach-air~ferryx", worktreePath: root.path, state: "active", effectiveState: "active", position: 0, revision: 1 };
    const rowB: LaneLifecycleView = { ...saved, worktreeKey: "w:mach-air~ferryx/wt-b", workspaceId: "mach-air~ferryx", worktreePath: second.path, state: "active", effectiveState: "active", position: 1, revision: 1 };

    let reorderCalled = false;
    const api = transport();
    api.reconcileIdentities = vi.fn(async () => (reorderCalled ? secondRead : initialRead));
    api.reorder = vi.fn(async () => {
      reorderCalled = true;
      return undefined; // void return -> triggers post-write refresh
    });
    setLaneLifecycleTransport(api);

    const registeredProjects = [{ workspaceId: "ferryx", repoRoot: "/code/ferryx", gitRoot: "/code/ferryx" }];
    const testServices: WorkspaceServices = { ...services, selfMachineId: async () => "mach-air" };
    const { result, unmount } = renderHook(() => useWorkspaceStore({
      workspaceId: "ferryx",
      initialWorktrees: [root, second],
      registeredProjects,
      services: testServices,
    }));

    // Drag immediately on startup BEFORE initialRead has settled (even though imported=true).
    act(() => {
      result.current.reorderWorktrees({
        groupId: "ferryx",
        sectionId: "ferryx",
        rows: [
          { worktreePath: second.path, rowWorkspaceId: "ferryx", branch: second.branch, fallbackKey: keyB },
          { worktreePath: root.path, rowWorkspaceId: "ferryx", branch: root.branch, fallbackKey: keyA },
        ],
        keys: [keyB, keyA],
        sortableIds: [`sidebar-worktree:ferryx:${second.path}`, `sidebar-worktree:ferryx:${root.path}`],
      });
    });

    // Must NOT have flushed under legacy keys before initialRead settled!
    await act(async () => { await Promise.resolve(); });
    expect(api.reorder).not.toHaveBeenCalled();

    // Settle initialRead with keyFormat: 2 -> flush now re-projects onto `mach-air~ferryx`!
    act(() => {
      finishInitialRead({ sections: [{ workspaceId: "mach-air~ferryx", rows: [rowA, rowB] }], revision: 2, keyFormat: 2 });
    });
    await waitFor(() => {
      expect(api.reorder).toHaveBeenCalledExactlyOnceWith("mach-air~ferryx", [rowB.worktreeKey, rowA.worktreeKey]);
    });
    // Because reorder() returned void and secondRead is still in flight, outbox must STILL be present
    // (no premature snap-back flicker!).
    expect(result.current.state.laneOrderOutbox?.ferryx).toBeDefined();

    // Once secondRead settles with the new order, outbox clears cleanly.
    act(() => {
      finishSecondRead({
        sections: [{ workspaceId: "mach-air~ferryx", rows: [{ ...rowB, position: 0, revision: 2 }, { ...rowA, position: 1, revision: 2 }] }],
        revision: 4,
        keyFormat: 2,
      });
    });
    await waitFor(() => {
      expect(result.current.state.laneOrder?.["mach-air~ferryx"]).toEqual([rowB.worktreeKey, rowA.worktreeKey]);
      expect(result.current.state.laneOrderOutbox ?? {}).toEqual({});
    });
    unmount();
  });
});
