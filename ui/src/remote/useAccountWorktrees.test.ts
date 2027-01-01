import { describe, it, expect, vi, beforeEach } from "vitest";
import { act, renderHook, waitFor } from "@testing-library/react";
import { accountHomeRelayRoute } from "../lib/homeRelay";
import * as accountAttachModule from "./accountAttach";
import {
  connectionFailureGraceMs,
  rankConnectionFailure,
  retryAfterSecondsFrom,
  TRANSIENT_FAILURE_GRACE_MS,
  useAccountWorktrees,
} from "./useAccountWorktrees";
import {
  listMachines,
  allocateSession,
  openTunnel,
  redeemInTunnel,
  requestGrant,
  AccountSessionError,
  PLAN_LIMIT_REACHED,
  REMOTE_SUSPENDED,
  type AccountMachineView,
  type PlanLimitState,
} from "./accountSession";
import { AttachTunnelRefusedError, TunnelError, type TunnelTransport, type TunnelResponse, type TunnelWebSocket } from "./attachTunnel";

vi.mock("./accountSession", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./accountSession")>();
  return {
    ...actual,
    listMachines: vi.fn(),
    allocateSession: vi.fn(),
    openTunnel: vi.fn(),
    redeemInTunnel: vi.fn(),
    requestGrant: vi.fn(),
  };
});

vi.mock("./deviceIdentity", () => ({
  suggestDeviceName: () => "Test Device",
}));

vi.mock("../lib/storageKeys", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/storageKeys")>()),
  getOrCreateInstallationId: () => "test-install-id",
}));

interface Deferred<T> {
  readonly promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (err: unknown) => void;
}

function createDeferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (err: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function awaitBoundedSignal<T>(
  signal: Deferred<T>,
  timeoutMs = 1000,
  label = "signal",
): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeoutPromise = new Promise<never>((_, reject) => {
    timer = setTimeout(() => {
      reject(new Error(`Timed out waiting for ${label} after ${timeoutMs}ms`));
    }, timeoutMs);
  });
  try {
    return await Promise.race([signal.promise, timeoutPromise]);
  } finally {
    if (timer !== undefined) clearTimeout(timer);
  }
}

