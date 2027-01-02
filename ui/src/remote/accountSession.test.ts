import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
const tauriCore = vi.hoisted(() => ({ invoke: vi.fn(async (_command: string, _args?: unknown): Promise<unknown> => undefined) }));
vi.mock("@tauri-apps/api/core", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@tauri-apps/api/core")>();
  return { ...actual, invoke: tauriCore.invoke };
});
import {
  isMobileTauriShell,
  syncCarCredentials,
  clearCarCredentials,
  writeCarPlayCredentials,
  clearCarPlayCredentials,
  requestLogin,
  pollLogin,
  consumeLogin,
  listMachines,
  requestGrant,
  allocateSession,
  homeRelayOf,
  openTunnel,
  redeemInTunnel,
  openAccountWebSocket,
  createAccountConnection,
  AccountSessionError,
  getStoredAccountSessionToken,
  storeAccountSessionToken,
  clearStoredAccountSessionToken,
  getStoredAccountOrigin,
  storeAccountOrigin,
  clearStoredAccountOrigin,
  getConfiguredAccountOrigin,
  resolveAccountOrigin,
  DEFAULT_ACCOUNT_ORIGIN,
  ACCOUNT_ORIGIN_PROBE_STORAGE_KEY,
  PLAN_LIMIT_REACHED,
  REMOTE_SUSPENDED,
  REMOTE_SUSPENDED_CLOSE_REASON,
  ACCOUNT_ENTITLEMENT_STORAGE_KEY,
  planLimitStateFromError,
  planLimitStateFromCloseEvent,
  planLimitStateWithEntitlement,
  storeAccountEntitlementSnapshot,
  getStoredAccountEntitlementSnapshot,
  clearStoredAccountEntitlementSnapshot,
  type AccountMachineView,
} from "./accountSession";
import * as attachTunnelModule from "./attachTunnel";
import { DEFAULT_RELAY_ORIGIN } from "../lib/pairedHostInventory";

