import { act, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { sidebarSyncStatus } from "../components/sidebar/sidebarSyncStatus";
import { toast } from "../components/ui/sonner";
import { setLaneLifecycleTransport, type LaneLifecycleModel, type LaneLifecycleTransport, type ListedLaneIdentity } from "../lib/sidebarPersistence";
import type { RegisteredProject } from "../lib/tauri";
import type { Worktree } from "../lib/types";
import { ACCOUNT_SESSION_CHANGED_EVENT, clearStoredAccountSessionToken, storeAccountSessionToken } from "../remote/accountSession";
import { createFakeLaneHub } from "../test/fakeLaneHub";
import { createLockManager } from "../test/fakeLockManager";
import { remoteHostStore } from "./remoteHostStore";
import { LANE_HOLDER_RETRY_LOCK, LANE_HOLDER_RETRY_MS, LANE_LISTING_TIMEOUT_MS, renderedLaneOwners, SELF_MACHINE_ID_WAIT_MS, useWorkspaceStore, type WorkspaceServices } from "./workspaceStore";

const ferryx: RegisteredProject = { workspaceId: "ferryx", repoRoot: "/code/ferryx", gitRoot: "/code/ferryx" };
const root: Worktree = { path: "/code/ferryx", head: "abc", branch: "main", bare: false, detached: false, locked: null, prunable: null };
const LEGACY = { worktreeKey: "p:ferryx/code/ferryx", workspaceId: "ferryx", path: root.path };
const QUALIFIED = { worktreeKey: "p:mach-me~ferryx/code/ferryx", workspaceId: "mach-me~ferryx", legacyKey: "p:ferryx/code/ferryx" };

function renderStore(selfMachineId: () => Promise<string | null>, extra: Partial<WorkspaceServices> = {}) {
  const services: WorkspaceServices = {
    ensureTerminalEvents: vi.fn(async () => undefined), spawnTerminal: vi.fn(async () => "unused"),
    getTerminalCwd: vi.fn(async () => null), closeTerminal: vi.fn(async () => undefined),
    waitForTerminalExit: vi.fn(async () => undefined),
    selfMachineId,
    ...extra,
  };
  return renderHook(() => useWorkspaceStore({
    workspaceId: "ferryx", initialWorktrees: [root], services, registeredProjects: [ferryx], inactiveProjectWorktrees: {},
  }));
}

/** Lets the mounted store's promise chains run without moving fake time. */
async function flush() {
  await act(async () => { for (let round = 0; round < 10; round += 1) await vi.advanceTimersByTimeAsync(0); });
}

/** A hub whose listing fails with `code` until `reachable` is set; `attempts` counts every listing. */
function holderTransport(code: string) {
  const hub = createFakeLaneHub();
  const holder = { reachable: false, attempts: 0 };
  const transport: LaneLifecycleTransport = {
    ...hub.transport,
    reconcileIdentities: async (listed) => {
      holder.attempts += 1;
      if (!holder.reachable) throw Object.assign(new Error("no reachable holder"), { code });
      return hub.transport.reconcileIdentities!(listed);
    },
  };
  return { hub, holder, transport };
}

afterEach(() => {
  clearStoredAccountSessionToken();
  setLaneLifecycleTransport(null);
  remoteHostStore.reset();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("lane holder sync state", () => {
  it.each([["SUPERVISOR_STANDBY", false], ["SUPERVISOR_UNAVAILABLE", true]] as const)(
    "a %s listing (signed in: %s) flags the holder unreachable without a toast, and the next answer clears it", async (code, signedIn) => {
      if (signedIn) storeAccountSessionToken("token-a");
      const { holder, transport } = holderTransport(code);
      setLaneLifecycleTransport(transport);
      const toastError = vi.spyOn(toast, "error");
      const { result, unmount } = renderStore(async () => null);
      await act(async () => { await result.current.refreshLaneLifecycles(); });

      expect(result.current.state.laneHolderUnreachable).toBe(true);
      expect(sidebarSyncStatus({ laneHolderUnreachable: result.current.state.laneHolderUnreachable })).toEqual({ reason: "holderUnreachable" });
      expect(toastError).not.toHaveBeenCalled();

      holder.reachable = true;
      await act(async () => { await result.current.refreshLaneLifecycles(); });
      expect(result.current.state.laneHolderUnreachable).toBeUndefined();
      expect(sidebarSyncStatus({ laneHolderUnreachable: result.current.state.laneHolderUnreachable })).toBeUndefined();
      unmount();
    },
  );

  it("a signed-out desktop whose hub is not running shows no line for SUPERVISOR_UNAVAILABLE", async () => {
    const { transport } = holderTransport("SUPERVISOR_UNAVAILABLE");
    setLaneLifecycleTransport(transport);
    const toastError = vi.spyOn(toast, "error");
    const { result, unmount } = renderStore(async () => null);
    await act(async () => { await result.current.refreshLaneLifecycles(); });

    expect(result.current.state.laneHolderUnreachable).toBeUndefined();
    expect(sidebarSyncStatus({ laneHolderUnreachable: result.current.state.laneHolderUnreachable })).toBeUndefined();
    expect(toastError).not.toHaveBeenCalled();
    unmount();
  });

  it("clears the line once the holder answers again, with no worktree change or lanes frame", async () => {
    vi.useFakeTimers();
    const { hub, holder, transport } = holderTransport("SUPERVISOR_STANDBY");
    setLaneLifecycleTransport(transport);
    const { result, unmount } = renderStore(async () => null);
    await flush();
    expect(result.current.state.laneHolderUnreachable).toBe(true);

    holder.reachable = true;
    const listings = hub.identityCalls.length;
    await act(async () => { await vi.advanceTimersByTimeAsync(LANE_HOLDER_RETRY_MS - 1); });
    expect(result.current.state.laneHolderUnreachable).toBe(true);
    await act(async () => { await vi.advanceTimersByTimeAsync(1); });
    await flush();
    expect(hub.identityCalls.length).toBeGreaterThan(listings);
    expect(result.current.state.laneHolderUnreachable).toBeUndefined();

    // Answered: no more retries.
    const answered = hub.identityCalls.length;
    await act(async () => { await vi.advanceTimersByTimeAsync(LANE_HOLDER_RETRY_MS); });
    expect(hub.identityCalls.length).toBe(answered);
    unmount();
  });

  it("clears the line when the lane transport goes away", async () => {
    const { transport } = holderTransport("SUPERVISOR_STANDBY");
    setLaneLifecycleTransport(transport);
    const { result, unmount } = renderStore(async () => null);
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    expect(result.current.state.laneHolderUnreachable).toBe(true);

    setLaneLifecycleTransport(null);
    await act(async () => { await result.current.refreshLaneLifecycles(); });
    expect(result.current.state.laneHolderUnreachable).toBeUndefined();
    unmount();
  });

  it("retries only in the lock holder window, and the next window takes over when it closes", async () => {
    vi.useFakeTimers();
    const { holder, transport } = holderTransport("SUPERVISOR_STANDBY");
    setLaneLifecycleTransport(transport);
    const locks = createLockManager();
    const first = renderStore(async () => null, { locks: locks.manager });
    const second = renderStore(async () => null, { locks: locks.manager });
    await flush();
    expect(first.result.current.state.laneHolderUnreachable).toBe(true);
    expect(second.result.current.state.laneHolderUnreachable).toBe(true);
    expect(locks.heldBy(LANE_HOLDER_RETRY_LOCK)).not.toBeNull();

    let listed = holder.attempts;
    await act(async () => { await vi.advanceTimersByTimeAsync(LANE_HOLDER_RETRY_MS); });
    await flush();
    expect(holder.attempts - listed).toBe(1);

    first.unmount();
    await flush();
    listed = holder.attempts;
    await act(async () => { await vi.advanceTimersByTimeAsync(LANE_HOLDER_RETRY_MS); });
    await flush();
    expect(holder.attempts - listed).toBe(1);
    second.unmount();
  });

  it("skips a retry tick while a listing is still waiting for its answer", async () => {
    vi.useFakeTimers();
    const hub = createFakeLaneHub();
    let attempts = 0;
    let hang = false;
    setLaneLifecycleTransport({
      ...hub.transport,
      reconcileIdentities: () => {
        attempts += 1;
        if (hang) return new Promise(() => undefined);
        return Promise.reject(Object.assign(new Error("no reachable holder"), { code: "SUPERVISOR_STANDBY" }));
      },
    });
    const { result, unmount } = renderStore(async () => null, { locks: null });
    await flush();
    expect(result.current.state.laneHolderUnreachable).toBe(true);

    // A listing sent 5 s before the tick is still waiting when the tick comes.
    hang = true;
    await act(async () => { await vi.advanceTimersByTimeAsync(LANE_HOLDER_RETRY_MS - 5_000); });
    const listed = attempts;
    await act(async () => { void result.current.refreshLaneLifecycles(); });
    await flush();
    expect(attempts).toBe(listed + 1);
    await act(async () => { await vi.advanceTimersByTimeAsync(5_000); });
    await flush();
    expect(attempts).toBe(listed + 1);
    unmount();
  });

  it("gives up a listing that does not answer within 10 s, so the next retry tick lists again", async () => {
    vi.useFakeTimers();
    const hub = createFakeLaneHub();
    let attempts = 0;
    let hang = false;
    setLaneLifecycleTransport({
      ...hub.transport,
      reconcileIdentities: () => {
        attempts += 1;
        if (hang) return new Promise(() => undefined);
        return Promise.reject(Object.assign(new Error("no reachable holder"), { code: "SUPERVISOR_STANDBY" }));
      },
    });
    const toastError = vi.spyOn(toast, "error");
    vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const { result, unmount } = renderStore(async () => null, { locks: null });
    await flush();
    expect(result.current.state.laneHolderUnreachable).toBe(true);

    hang = true;
    const listed = attempts;
    let done = false;
    await act(async () => { void result.current.refreshLaneLifecycles().then(() => { done = true; }); });
    await flush();
    expect(attempts).toBe(listed + 1);
    await act(async () => { await vi.advanceTimersByTimeAsync(LANE_LISTING_TIMEOUT_MS - 1); });
    expect(done).toBe(false);
    await act(async () => { await vi.advanceTimersByTimeAsync(1); });
    await flush();
    expect(done).toBe(true);

    // The guard is free again: the next tick lists, and the line and toasts are as before.
    await act(async () => { await vi.advanceTimersByTimeAsync(LANE_HOLDER_RETRY_MS); });
    await flush();
    expect(attempts).toBe(listed + 2);
    expect(result.current.state.laneHolderUnreachable).toBe(true);
    expect(toastError).not.toHaveBeenCalled();
    unmount();
  });

  it("ignores a standby refusal from a listing older than the latest answer", async () => {
    vi.useFakeTimers();
    const hub = createFakeLaneHub();
    const calls: { listed: readonly ListedLaneIdentity[]; resolve(model: LaneLifecycleModel): void; reject(error: unknown): void }[] = [];
    setLaneLifecycleTransport({
      ...hub.transport,
      reconcileIdentities: (listed) => new Promise((resolve, reject) => { calls.push({ listed, resolve, reject }); }),
    });
    const standby = () => Object.assign(new Error("no reachable holder"), { code: "SUPERVISOR_STANDBY" });
    const answer = async (index: number) => {
      const call = calls[index]!;
      call.resolve(await hub.transport.reconcileIdentities!(call.listed));
    };
    const { result, unmount } = renderStore(async () => null);
    await flush();
    // Answer the mount's listings, and any listing an answer leads to.
    for (let answered = 0; answered < calls.length; answered += 1) {
      await act(async () => { await answer(answered); });
      await flush();
    }

    const first = calls.length;
    await act(async () => {
      void result.current.refreshLaneLifecycles();
      void result.current.refreshLaneLifecycles();
    });
    await flush();
    expect(calls).toHaveLength(first + 2);
    // The newer listing is answered, then the older one is refused: the holder answered last.
    await act(async () => { await answer(first + 1); });
    await flush();
    await act(async () => { calls[first]!.reject(standby()); });
    await flush();
    expect(result.current.state.laneHolderUnreachable).toBeUndefined();

    // A refusal of the newest listing still flags the line.
    await act(async () => { void result.current.refreshLaneLifecycles(); });
    await flush();
    await act(async () => { calls[first + 2]!.reject(standby()); });
    await flush();
    expect(result.current.state.laneHolderUnreachable).toBe(true);
    unmount();
  });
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
    vi.useFakeTimers();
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
    await flush();

    expect(hub.identityCalls.length).toBeGreaterThan(listings);
    expect(hub.identityCalls.at(-1)?.[0]).toMatchObject(QUALIFIED);
    expect(renderedLaneOwners(result.current.state)?.ferryx).toBeDefined();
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

  it("waits for an id that never answers only once: later listings go out at once until the session changes", async () => {
    vi.useFakeTimers();
    const hub = createFakeLaneHub();
    setLaneLifecycleTransport(hub.transport);
    const selfMachineId = vi.fn(() => new Promise<string | null>(() => undefined));
    const { result, unmount } = renderStore(selfMachineId);
    await act(async () => { await vi.advanceTimersByTimeAsync(SELF_MACHINE_ID_WAIT_MS); });
    await flush();
    expect(hub.identityCalls.length).toBeGreaterThan(0);
    const listings = hub.identityCalls.length;

    let done = false;
    await act(async () => { void result.current.refreshLaneLifecycles().then(() => { done = true; }); });
    await flush();
    expect(done).toBe(true);
    expect(hub.identityCalls).toHaveLength(listings + 1);
    expect(hub.identityCalls.at(-1)).toEqual([LEGACY]);
    expect(selfMachineId).toHaveBeenCalledTimes(1);

    // An account session change asks for the id again, and the next listing waits for it once more.
    await act(async () => { window.dispatchEvent(new CustomEvent(ACCOUNT_SESSION_CHANGED_EVENT)); });
    await flush();
    expect(selfMachineId).toHaveBeenCalledTimes(2);
    done = false;
    await act(async () => { void result.current.refreshLaneLifecycles().then(() => { done = true; }); });
    await flush();
    expect(done).toBe(false);
    expect(hub.identityCalls).toHaveLength(listings + 1);
    await act(async () => { await vi.advanceTimersByTimeAsync(SELF_MACHINE_ID_WAIT_MS); });
    await flush();
    expect(done).toBe(true);
    expect(hub.identityCalls).toHaveLength(listings + 2);
    unmount();
  });
});