describe("useAccountWorktrees machine discovery and plan limits", () => {
  const sampleMachine: AccountMachineView = {
    machineRecordId: "rec-1",
    machineId: "mach-1",
    displayName: "Machine 1",
    publicKey: "pk-1",
    attachPublicKey: "apk-1",
    relayOrigin: "https://relay.test",
    platform: "linux",
    online: true,
    enrollmentEpoch: "1",
    lastSeenAt: Date.now(),
  };

  beforeEach(() => {
    vi.clearAllMocks();
    vi.spyOn(accountAttachModule, "getOrCreateAttachKey").mockResolvedValue({
      publicKey: "test-pubkey",
      privateKey: "test-privkey",
    });
  });

  it("discovers machines and populates account options on ready", async () => {
    const listMachinesDef = createDeferred<AccountMachineView[]>();
    const requestGrantDef = createDeferred<{
      grantId: string;
      machineId: string;
      relayOrigin: string;
      pairingToken: string;
      machineAttachPublicKey: string;
      grantScope: "machine";
      expiresAt: number;
    }>();
    const allocateSessionDef = createDeferred<{ sessionId: string }>();
    const redeemInTunnelDef = createDeferred<{
      token: string;
      device: { id: string; name: string };
      machineId: string;
      displayName: string;
    }>();
    const workspaceProjectsDef = createDeferred<TunnelResponse>();
    const jsonResponse = (value: unknown): TunnelResponse => ({
      status: 200,
      headers: { "content-type": "application/json" },
      body: new TextEncoder().encode(JSON.stringify(value)),
    });

    vi.mocked(listMachines).mockReturnValue(listMachinesDef.promise);
    vi.mocked(requestGrant).mockReturnValue(requestGrantDef.promise);
    vi.mocked(allocateSession).mockReturnValue(allocateSessionDef.promise);

    const mockFetchLike = vi.fn().mockImplementation(async (path: string): Promise<TunnelResponse> => {
      if (path === "/api/v1/workspace/projects") {
        return workspaceProjectsDef.promise;
      }
      if (path.startsWith("/api/v1/workspace/worktrees?workspaceId=")) {
        return jsonResponse({
          revision: 1,
          worktrees: [
            {
              workspaceId: "ws-ferryx",
              identity: { wsId: "ws-ferryx", slug: "main" },
              path: "/test/main",
              head: "abc1234",
              branch: "refs/heads/main",
              bare: false,
              detached: false,
              locked: null,
              prunable: null,
              managed: false,
            },
          ],
        });
      }
      if (path === "/api/v1/sessions") {
        return jsonResponse({ revision: "1", completeness: "complete", sessions: [] });
      }
      return { status: 404, headers: {}, body: new Uint8Array(0) };
    });

    const mockOpenWebSocket = vi.fn().mockImplementation(async (): Promise<TunnelWebSocket> => {
      return {
        send: vi.fn(),
        close: vi.fn(),
        readyState: 1,
        binaryType: "arraybuffer",
        onopen: null,
        onmessage: null,
        onerror: null,
        onclose: null,
      };
    });

    const mockClose = vi.fn();
    const mockTransport: TunnelTransport = {
      fetchLike: mockFetchLike,
      openWebSocket: mockOpenWebSocket,
      close: mockClose,
    };

    vi.mocked(openTunnel).mockResolvedValue({
      transport: mockTransport,
      close: mockClose,
    });
    vi.mocked(redeemInTunnel).mockReturnValue(redeemInTunnelDef.promise);

    const { result } = renderHook(() =>
      useAccountWorktrees("https://relay.test", "token-xyz", true),
    );

    expect(result.current.loading).toBe(true);
    expect(result.current.accountOptions).toHaveLength(0);

    await act(async () => {
      listMachinesDef.resolve([sampleMachine]);
    });

    expect(result.current.machines).toHaveLength(1);
    expect(result.current.loading).toBe(false);

    await act(async () => {
      requestGrantDef.resolve({
        grantId: "g-1",
        machineId: "mach-1",
        relayOrigin: "https://relay.test",
        pairingToken: "pair-1",
        machineAttachPublicKey: "apk-1",
        grantScope: "machine",
        expiresAt: Date.now() + 60000,
      });
    });

    await act(async () => {
      allocateSessionDef.resolve({ sessionId: "sess-1" });
    });

    await act(async () => {
      redeemInTunnelDef.resolve({
        token: "tok-1",
        device: { id: "dev-1", name: "Dev" },
        machineId: "mach-1",
        displayName: "Machine 1",
      });
    });

    await act(async () => {
      workspaceProjectsDef.resolve(
        jsonResponse({
          revision: 1,
          completeness: "complete",
          projects: [
            {
              workspaceId: "ws-ferryx",
              repoRoot: "/test/main",
              availability: "ready",
              revision: 1,
            },
          ],
          unavailableWorkspaceIds: [],
        }),
      );
    });

    await waitFor(() => {
      expect(result.current.machineStatuses["mach-1"]?.status).toBe("ready");
    });
    expect(result.current.accountOptions).toHaveLength(1);
    expect(result.current.accountOptions[0].worktreeSlug).toBe("main");
    expect(result.current.accountOptions[0].workspaceId).toBe("ws-ferryx");
    expect(result.current.machineStatuses["mach-1"]?.status).toBe("ready");
  });

  it.each([
    { failure: new AccountSessionError("UNAUTHORIZED", "expired", 401), code: "UNAUTHORIZED" },
    { failure: new AccountSessionError("MACHINE_KEY_CHANGED", "key mismatch"), code: "MACHINE_KEY_CHANGED" },
    { failure: new AccountSessionError("MACHINE_OFFLINE", "offline"), code: "MACHINE_OFFLINE" },
    { failure: new AccountSessionError("MACHINE_NOT_FOUND", "removed", 404), code: "MISSING_MACHINE" },
    { failure: new TunnelError("UNAUTHORIZED", "device rejected", 401), code: "UNAUTHORIZED" },
    { failure: new TunnelError("MACHINE_KEY_CHANGED", "attach key mismatch"), code: "MACHINE_KEY_CHANGED" },
    { failure: new TunnelError("MACHINE_OFFLINE", "relay offline"), code: "MACHINE_OFFLINE" },
    { failure: new TunnelError("STREAM_CLOSED", "socket gone"), code: "TRANSPORT_ERROR" },
    { failure: new TypeError("network unavailable"), code: "TRANSPORT_ERROR" },
    { failure: new AccountSessionError(PLAN_LIMIT_REACHED, "limit", 402), code: "PLAN_LIMIT" },
    { failure: new AttachTunnelRefusedError(REMOTE_SUSPENDED), code: "PLAN_LIMIT" },
    { failure: new AccountSessionError("RATE_LIMITED", "slow down", 429), code: "RATE_LIMITED" },
    { failure: new TunnelError("TOO_MANY_REQUESTS", "slow down", 429), code: "RATE_LIMITED" },
    { failure: new TunnelError("DIRECT_ROUTE_UNAVAILABLE", "no direct route"), code: "DIRECT_ROUTE_UNAVAILABLE" },
  ])("returns $code when acquisition fails with $failure.name / $failure.message", async ({ failure, code }) => {
    // Given a discovered machine whose initial probe failed before opening a tunnel.
    const listed = createDeferred<AccountMachineView[]>();
    vi.mocked(listMachines).mockReturnValue(listed.promise);
    vi.mocked(requestGrant).mockRejectedValueOnce(new AccountSessionError("NETWORK", "probe failed"));
    const onPlanLimit = vi.fn();
    const { result } = renderHook(() =>
      useAccountWorktrees("https://relay.test", "token-xyz", true, undefined, onPlanLimit),
    );
    await act(async () => { listed.resolve([sampleMachine]); });
    expect(result.current.machineStatuses[sampleMachine.machineId]?.status).toBe("error");
    if (failure instanceof TunnelError || failure instanceof AttachTunnelRefusedError) {
      vi.mocked(requestGrant).mockResolvedValueOnce({
        grantId: "g", machineId: sampleMachine.machineId, relayOrigin: "https://relay.test",
        pairingToken: "pair", machineAttachPublicKey: "apk-1", grantScope: "machine", expiresAt: 1,
      });
      vi.mocked(allocateSession).mockResolvedValueOnce({ sessionId: "acquisition-session" });
      vi.mocked(openTunnel).mockRejectedValueOnce(failure);
    } else {
      vi.mocked(requestGrant).mockRejectedValueOnce(failure);
    }

    // When the caller requests a detailed connection.
    const outcome = await result.current.acquireConnectionDetailed(sampleMachine.machineId);

    // Then the structured reason survives without exposing transport diagnostics.
    expect(outcome).toMatchObject({ ok: false, code, message: expect.any(String) });
    expect(onPlanLimit).toHaveBeenCalledTimes(code === "PLAN_LIMIT" ? 1 : 0);
  });

  it("files a computer the relay answers 'unknown host' for under offline, with no raw text", async () => {
    // Given a listed computer the relay no longer knows (a stale `.local` name).
    const listed = createDeferred<AccountMachineView[]>();
    vi.mocked(listMachines).mockReturnValue(listed.promise);
    const unknownHost = () => new AccountSessionError("GRANT_FAILED", "HTTP 400: unknown host", 400);
    vi.mocked(requestGrant).mockRejectedValueOnce(unknownHost());
    const { result } = renderHook(() => useAccountWorktrees("https://relay.test", "token-xyz", true));

    // When discovery probes it.
    await act(async () => { listed.resolve([sampleMachine]); });

    // Then it is offline, not an error, and nothing user-facing names the transport.
    await waitFor(() => expect(result.current.machineStatuses[sampleMachine.machineId]?.status).toBe("offline"));
    const status = result.current.machineStatuses[sampleMachine.machineId];
    expect(status).toMatchObject({ errorCode: "HOST_UNKNOWN", options: [] });
    expect(result.current.error).toBeNull();
    vi.mocked(requestGrant).mockRejectedValueOnce(unknownHost());
    const outcome = await result.current.acquireConnectionDetailed(sampleMachine.machineId);
    expect(outcome).toMatchObject({ ok: false, code: "MISSING_MACHINE" });
    for (const text of [status?.error, outcome.ok ? "" : outcome.message]) {
      expect(text).toBe("This computer is no longer connected to your account.");
      expect(text).not.toMatch(/HTTP|unknown host/i);
    }
  });

  it("asks an offline computer again when the app returns to the screen, keeping its row while it stays down", async () => {
    vi.mocked(listMachines).mockResolvedValue([{ ...sampleMachine, online: false }]);
    const { result } = renderHook(() => useAccountWorktrees("https://relay.test", "token-xyz", true));
    await waitFor(() => expect(result.current.machineStatuses[sampleMachine.machineId]?.status).toBe("offline"));
    expect(requestGrant).not.toHaveBeenCalled();

    // Back on the relay, but the first answer fails: the row does not turn into an error.
    vi.mocked(listMachines).mockResolvedValue([sampleMachine]);
    const asked = createDeferred<void>();
    vi.mocked(requestGrant).mockImplementationOnce(async () => {
      asked.resolve();
      throw new AccountSessionError("GRANT_FAILED", "HTTP 400: unknown host", 400);
    });
    await act(async () => {
      document.dispatchEvent(new Event("visibilitychange"));
      await awaitBoundedSignal(asked, 1000, "grant request");
    });
    expect(result.current.machines[0]?.online).toBe(true);
    expect(result.current.machineStatuses[sampleMachine.machineId]?.status).toBe("offline");
  });

  it("asks an offline computer again within seconds while the app stays on the screen", async () => {
    vi.mocked(listMachines).mockResolvedValue([{ ...sampleMachine, online: false }]);
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      const { result } = renderHook(() => useAccountWorktrees("https://relay.test", "token-xyz", true));
      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(result.current.machineStatuses[sampleMachine.machineId]?.status).toBe("offline");

      vi.mocked(listMachines).mockResolvedValue([sampleMachine]);
      vi.mocked(requestGrant).mockRejectedValueOnce(new AccountSessionError("GRANT_FAILED", "HTTP 400: unknown host", 400));
      await act(async () => {
        await vi.advanceTimersByTimeAsync(5_000);
      });
      expect(requestGrant).toHaveBeenCalledTimes(1);
      expect(result.current.machines[0]?.online).toBe(true);
    } finally {
      vi.useRealTimers();
    }
  });

  it("asks the computer itself on Retry even though its cached presence is offline", async () => {
    vi.mocked(listMachines).mockResolvedValue([{ ...sampleMachine, online: false }]);
    const { result } = renderHook(() => useAccountWorktrees("https://relay.test", "token-xyz", true));
    await waitFor(() => expect(result.current.machineStatuses[sampleMachine.machineId]?.status).toBe("offline"));
    vi.mocked(requestGrant).mockRejectedValueOnce(new AccountSessionError("NETWORK", "still down"));
    await act(async () => { await result.current.retryMachine(sampleMachine.machineId); });
    expect(requestGrant).toHaveBeenCalledTimes(1);
  });

  it("returns MACHINE_OFFLINE without opening a tunnel when presence is offline", async () => {
    // Given an offline machine in the account inventory.
    const listed = createDeferred<AccountMachineView[]>();
    vi.mocked(listMachines).mockReturnValue(listed.promise);
    const { result } = renderHook(() => useAccountWorktrees("https://relay.test", "token-xyz", true));
    await act(async () => { listed.resolve([{ ...sampleMachine, online: false }]); });

    // When a detailed connection is requested.
    const outcome = await result.current.acquireConnectionDetailed(sampleMachine.machineId);

    // Then presence is reported without attempting a grant or tunnel.
    expect(outcome).toMatchObject({ ok: false, code: "MACHINE_OFFLINE" });
    expect(requestGrant).not.toHaveBeenCalled();
    expect(openTunnel).not.toHaveBeenCalled();
  });

  it("force bypasses a stale offline flag while default calls still return MACHINE_OFFLINE", async () => {
    // Given a machine whose cached presence is offline.
    const listed = createDeferred<AccountMachineView[]>();
    vi.mocked(listMachines).mockReturnValue(listed.promise);
    const { result } = renderHook(() => useAccountWorktrees("https://relay.test", "token-xyz", true));
    await act(async () => { listed.resolve([{ ...sampleMachine, online: false }]); });
    vi.mocked(requestGrant).mockClear();
    vi.mocked(requestGrant).mockRejectedValueOnce(new AccountSessionError("NETWORK", "still down"));

    // When the default and forced acquisitions run.
    const normal = await result.current.acquireConnectionDetailed(sampleMachine.machineId);
    expect(requestGrant).not.toHaveBeenCalled();
    const forced = await result.current.acquireConnectionDetailed(sampleMachine.machineId, { force: true });

    // Then only the forced call attempts the grant.
    expect(normal).toMatchObject({ ok: false, code: "MACHINE_OFFLINE" });
    expect(requestGrant).toHaveBeenCalledTimes(1);
    expect(forced).toMatchObject({ ok: false });
    expect((forced as { code: string }).code).not.toBe("MACHINE_OFFLINE");
  });

  it("starts a session listed after its state was heard from that state", () => {
    const { result } = renderHook(() => useAccountWorktrees("https://relay.test", null, false));
    const list = (...ids: string[]) => ({
      revision: "1",
      completeness: "complete",
      sessions: ids.map((sessionId) => ({
        workspaceId: "ws-1", worktree: null, running: true,
        target: { machineId: "mach-1", sessionId, daemonEpoch: "1" },
      })),
    });
    const states = () => result.current.sessionInventories["mach-1"]?.entries.map((entry) => entry.activityState);
    const hear = (sessionId: string, state: "working" | "idle") =>
      act(() => result.current.noteSessionActivity("mach-1", { sessionId, state, source: "agent_state" }));

    hear("s1", "working");
    act(() => result.current.noteSessionsPayload("mach-1", list("s1")));
    expect(states()).toEqual(["working"]);

    hear("s1", "idle");
    hear("s2", "working");
    act(() => result.current.noteSessionsPayload("mach-1", list("s1", "s2")));
    expect(states()).toEqual([null, "working"]);
  });

  it("returns UNAUTHORIZED when no account session exists", async () => {
    // Given discovery without a session token.
    const { result } = renderHook(() => useAccountWorktrees("https://relay.test", null, false));

    // When a detailed connection is requested.
    const outcome = await result.current.acquireConnectionDetailed(sampleMachine.machineId);

    // Then callers can route to sign-in instead of generic retry.
    expect(outcome).toMatchObject({ ok: false, code: "UNAUTHORIZED" });
  });

  it("returns MISSING_MACHINE when the requested machine is absent", async () => {
    // Given a loaded empty inventory.
    const listed = createDeferred<AccountMachineView[]>();
    vi.mocked(listMachines).mockReturnValue(listed.promise);
    const { result } = renderHook(() => useAccountWorktrees("https://relay.test", "token-xyz", true));
    await act(async () => { listed.resolve([]); });

    // When a removed machine is requested.
    const outcome = await result.current.acquireConnectionDetailed("removed-machine");

    // Then the absent machine has its own outcome.
    expect(outcome).toMatchObject({ ok: false, code: "MISSING_MACHINE" });
  });

  it("keeps the legacy null result when detailed acquisition fails", async () => {
    // Given discovery without a session token.
    const { result } = renderHook(() => useAccountWorktrees("https://relay.test", null, false));

    // When an existing caller uses the legacy API.
    const connection = await result.current.acquireConnection(sampleMachine.machineId);

    // Then failure remains backward compatible.
    expect(connection).toBeNull();
  });

  it("fires onPlanLimit callback when listMachines fails with PLAN_LIMIT_REACHED", async () => {
    const planLimitSignal = createDeferred<PlanLimitState>();
    const onPlanLimit = vi.fn().mockImplementation((state: PlanLimitState) => {
      planLimitSignal.resolve(state);
    });

    const listMachinesDef = createDeferred<AccountMachineView[]>();
    vi.mocked(listMachines).mockReturnValue(listMachinesDef.promise);

    renderHook(() =>
      useAccountWorktrees("https://relay.test", "token-xyz", true, undefined, onPlanLimit),
    );

    await act(async () => {
      listMachinesDef.reject(
        new AccountSessionError(PLAN_LIMIT_REACHED, "Plan limit reached", 402, {
          plan: "free",
          limit: 1,
          used: 2,
        }),
      );
    });

    const captured = await awaitBoundedSignal(planLimitSignal, 1000, "planLimitSignal");
    expect(captured).toEqual(
      expect.objectContaining({
        code: PLAN_LIMIT_REACHED,
        plan: "free",
        limit: 1,
        used: 2,
      }),
    );
    expect(onPlanLimit).toHaveBeenCalledTimes(1);
  });

  it("fires onPlanLimit callback when machine probe fails with REMOTE_SUSPENDED", async () => {
    const planLimitSignal = createDeferred<PlanLimitState>();
    const onPlanLimit = vi.fn().mockImplementation((state: PlanLimitState) => {
      planLimitSignal.resolve(state);
    });

    const listMachinesDef = createDeferred<AccountMachineView[]>();
    const requestGrantDef = createDeferred<{
      grantId: string;
      machineId: string;
      relayOrigin: string;
      pairingToken: string;
      machineAttachPublicKey: string;
      grantScope: "machine";
      expiresAt: number;
    }>();

    vi.mocked(listMachines).mockReturnValue(listMachinesDef.promise);
    vi.mocked(requestGrant).mockReturnValue(requestGrantDef.promise);

    renderHook(() =>
      useAccountWorktrees("https://relay.test", "token-xyz", true, undefined, onPlanLimit),
    );

    await act(async () => {
      listMachinesDef.resolve([sampleMachine]);
    });

    await act(async () => {
      requestGrantDef.reject(
        new AccountSessionError(REMOTE_SUSPENDED, "Remote access suspended", 402, {
          plan: "pro_monthly",
          status: "stopped",
        }),
      );
    });

    const captured = await awaitBoundedSignal(planLimitSignal, 1000, "planLimitSignal");
    expect(captured).toEqual(
      expect.objectContaining({
        code: REMOTE_SUSPENDED,
        plan: "pro_monthly",
        status: "stopped",
      }),
    );
    expect(onPlanLimit).toHaveBeenCalledTimes(1);
  });

  it("links a machine through its home node, and through the canonical relay once that node is gone", async () => {
    const machine = { ...sampleMachine, machineId: "mach-home" };
    const route = accountHomeRelayRoute("https://relay.test", machine.machineId);
    route.answered({ homeOrigin: "https://node-1.relay.test", routeEpoch: 2 });
    vi.mocked(listMachines).mockResolvedValue([machine]);
    vi.mocked(requestGrant).mockResolvedValue({
      grantId: "g-1", machineId: machine.machineId, relayOrigin: "https://relay.test", pairingToken: "pair-1",
      machineAttachPublicKey: "apk-1", grantScope: "machine", expiresAt: Date.now() + 60_000,
    });
    vi.mocked(allocateSession).mockImplementation(async (origin) => ({ sessionId: `from ${origin}` }));
    const linked = createDeferred<void>();
    vi.mocked(openTunnel).mockImplementation(async ({ relayOrigin }) => {
      if (relayOrigin === "https://node-1.relay.test") throw new TunnelError("WEBSOCKET_ERROR", "node is gone");
      linked.resolve();
      return { transport: { fetchLike: vi.fn(), openWebSocket: vi.fn(), close: vi.fn() }, close: vi.fn() };
    });
    vi.mocked(redeemInTunnel).mockRejectedValue(new TunnelError("STREAM_CLOSED", "end of the test"));

    const { unmount } = renderHook(() => useAccountWorktrees("https://relay.test", "token-xyz", true));
    await act(async () => { await awaitBoundedSignal(linked, 1000, "canonical link"); });

    expect(vi.mocked(openTunnel).mock.calls.slice(0, 2).map(([params]) => [params.relayOrigin, params.sessionId])).toEqual([
      ["https://node-1.relay.test", "from https://node-1.relay.test"],
      ["https://relay.test", "from https://relay.test"],
    ]);
    // Only the connection to the home is watched for silence.
    expect(vi.mocked(openTunnel).mock.calls.slice(0, 2).map(([params]) => typeof params.onSilent)).toEqual(["function", "undefined"]);
    // The canonical answer named no home.
    expect(route.current()).toBeNull();
    unmount();
  });
});

