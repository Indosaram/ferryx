import { act, cleanup, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { SUPERVISOR_ACTING_MS } from "../lib/supervisorModel";
import {
  adoptRemoteArchivedGoals,
  adoptRemoteAll,
  fetchRemoteDevicePermission,
  fetchSupervisorConversation,
  fetchSupervisorMemory,
  fetchSupervisorSnapshot,
  moveRemoteSupervisor,
  postSupervisorMemory,
  postSupervisorRequest,
  hasSupervisorCapability,
  isSupervisorChangedFrame,
  isResyncBoundaryFrame,
  getRemoteSetup,
  runRemoteSetup,
  setRemoteLanePaused,
  standbyHolderOf,
  useRemoteSupervisor,
  type RemoteSupervisorMachine,
  type SupervisorFetch,
  type SupervisorHttpResponse,
} from "./remoteSupervisor";

const lane = { key: "ledger", title: "Ledger", status: "working", sessionId: "s1", cwd: "/r", goal: null, paused: false, lastActivityAt: "", lastReason: null };
const snapshotBody = (over: Record<string, unknown> = {}) => ({
  hub: { available: true, running: true, error: null }, lanes: [lane], watched: [], actions: [], ...over,
});
const json = (status: number, body: unknown): SupervisorHttpResponse => ({ status, body: new TextEncoder().encode(JSON.stringify(body)) });

/** A fake events socket plus a recorded transport; `log` keeps subscribe/fetch order. */
function fakeMachine(responses: Array<() => SupervisorHttpResponse>, over: Partial<RemoteSupervisorMachine> = {}) {
  const log: string[] = [];
  const handlers = new Set<(frame: unknown) => void>();
  let call = 0;
  const fetchLike = vi.fn<SupervisorFetch>((path) => {
    log.push(`fetch ${path}`);
    const next = responses[Math.min(call++, responses.length - 1)];
    return Promise.resolve(next ? next() : json(500, {}));
  });
  const machine: RemoteSupervisorMachine = {
    machineId: "m1",
    label: "Studio",
    fetchLike,
    capabilities: { capabilities: ["supervisorV1"] },
    subscribe: (handler) => {
      log.push("subscribe");
      handlers.add(handler);
      return () => handlers.delete(handler);
    },
    ...over,
  };
  const emit = (frame: unknown) => act(() => handlers.forEach((h) => h(frame)));
  return { machine, fetchLike, log, emit, handlers };
}

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe("remote supervisor client", () => {
  it("maps a view device's 403 on setup to FORBIDDEN, keeping the machine's own code", async () => {
    const bare: SupervisorFetch = () => Promise.resolve({ status: 403, body: "" });
    await expect(runRemoteSetup(bare, { importMemory: true, projects: [] })).resolves.toMatchObject({ kind: "error", code: "FORBIDDEN" });
    await expect(adoptRemoteAll(bare)).resolves.toMatchObject({ kind: "error", code: "FORBIDDEN" });
    const typed: SupervisorFetch = () => Promise.resolve(json(403, { error: { code: "DEVICE_VIEW_ONLY", message: "view devices cannot change setup" } }));
    await expect(runRemoteSetup(typed, { importMemory: false, projects: [] })).resolves.toEqual({
      kind: "error",
      code: "DEVICE_VIEW_ONLY",
      message: "view devices cannot change setup",
    });
  });

  it("posts setup with its options and parses the SetupStatus", async () => {
    const fetchLike = vi.fn<SupervisorFetch>(() => Promise.resolve(json(200, { nextAction: "wait_engine", engineState: "starting" })));
    const result = await runRemoteSetup(fetchLike, { importMemory: true, projects: [{ name: "ferryx", path: "/code/ferryx" }] });
    expect(fetchLike).toHaveBeenCalledWith("/api/v1/supervisor/setup", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ importMemory: true, projects: [{ name: "ferryx", path: "/code/ferryx" }] }),
    });
    expect(result).toMatchObject({ kind: "ok", status: { nextAction: "wait_engine", engineState: "starting" } });
  });

  it("reads setup and adopt-all through their routes", async () => {
    const get = vi.fn<SupervisorFetch>(() => Promise.resolve(json(200, { nextAction: "none" })));
    await expect(getRemoteSetup(get)).resolves.toMatchObject({ kind: "ok", status: { nextAction: "none" } });
    expect(get).toHaveBeenCalledWith("/api/v1/supervisor/setup");
    const adopt = vi.fn<SupervisorFetch>(() => Promise.resolve(json(200, { adopted: ["a"], refused: [] })));
    await expect(adoptRemoteAll(adopt)).resolves.toEqual({ kind: "ok", adopted: ["a"], refused: [] });
    expect(adopt).toHaveBeenCalledWith("/api/v1/supervisor/adopt-all", { method: "POST" });
  });

  it("reports an offline machine and an older machine without the route", async () => {
    await expect(getRemoteSetup(() => Promise.reject(new Error("tunnel closed")))).resolves.toMatchObject({ kind: "error", code: "OFFLINE" });
    await expect(getRemoteSetup(() => Promise.resolve(json(404, {})))).resolves.toMatchObject({ kind: "error", code: "NOT_FOUND" });
  });

  it("reads this device's permission from the capabilities document", async () => {
    await expect(fetchRemoteDevicePermission(() => Promise.resolve(json(200, { permission: "control" })))).resolves.toBe("control");
    await expect(fetchRemoteDevicePermission(() => Promise.resolve(json(200, { permission: "view" })))).resolves.toBe("view");
    await expect(fetchRemoteDevicePermission(() => Promise.resolve(json(200, {})))).resolves.toBeNull();
    await expect(fetchRemoteDevicePermission(() => Promise.reject(new Error("x")))).resolves.toBeNull();
  });

  it("reads supervisorV1 from the capabilities document or list", () => {
    expect(hasSupervisorCapability({ capabilities: ["terminalCreateV1", "supervisorV1"] })).toBe(true);
    expect(hasSupervisorCapability(["supervisorV1"])).toBe(true);
    expect(hasSupervisorCapability({ capabilities: ["terminalCreateV1"] })).toBe(false);
    expect(hasSupervisorCapability(null)).toBe(false);
  });

  it("recognizes supervisorChanged frames as text or objects", () => {
    expect(isSupervisorChangedFrame('{"type":"supervisorChanged","payload":{"laneKey":"k"}}')).toBe(true);
    expect(isSupervisorChangedFrame({ type: "supervisorChanged", payload: { sessionId: "s" } })).toBe(true);
    expect(isSupervisorChangedFrame({ type: "inventoryInvalidated" })).toBe(false);
    expect(isSupervisorChangedFrame("not json")).toBe(false);
  });

  it("reads only the subscribe, lag and restart boundaries as a resync", () => {
    expect(isResyncBoundaryFrame({ type: "inventoryInvalidated", reason: "subscribe" })).toBe(true);
    expect(isResyncBoundaryFrame({ type: "inventoryInvalidated", reason: "lag" })).toBe(true);
    expect(isResyncBoundaryFrame('{"type":"inventoryInvalidated","reason":"restart"}')).toBe(true);
    for (const reason of ["registration", "filesystem", "concurrentCommit", "ownerUnavailable"]) {
      expect(isResyncBoundaryFrame({ type: "inventoryInvalidated", reason })).toBe(false);
    }
    expect(isResyncBoundaryFrame({ type: "inventoryInvalidated" })).toBe(false);
    expect(isResyncBoundaryFrame({ type: "supervisorChanged", reason: "subscribe" })).toBe(false);
  });

  it("reports an older daemon's 404 route as unsupported", async () => {
    await expect(fetchSupervisorSnapshot(() => Promise.resolve(json(404, { code: "NOT_FOUND", message: "x" })))).resolves.toEqual({ kind: "unsupported" });
  });

  it("parses a snapshot including lastReason", async () => {
    const result = await fetchSupervisorSnapshot(() => Promise.resolve(json(200, snapshotBody({ lanes: [{ ...lane, lastReason: "stuck" }] }))));
    expect(result.kind === "ok" ? result.snapshot.lanes[0]?.lastReason : "wrong").toBe("stuck");
  });

  it("parses the lease role, holder and standby notices of the hub", async () => {
    const hub = {
      available: true, running: false, error: null, role: "standby", holderMachineId: "studio", holderLabel: "Studio", holderPaired: false,
      unmappedHosts: ["host-9"], adoptable: [{ goalId: "old-1", title: "Fix it", supervisorId: "s-old", fromMachine: "Laptop" }, { title: "no id" }],
    };
    const result = await fetchSupervisorSnapshot(() => Promise.resolve(json(200, snapshotBody({ hub }))));
    expect(result.kind === "ok" ? result.snapshot.hub : null).toEqual({
      available: true, running: false, error: null, role: "standby", holderMachineId: "studio", holderLabel: "Studio", holderPaired: false,
      // The standby's pairing and its host id on the holder read null when the daemon sends none.
      holderPairing: null, holderPairingReason: null, selfHostIdOnHolder: null,
      unmappedHosts: ["host-9"], adoptable: [{ goalId: "old-1", title: "Fix it", supervisorId: "s-old", fromMachine: "Laptop" }],
    });
    const older = await fetchSupervisorSnapshot(() => Promise.resolve(json(200, snapshotBody({ hub: { available: true, running: true, role: "boss" } }))));
    expect(older.kind === "ok" ? older.snapshot.hub.role : "wrong").toBeNull();
  });

  it("reads the pinned lease status fields of a holder", async () => {
    const hub = {
      available: true, running: true, error: null, role: "holder", holderMachineId: "studio", holderLabel: "Studio", holderPaired: true,
      unmappedHosts: [], adoptable: [], fence: 7, leaseExpiresIn: 42, checkpointId: "cp-9", checkpointAge: 12, observeDropped: 3,
      promotionBlockReason: "the hub is stopped on this machine, so it does not take over", unreachableHosts: ["Laptop"],
    };
    const result = await fetchSupervisorSnapshot(() => Promise.resolve(json(200, snapshotBody({ hub }))));
    expect(result.kind === "ok" ? result.snapshot.hub : null).toEqual({
      ...hub,
      holderPairing: null,
      holderPairingReason: null,
      selfHostIdOnHolder: null,
    });
  });

  it("leaves the optional lease fields out when the daemon does not send them", async () => {
    const hub = { available: true, running: false, role: "standby", holderMachineId: "studio", holderLabel: "Studio", fence: 2, leaseExpiresIn: 30, observeDropped: 0, unreachableHosts: [] };
    const result = await fetchSupervisorSnapshot(() => Promise.resolve(json(200, snapshotBody({ hub }))));
    const parsed = result.kind === "ok" ? result.snapshot.hub : null;
    expect(parsed).not.toBeNull();
    expect(parsed && "checkpointId" in parsed).toBe(false);
    expect(parsed && "checkpointAge" in parsed).toBe(false);
    expect(parsed && "promotionBlockReason" in parsed).toBe(false);
    expect(parsed?.adoptable).toEqual([]);
    expect(parsed).toMatchObject({ role: "standby", holderLabel: "Studio", fence: 2, leaseExpiresIn: 30, observeDropped: 0, unreachableHosts: [] });
  });

  it("reads the machines without lease support and drops empty names", async () => {
    const hub = { available: true, running: true, role: "holder", machinesWithoutLease: ["Desk", "", 3, "2 unpaired machines"] };
    const result = await fetchSupervisorSnapshot(() => Promise.resolve(json(200, snapshotBody({ hub }))));
    expect(result.kind === "ok" ? result.snapshot.hub.machinesWithoutLease : null).toEqual(["Desk", "2 unpaired machines"]);
    const older = await fetchSupervisorSnapshot(() => Promise.resolve(json(200, snapshotBody({ hub: { available: true, running: true } }))));
    expect(older.kind === "ok" && "machinesWithoutLease" in older.snapshot.hub).toBe(false);
  });

  it("reads unreachable hosts sent as pairs or objects", async () => {
    const hub = { available: true, running: true, role: "holder", unreachableHosts: [["host-1", "timed out"], [null, "refused"], { host: "host-2", label: "Desk" }, 7] };
    const result = await fetchSupervisorSnapshot(() => Promise.resolve(json(200, snapshotBody({ hub }))));
    expect(result.kind === "ok" ? result.snapshot.hub.unreachableHosts : null).toEqual(["host-1", "this computer", "Desk"]);
  });

  it.each([
    [403, "FORBIDDEN"],
    [503, "SUPERVISOR_UNAVAILABLE"],
    [404, "NOT_FOUND"],
    [409, "LANE_ENDED"],
    [400, "INVALID_REQUEST"],
  ])("maps a %i pause failure to the server code", async (status, code) => {
    const result = await setRemoteLanePaused(() => Promise.resolve(json(status, { code, message: "m" })), "ledger", true);
    expect(result).toMatchObject({ kind: "error", code, status });
  });

  it("falls back to a status code when the error has no envelope", async () => {
    const result = await setRemoteLanePaused(() => Promise.resolve({ status: 503, body: "gateway" }), "ledger", true);
    expect(result).toMatchObject({ kind: "error", code: "SUPERVISOR_UNAVAILABLE", status: 503 });
  });

  it("reports a thrown transport as OFFLINE with no status", async () => {
    const result = await setRemoteLanePaused(() => Promise.reject(new Error("tunnel closed")), "ledger", true);
    expect(result).toMatchObject({ kind: "error", code: "OFFLINE", status: null });
  });

  it("posts the pause body and returns the server's answer", async () => {
    const fetchLike = vi.fn<SupervisorFetch>(() => Promise.resolve(json(200, { laneKey: "ledger", paused: true, changed: true })));
    await expect(setRemoteLanePaused(fetchLike, "ledger", true)).resolves.toEqual({ kind: "ok", laneKey: "ledger", paused: true, changed: true });
    expect(fetchLike).toHaveBeenCalledWith("/api/v1/supervisor/pause", expect.objectContaining({ method: "POST", body: JSON.stringify({ laneKey: "ledger", paused: true }) }));
  });
});

