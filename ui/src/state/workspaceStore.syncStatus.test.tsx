import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { sidebarSyncStatus } from "../components/sidebar/sidebarSyncStatus";
import { toast } from "../components/ui/sonner";
import { setLaneLifecycleTransport, type LaneLifecycleTransport } from "../lib/sidebarPersistence";
import type { RegisteredProject } from "../lib/tauri";
import type { Worktree } from "../lib/types";
import { ACCOUNT_SESSION_CHANGED_EVENT } from "../remote/accountSession";
import { createFakeLaneHub } from "../test/fakeLaneHub";
import { remoteHostStore } from "./remoteHostStore";
import { renderedLaneOwners, SELF_MACHINE_ID_WAIT_MS, useWorkspaceStore, type WorkspaceServices } from "./workspaceStore";

const ferryx: RegisteredProject = { workspaceId: "ferryx", repoRoot: "/code/ferryx", gitRoot: "/code/ferryx" };
const root: Worktree = { path: "/code/ferryx", head: "abc", branch: "main", bare: false, detached: false, locked: null, prunable: null };
const LEGACY = { worktreeKey: "p:ferryx/code/ferryx", workspaceId: "ferryx", path: root.path };
const QUALIFIED = { worktreeKey: "p:mach-me~ferryx/code/ferryx", workspaceId: "mach-me~ferryx", legacyKey: "p:ferryx/code/ferryx" };

function renderStore(selfMachineId: () => Promise<string | null>) {
  const services: WorkspaceServices = {
    ensureTerminalEvents: vi.fn(async () => undefined), spawnTerminal: vi.fn(async () => "unused"),
    getTerminalCwd: vi.fn(async () => null), closeTerminal: vi.fn(async () => undefined),
    waitForTerminalExit: vi.fn(async () => undefined),
    selfMachineId,
  };
  return renderHook(() => useWorkspaceStore({
    workspaceId: "ferryx", initialWorktrees: [root], services, registeredProjects: [ferryx], inactiveProjectWorktrees: {},
  }));
}

afterEach(() => {
  setLaneLifecycleTransport(null);
  remoteHostStore.reset();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("lane holder sync state", () => {
  it.each(["SUPERVISOR_STANDBY", "SUPERVISOR_UNAVAILABLE"])(
    "a %s listing flags the holder unreachable without a toast, and the next answer clears it", async (code) => {
      const hub = createFakeLaneHub();
      let reachable = false;
      const transport: LaneLifecycleTransport = {
        ...hub.transport,
        reconcileIdentities: async (listed) => {
          if (!reachable) throw Object.assign(new Error("no reachable holder"), { code });
          return hub.transport.reconcileIdentities!(listed);
        },
      };
      setLaneLifecycleTransport(transport);
      const toastError = vi.spyOn(toast, "error");
      const { result, unmount } = renderStore(async () => null);
      await act(async () => { await result.current.refreshLaneLifecycles(); });

      expect(result.current.state.laneHolderUnreachable).toBe(true);
      expect(sidebarSyncStatus({ laneHolderUnreachable: result.current.state.laneHolderUnreachable })).toEqual({ reason: "holderUnreachable" });
      expect(toastError).not.toHaveBeenCalled();

      reachable = true;
      await act(async () => { await result.current.refreshLaneLifecycles(); });
      expect(result.current.state.laneHolderUnreachable).toBeUndefined();
      expect(sidebarSyncStatus({ laneHolderUnreachable: result.current.state.laneHolderUnreachable })).toBeUndefined();
      unmount();
    },
  );
});

describe("this machine's id for lane keys", () => {
  it("does not keep a missing id: the next listing asks again and sends qualified keys", async () => {
    const hub = createFakeLaneHub();
    setLaneLifecycleTransport(hub.transport);
    let self: string | null = null;
    const selfMachineId = vi.fn(async () => self);
    const { result, unmount } = renderStore(selfMachineId);
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    expect(hub.identityCalls.at(-1)).toEqual([LEGACY]);

    self = "mach-me";
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    expect(hub.identityCalls.at(-1)?.[0]).toMatchObject(QUALIFIED);
    expect(renderedLaneOwners(result.current.state)).toBeDefined();
    unmount();
  });

  it("re-reads the id on an account session change and relists so rows converge to qualified keys", async () => {
    const hub = createFakeLaneHub();
    setLaneLifecycleTransport(hub.transport);
    let self: string | null = null;
    const { result, unmount } = renderStore(async () => self);
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    expect(hub.identityCalls.at(-1)).toEqual([LEGACY]);
    const listings = hub.identityCalls.length;

    // A first sign-in during the session creates the machine identity.
    self = "mach-me";
    await act(async () => { window.dispatchEvent(new CustomEvent(ACCOUNT_SESSION_CHANGED_EVENT)); });

    await waitFor(() => expect(hub.identityCalls.length).toBeGreaterThan(listings));
    expect(hub.identityCalls.at(-1)?.[0]).toMatchObject(QUALIFIED);
    await waitFor(() => expect(renderedLaneOwners(result.current.state)?.ferryx).toBeDefined());
    unmount();
  });

  it("lists legacy keys when the id does not answer within 5 s, then relists once it does", async () => {
    vi.useFakeTimers();
    const hub = createFakeLaneHub();
    setLaneLifecycleTransport(hub.transport);
    let answer!: (machineId: string | null) => void;
    const late = new Promise<string | null>((resolve) => { answer = resolve; });
    const { unmount } = renderStore(() => late);

    await act(async () => { await vi.advanceTimersByTimeAsync(SELF_MACHINE_ID_WAIT_MS - 1); });
    expect(hub.identityCalls).toHaveLength(0);
    await act(async () => { await vi.advanceTimersByTimeAsync(1); });
    expect(hub.identityCalls.length).toBeGreaterThan(0);
    expect(hub.identityCalls.every((listed) => listed.length === 1 && listed[0]!.worktreeKey === LEGACY.worktreeKey)).toBe(true);
    const listings = hub.identityCalls.length;

    await act(async () => {
      answer("mach-me");
      for (let round = 0; round < 10; round += 1) await vi.advanceTimersByTimeAsync(0);
    });
    expect(hub.identityCalls.length).toBeGreaterThan(listings);
    expect(hub.identityCalls.at(-1)?.[0]).toMatchObject(QUALIFIED);
    unmount();
  });
});