describe("connection failure classification", () => {
  it("ranks a stale credential over a rate limit over a forced direct route over transport noise", () => {
    expect(rankConnectionFailure(["MACHINE_OFFLINE", "TRANSPORT_ERROR", "RATE_LIMITED"])).toBe("RATE_LIMITED");
    expect(rankConnectionFailure(["RATE_LIMITED", "UNAUTHORIZED"])).toBe("UNAUTHORIZED");
    expect(rankConnectionFailure(["DIRECT_ROUTE_UNAVAILABLE", "MACHINE_KEY_CHANGED"])).toBe("MACHINE_KEY_CHANGED");
    expect(rankConnectionFailure(["TRANSPORT_ERROR", "DIRECT_ROUTE_UNAVAILABLE"])).toBe("DIRECT_ROUTE_UNAVAILABLE");
    expect(rankConnectionFailure(["DIRECT_ROUTE_UNAVAILABLE", "RATE_LIMITED"])).toBe("RATE_LIMITED");
    expect(rankConnectionFailure([])).toBeNull();
  });

  it("gives transient failures a 2.5 s grace and shows credential failures at once", () => {
    expect(TRANSIENT_FAILURE_GRACE_MS).toBe(2_500);
    expect(connectionFailureGraceMs("RATE_LIMITED")).toBe(2_500);
    expect(connectionFailureGraceMs("TRANSPORT_ERROR")).toBe(2_500);
    expect(connectionFailureGraceMs("MACHINE_OFFLINE")).toBe(2_500);
    expect(connectionFailureGraceMs("UNAUTHORIZED")).toBe(0);
    expect(connectionFailureGraceMs("MACHINE_KEY_CHANGED")).toBe(0);
  });

  it("reads a positive Retry-After in whole seconds from the error or its details", () => {
    expect(retryAfterSecondsFrom({ retryAfterSeconds: 12 })).toBe(12);
    expect(retryAfterSecondsFrom({ details: { retryAfter: "2.2" } })).toBe(3);
    expect(retryAfterSecondsFrom({ retryAfter: 0 })).toBeUndefined();
    expect(retryAfterSecondsFrom(null)).toBeUndefined();
  });
});