describe("useRemoteSupervisor", () => {
  it("subscribes to the events socket before the first fetch", async () => {
    const { machine, log } = fakeMachine([() => json(200, snapshotBody())]);
    const { result } = renderHook(() => useRemoteSupervisor({ machines: [machine] }));
    await waitFor(() => expect(result.current.machines[0]?.state).toBe("ok"));
    expect(log).toEqual(["subscribe", "fetch /api/v1/supervisor"]);
    expect(result.current.lanes).toEqual([{ ...lane, machineId: "m1" }]);
  });

  it("refetches exactly once per supervisorChanged event", async () => {
    const { machine, fetchLike, emit } = fakeMachine([
      () => json(200, snapshotBody()),
      () => json(200, snapshotBody({ lanes: [{ ...lane, paused: true }] })),
    ]);
    const { result } = renderHook(() => useRemoteSupervisor({ machines: [machine] }));
    await waitFor(() => expect(result.current.machines[0]?.state).toBe("ok"));
    emit({ type: "supervisorChanged", payload: { laneKey: "ledger" } });
    await waitFor(() => expect(result.current.lanes[0]?.paused).toBe(true));
    expect(fetchLike).toHaveBeenCalledTimes(2);
    emit({ type: "sessionOutput" });
    expect(fetchLike).toHaveBeenCalledTimes(2);
  });

  it("refetches when the events socket resubscribes", async () => {
    const { machine, fetchLike, emit } = fakeMachine([() => json(200, snapshotBody())]);
    const { result } = renderHook(() => useRemoteSupervisor({ machines: [machine] }));
    await waitFor(() => expect(result.current.machines[0]?.state).toBe("ok"));
    emit({ type: "inventoryInvalidated", reason: "subscribe", payload: {} });
    await waitFor(() => expect(fetchLike).toHaveBeenCalledTimes(2));
  });

  // The restart boundary is numbered at the persisted head, which this subscriber may already have
  // seen: ignoring its reason leaves a pre-restart lane on screen.
  it("refetches on the restart boundary a mounted subscriber receives", async () => {
    const { machine, fetchLike, emit } = fakeMachine([
      () => json(200, snapshotBody()),
      () => json(200, snapshotBody({ lanes: [{ ...lane, paused: true }] })),
    ]);
    const { result } = renderHook(() => useRemoteSupervisor({ machines: [machine] }));
    await waitFor(() => expect(result.current.machines[0]?.state).toBe("ok"));
    emit({ type: "inventoryInvalidated", reason: "restart", sequence: "1", revision: "1", payload: {} });
    await waitFor(() => expect(result.current.lanes[0]?.paused).toBe(true));
    expect(fetchLike).toHaveBeenCalledTimes(2);
  });

  it("marks a machine without the capability unsupported and never fetches", async () => {
    const { machine, fetchLike, handlers } = fakeMachine([() => json(200, snapshotBody())], { capabilities: { capabilities: [] } });
    const { result } = renderHook(() => useRemoteSupervisor({ machines: [machine] }));
    await waitFor(() => expect(result.current.machines[0]?.state).toBe("unsupported"));
    expect(fetchLike).not.toHaveBeenCalled();
    expect(handlers.size).toBe(0);
  });

  it("marks a 404 route unsupported when capabilities are unknown", async () => {
    const { machine } = fakeMachine([() => json(404, { code: "NOT_FOUND", message: "no route" })], { capabilities: null });
    const { result } = renderHook(() => useRemoteSupervisor({ machines: [machine] }));
    await waitFor(() => expect(result.current.machines[0]?.state).toBe("unsupported"));
  });

  it("marks a throwing transport offline", async () => {
    const { machine } = fakeMachine([() => { throw new Error("tunnel gone"); }]);
    const { result } = renderHook(() => useRemoteSupervisor({ machines: [machine] }));
    await waitFor(() => expect(result.current.machines[0]?.state).toBe("offline"));
  });

  it("unsubscribes on unmount", async () => {
    const { machine, handlers } = fakeMachine([() => json(200, snapshotBody())]);
    const { result, unmount } = renderHook(() => useRemoteSupervisor({ machines: [machine] }));
    await waitFor(() => expect(result.current.machines[0]?.state).toBe("ok"));
    unmount();
    expect(handlers.size).toBe(0);
  });

  it("re-renders once when the acting glow expires, without refetching", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    const start = Date.now();
    const { machine, fetchLike } = fakeMachine([
      () => json(200, snapshotBody({ actions: [{ deviceId: "d", op: "send", sessionId: "s1", requestId: null, code: "OK", atMs: start, text: "go" }] })),
    ]);
    const { result } = renderHook(() => useRemoteSupervisor({ machines: [machine] }));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(result.current.machines[0]?.state).toBe("ok");
    const before = result.current.now;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(SUPERVISOR_ACTING_MS + 20);
    });
    expect(result.current.now).toBeGreaterThan(before + SUPERVISOR_ACTING_MS - 1);
    expect(fetchLike).toHaveBeenCalledTimes(1);
    expect(vi.getTimerCount()).toBe(0);
  });
});