describe("accountSession client module", () => {
  const origin = "https://relay.example.com";
  const sessionToken = "account-token-secret-7788";
  const pairingToken = "pairing-token-secret-9944";
  const loginHandle =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
  const approvedLoginHandle =
    "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
  let fetchCalls: Array<{ url: string; init?: RequestInit }> = [];

  function clearAccountOriginProbeCache() {
    for (const key of Array.from(Object.keys(window.sessionStorage))) {
      if (key.startsWith(ACCOUNT_ORIGIN_PROBE_STORAGE_KEY)) {
        window.sessionStorage.removeItem(key);
      }
    }
  }

  beforeEach(() => {
    fetchCalls = [];
    clearStoredAccountSessionToken();
    clearAccountOriginProbeCache();

    globalThis.fetch = vi.fn().mockImplementation((input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input.toString();
      fetchCalls.push({ url, init });

      if (url.endsWith("/api/account/v1/login/request")) {
        return Promise.resolve(
          new Response(JSON.stringify({ loginHandle }), { status: 202 }),
        );
      }

      if (url.endsWith("/api/account/v1/login/poll")) {
        const body = init?.body ? JSON.parse(init.body as string) : {};
        if (body.loginHandle === approvedLoginHandle) {
          return Promise.resolve(
            new Response(
              JSON.stringify({
                status: "approved",
                token: sessionToken,
                accountId: "acc-user-1",
                email: "user@example.com",
              }),
              { status: 200 },
            ),
          );
        }
        if (body.loginHandle === loginHandle) {
          return Promise.resolve(
            new Response(JSON.stringify({ status: "pending" }), { status: 200 }),
          );
        }
        return Promise.resolve(
          new Response(
            JSON.stringify({
              code: "LOGIN_HANDLE_INVALID",
              message: "unknown login handle",
            }),
            { status: 401 },
          ),
        );
      }

      if (url.endsWith("/api/account/v1/login/consume")) {
        const body = init?.body ? JSON.parse(init.body as string) : {};
        if (body.code === "valid-code") {
          return Promise.resolve(
            new Response(
              JSON.stringify({
                token: sessionToken,
                accountId: "acc-user-1",
                email: "user@example.com",
              }),
              { status: 200 },
            ),
          );
        }
        return Promise.resolve(
          new Response(
            JSON.stringify({ code: "UNAUTHORIZED", message: "Invalid or expired login code" }),
            { status: 401 },
          ),
        );
      }

      if (url.endsWith("/api/account/v1/machines")) {
        const auth = (init?.headers as Record<string, string>)?.Authorization;
        if (auth !== `Bearer ${sessionToken}`) {
          return Promise.resolve(
            new Response(JSON.stringify({ code: "UNAUTHORIZED" }), { status: 401 }),
          );
        }
        const sampleMachines: AccountMachineView[] = [
          {
            machineRecordId: "rec-mach-1",
            machineId: "mach-uuid-1",
            displayName: "Test Laptop",
            publicKey: "ed25519-pub-1",
            attachPublicKey: "x25519-pub-1",
            relayOrigin: origin,
            platform: "macos",
            online: true,
            enrollmentEpoch: "2",
            lastSeenAt: 1700000000,
          },
        ];
        return Promise.resolve(new Response(JSON.stringify(sampleMachines), { status: 200 }));
      }

      if (url.includes("/api/account/v1/machines/rec-mach-1/grants")) {
        const auth = (init?.headers as Record<string, string>)?.Authorization;
        if (auth !== `Bearer ${sessionToken}`) {
          return Promise.resolve(
            new Response(JSON.stringify({ code: "UNAUTHORIZED" }), { status: 401 }),
          );
        }
        return Promise.resolve(
          new Response(
            JSON.stringify({
              grantId: "grant-1",
              machineId: "mach-uuid-1",
              relayOrigin: origin,
              pairingToken: pairingToken,
              machineAttachPublicKey: "machine-attach-pub-key-1",
              grantScope: "mirror",
              expiresAt: 1700000600,
            }),
            { status: 200 },
          ),
        );
      }

      if (url.endsWith("/api/v1/attach/session")) {
        const auth = (init?.headers as Record<string, string>)?.Authorization;
        if (auth !== `Bearer ${sessionToken}`) {
          return Promise.resolve(
            new Response(JSON.stringify({ code: "UNAUTHORIZED" }), { status: 401 }),
          );
        }
        return Promise.resolve(
          new Response(JSON.stringify({ sessionId: "sess-alloc-123" }), { status: 200 }),
        );
      }

      return Promise.resolve(new Response("Not Found", { status: 404 }));
    });
  });

  afterEach(() => {
    vi.restoreAllMocks();
    clearStoredAccountSessionToken();
    clearAccountOriginProbeCache();
  });

  it("requestLogin sends POST to /api/account/v1/login/request with email body", async () => {
    const res = await requestLogin(origin, "user@example.com");
    expect(res.loginHandle).toBe(loginHandle);
    expect(fetchCalls.length).toBe(1);
    const call = fetchCalls[0];
    expect(call.url).toBe("https://relay.example.com/api/account/v1/login/request");
    expect(call.init?.method).toBe("POST");
    expect(call.init?.headers).toEqual({ "Content-Type": "application/json" });
    expect(JSON.parse(call.init?.body as string)).toEqual({ email: "user@example.com" });
    expect(call.url).not.toContain("token");
  });

  it("requestLogin throws AccountSessionError with INVALID_RESPONSE when response lacks loginHandle", async () => {
    globalThis.fetch = vi.fn().mockImplementation((input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input.toString();
      fetchCalls.push({ url, init });
      if (url.endsWith("/api/account/v1/login/request")) {
        return Promise.resolve(
          new Response(JSON.stringify({ status: "accepted" }), { status: 202 }),
        );
      }
      return Promise.resolve(new Response("Not Found", { status: 404 }));
    });

    await expect(requestLogin(origin, "user@example.com")).rejects.toThrowError(AccountSessionError);
    try {
      await requestLogin(origin, "user@example.com");
      expect.unreachable("should have thrown");
    } catch (err) {
      expect(err instanceof AccountSessionError).toBe(true);
      expect((err as AccountSessionError).code).toBe("INVALID_RESPONSE");
      expect((err as AccountSessionError).status).toBe(202);
      expect((err as AccountSessionError).message).toContain("Malformed login request response");
    }

    expect(fetchCalls.length).toBe(2);
    const call = fetchCalls[0];
    expect(call.url).toBe("https://relay.example.com/api/account/v1/login/request");
    expect(call.init?.method).toBe("POST");
    expect(call.init?.headers).toEqual({ "Content-Type": "application/json" });
    expect(JSON.parse(call.init?.body as string)).toEqual({ email: "user@example.com" });
  });

  it("pollLogin sends POST to /api/account/v1/login/poll and returns status pending", async () => {
    const res = await pollLogin(origin, loginHandle);
    expect(res.status).toBe("pending");
    expect(res.token).toBeUndefined();

    expect(fetchCalls.length).toBe(1);
    const call = fetchCalls[0];
    expect(call.url).toBe("https://relay.example.com/api/account/v1/login/poll");
    expect(call.init?.method).toBe("POST");
    expect(call.init?.headers).toEqual({ "Content-Type": "application/json" });
    expect(JSON.parse(call.init?.body as string)).toEqual({ loginHandle });
    expect(call.url).not.toContain(loginHandle);
    expect(getStoredAccountSessionToken()).toBeNull();
  });

  it("pollLogin returns status approved with session token for approved handle", async () => {
    const res = await pollLogin(origin, approvedLoginHandle);
    expect(res.status).toBe("approved");
    expect(res.token).toBe(sessionToken);
    expect(res.accountId).toBe("acc-user-1");
    expect(res.email).toBe("user@example.com");

    expect(fetchCalls.length).toBe(1);
    const call = fetchCalls[0];
    expect(call.url).toBe("https://relay.example.com/api/account/v1/login/poll");
    expect(call.init?.method).toBe("POST");
    expect(call.init?.headers).toEqual({ "Content-Type": "application/json" });
    expect(JSON.parse(call.init?.body as string)).toEqual({ loginHandle: approvedLoginHandle });
    expect(call.url).not.toContain(approvedLoginHandle);
    expect(call.url).not.toContain(sessionToken);
    expect(getStoredAccountSessionToken()).toBeNull();
  });

  it("pollLogin throws typed AccountSessionError on unknown login handle", async () => {
    const unknownHandle = "0000000000000000000000000000000000000000000000000000000000000000";
    await expect(pollLogin(origin, unknownHandle)).rejects.toThrowError(AccountSessionError);
    try {
      await pollLogin(origin, unknownHandle);
      expect.unreachable("should have thrown");
    } catch (err) {
      expect(err instanceof AccountSessionError).toBe(true);
      expect((err as AccountSessionError).code).toBe("LOGIN_HANDLE_INVALID");
      expect((err as AccountSessionError).status).toBe(401);
      expect((err as AccountSessionError).message).toBe("unknown login handle");
    }

    const call = fetchCalls.find((c) => c.url.endsWith("/api/account/v1/login/poll"));
    expect(call).toBeDefined();
    expect(call!.url).toBe("https://relay.example.com/api/account/v1/login/poll");
    expect(call!.init?.method).toBe("POST");
    expect(call!.init?.headers).toEqual({ "Content-Type": "application/json" });
    expect(JSON.parse(call!.init?.body as string)).toEqual({ loginHandle: unknownHandle });
  });

  it("consumeLogin sends POST to /api/account/v1/login/consume and stores session token", async () => {
    const res = await consumeLogin(origin, "valid-code");
    expect(res.token).toBe(sessionToken);
    expect(res.accountId).toBe("acc-user-1");
    expect(res.email).toBe("user@example.com");

    expect(fetchCalls.length).toBe(1);
    const call = fetchCalls[0];
    expect(call.url).toBe("https://relay.example.com/api/account/v1/login/consume");
    expect(call.init?.method).toBe("POST");
    expect(JSON.parse(call.init?.body as string)).toEqual({ code: "valid-code" });
    expect(call.url).not.toContain(sessionToken);
    expect(call.url).not.toContain("valid-code");

    expect(getStoredAccountSessionToken(origin)).toBe(sessionToken);
    expect(getStoredAccountSessionToken(DEFAULT_RELAY_ORIGIN)).toBeNull();
  });

  it("consumeLogin throws typed AccountSessionError on invalid code", async () => {
    await expect(consumeLogin(origin, "bad-code")).rejects.toThrowError(AccountSessionError);
    try {
      await consumeLogin(origin, "bad-code");
    } catch (err) {
      expect((err as AccountSessionError).code).toBe("UNAUTHORIZED");
      expect((err as AccountSessionError).status).toBe(401);
    }
  });

  it("listMachines sends GET to /api/account/v1/machines with bearer token", async () => {
    const machines = await listMachines(origin, sessionToken);
    expect(machines.length).toBe(1);
    expect(machines[0].machineRecordId).toBe("rec-mach-1");

    expect(fetchCalls.length).toBe(1);
    const call = fetchCalls[0];
    expect(call.url).toBe("https://relay.example.com/api/account/v1/machines");
    expect(call.init?.headers).toEqual({ Authorization: `Bearer ${sessionToken}` });
    expect(call.url).not.toContain(sessionToken);
  });

  describe("home relay fields", () => {
    const homeOrigin = "https://node-1.relay.example.com";
    // The second relay epoch: far above 2^32, where a 32-bit read would lose the relay epoch.
    const routeEpoch = 2 * 2 ** 32 + 7;
    const machine = {
      machineRecordId: "rec-mach-1",
      machineId: "mach-uuid-1",
      displayName: "Test Laptop",
      publicKey: "pub",
      attachPublicKey: "attach-pub",
      relayOrigin: origin,
      platform: "macos",
      online: true,
      enrollmentEpoch: "2",
      lastSeenAt: 1700000000,
    };
    const grant = { relayOrigin: origin, pairingToken, machineAttachPublicKey: "machine-key" };
    const answerWith = (body: unknown, status = 200) => {
      globalThis.fetch = vi.fn().mockImplementation(() => Promise.resolve(new Response(JSON.stringify(body), { status })));
    };

    it("are read from machine lists, grants and session allocations", async () => {
      const home = { homeOrigin, routeEpoch };
      answerWith([{ ...machine, ...home }]);
      expect(await listMachines(origin, sessionToken)).toEqual([{ ...machine, ...home }]);
      answerWith({ ...grant, ...home });
      expect(await requestGrant(origin, sessionToken, machine, "key")).toEqual({ ...grant, ...home });
      answerWith({ sessionId: "s1", ...home });
      expect(await allocateSession(origin, sessionToken, "mach-uuid-1")).toEqual({ sessionId: "s1", ...home });
    });

    it("are absent for a machine on its canonical relay and dropped together when invalid", async () => {
      answerWith([machine, { ...machine, homeOrigin, routeEpoch: 0 }]);
      const machines = await listMachines(origin, sessionToken);
      expect(machines).toEqual([machine, machine]);
      expect(machines.some((listed) => "homeOrigin" in listed || "routeEpoch" in listed)).toBe(false);
      answerWith({ ...grant, homeOrigin: "http://node-1.relay.example.com", routeEpoch });
      expect(await requestGrant(origin, sessionToken, machine, "key")).toEqual(grant);
      answerWith({ sessionId: "s1", homeOrigin });
      expect(await allocateSession(origin, sessionToken, "mach-uuid-1")).toEqual({ sessionId: "s1" });
    });

    it.each([
      ["a path", `${homeOrigin}/tunnel`, routeEpoch],
      ["a query", `${homeOrigin}?x=1`, routeEpoch],
      ["user info", "https://user:pw@node-1.relay.example.com", routeEpoch],
      ["loopback http behind a public relay", "http://127.0.0.1:8788", routeEpoch],
      ["the canonical relay itself", `${origin}/`, routeEpoch],
      ["an epoch above 2^53 - 1", homeOrigin, 2 ** 53],
      ["a fractional epoch", homeOrigin, 1.5],
      ["a text epoch", homeOrigin, "7"],
    ])("refuse %s", (_case, badOrigin, epoch) => {
      expect(homeRelayOf({ homeOrigin: badOrigin, routeEpoch: epoch }, origin)).toBeNull();
    });

    it("accept the largest epoch, and http when both relays are loopback", () => {
      const largest = Number.MAX_SAFE_INTEGER;
      expect(homeRelayOf({ homeOrigin: `${homeOrigin}/`, routeEpoch: largest }, origin)).toEqual({ homeOrigin, routeEpoch: largest });
      const local = { homeOrigin: "http://127.0.0.1:8788", routeEpoch: 1 };
      expect(homeRelayOf(local, "http://localhost:8787")).toEqual(local);
    });

    it("come with HOME_RELAY_MOVED as error details", async () => {
      const details = { homeOrigin, routeEpoch };
      answerWith({ code: "HOME_RELAY_MOVED", message: "moved", details }, 409);
      await expect(allocateSession(origin, sessionToken, "mach-uuid-1")).rejects.toMatchObject({
        code: "HOME_RELAY_MOVED",
        status: 409,
        details,
      });
    });
  });

  it("listMachines throws typed AccountSessionError on 401 unauthorized", async () => {
    await expect(listMachines(origin, "invalid-token")).rejects.toThrowError(AccountSessionError);
    try {
      await listMachines(origin, "invalid-token");
    } catch (err) {
      expect((err as AccountSessionError).code).toBe("UNAUTHORIZED");
      expect((err as AccountSessionError).status).toBe(401);
    }
  });

  it("requestGrant sends POST to /api/account/v1/machines/{id}/grant with camelCase body", async () => {
    const machine: AccountMachineView = {
      machineRecordId: "rec-mach-1",
      machineId: "mach-uuid-1",
      displayName: "Test Laptop",
      publicKey: "pub",
      attachPublicKey: "attach-pub",
      relayOrigin: origin,
      platform: "macos",
      online: true,
      enrollmentEpoch: "2",
      lastSeenAt: 1700000000,
    };

    const grant = await requestGrant(origin, sessionToken, machine, "phone-attach-pub-key");
    expect(grant.grantId).toBe("grant-1");
    expect(grant.pairingToken).toBe(pairingToken);

    expect(fetchCalls.length).toBe(1);
    const call = fetchCalls[0];
    expect(call.url).toBe("https://relay.example.com/api/account/v1/machines/rec-mach-1/grants");
    expect(call.init?.method).toBe("POST");
    expect((call.init?.headers as Record<string, string>).Authorization).toBe(`Bearer ${sessionToken}`);

    const body = JSON.parse(call.init?.body as string);
    expect(body.machineRecordId).toBe("rec-mach-1");
    expect(body.enrollmentEpoch).toBe("2");
    expect(body.grantScope).toBe("mirror");
    expect(body.attachPublicKey).toBe("phone-attach-pub-key");
    expect(typeof body.deviceLabel).toBe("string");
    expect(typeof body.installationId).toBe("string");

    expect(call.url).not.toContain(sessionToken);
    expect(call.url).not.toContain(pairingToken);
  });

  it("requestGrant throws typed MACHINE_NOT_FOUND when machine returns 404", async () => {
    const missingMachine: AccountMachineView = {
      machineRecordId: "rec-mach-missing",
      machineId: "mach-missing",
      displayName: "Missing",
      publicKey: "pub",
      attachPublicKey: "attach",
      relayOrigin: origin,
      platform: "linux",
      online: false,
      enrollmentEpoch: "1",
      lastSeenAt: 0,
    };

    try {
      await requestGrant(origin, sessionToken, missingMachine, "key");
      expect.unreachable("should have thrown");
    } catch (err) {
      expect(err instanceof AccountSessionError).toBe(true);
      expect((err as AccountSessionError).code).toBe("MACHINE_NOT_FOUND");
      expect((err as AccountSessionError).status).toBe(404);
    }
  });

  it("requestGrant and allocateSession read a plain-text 'unknown host' refusal as HOST_UNKNOWN", async () => {
    const staleMachine: AccountMachineView = {
      machineRecordId: "rec-stale",
      machineId: "Indoui-MacBookPro-3.local",
      displayName: "Indoui-MacBookPro-3.local",
      publicKey: "pub",
      attachPublicKey: "attach",
      relayOrigin: origin,
      platform: "macos",
      online: true,
      enrollmentEpoch: "1",
      lastSeenAt: 0,
    };
    globalThis.fetch = vi.fn().mockImplementation(() => Promise.resolve(new Response("unknown host", { status: 400 })));

    await expect(requestGrant(origin, sessionToken, staleMachine, "key")).rejects.toMatchObject({ code: "HOST_UNKNOWN", status: 400 });
    await expect(allocateSession(origin, sessionToken, staleMachine.machineId)).rejects.toMatchObject({ code: "HOST_UNKNOWN", status: 400 });
  });

  it("allocateSession sends POST to /api/v1/attach/session returning sessionId", async () => {
    const alloc = await allocateSession(origin, sessionToken, "mach-uuid-1");
    expect(alloc.sessionId).toBe("sess-alloc-123");

    expect(fetchCalls.length).toBe(1);
    const call = fetchCalls[0];
    expect(call.url).toBe("https://relay.example.com/api/v1/attach/session");
    expect(call.init?.method).toBe("POST");
    expect((call.init?.headers as Record<string, string>).Authorization).toBe(`Bearer ${sessionToken}`);
    expect(JSON.parse(call.init?.body as string)).toEqual({ machineId: "mach-uuid-1" });

    expect(call.url).not.toContain(sessionToken);
  });

  it("allocateSession throws typed MACHINE_OFFLINE when machine is offline", async () => {
    globalThis.fetch = vi.fn().mockImplementation(() => {
      return Promise.resolve(
        new Response(
          JSON.stringify({ code: "MACHINE_OFFLINE", message: "Target machine is offline" }),
          { status: 503 },
        ),
      );
    });

    try {
      await allocateSession(origin, sessionToken, "mach-offline");
      expect.unreachable("should have thrown");
    } catch (err) {
      expect(err instanceof AccountSessionError).toBe(true);
      expect((err as AccountSessionError).code).toBe("MACHINE_OFFLINE");
      expect((err as AccountSessionError).status).toBe(503);
    }
  });

  it("allocateSession throws typed ALLOCATE_SESSION_NOT_FOUND on 404", async () => {
    globalThis.fetch = vi.fn().mockImplementation(() => {
      return Promise.resolve(new Response("Not Found", { status: 404 }));
    });

    try {
      await allocateSession(origin, sessionToken, "mach-any");
      expect.unreachable("should have thrown");
    } catch (err) {
      expect(err instanceof AccountSessionError).toBe(true);
      expect((err as AccountSessionError).code).toBe("ALLOCATE_SESSION_NOT_FOUND");
      expect((err as AccountSessionError).status).toBe(404);
    }
  });

  it("openTunnel delegates to openAccountTunnel with correct socketUrl and parameters", async () => {
    const mockTunnelTransport = {
      fetchLike: vi.fn(),
      openWebSocket: vi.fn(),
      close: vi.fn(),
    };
    const spy = vi.spyOn(attachTunnelModule, "openAccountTunnel").mockResolvedValue({
      transport: mockTunnelTransport as any,
      close: vi.fn(),
    });

    const localKeyPair = {
      publicKey: "local-pub-32-bytes",
      privateKey: "local-priv-32-bytes",
    };

    const res = await openTunnel({
      relayOrigin: origin,
      machineId: "mach-uuid-1",
      enrollmentEpoch: "2",
      machineAttachPublicKey: "machine-attach-pub-key-1",
      localKeyPair,
      sessionId: "sess-alloc-123",
    });

    expect(spy).toHaveBeenCalledTimes(1);
    const callArgs = spy.mock.calls[0][0];
    expect(callArgs.socketUrl).toBe("wss://relay.example.com/tunnel/opaque/sess-alloc-123");
    expect(callArgs.socketUrl).not.toContain("?");
    expect(callArgs.socketUrl).not.toContain("sessionId=");
    expect(callArgs.socketUrl).not.toContain("attachKey=");
    expect(callArgs.machineId).toBe("mach-uuid-1");
    expect(callArgs.enrollmentEpoch).toBe("2");
    expect(callArgs.machineAttachPublicKey).toBe("machine-attach-pub-key-1");
    expect(callArgs.sessionId).toBe("sess-alloc-123");
    expect(res.transport).toBe(mockTunnelTransport);
  });

  it("openTunnel does not put terminal admission flags on the opaque relay URL", async () => {
    const spy = vi.spyOn(attachTunnelModule, "openAccountTunnel").mockResolvedValue({
      transport: { fetchLike: vi.fn(), openWebSocket: vi.fn(), close: vi.fn() } as any,
      close: vi.fn(),
    });
    const base = {
      relayOrigin: origin,
      machineId: "mach-uuid-1",
      enrollmentEpoch: "2",
      machineAttachPublicKey: "machine-attach-pub-key-1",
      localKeyPair: { publicKey: "local-pub-32-bytes", privateKey: "local-priv-32-bytes" },
      sessionId: "sess-alloc-123",
    };

    await openTunnel({ ...base });
    expect(spy.mock.calls[0][0].socketUrl).toBe(
      "wss://relay.example.com/tunnel/opaque/sess-alloc-123",
    );
  });

  it("redeemInTunnel sends POST /api/v1/pair/exchange inside tunnel and receives device token", async () => {
    const mockTransport = {
      fetchLike: vi.fn().mockImplementation((path: string, init?: any) => {
        expect(path).toBe("/api/v1/pair/exchange");
        expect(init.method).toBe("POST");
        const body = JSON.parse(init.body);
        expect(body.code).toBe(pairingToken);
        expect(body.deviceName).toBe("My Phone");
        expect(body.installationId).toBe("install-uuid-9");

        const responsePayload = {
          token: "device-bearer-token-live-456",
          device: {
            id: "dev-1",
            name: "My Phone",
            accessScope: "mirror",
            permission: "control",
          },
          machineId: "mach-uuid-1",
          displayName: "Test Laptop",
        };
        const bytes = new TextEncoder().encode(JSON.stringify(responsePayload));
        return Promise.resolve({
          status: 200,
          headers: { "content-type": "application/json" },
          body: bytes,
        });
      }),
      openWebSocket: vi.fn(),
      close: vi.fn(),
    };

    const redeemed = await redeemInTunnel(
      mockTransport as any,
      pairingToken,
      "My Phone",
      "install-uuid-9",
    );

    expect(redeemed.token).toBe("device-bearer-token-live-456");
    expect(redeemed.machineId).toBe("mach-uuid-1");
    expect(redeemed.displayName).toBe("Test Laptop");
    expect(mockTransport.fetchLike).toHaveBeenCalledTimes(1);
  });

  it("pairing token, account session token, and login handle never appear in any request URL", async () => {
    const loginRes = await requestLogin(origin, "user@example.com");
    await pollLogin(origin, loginRes.loginHandle);
    await pollLogin(origin, approvedLoginHandle);
    await consumeLogin(origin, "valid-code");
    await listMachines(origin, sessionToken);
    await requestGrant(
      origin,
      sessionToken,
      {
        machineRecordId: "rec-mach-1",
        machineId: "mach-uuid-1",
        displayName: "Test",
        publicKey: "pub",
        attachPublicKey: "attach",
        relayOrigin: origin,
        platform: "macos",
        online: true,
        enrollmentEpoch: "1",
        lastSeenAt: 0,
      },
      "attach-key",
    );
    await allocateSession(origin, sessionToken, "mach-uuid-1");

    for (const call of fetchCalls) {
      expect(call.url).not.toContain(sessionToken);
      expect(call.url).not.toContain(pairingToken);
      expect(call.url).not.toContain(loginHandle);
      expect(call.url).not.toContain(approvedLoginHandle);
      expect(call.url).not.toContain("token=");
      expect(call.url).not.toContain("ticket=");
      expect(call.url).not.toContain("handle=");
      expect(call.url).not.toContain("loginHandle=");
    }
  });

  it("resolveAccountOrigin keeps the page origin when its account health probe succeeds", async () => {
    const pageOrigin = "https://app-origin-probe.example.com";
    globalThis.fetch = vi.fn().mockImplementation((input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input.toString();
      fetchCalls.push({ url, init });
      return Promise.resolve(new Response(JSON.stringify({ status: "ok" }), { status: 200 }));
    });

    const resolved = await resolveAccountOrigin(pageOrigin);
    expect(resolved).toBe(pageOrigin);

    // Cached per origin: the second call must not probe again.
    const cached = await resolveAccountOrigin(pageOrigin);
    expect(cached).toBe(pageOrigin);

    expect(fetchCalls).toHaveLength(1);
    expect(fetchCalls[0].url).toBe("https://app-origin-probe.example.com/api/account/v1/health");
  });

  it("resolveAccountOrigin falls back to DEFAULT_ACCOUNT_ORIGIN when the health probe is 404", async () => {
    const pageOrigin = "http://127.0.0.1:43821";
    globalThis.fetch = vi.fn().mockImplementation((input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input.toString();
      fetchCalls.push({ url, init });
      return Promise.resolve(
        new Response(JSON.stringify({ code: "NOT_FOUND" }), { status: 404 }),
      );
    });

    const resolved = await resolveAccountOrigin(pageOrigin);
    expect(resolved).toBe(DEFAULT_ACCOUNT_ORIGIN);
    expect(fetchCalls).toHaveLength(1);
    expect(fetchCalls[0].url).toBe("http://127.0.0.1:43821/api/account/v1/health");
  });

  it("resolveAccountOrigin retains candidate origin when the health probe fails on the network", async () => {
    const pageOrigin = "https://app-origin-network-fail.example.com";
    globalThis.fetch = vi.fn().mockImplementation(() => Promise.reject(new Error("ECONNREFUSED")));

    await expect(resolveAccountOrigin(pageOrigin)).resolves.toBe(pageOrigin);
    expect(fetchCalls).toHaveLength(0);
  });

  it("requestLogin targets the origin resolved for the page instead of the raw page origin", async () => {
    const pageOrigin = "http://127.0.0.1:43999";
    globalThis.fetch = vi.fn().mockImplementation((input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input.toString();
      fetchCalls.push({ url, init });
      if (url.endsWith("/api/account/v1/health")) {
        return Promise.resolve(
          new Response(JSON.stringify({ code: "NOT_FOUND" }), { status: 404 }),
        );
      }
      if (url.endsWith("/api/account/v1/login/request")) {
        return Promise.resolve(
          new Response(JSON.stringify({ loginHandle }), { status: 202 }),
        );
      }
      return Promise.resolve(new Response("Not Found", { status: 404 }));
    });

    const origin = await resolveAccountOrigin(pageOrigin);
    expect(origin).toBe(DEFAULT_ACCOUNT_ORIGIN);

    await requestLogin(origin, "user@example.com");

    const loginCall = fetchCalls.find((call) => call.url.endsWith("/api/account/v1/login/request"));
    expect(loginCall).toBeDefined();
    expect(loginCall!.url.startsWith(`${origin}/`)).toBe(true);
    expect(loginCall!.url).toBe(`${DEFAULT_ACCOUNT_ORIGIN}/api/account/v1/login/request`);
  });

  it("opens an events socket and a terminal socket on the same connection and asserts BOTH stay usable", async () => {
    let sessionCount = 0;
    const allocatedSessions: string[] = [];
    const openTunnels: Array<{ sessionId: string; close: any }> = [];

    globalThis.fetch = vi.fn().mockImplementation((input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input.toString();
      fetchCalls.push({ url, init });

      if (url.endsWith("/api/v1/attach/session")) {
        sessionCount += 1;
        const sessionId = `sess-alloc-${sessionCount}`;
        allocatedSessions.push(sessionId);
        return Promise.resolve(
          new Response(JSON.stringify({ sessionId }), { status: 200 }),
        );
      }
      return Promise.resolve(new Response("OK", { status: 200 }));
    });

    vi.spyOn(attachTunnelModule, "openAccountTunnel").mockImplementation(async (params) => {
      let isUpgraded = false;
      const tunnelCloseSpy = vi.fn();
      const mockWs: any = {
        readyState: 1,
        send: vi.fn(),
        close: vi.fn(function (this: any) {
          this.readyState = 3;
          if (this.onclose) this.onclose({ code: 1000, reason: "normal", wasClean: true });
        }),
        onmessage: null,
        onclose: null,
        onerror: null,
      };

      const transport: any = {
        fetchLike: vi.fn(async (path: string) => {
          if (isUpgraded) {
            throw new Error("STREAM_UPGRADED: stream has been handed over to WebSocket");
          }
          return {
            status: 200,
            headers: { "content-type": "application/json" },
            body: new TextEncoder().encode(JSON.stringify({ ok: true, path })),
          };
        }),
        openWebSocket: vi.fn(async (pathAndQuery: string) => {
          if (isUpgraded) {
            throw new Error("STREAM_UPGRADED: stream has been handed over to WebSocket");
          }
          isUpgraded = true;
          mockWs.pathAndQuery = pathAndQuery;
          return mockWs;
        }),
      };

      openTunnels.push({ sessionId: params.sessionId, close: tunnelCloseSpy });
      return { transport, close: tunnelCloseSpy };
    });

    const machine: AccountMachineView = {
      machineRecordId: "rec-1",
      machineId: "mach-1",
      displayName: "My Laptop",
      publicKey: "pub-key-1",
      attachPublicKey: "attach-pub-key-1",
      relayOrigin: origin,
      platform: "macos",
      online: true,
      enrollmentEpoch: "1",
      lastSeenAt: 123456789,
    };

    const httpCloseSpy = vi.fn();
    let httpTransportUpgraded = false;
    const httpTransport: any = {
      fetchLike: vi.fn(async (_path: string) => {
        if (httpTransportUpgraded) {
          throw new Error("STREAM_UPGRADED: stream has been handed over to WebSocket");
        }
        return {
          status: 200,
          headers: { "content-type": "application/json" },
          body: new TextEncoder().encode(JSON.stringify({ workspaceId: "ws-1" })),
        };
      }),
      openWebSocket: vi.fn(async () => {
        httpTransportUpgraded = true;
        throw new Error("STREAM_UPGRADED: stream has been handed over to WebSocket");
      }),
    };

    const attachKey = {
      publicKey: "key-pub-1",
      privateKey: "key-priv-1",
    };

    const conn = createAccountConnection({
      relayUrl: origin,
      accountSessionToken: sessionToken,
      machine,
      deviceToken: "device-bearer-token-live",
      httpTransport,
      httpClose: httpCloseSpy,
      attachKey,
    });

    // 1. Open events socket on this connection
    const eventsWs = await conn.openWebSocket("/api/v1/events");
    expect(eventsWs).toBeDefined();
    expect(eventsWs.readyState).toBe(1);

    // 2. Open terminal socket on the SAME connection simultaneously
    const terminalWs = await conn.openWebSocket("/api/v1/terminal/term-session-1?daemonEpoch=1");
    expect(terminalWs).toBeDefined();
    expect(terminalWs.readyState).toBe(1);

    // 3. Assert BOTH stay usable simultaneously
    eventsWs.send(JSON.stringify({ type: "ping" }));
    terminalWs.send("echo hello\n");

    const eventsReceived: any[] = [];
    eventsWs.onmessage = (event) => eventsReceived.push(event.data);
    eventsWs.onmessage({ data: JSON.stringify({ type: "remote_active_selection_changed" }) });

    const terminalReceived: any[] = [];
    terminalWs.onmessage = (event) => terminalReceived.push(event.data);
    terminalWs.onmessage({ data: "hello\n" });

    expect(eventsReceived).toEqual([JSON.stringify({ type: "remote_active_selection_changed" })]);
    expect(terminalReceived).toEqual(["hello\n"]);

    // 4. Assert short HTTP requests on conn.httpTransport remain usable and NOT upgraded
    const httpRes = await conn.httpTransport.fetchLike("/api/v1/workspace/state");
    expect(httpRes.status).toBe(200);

    // 5. Assert two separate sessions and tunnels were allocated for the two sockets
    expect(allocatedSessions).toHaveLength(2);
    expect(allocatedSessions[0]).not.toBe(allocatedSessions[1]);
    expect(openTunnels).toHaveLength(2);

    // 6. Close eventsWs; assert terminalWs and httpTransport stay usable
    eventsWs.close();
    expect(openTunnels[0].close).toHaveBeenCalledTimes(1);
    expect(openTunnels[1].close).not.toHaveBeenCalled();

    terminalWs.send("still alive\n");
    const httpRes2 = await conn.httpTransport.fetchLike("/api/v1/workspace/select");
    expect(httpRes2.status).toBe(200);

    // 7. Close terminalWs; assert its tunnel closes
    terminalWs.close();
    expect(openTunnels[1].close).toHaveBeenCalledTimes(1);

    // 8. Close connection; assert httpClose is called
    conn.close();
    expect(httpCloseSpy).toHaveBeenCalledTimes(1);
  });

  it("stops and reports exact error if daemon or relay refuses second concurrent session", async () => {
    let sessionCount = 0;
    globalThis.fetch = vi.fn().mockImplementation((input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input.toString();
      if (url.endsWith("/api/v1/attach/session")) {
        sessionCount += 1;
        if (sessionCount === 1) {
          return Promise.resolve(new Response(JSON.stringify({ sessionId: "sess-events-1" }), { status: 200 }));
        }
        return Promise.resolve(
          new Response(
            JSON.stringify({
              code: "CONCURRENT_ATTACH_SESSION_LIMIT",
              message: "Maximum concurrent attach sessions reached for this machine",
            }),
            { status: 429 },
          ),
        );
      }
      return Promise.resolve(new Response("OK", { status: 200 }));
    });

    vi.spyOn(attachTunnelModule, "openAccountTunnel").mockResolvedValue({
      transport: {
        fetchLike: vi.fn(),
        openWebSocket: vi.fn(async () => ({ readyState: 1, send: vi.fn(), close: vi.fn() } as any)),
      } as any,
      close: vi.fn(),
    });

    const machine: AccountMachineView = {
      machineRecordId: "rec-1",
      machineId: "mach-1",
      displayName: "My Laptop",
      publicKey: "pub-key-1",
      attachPublicKey: "attach-pub-key-1",
      relayOrigin: origin,
      platform: "macos",
      online: true,
      enrollmentEpoch: "1",
      lastSeenAt: 123456789,
    };

    const conn = createAccountConnection({
      relayUrl: origin,
      accountSessionToken: sessionToken,
      machine,
      deviceToken: "device-bearer-token-live",
      httpTransport: { fetchLike: vi.fn(), openWebSocket: vi.fn() } as any,
      httpClose: vi.fn(),
      attachKey: { publicKey: "k1", privateKey: "k2" },
    });

    // First socket succeeds
    const eventsWs = await conn.openWebSocket("/api/v1/events");
    expect(eventsWs).toBeDefined();

    // Second socket fails with exact error from server and does NOT paper over it
    await expect(
      conn.openWebSocket("/api/v1/terminal/sess-2?daemonEpoch=1"),
    ).rejects.toThrow("Maximum concurrent attach sessions reached for this machine");

    try {
      await conn.openWebSocket("/api/v1/terminal/sess-2?daemonEpoch=1");
    } catch (err: any) {
      expect(err instanceof AccountSessionError).toBe(true);
      expect(err.code).toBe("CONCURRENT_ATTACH_SESSION_LIMIT");
      expect(err.status).toBe(429);
    }
  });

  it("openAccountWebSocket allocates a dedicated session, opens a tunnel and returns an upgraded socket", async () => {
    globalThis.fetch = vi.fn().mockImplementation((input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input.toString();
      if (url.endsWith("/api/v1/attach/session")) {
        return Promise.resolve(new Response(JSON.stringify({ sessionId: "sess-standalone-1" }), { status: 200 }));
      }
      return Promise.resolve(new Response("OK", { status: 200 }));
    });

    const tunnelCloseSpy = vi.fn();
    vi.spyOn(attachTunnelModule, "openAccountTunnel").mockResolvedValue({
      transport: {
        fetchLike: vi.fn(),
        openWebSocket: vi.fn(async () => ({ readyState: 1, send: vi.fn(), close: vi.fn() } as any)),
      } as any,
      close: tunnelCloseSpy,
    });

    const machine: AccountMachineView = {
      machineRecordId: "rec-1",
      machineId: "mach-1",
      displayName: "My Laptop",
      publicKey: "pub-key-1",
      attachPublicKey: "attach-pub-key-1",
      relayOrigin: origin,
      platform: "macos",
      online: true,
      enrollmentEpoch: "1",
      lastSeenAt: 123456789,
    };

    const ws = await openAccountWebSocket({
      relayUrl: origin,
      accountSessionToken: sessionToken,
      machine,
      deviceToken: "device-bearer-token-live",
      pathAndQuery: "/api/v1/events",
      attachKey: { publicKey: "k1", privateKey: "k2" },
    });

    expect(ws).toBeDefined();
    expect(ws.readyState).toBe(1);

    ws.close();
    expect(tunnelCloseSpy).toHaveBeenCalledTimes(1);
  });

  it("closes a socket's tunnel exactly once when the connection closes while its upgrade is pending", async () => {
    globalThis.fetch = vi.fn().mockImplementation((input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input.toString();
      if (url.endsWith("/api/v1/attach/session")) {
        return Promise.resolve(new Response(JSON.stringify({ sessionId: "sess-pending-1" }), { status: 200 }));
      }
      return Promise.resolve(new Response("OK", { status: 200 }));
    });
    const tunnelCloseSpy = vi.fn();
    let upgraded!: (ws: any) => void;
    let upgradeStarted!: () => void;
    // Resolved when the socket upgrade is in flight: the tunnel is open, the socket is not.
    const upgrading = new Promise<void>((resolve) => { upgradeStarted = resolve; });
    vi.spyOn(attachTunnelModule, "openAccountTunnel").mockImplementation(async () => {
      return {
        transport: {
          fetchLike: vi.fn(),
          openWebSocket: vi.fn(() => new Promise((resolve) => {
            upgraded = resolve;
            upgradeStarted();
          })),
        } as any,
        close: tunnelCloseSpy,
      };
    });
    const machine: AccountMachineView = {
      machineRecordId: "rec-1", machineId: "mach-1", displayName: "My Laptop", publicKey: "pub-key-1",
      attachPublicKey: "attach-pub-key-1", relayOrigin: origin, platform: "macos", online: true,
      enrollmentEpoch: "1", lastSeenAt: 123456789,
    };
    const httpClose = vi.fn();
    const conn = createAccountConnection({
      relayUrl: origin, accountSessionToken: sessionToken, machine, deviceToken: "device-bearer-token-live",
      httpTransport: { fetchLike: vi.fn(), openWebSocket: vi.fn() } as any, httpClose, attachKey: { publicKey: "k1", privateKey: "k2" },
    });

    const opening = conn.openWebSocket("/api/v1/events");
    await upgrading;
    // Suspended while the socket upgrade is still pending: its tunnel closes now, not later.
    conn.close();
    expect(httpClose).toHaveBeenCalledTimes(1);
    expect(tunnelCloseSpy).toHaveBeenCalledTimes(1);

    // openAccountWebSocket wraps the socket's close, so the spy is kept apart to see the
    // underlying socket really closed.
    const lateClose = vi.fn();
    const lateSocket = { readyState: 1, send: vi.fn(), close: lateClose, onclose: null, onmessage: null, onerror: null };
    upgraded(lateSocket);
    await expect(opening).rejects.toMatchObject({ code: "CONNECTION_CLOSED" });
    expect(lateClose).toHaveBeenCalledTimes(1);
    expect(tunnelCloseSpy).toHaveBeenCalledTimes(1);
  });

  it("opens no tunnel for a socket whose owner gave up before the session was allocated", async () => {
    globalThis.fetch = vi.fn().mockImplementation(() =>
      Promise.resolve(new Response(JSON.stringify({ sessionId: "sess-late-1" }), { status: 200 })));
    const openTunnelSpy = vi.spyOn(attachTunnelModule, "openAccountTunnel");
    let alive = true;
    const machine: AccountMachineView = {
      machineRecordId: "rec-1", machineId: "mach-1", displayName: "My Laptop", publicKey: "pub-key-1",
      attachPublicKey: "attach-pub-key-1", relayOrigin: origin, platform: "macos", online: true,
      enrollmentEpoch: "1", lastSeenAt: 123456789,
    };
    const opening = openAccountWebSocket({
      relayUrl: origin, accountSessionToken: sessionToken, machine, deviceToken: "device-bearer-token-live",
      pathAndQuery: "/api/v1/events", attachKey: { publicKey: "k1", privateKey: "k2" }, isAlive: () => alive,
    });
    alive = false;
    await expect(opening).rejects.toMatchObject({ code: "CONNECTION_CLOSED" });
    expect(openTunnelSpy).not.toHaveBeenCalled();
  });

  it("replays an early close after buffered frames when the tunnel closes before the caller attaches onclose", async () => {
    globalThis.fetch = vi.fn().mockImplementation((input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input.toString();
      if (url.endsWith("/api/v1/attach/session")) {
        return Promise.resolve(new Response(JSON.stringify({ sessionId: "sess-early-close" }), { status: 200 }));
      }
      return Promise.resolve(new Response("OK", { status: 200 }));
    });

    const attachedPayload = JSON.stringify({
      type: "attached",
      target: { machineId: "mach-1", sessionId: "sess-1", daemonEpoch: "1" },
      generation: "1",
    });
    const incoming: Uint8Array[] = [];
    let pendingRead: ((chunk: Uint8Array) => void) | null = null;
    let streamEnded = false;
    let upgraded = false;
    const stream: attachTunnelModule.TunnelByteStream = {
      async write(bytes: Uint8Array): Promise<void> {
        if (upgraded) return;
        upgraded = true;
        const reqText = new TextDecoder().decode(bytes);
        const secKey = reqText.match(/Sec-WebSocket-Key:\s*([^\r\n]+)/i)![1].trim();
        const digest = await crypto.subtle.digest(
          "SHA-1",
          new TextEncoder().encode(secKey + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"),
        );
        let binary = "";
        for (const byte of new Uint8Array(digest)) binary += String.fromCharCode(byte);
        const head = new TextEncoder().encode(
          `HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${btoa(binary)}\r\n\r\n`,
        );
        const body = new TextEncoder().encode(attachedPayload);
        const frameHeader = body.length < 126
          ? new Uint8Array([0x81, body.length])
          : new Uint8Array([0x81, 126, (body.length >> 8) & 0xff, body.length & 0xff]);
        const chunk = new Uint8Array(head.length + frameHeader.length + body.length);
        chunk.set(head, 0);
        chunk.set(frameHeader, head.length);
        chunk.set(body, head.length + frameHeader.length);
        streamEnded = true;
        if (pendingRead) {
          const resolveRead = pendingRead;
          pendingRead = null;
          resolveRead(chunk);
        } else {
          incoming.push(chunk);
        }
      },
      async read(): Promise<Uint8Array> {
        if (incoming.length > 0) return incoming.shift()!;
        if (streamEnded) return new Uint8Array(0);
        return new Promise<Uint8Array>((resolve) => {
          pendingRead = resolve;
        });
      },
      close(): void {
        streamEnded = true;
        if (pendingRead) {
          const resolveRead = pendingRead;
          pendingRead = null;
          resolveRead(new Uint8Array(0));
        }
      },
    };

    const tunnelCloseSpy = vi.fn();
    vi.spyOn(attachTunnelModule, "openAccountTunnel").mockResolvedValue({
      transport: attachTunnelModule.createTunnelTransport(stream),
      close: tunnelCloseSpy,
    });

    const machine: AccountMachineView = {
      machineRecordId: "rec-1",
      machineId: "mach-1",
      displayName: "My Laptop",
      publicKey: "pub-key-1",
      attachPublicKey: "attach-pub-key-1",
      relayOrigin: origin,
      platform: "macos",
      online: true,
      enrollmentEpoch: "1",
      lastSeenAt: 123456789,
    };

    const ws = await openAccountWebSocket({
      relayUrl: origin,
      accountSessionToken: sessionToken,
      machine,
      deviceToken: "device-bearer-token-live",
      pathAndQuery: "/api/v1/terminal/sess-1?daemonEpoch=1&render=grid",
      attachKey: { publicKey: "k1", privateKey: "k2" },
    });

    const events: string[] = [];
    const closed = new Promise<number>((resolve) => {
      ws.onclose = (event) => {
        events.push(`close:${event.code}`);
        resolve(event.code);
      };
    });
    ws.onmessage = (event) => {
      events.push(String(event.data));
    };

    expect(await closed).toBe(1006);
    expect(events).toEqual([attachedPayload, "close:1006"]);
    expect(tunnelCloseSpy).toHaveBeenCalledTimes(1);
  });

  describe("account origin configuration", () => {
    beforeEach(() => {
      clearStoredAccountOrigin();
    });

    afterEach(() => {
      clearStoredAccountOrigin();
    });

    it("defaults to DEFAULT_RELAY_ORIGIN when no origin is configured", () => {
      expect(getStoredAccountOrigin()).toBeNull();
      expect(getConfiguredAccountOrigin()).toBe(DEFAULT_RELAY_ORIGIN);
    });

    it("stores, retrieves, and clears configured account origin", () => {
      storeAccountOrigin("https://account.custom-origin.dev");
      expect(getStoredAccountOrigin()).toBe("https://account.custom-origin.dev");
      expect(getConfiguredAccountOrigin()).toBe("https://account.custom-origin.dev");

      clearStoredAccountOrigin();
      expect(getStoredAccountOrigin()).toBeNull();
      expect(getConfiguredAccountOrigin()).toBe(DEFAULT_RELAY_ORIGIN);
    });

    it("does not expose a session issued by one account origin to another", () => {
      storeAccountOrigin("https://first.account.example");
      storeAccountSessionToken("issued-by-first");
      expect(getStoredAccountSessionToken()).toBe("issued-by-first");

      storeAccountOrigin("https://second.account.example");
      expect(getStoredAccountSessionToken()).toBeNull();
      expect(getStoredAccountSessionToken("https://first.account.example")).toBe("issued-by-first");
      clearStoredAccountSessionToken();
    });

  });

  describe("plan limit and suspension contract", () => {
    const GRACE_ENDS_AT = 1700000000;
    const STOPPED_AT = 1700086400;
    const machine: AccountMachineView = {
      machineRecordId: "rec-mach-1",
      machineId: "mach-uuid-1",
      displayName: "Test Laptop",
      publicKey: "ed25519-pub-1",
      attachPublicKey: "x25519-pub-1",
      relayOrigin: origin,
      platform: "macos",
      online: true,
      enrollmentEpoch: "2",
      lastSeenAt: 1700000000,
    };

    it("preserves structured PLAN_LIMIT_REACHED details on the grant error", async () => {
      globalThis.fetch = vi.fn().mockImplementation((input: RequestInfo | URL) => {
        const url = typeof input === "string" ? input : input.toString();
        if (url.includes("/grants")) {
          return Promise.resolve(
            new Response(
              JSON.stringify({
                code: PLAN_LIMIT_REACHED,
                message: "Machine limit reached",
                details: { plan: "free", limit: 1, used: 2 },
              }),
              { status: 402 },
            ),
          );
        }
        return Promise.resolve(new Response("Not Found", { status: 404 }));
      });

      let captured: unknown;
      try {
        await requestGrant(origin, sessionToken, machine, "attach-pub-key");
      } catch (err) {
        captured = err;
      }

      expect(captured).toBeInstanceOf(AccountSessionError);
      expect((captured as AccountSessionError).code).toBe(PLAN_LIMIT_REACHED);
      expect((captured as AccountSessionError).details).toEqual({
        plan: "free",
        limit: 1,
        used: 2,
      });
      expect(planLimitStateFromError(captured)).toEqual({
        code: PLAN_LIMIT_REACHED,
        plan: "free",
        limit: 1,
        used: 2,
      });
    });

    it("preserves REMOTE_SUSPENDED details on a refused attach session", async () => {
      globalThis.fetch = vi.fn().mockImplementation((input: RequestInfo | URL) => {
        const url = typeof input === "string" ? input : input.toString();
        if (url.endsWith("/api/v1/attach/session")) {
          return Promise.resolve(
            new Response(
              JSON.stringify({
                code: REMOTE_SUSPENDED,
                message: "Remote access is suspended",
                details: {
                  plan: "pro_monthly",
                  status: "stopped",
                  graceEndsAt: 1700000000,
                  stoppedAt: 1700086400,
                },
              }),
              { status: 402 },
            ),
          );
        }
        return Promise.resolve(new Response("Not Found", { status: 404 }));
      });

      let captured: unknown;
      try {
        await allocateSession(origin, sessionToken, "mach-uuid-1");
      } catch (err) {
        captured = err;
      }

      expect(captured).toBeInstanceOf(AccountSessionError);
      expect((captured as AccountSessionError).status).toBe(402);
      expect(planLimitStateFromError(captured)).toEqual({
        code: REMOTE_SUSPENDED,
        plan: "pro_monthly",
        status: "stopped",
        graceEndsAt: 1700000000,
        stoppedAt: 1700086400,
      });
    });

    it("classifies only the exact contract codes and the exact close reason", () => {
      expect(
        planLimitStateFromError(
          new AccountSessionError("CONCURRENT_ATTACH_SESSION_LIMIT", "limit", 429),
        ),
      ).toBeNull();
      expect(
        planLimitStateFromError(new AccountSessionError("REMOTE_SUSPENDED_BY_ADMIN", "x", 402)),
      ).toBeNull();
      expect(planLimitStateFromError(new Error(`PLAN_LIMIT_REACHED: ${PLAN_LIMIT_REACHED}`))).toBeNull();
      expect(planLimitStateFromError(null)).toBeNull();

      expect(
        planLimitStateFromCloseEvent({
          code: 1012,
          reason: REMOTE_SUSPENDED_CLOSE_REASON,
          wasClean: true,
        }),
      ).toEqual({ code: REMOTE_SUSPENDED });
      expect(planLimitStateFromCloseEvent({ code: 1012, reason: "remote_suspended" })).toBeNull();
      expect(planLimitStateFromCloseEvent({ code: 1012, reason: "REMOTE_SUSPENDED " })).toBeNull();
      expect(planLimitStateFromCloseEvent({ code: 1006, reason: "" })).toBeNull();
      expect(planLimitStateFromCloseEvent(undefined)).toBeNull();
    });

    it("reuses the stored entitlement for a close-reason-only suspension", () => {
      storeAccountSessionToken(sessionToken, origin);
      storeAccountEntitlementSnapshot(origin, {
        plan: "pro_annual",
        status: "stopped",
        graceEndsAt: GRACE_ENDS_AT,
        stoppedAt: STOPPED_AT,
      });
      expect(getStoredAccountEntitlementSnapshot(origin)).toEqual({
        plan: "pro_annual",
        status: "stopped",
        graceEndsAt: GRACE_ENDS_AT,
        stoppedAt: STOPPED_AT,
      });
      expect(getStoredAccountEntitlementSnapshot("https://other.example.com")).toBeNull();

      const fromClose = planLimitStateFromCloseEvent({ reason: REMOTE_SUSPENDED_CLOSE_REASON });
      expect(planLimitStateWithEntitlement(fromClose!, getStoredAccountEntitlementSnapshot(origin))).toEqual({
        code: REMOTE_SUSPENDED,
        plan: "pro_annual",
        status: "stopped",
        graceEndsAt: GRACE_ENDS_AT,
        stoppedAt: STOPPED_AT,
      });

      expect(
        planLimitStateWithEntitlement(
          { code: REMOTE_SUSPENDED, stoppedAt: 1 },
          { stoppedAt: 2, graceEndsAt: 3 },
        ),
      ).toEqual({ code: REMOTE_SUSPENDED, stoppedAt: 1, graceEndsAt: 3 });
      expect(planLimitStateWithEntitlement({ code: PLAN_LIMIT_REACHED, limit: 1 }, null)).toEqual({
        code: PLAN_LIMIT_REACHED,
        limit: 1,
      });

      clearStoredAccountEntitlementSnapshot(origin);
      expect(getStoredAccountEntitlementSnapshot(origin)).toBeNull();
      clearStoredAccountSessionToken();
    });

    it("binds the stored snapshot to the account session", () => {
      const key = `${ACCOUNT_ENTITLEMENT_STORAGE_KEY}:${origin}`;
      storeAccountSessionToken("session-token-a", origin);
      storeAccountEntitlementSnapshot(origin, { plan: "pro_monthly", graceEndsAt: GRACE_ENDS_AT });
      expect(getStoredAccountEntitlementSnapshot(origin)).toEqual({
        plan: "pro_monthly",
        graceEndsAt: GRACE_ENDS_AT,
      });

      storeAccountSessionToken("session-token-b", origin);
      expect(getStoredAccountEntitlementSnapshot(origin)).toBeNull();
      expect(window.localStorage.getItem(key)).toBeNull();

      storeAccountSessionToken("session-token-b", origin);
      storeAccountEntitlementSnapshot(origin, { plan: "team_annual" });
      expect(getStoredAccountEntitlementSnapshot(origin)).toEqual({ plan: "team_annual" });

      storeAccountSessionToken("session-token-c", origin);
      expect(getStoredAccountEntitlementSnapshot(origin)).toBeNull();

      window.localStorage.setItem(key, JSON.stringify({ plan: "free" }));
      expect(getStoredAccountEntitlementSnapshot(origin)).toBeNull();
      expect(window.localStorage.getItem(key)).toBeNull();

      clearStoredAccountSessionToken();
      expect(getStoredAccountEntitlementSnapshot(origin)).toBeNull();
    });

    it("drops malformed counts and unrenderable timestamps from structured details", () => {
      const malformed = new AccountSessionError(REMOTE_SUSPENDED, "suspended", 402, {
        plan: "pro_monthly",
        status: "stopped",
        limit: 1.5,
        used: -3,
        graceEndsAt: 18446744073709551615,
        stoppedAt: 8640000000001,
      });
      expect(planLimitStateFromError(malformed)).toEqual({
        code: REMOTE_SUSPENDED,
        plan: "pro_monthly",
        status: "stopped",
      });
      expect(() => new Date(18446744073709551615 * 1000).toISOString()).toThrow(RangeError);

      const accepted = new AccountSessionError(REMOTE_SUSPENDED, "suspended", 402, {
        limit: 0,
        used: Number.MAX_SAFE_INTEGER,
        graceEndsAt: 8640000000000,
        stoppedAt: 0,
      });
      expect(planLimitStateFromError(accepted)).toEqual({
        code: REMOTE_SUSPENDED,
        limit: 0,
        used: Number.MAX_SAFE_INTEGER,
        graceEndsAt: 8640000000000,
        stoppedAt: 0,
      });
      expect(() => new Date(8640000000000 * 1000).toISOString()).not.toThrow();
    });

    it("sanitises stored entitlement payloads on write and on read", () => {
      const key = `${ACCOUNT_ENTITLEMENT_STORAGE_KEY}:${origin}`;
      storeAccountSessionToken(sessionToken, origin);

      storeAccountEntitlementSnapshot(origin, { plan: "free", graceEndsAt: Number.MAX_VALUE });
      expect(getStoredAccountEntitlementSnapshot(origin)).toEqual({ plan: "free" });

      storeAccountEntitlementSnapshot(origin, { plan: "free", graceEndsAt: GRACE_ENDS_AT });
      const record = JSON.parse(window.localStorage.getItem(key) as string);
      expect(record.graceEndsAt).toBe(GRACE_ENDS_AT);
      record.graceEndsAt = 8640000000001;
      record.limit = -1;
      window.localStorage.setItem(key, JSON.stringify(record));
      expect(getStoredAccountEntitlementSnapshot(origin)).toEqual({ plan: "free" });

      window.localStorage.setItem(key, "{not json");
      expect(getStoredAccountEntitlementSnapshot(origin)).toBeNull();

      clearStoredAccountEntitlementSnapshot(origin);
      expect(window.localStorage.getItem(key)).toBeNull();
      clearStoredAccountSessionToken();
    });
  });
});

describe("accountSession review hardening", () => {
  const sessionToken = "account-token-secret-7788";
  const pinKey = (machineId: string) => `ferryx.account.machine_attach_key_pin.${encodeURIComponent(machineId)}`;
  const localKeyPair = { publicKey: "local-pub", privateKey: "local-priv" };

  afterEach(() => {
    vi.useRealTimers();
    clearStoredAccountOrigin();
  });

  it("never sends the account token to an invalid stored or passed origin", async () => {
    window.localStorage.setItem("ferryx.account.origin", "http://evil.example");
    expect(getStoredAccountOrigin()).toBeNull();
    expect(getConfiguredAccountOrigin()).toBe(DEFAULT_RELAY_ORIGIN);
    expect(() => storeAccountOrigin("https://user:pw@relay.example.com")).toThrow(AccountSessionError);

    const urls: string[] = [];
    globalThis.fetch = vi.fn().mockImplementation((input: RequestInfo | URL) => {
      urls.push(String(input));
      return Promise.resolve(new Response(JSON.stringify([]), { status: 200 }));
    });
    await listMachines("http://evil.example", sessionToken);
    expect(urls).toEqual([`${DEFAULT_RELAY_ORIGIN}/api/account/v1/machines`]);
  });

  it("times out a hung account call and does not cache a timed-out origin probe", async () => {
    vi.useFakeTimers();
    let calls = 0;
    globalThis.fetch = vi.fn().mockImplementation((_input: RequestInfo | URL, init?: RequestInit) => {
      calls += 1;
      return new Promise((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")));
      });
    });

    const listing = listMachines("https://relay.example.com", sessionToken).catch((err) => err);
    await vi.advanceTimersByTimeAsync(15_000);
    const err = await listing;
    expect(err).toBeInstanceOf(AccountSessionError);
    expect((err as AccountSessionError).code).toBe("REQUEST_TIMEOUT");

    const pageOrigin = "https://probe-timeout.example.com";
    const first = resolveAccountOrigin(pageOrigin);
    await vi.advanceTimersByTimeAsync(15_000);
    await expect(first).resolves.toBe(pageOrigin);
    const second = resolveAccountOrigin(pageOrigin);
    await vi.advanceTimersByTimeAsync(15_000);
    await expect(second).resolves.toBe(pageOrigin);
    // listMachines + two separate probes: the failed probe was not cached.
    expect(calls).toBe(3);
  });

  it("rejects malformed 2xx bodies and truncates raw error bodies", async () => {
    globalThis.fetch = vi.fn().mockImplementation(() =>
      Promise.resolve(new Response(JSON.stringify({ sessionId: 42 }), { status: 200 })),
    );
    await expect(allocateSession("https://relay.example.com", sessionToken, "m-1")).rejects.toMatchObject({
      code: "INVALID_RESPONSE",
    });
    globalThis.fetch = vi.fn().mockImplementation(() => Promise.resolve(new Response("<html>", { status: 200 })));
    await expect(allocateSession("https://relay.example.com", sessionToken, "m-1")).rejects.toMatchObject({
      code: "INVALID_RESPONSE",
    });

    const transport = {
      fetchLike: vi.fn(async () => ({ status: 500, headers: {}, body: new TextEncoder().encode("x".repeat(5000)) })),
      openWebSocket: vi.fn(),
      close: vi.fn(),
    };
    const err = await redeemInTunnel(transport as any, "pairing", "device").catch((e) => e);
    expect(err).toBeInstanceOf(AccountSessionError);
    expect((err as AccountSessionError).message.length).toBeLessThanOrEqual(203);
  });

  it("pins the machine attach key on first use and refuses a change without a newer enrollment epoch", async () => {
    window.localStorage.removeItem(pinKey("pin-machine"));
    const spy = vi.spyOn(attachTunnelModule, "openAccountTunnel").mockResolvedValue({
      transport: { fetchLike: vi.fn(), openWebSocket: vi.fn(), close: vi.fn() } as any,
      close: vi.fn(),
    });
    const base = {
      relayOrigin: "https://relay.example.com",
      machineId: "pin-machine",
      localKeyPair,
      sessionId: "s-1",
    };

    await openTunnel({ ...base, enrollmentEpoch: "1", machineAttachPublicKey: "key-a" });
    await expect(
      openTunnel({ ...base, enrollmentEpoch: "1", machineAttachPublicKey: "key-evil" }),
    ).rejects.toMatchObject({ code: "MACHINE_KEY_CHANGED" });
    await openTunnel({ ...base, enrollmentEpoch: "2", machineAttachPublicKey: "key-b" });
    await expect(
      openTunnel({ ...base, enrollmentEpoch: "1", machineAttachPublicKey: "key-a" }),
    ).rejects.toMatchObject({ code: "MACHINE_KEY_CHANGED" });
    await expect(
      openTunnel({ ...base, relayOrigin: "http://evil.example", enrollmentEpoch: "2", machineAttachPublicKey: "key-b" }),
    ).rejects.toMatchObject({ code: "INVALID_RELAY_ORIGIN" });
    expect(spy).toHaveBeenCalledTimes(2);
    window.localStorage.removeItem(pinKey("pin-machine"));
  });

  it("syncs and clears car credentials inside iOS and Android Tauri shells, and clears on token logout", async () => {
    tauriCore.invoke.mockClear();
    const origUserAgent = navigator.userAgent;
    const origPlatform = navigator.platform;
    const hadInternals = "__TAURI_INTERNALS__" in window;
    const prevInternals = (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;

    const setEnv = (tauri: boolean, ua: string, platform: string) => {
      if (tauri) {
        (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {
          invoke: (cmd: string, args?: unknown) => tauriCore.invoke(cmd, args),
        };
      } else {
        delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
      }
      Object.defineProperty(navigator, "userAgent", { value: ua, configurable: true });
      Object.defineProperty(navigator, "platform", { value: platform, configurable: true });
    };

    try {
      // Outside mobile Tauri shell: no-op
      setEnv(true, "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)", "MacIntel");
      expect(isMobileTauriShell()).toBe(false);
      syncCarCredentials({ mode: "direct", baseUrl: "https://host.example.com", token: "tok-1", label: "Studio" });
      await Promise.resolve();
      await Promise.resolve();
      expect(tauriCore.invoke).not.toHaveBeenCalled();

      // Android Tauri shell: supports sync_car_credentials (account mode) and clear_car_credentials
      setEnv(true, "Mozilla/5.0 (Linux; Android 15; Pixel 9)", "Linux armv81");
      expect(isMobileTauriShell()).toBe(true);
      const accountCreds = {
        mode: "account" as const,
        accountOrigin: "https://relay.example.com",
        relayOrigin: "https://relay.example.com",
        accountSessionToken: "acct-tok",
        installationId: "inst-1",
        holderMachineId: "mach-1",
        botId: "default",
        machines: [
          {
            machineId: "mach-1",
            machineRecordId: "rec-1",
            displayName: "Studio",
            enrollmentEpoch: "2",
            attachPublicKey: "pub-1",
            relayOrigin: "https://relay.example.com",
            homeRelayOrigin: "https://home.example.com",
            online: true,
          },
        ],
      };
      syncCarCredentials(accountCreds);
      await vi.waitFor(() =>
        expect(tauriCore.invoke).toHaveBeenCalledWith("sync_car_credentials", { credentials: accountCreds }),
      );

      // iOS Tauri shell: compatibility wrappers writeCarPlayCredentials / clearCarPlayCredentials delegate cleanly
      tauriCore.invoke.mockClear();
      setEnv(true, "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)", "iPhone");
      expect(isMobileTauriShell()).toBe(true);
      writeCarPlayCredentials("https://direct.example.com", "dev-tok", "Desk");
      await vi.waitFor(() =>
        expect(tauriCore.invoke).toHaveBeenCalledWith("sync_car_credentials", {
          credentials: { mode: "direct", baseUrl: "https://direct.example.com", token: "dev-tok", label: "Desk" },
        }),
      );

      tauriCore.invoke.mockClear();
      clearCarPlayCredentials();
      await vi.waitFor(() => expect(tauriCore.invoke).toHaveBeenCalledWith("clear_car_credentials"));

      // clearStoredAccountSessionToken clears car credentials too
      tauriCore.invoke.mockClear();
      storeAccountSessionToken(sessionToken, origin);
      clearStoredAccountSessionToken();
      await vi.waitFor(() => expect(tauriCore.invoke).toHaveBeenCalledWith("clear_car_credentials"));

      tauriCore.invoke.mockClear();
      clearCarCredentials();
      await vi.waitFor(() => expect(tauriCore.invoke).toHaveBeenCalledWith("clear_car_credentials"));
    } finally {
      if (hadInternals) {
        (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = prevInternals;
      } else {
        delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
      }
      Object.defineProperty(navigator, "userAgent", { value: origUserAgent, configurable: true });
      Object.defineProperty(navigator, "platform", { value: origPlatform, configurable: true });
    }
  });
});