describe("a first load that fails", () => {
  const machine = { machineId: "mach-late", machineRecordId: "rec-late", displayName: "late", online: true } as AccountMachineView;
  beforeEach(() => {
    vi.restoreAllMocks();
    vi.mocked(listMachines).mockReset().mockResolvedValue([machine]);
    vi.mocked(requestGrant).mockReset().mockReturnValue(new Promise(() => {}));
  });

  it.each(["the machine list", "the connection key"])("is tried again by itself within seconds after %s failed", async (step) => {
    vi.useFakeTimers();
    try {
      const key = vi.spyOn(accountAttachModule, "getOrCreateAttachKey").mockResolvedValue({ publicKey: "pub", privateKey: "priv" });
      if (step === "the machine list") vi.mocked(listMachines).mockRejectedValueOnce(new TypeError("Load failed"));
      else key.mockRejectedValueOnce(new Error("the key store did not open"));
      const { result, unmount } = renderHook(() => useAccountWorktrees("https://relay.test", "token", true));
      await act(async () => { await vi.advanceTimersByTimeAsync(0); });
      expect(result.current.error).not.toBeNull();
      expect(requestGrant).not.toHaveBeenCalled();

      await act(async () => { await vi.advanceTimersByTimeAsync(3_000); });
      expect(requestGrant).toHaveBeenCalledTimes(1);
      expect(result.current.error).toBeNull();
      unmount();
    } finally {
      vi.useRealTimers();
    }
  });

  it("is tried again when the machine list never ends", async () => {
    vi.useFakeTimers();
    try {
      vi.spyOn(accountAttachModule, "getOrCreateAttachKey").mockResolvedValue({ publicKey: "pub", privateKey: "priv" });
      vi.mocked(listMachines).mockReturnValueOnce(new Promise(() => {}));
      const { unmount } = renderHook(() => useAccountWorktrees("https://relay.test", "token", true));
      await act(async () => { await vi.advanceTimersByTimeAsync(60_000); });
      expect(listMachines).toHaveBeenCalledTimes(2);
      expect(requestGrant).toHaveBeenCalledTimes(1);
      unmount();
    } finally {
      vi.useRealTimers();
    }
  });

  it("is tried less and less often, and not at all once the page is left", async () => {
    vi.useFakeTimers();
    try {
      vi.mocked(listMachines).mockRejectedValue(new TypeError("Load failed"));
      const { unmount } = renderHook(() => useAccountWorktrees("https://relay.test", "token", true));
      await act(async () => { await vi.advanceTimersByTimeAsync(60_000); });
      // At once, then after 1, 2, 4, 8, 16 and 30 seconds.
      expect(listMachines).toHaveBeenCalledTimes(6);
      unmount();
      await act(async () => { await vi.advanceTimersByTimeAsync(60_000); });
      expect(listMachines).toHaveBeenCalledTimes(6);
    } finally {
      vi.useRealTimers();
    }
  });

  it.each([["the session is refused", "UNAUTHORIZED", 401], ["the plan does not allow it", "REMOTE_SUSPENDED", 402]])("is not tried again once %s", async (_when, code, status) => {
    vi.useFakeTimers();
    try {
      vi.mocked(listMachines).mockRejectedValue(new AccountSessionError(code, "expired", status));
      renderHook(() => useAccountWorktrees("https://relay.test", "token", true));
      await act(async () => { await vi.advanceTimersByTimeAsync(40_000); });
      expect(listMachines).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });
});