describe("unified supervisor remote calls", () => {
  it("moves the supervisor to the machine it is called on", async () => {
    const fetchLike = vi.fn<SupervisorFetch>(() => Promise.resolve(json(200, { moved: true })));
    await expect(moveRemoteSupervisor(fetchLike, false)).resolves.toEqual({ kind: "ok", moved: true });
    expect(fetchLike).toHaveBeenCalledWith("/api/v1/supervisor/move", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ force: false }) });
  });

  it("reads a force-required move's data-loss window from the error details", async () => {
    const refused = json(409, { error: { code: "SUPERVISOR_FORCE_REQUIRED", message: "holder unreachable", details: { holderLabel: "Studio", checkpointAt: 1_790_000_000 } } });
    await expect(moveRemoteSupervisor(() => Promise.resolve(refused), false)).resolves.toEqual({
      kind: "force-required", holderLabel: "Studio", checkpointAt: 1_790_000_000_000, message: "holder unreachable",
    });
    const other = json(409, { error: { code: "SUPERVISOR_IDENTITY_MISMATCH", message: "force required for a different hub" } });
    await expect(moveRemoteSupervisor(() => Promise.resolve(other), true)).resolves.toEqual({
      kind: "error", code: "SUPERVISOR_IDENTITY_MISMATCH", message: "force required for a different hub", status: 409,
    });
  });

  it("names the holder of a SUPERVISOR_STANDBY refusal and nothing else", () => {
    const standby = json(409, { error: { code: "SUPERVISOR_STANDBY", message: "runs on Studio", details: { holderMachineId: "studio", holderLabel: "Studio" } } });
    expect(standbyHolderOf(standby)).toEqual({ holderMachineId: "studio", holderLabel: "Studio" });
    expect(standbyHolderOf(json(409, { error: { code: "REVISION_CONFLICT", message: "SUPERVISOR_STANDBY studio" } }))).toBeNull();
    expect(standbyHolderOf(json(503, { error: { code: "SUPERVISOR_STANDBY", details: { holderMachineId: "studio" } } }))).toBeNull();
  });

  it("adopts archived goals on the machine that archived them", async () => {
    const fetchLike = vi.fn<SupervisorFetch>(() => Promise.resolve(json(200, { adopted: 2 })));
    await expect(adoptRemoteArchivedGoals(fetchLike, ["a", "b"])).resolves.toEqual({ kind: "ok", adopted: 2 });
    expect(fetchLike).toHaveBeenCalledWith("/api/v1/supervisor/adopt-archived", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ goalIds: ["a", "b"] }) });
  });

  it("posts an envelope to the request route and returns the receipt", async () => {
    const fetchLike = vi.fn<SupervisorFetch>(() => Promise.resolve(json(200, { goalId: "g", revision: 4, runState: "paused" })));
    const envelope = { requestId: "phone-pause-1", goalId: "g", expectedRevision: 3, action: "pause", payload: {} };
    await expect(postSupervisorRequest(fetchLike, envelope)).resolves.toEqual({ kind: "ok", value: { goalId: "g", revision: 4, runState: "paused" } });
    expect(fetchLike).toHaveBeenCalledWith("/api/v1/supervisor/request", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(envelope) });
  });

  it("reads the machine error envelope's code for a stale revision", async () => {
    const result = await postSupervisorRequest(
      () => Promise.resolve(json(409, { error: { code: "REVISION_CONFLICT", message: "goal g revision changed", retryable: false, requestId: "", details: {} } })),
      { requestId: "r", goalId: "g", expectedRevision: 1, action: "resume", payload: {} },
    );
    expect(result).toEqual({ kind: "error", code: "REVISION_CONFLICT", message: "goal g revision changed", status: 409 });
  });

  it("reads conversation and memory through their routes", async () => {
    const fetchLike = vi.fn<SupervisorFetch>((path) =>
      Promise.resolve(path.startsWith("/api/v1/supervisor/memory")
        ? json(503, { error: { code: "MEMORY_RECEIPTS_UNAVAILABLE", message: "not yet" } })
        : json(200, { projectId: "p 1", messages: [], next: 0 })),
    );
    await expect(fetchSupervisorConversation(fetchLike, "p 1", 5)).resolves.toMatchObject({ kind: "ok" });
    expect(fetchLike).toHaveBeenCalledWith("/api/v1/supervisor/conversation?projectId=p+1&after=5");
    await expect(fetchSupervisorMemory(fetchLike)).resolves.toMatchObject({ kind: "error", code: "MEMORY_RECEIPTS_UNAVAILABLE", status: 503 });
    const teach = { requestId: "t", action: "teach", payload: { text: "x" } };
    await postSupervisorMemory(fetchLike, teach);
    expect(fetchLike).toHaveBeenLastCalledWith("/api/v1/supervisor/memory", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(teach) });
  });

  it("reports a thrown transport as OFFLINE", async () => {
    await expect(postSupervisorRequest(() => Promise.reject(new Error("tunnel closed")), { requestId: "r", action: "message", payload: { text: "hi" } }))
      .resolves.toMatchObject({ kind: "error", code: "OFFLINE", status: null });
  });

  it("carries the unified supervisor part of the snapshot", async () => {
    const result = await fetchSupervisorSnapshot(() => Promise.resolve(json(200, snapshotBody({
      supervisor: { identity: { supervisorId: "s", ownerPrincipal: "o" }, projects: [], goals: [], health: null },
    }))));
    expect(result.kind === "ok" ? result.snapshot.supervisor?.identity?.ownerPrincipal : "wrong").toBe("o");
  });
});
