import { afterEach, describe, expect, it, vi } from "vitest";
import type { HostEndpoint } from "../state/remoteHostStore";
import type { OpenTunnelParams } from "./accountSession";
import type { TunnelTransport, TunnelWebSocket } from "./attachTunnel";
import {
  allocateE2ESession,
  CLIENT_BUILD_HEADER,
  directCandidateKeepsTrafficPrivate,
  E2E_UNSUPPORTED,
  isPermanentRelayE2EFailure,
  openRelayE2ETransport,
  RELAY_E2E_AWARE_HEADER,
  RelayE2EError,
  registerRelayE2E,
  remoteFetchHeld,
  remoteSocketTarget,
  REPAIR_REQUIRED,
  RelayRepairRequiredError,
  relayE2EState,
} from "./relayE2E";
import { remoteFetch, remoteOpenSocket, remoteSocketUrl, RemoteRequestTimeoutError, REMOTE_REQUEST_TIMEOUT_MS } from "./remoteClient";

const RELAY = "https://relay.example.test";
const MACHINE = "machine-1";
const BASE = `${RELAY}/host/${MACHINE}`;

function fakeSocket(): TunnelWebSocket {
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
}

function jsonResponse(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
}

describe("relay end-to-end encryption", () => {
  const unregister: Array<() => void> = [];

  afterEach(() => {
    for (const fn of unregister.splice(0)) fn();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("reaches /host/ APIs and sockets only inside the encrypted tunnel", async () => {
    const globalFetch = vi.fn(async () => jsonResponse(500, {}));
    const GlobalSocket = vi.fn();
    vi.stubGlobal("fetch", globalFetch);
    vi.stubGlobal("WebSocket", GlobalSocket);

    let sessions = 0;
    const allocate = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) =>
      jsonResponse(200, { sessionId: `sess-${++sessions}`, machineId: MACHINE, opaque: true }));
    const tunnelPaths: string[] = [];
    const openedSessions: string[] = [];
    const openTunnel = vi.fn(async (params: OpenTunnelParams) => {
      openedSessions.push(params.sessionId);
      const transport: TunnelTransport = {
        fetchLike: vi.fn(async (path: string) => {
          tunnelPaths.push(path);
          return { status: 200, headers: { "content-type": "application/json" }, body: new TextEncoder().encode("[]") };
        }),
        openWebSocket: vi.fn(async (path: string) => {
          tunnelPaths.push(path);
          return fakeSocket();
        }),
        close: vi.fn(),
        isClosed: false,
      };
      return { transport, close: vi.fn() };
    });

    const connection = openRelayE2ETransport({
      relayOrigin: RELAY,
      machineId: MACHINE,
      enrollmentEpoch: "7",
      machineAttachPublicKey: "bWFjaGluZS1wdWJsaWMta2V5LTMyLWJ5dGVzLWxvbmchIQ==",
      attachKey: { publicKey: "pub", privateKey: "priv" },
      bearer: "device-token",
      deps: { fetch: allocate as unknown as typeof fetch, openTunnel },
    });
    unregister.push(registerRelayE2E(BASE, connection), () => connection.close());

    const response = await remoteFetch(BASE, "/api/v1/sessions");
    expect(response.status).toBe(200);
    expect(await response.json()).toEqual([]);
    const socket = await remoteOpenSocket(BASE, "/api/v1/events", "device-token");
    expect(socket.readyState).toBe(1);

    expect(globalFetch).not.toHaveBeenCalled();
    expect(GlobalSocket).not.toHaveBeenCalled();
    expect(tunnelPaths).toEqual(["/api/v1/sessions", "/api/v1/events"]);
    // HTTP shares one session; the WebSocket gets its own.
    expect(openedSessions).toEqual(["sess-1", "sess-2"]);
    expect(allocate).toHaveBeenCalledTimes(2);
    for (const [input, init] of allocate.mock.calls) {
      expect(String(input)).toBe(`${RELAY}/api/v1/attach/session?e2e=1`);
      expect(String(input)).not.toContain("/host/");
      expect(init?.method).toBe("POST");
      expect((init?.headers as Record<string, string>)[CLIENT_BUILD_HEADER]).toBeTruthy();
      expect(JSON.parse(String(init?.body))).toEqual({ machineId: MACHINE });
    }
  });

  it("keeps a held long-poll on its own encrypted session so it never stalls other requests", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => jsonResponse(500, {})));
    let sessions = 0;
    const allocate = vi.fn(async () => jsonResponse(200, { sessionId: `sess-${++sessions}`, machineId: MACHINE }));
    // Each session serves its requests one at a time, like the real HTTP/1.1 tunnel stream, and
    // the held poll never answers until the test releases it.
    let releasePoll!: () => void;
    const pollAnswered = new Promise<void>((resolve) => {
      releasePoll = resolve;
    });
    const timeouts: Array<number | undefined> = [];
    const bySession = new Map<string, string[]>();
    const openTunnel = vi.fn(async (params: OpenTunnelParams) => {
      const seen: string[] = [];
      bySession.set(params.sessionId, seen);
      let queue: Promise<unknown> = Promise.resolve();
      const transport: TunnelTransport = {
        fetchLike: vi.fn((path: string, init?: { timeoutMs?: number }) => {
          seen.push(path);
          timeouts.push(init?.timeoutMs);
          const answer = queue.then(async () => {
            if (path.includes("/events")) await pollAnswered;
            return { status: 200, headers: { "content-type": "application/json" }, body: new TextEncoder().encode("{}") };
          });
          queue = answer;
          return answer;
        }),
        openWebSocket: vi.fn(async () => fakeSocket()),
        close: vi.fn(),
        isClosed: false,
      };
      return { transport, close: vi.fn() };
    });
    const connection = openRelayE2ETransport({
      relayOrigin: RELAY,
      machineId: MACHINE,
      enrollmentEpoch: "7",
      machineAttachPublicKey: "key",
      attachKey: { publicKey: "pub", privateKey: "priv" },
      bearer: "device-token",
      deps: { fetch: allocate as unknown as typeof fetch, openTunnel },
    });
    unregister.push(registerRelayE2E(BASE, connection), () => connection.close());

    const poll = remoteFetchHeld(BASE, "/api/v1/reference-chat/s1/events?after=0", {}, 40_000);
    // The send answers while the poll is still held: it never waited behind it.
    const send = await remoteFetch(BASE, "/api/v1/reference-chat/s1/submit", { method: "POST", body: "{}" });
    expect(send.status).toBe(200);
    releasePoll();
    expect((await poll).status).toBe(200);

    const paths = [...bySession.values()];
    expect(paths).toHaveLength(2);
    expect(paths).toContainEqual(["/api/v1/reference-chat/s1/events?after=0"]);
    expect(paths).toContainEqual(["/api/v1/reference-chat/s1/submit"]);
    // The held poll carries its own deadline; the ordinary request keeps the tunnel default.
    expect(timeouts).toContain(40_000);
    expect(timeouts).toContain(undefined);
  });

  it("reports REPAIR_REQUIRED for a relay host without attach info", () => {
    const host: HostEndpoint = {
      hostId: BASE,
      name: "Machine",
      address: RELAY,
      transport: "relay",
      machineId: MACHINE,
      relayOrigin: RELAY,
      online: true,
      authStatus: "paired",
    };
    expect(relayE2EState(host, RELAY)).toBe(REPAIR_REQUIRED);
    expect(relayE2EState({ ...host, attachPublicKey: "key", enrollmentEpoch: "7" }, RELAY)).toBe("e2e");
    expect(relayE2EState({ ...host, attachPublicKey: "key", enrollmentEpoch: "" }, RELAY)).toBe("e2e");
    expect(relayE2EState(host, "http://192.168.1.20:7777", "http://192.168.1.20:7777")).toBe("direct");
  });

  it("refuses a plaintext /host/ relay request client-side with RelayRepairRequiredError without calling fetch", async () => {
    const fetchSpy = vi.fn(async () => jsonResponse(426, {
      error: { code: "E2E_REQUIRED", message: "refused", retryable: false, requestId: "", details: {} },
    }));
    vi.stubGlobal("fetch", fetchSpy);
    const failure = remoteFetch(BASE, "/api/v1/sessions");
    await expect(failure).rejects.toBeInstanceOf(RelayRepairRequiredError);
    await expect(failure).rejects.toMatchObject({ code: REPAIR_REQUIRED });
    // Normalization bypasses (traversal, double-slash, uppercase, percent-encoding, protocol-relative)
    // must all fail closed without hitting fetch.
    await expect(remoteFetch(BASE, "/../../api/v1/sessions")).rejects.toBeInstanceOf(RelayRepairRequiredError);
    await expect(remoteFetch(`${RELAY}/`, "/host/m1/api/v1/sessions")).rejects.toBeInstanceOf(RelayRepairRequiredError);
    await expect(remoteFetch(RELAY, "//host/m1/api/v1/sessions")).rejects.toBeInstanceOf(RelayRepairRequiredError);
    await expect(remoteFetch(RELAY, "/HOST/m1/api/v1/sessions")).rejects.toBeInstanceOf(RelayRepairRequiredError);
    await expect(remoteFetch(RELAY, "/%68ost/m1/api/v1/sessions")).rejects.toBeInstanceOf(RelayRepairRequiredError);
    expect(fetchSpy).not.toHaveBeenCalled();
  });

  it("refuses a plaintext /host/ socket target client-side with RelayRepairRequiredError without calling fetch", async () => {
    const fetchSpy = vi.fn();
    vi.stubGlobal("fetch", fetchSpy);
    await expect(remoteSocketTarget(BASE, "/api/v1/events", "device-token")).rejects.toBeInstanceOf(RelayRepairRequiredError);
    await expect(remoteSocketTarget(BASE, "/../../api/v1/events", "device-token")).rejects.toBeInstanceOf(RelayRepairRequiredError);
    await expect(remoteSocketTarget(RELAY, "//host/m1/api/v1/events", "device-token")).rejects.toBeInstanceOf(RelayRepairRequiredError);
    expect(fetchSpy).not.toHaveBeenCalled();
  });

  it.each([
    ["404", () => new Response("not found", { status: 404 })],
    ["405", () => new Response("method not allowed", { status: 405 })],
    ["401 without a JSON code from an old relay", () => new Response("unauthorized", { status: 401 })],
    ["401 UNAUTHORIZED from an old account relay", () => jsonResponse(401, { code: "UNAUTHORIZED" })],
  ])("never falls back to plaintext when an old relay answers %s to ?e2e=1", async (_label, answer) => {
    const globalFetch = vi.fn(async () => jsonResponse(200, { ok: true }));
    vi.stubGlobal("fetch", globalFetch);
    const allocate = vi.fn(async () => answer());
    const openTunnel = vi.fn();
    const connection = openRelayE2ETransport({
      relayOrigin: RELAY,
      machineId: MACHINE,
      enrollmentEpoch: "7",
      machineAttachPublicKey: "key",
      attachKey: { publicKey: "pub", privateKey: "priv" },
      bearer: "device-token",
      deps: { fetch: allocate as unknown as typeof fetch, openTunnel },
    });
    unregister.push(registerRelayE2E(BASE, connection), () => connection.close());

    const error = await remoteFetch(BASE, "/api/v1/health").then(() => null, (err: unknown) => err);
    expect(error).toBeInstanceOf(RelayE2EError);
    expect(error).toMatchObject({ code: E2E_UNSUPPORTED });
    expect(openTunnel).not.toHaveBeenCalled();
    expect(globalFetch).not.toHaveBeenCalled();
  });

  it("does not fall back when the relay requires E2E or the machine is offline", async () => {
    const globalFetch = vi.fn(async () => jsonResponse(200, { ok: true }));
    vi.stubGlobal("fetch", globalFetch);
    for (const [status, code] of [
      [426, "E2E_REQUIRED"],
      [409, "MACHINE_OFFLINE"],
      [402, "REMOTE_SUSPENDED"],
    ] as const) {
      const allocate = vi.fn(async () => jsonResponse(status, { code }));
      const connection = openRelayE2ETransport({
        relayOrigin: RELAY,
        machineId: MACHINE,
        enrollmentEpoch: "7",
        machineAttachPublicKey: "key",
        attachKey: { publicKey: "pub", privateKey: "priv" },
        bearer: "device-token",
        deps: { fetch: allocate as unknown as typeof fetch, openTunnel: vi.fn() },
      });
      const unregisterBase = registerRelayE2E(BASE, connection);
      await expect(remoteFetch(BASE, "/api/v1/health")).rejects.toMatchObject({
        code: status === 426 ? REPAIR_REQUIRED : code,
      });
      unregisterBase();
      connection.close();
    }
    expect(globalFetch).not.toHaveBeenCalled();
  });

  function connectionWith(allocate: () => Promise<Response>) {
    return openRelayE2ETransport({
      relayOrigin: RELAY,
      machineId: MACHINE,
      enrollmentEpoch: "7",
      machineAttachPublicKey: "key",
      attachKey: { publicKey: "pub", privateKey: "priv" },
      bearer: "device-token",
      deps: { fetch: vi.fn(allocate) as unknown as typeof fetch, openTunnel: vi.fn() },
    });
  }

  it.each([400, 401, 404, 405])(
    "never downgrades a relay that marks itself e2e-aware when it answers %s",
    async (status) => {
      const globalFetch = vi.fn(async () => jsonResponse(200, { ok: true }));
      vi.stubGlobal("fetch", globalFetch);
      const connection = connectionWith(async () => new Response(JSON.stringify({ code: status === 401 ? "UNAUTHORIZED" : "BAD_REQUEST" }), {
        status,
        headers: { "content-type": "application/json", [RELAY_E2E_AWARE_HEADER]: "1" },
      }));
      unregister.push(registerRelayE2E(BASE, connection), () => connection.close());

      const error = await remoteFetch(BASE, "/api/v1/health").then(() => null, (err: unknown) => err);
      expect(error).toBeInstanceOf(RelayE2EError);
      expect(error).not.toMatchObject({ code: E2E_UNSUPPORTED });
      expect(error).toMatchObject({ status });
      if (status === 401) expect(error).toMatchObject({ code: "UNAUTHORIZED" });
      expect(globalFetch).not.toHaveBeenCalled();
    },
  );

  it.each([
    ["UNAUTHORIZED", () => new Response(JSON.stringify({ code: "UNAUTHORIZED" }), {
      status: 401,
      headers: { "content-type": "application/json", [RELAY_E2E_AWARE_HEADER]: "1" },
    })],
    [E2E_UNSUPPORTED, () => new Response("not found", { status: 404 })],
  ])("stops allocating after a permanent %s refusal instead of re-POSTing every retry", async (code, answer) => {
    // Given a transport whose relay refuses allocation for good
    const allocate = vi.fn(async () => answer());
    const connection = openRelayE2ETransport({
      relayOrigin: RELAY,
      machineId: MACHINE,
      enrollmentEpoch: "7",
      machineAttachPublicKey: "key",
      attachKey: { publicKey: "pub", privateKey: "priv" },
      bearer: "device-token",
      deps: { fetch: allocate as unknown as typeof fetch, openTunnel: vi.fn() },
    });
    unregister.push(() => connection.close());

    // When the first request and a socket retry both run
    const first = await connection.fetchLike("/api/v1/health").then(() => null, (err: unknown) => err);
    const retry = await connection.openWebSocket("/api/v1/events").then(() => null, (err: unknown) => err);

    // Then both carry the typed code a caller branches on, and the relay was asked only once
    expect(first).toMatchObject({ code });
    expect(retry).toMatchObject({ code });
    expect(isPermanentRelayE2EFailure(first)).toBe(true);
    expect(allocate).toHaveBeenCalledTimes(1);
  });

  it("treats offline and rate-limited allocation failures as retryable", () => {
    expect(isPermanentRelayE2EFailure(new RelayE2EError("MACHINE_OFFLINE", "offline", 409))).toBe(false);
    expect(isPermanentRelayE2EFailure(new RelayE2EError("RATE_LIMITED", "slow down", 429))).toBe(false);
    expect(isPermanentRelayE2EFailure(new Error("UNAUTHORIZED"))).toBe(false);
  });

  it("keeps a relay-paired host off a cleartext http direct candidate", () => {
    // A relay-paired host: only TLS or a Tailscale overlay address may carry WebView traffic
    expect(directCandidateKeepsTrafficPrivate(true, { type: "lan", url: "http://192.168.1.20:7777", priority: 2 })).toBe(false);
    expect(directCandidateKeepsTrafficPrivate(true, { type: "lan", url: "http://ferryx-mac.local:7777", priority: 2 })).toBe(false);
    // A LAN address labelled as Tailscale is still cleartext
    expect(directCandidateKeepsTrafficPrivate(true, { type: "tailscale", url: "http://192.168.1.20:7777", priority: 1 })).toBe(false);
    expect(directCandidateKeepsTrafficPrivate(true, { type: "tailscale", url: "http://100.101.2.3:7777", priority: 1 })).toBe(true);
    expect(directCandidateKeepsTrafficPrivate(true, { type: "lan", url: "https://192.168.1.20:7777", priority: 2 })).toBe(true);
    // A host paired without a relay has no encrypted relay path to keep
    expect(directCandidateKeepsTrafficPrivate(false, { type: "lan", url: "http://192.168.1.20:7777", priority: 2 })).toBe(true);
  });

  it("keeps an old relay on e2e and fails typed instead of downgrading", async () => {
    const globalFetch = vi.fn(async () => jsonResponse(200, { ok: true }));
    vi.stubGlobal("fetch", globalFetch);
    const host: HostEndpoint = {
      hostId: BASE,
      name: "Machine",
      address: RELAY,
      transport: "relay",
      machineId: MACHINE,
      relayOrigin: RELAY,
      online: true,
      authStatus: "paired",
      attachPublicKey: "key",
      enrollmentEpoch: "7",
    };
    const old = connectionWith(async () => new Response("not found", { status: 404 }));
    unregister.push(registerRelayE2E(BASE, old), () => old.close());
    expect(relayE2EState(host, RELAY)).toBe("e2e");
    await expect(remoteFetch(BASE, "/api/v1/health")).rejects.toMatchObject({ code: E2E_UNSUPPORTED, status: 404 });
    expect(relayE2EState(host, RELAY)).toBe("e2e");
    expect(globalFetch).not.toHaveBeenCalled();
  });

  it.each(["MACHINE_OFFLINE", "RATE_LIMITED"])(
    "caches a %s allocation failure with a growing backoff instead of re-POSTing every poll",
    async (code) => {
      vi.useFakeTimers();
      try {
        const status = code === "RATE_LIMITED" ? 429 : 409;
        let answer: () => Response = () => jsonResponse(status, { code });
        const allocate = vi.fn(async () => answer());
        const connection = openRelayE2ETransport({
          relayOrigin: RELAY,
          machineId: MACHINE,
          enrollmentEpoch: "7",
          machineAttachPublicKey: "key",
          attachKey: { publicKey: "pub", privateKey: "priv" },
          bearer: "device-token",
          deps: {
            fetch: allocate as unknown as typeof fetch,
            openTunnel: vi.fn(async () => ({
              transport: {
                fetchLike: vi.fn(async () => ({ status: 200, headers: {}, body: new Uint8Array(0) })),
                openWebSocket: vi.fn(),
                close: vi.fn(),
                isClosed: false,
              } as unknown as TunnelTransport,
              close: vi.fn(),
            })),
          },
        });

        // Given one failed allocation
        await expect(connection.fetchLike("/api/v1/health")).rejects.toMatchObject({ code });
        expect(allocate).toHaveBeenCalledTimes(1);

        // When polls arrive inside the 2s backoff, they get the cached rejection
        await expect(connection.fetchLike("/api/v1/health")).rejects.toMatchObject({ code });
        expect(allocate).toHaveBeenCalledTimes(1);

        // After 2s one retry is allowed; it fails again and the backoff doubles to 4s
        await vi.advanceTimersByTimeAsync(2_000);
        await expect(connection.fetchLike("/api/v1/health")).rejects.toMatchObject({ code });
        expect(allocate).toHaveBeenCalledTimes(2);
        await vi.advanceTimersByTimeAsync(2_000);
        await expect(connection.fetchLike("/api/v1/health")).rejects.toMatchObject({ code });
        expect(allocate).toHaveBeenCalledTimes(2);

        // Then a success after the backoff resets it
        await vi.advanceTimersByTimeAsync(2_000);
        answer = () => jsonResponse(200, { sessionId: "sess-ok" });
        expect((await connection.fetchLike("/api/v1/health")).status).toBe(200);
        expect(allocate).toHaveBeenCalledTimes(3);
        connection.close();
      } finally {
        vi.useRealTimers();
      }
    },
  );

  it("times out an allocation whose response body stalls", async () => {
    vi.useFakeTimers();
    try {
      // Given a relay that sends headers and then never finishes the body
      const allocate = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
        const body = new ReadableStream<Uint8Array>({
          start(controller) {
            init?.signal?.addEventListener("abort", () => controller.error(new DOMException("aborted", "AbortError")), { once: true });
          },
        });
        return new Response(body, { status: 200, headers: { "content-type": "application/json" } });
      });
      const result = expect(
        allocateE2ESession(RELAY, "device-token", MACHINE, allocate as unknown as typeof fetch),
      ).rejects.toMatchObject({ code: "RELAY_TIMEOUT" });

      // When the allocation deadline passes
      await vi.advanceTimersByTimeAsync(15_000);

      // Then the stalled body is a typed timeout
      await result;
    } finally {
      vi.useRealTimers();
    }
  });

  it("types an unreachable relay as RELAY_UNREACHABLE", async () => {
    const allocate = vi.fn(async () => {
      throw new TypeError("Failed to fetch");
    });
    await expect(
      allocateE2ESession(RELAY, "device-token", MACHINE, allocate as unknown as typeof fetch),
    ).rejects.toMatchObject({ code: "RELAY_UNREACHABLE" });
  });

  it("closes a socket whose upgrade finished after the connection was closed", async () => {
    let finishUpgrade!: (socket: TunnelWebSocket) => void;
    const socket = fakeSocket();
    const tunnelClose = vi.fn();
    let upgradeStarted!: () => void;
    const started = new Promise<void>((resolve) => (upgradeStarted = resolve));
    const openTunnel = vi.fn(async () => ({
      transport: {
        fetchLike: vi.fn(),
        openWebSocket: vi.fn(() => {
          upgradeStarted();
          return new Promise<TunnelWebSocket>((resolve) => {
            finishUpgrade = resolve;
          });
        }),
        close: vi.fn(),
        isClosed: false,
      } as unknown as TunnelTransport,
      close: tunnelClose,
    }));
    const connection = openRelayE2ETransport({
      relayOrigin: RELAY,
      machineId: MACHINE,
      enrollmentEpoch: "7",
      machineAttachPublicKey: "key",
      attachKey: { publicKey: "pub", privateKey: "priv" },
      bearer: "device-token",
      deps: {
        fetch: vi.fn(async () => jsonResponse(200, { sessionId: "sess-1" })) as unknown as typeof fetch,
        openTunnel,
      },
    });
    const pending = connection.openWebSocket("/api/v1/events");
    await started;

    // When the connection closes mid-upgrade and the upgrade then completes
    connection.close();
    finishUpgrade(socket);

    // Then the late socket and its tunnel are released and the caller is told
    await expect(pending).rejects.toMatchObject({ code: "CONNECTION_CLOSED" });
    expect(socket.close).toHaveBeenCalled();
    expect(tunnelClose).toHaveBeenCalled();
  });
});

const DIRECT_BASE = "http://192.168.1.20:7777";

describe("plain host request deadlines", () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  function hangingFetch() {
    return vi.fn((_input: RequestInfo | URL, init?: RequestInit) => new Promise<Response>((_resolve, reject) => {
      init?.signal?.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")), { once: true });
    }));
  }

  it.each([
    ["socket ticket", () => remoteSocketUrl(DIRECT_BASE, "/api/v1/events", "device-token", new AbortController().signal)],
    ["plaintext remoteFetch", () => remoteFetch(DIRECT_BASE, "/api/v1/workspace/state", { signal: new AbortController().signal })],
  ])("bounds a %s request that never answers", async (_label, start) => {
    vi.useFakeTimers();
    vi.stubGlobal("fetch", hangingFetch());
    const result = expect(start()).rejects.toBeInstanceOf(RemoteRequestTimeoutError);
    await vi.advanceTimersByTimeAsync(REMOTE_REQUEST_TIMEOUT_MS);
    await result;
  });

  it("still honours the caller's own abort before the deadline", async () => {
    vi.stubGlobal("fetch", hangingFetch());
    const controller = new AbortController();
    const pending = remoteFetch(DIRECT_BASE, "/api/v1/workspace/state", { signal: controller.signal });
    controller.abort();
    const error = await pending.then(() => null, (err: unknown) => err);
    expect(error).not.toBeInstanceOf(RemoteRequestTimeoutError);
    expect((error as Error).name).toBe("AbortError");
  });
});

describe("plain host response bodies", () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  // A direct host has answered the head; the rest of the body never arrives.
  function stalledBody(): ReadableStream<Uint8Array> {
    return new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(new TextEncoder().encode('{"entries":['));
      },
    });
  }

  it("remoteFetch aborts a stalled streamed body on caller abort", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => new Response(stalledBody(), { status: 200 })));
    const controller = new AbortController();
    const response = await remoteFetch(DIRECT_BASE, "/api/v1/fs/directories", { signal: controller.signal });
    const read = response.text().then(() => null, (err: unknown) => err);
    controller.abort();
    const error = await read;
    expect(error).not.toBeInstanceOf(RemoteRequestTimeoutError);
    expect((error as Error).name).toBe("AbortError");
  });

  it("remoteFetch bounds a stalled streamed body by the request deadline", async () => {
    vi.useFakeTimers();
    vi.stubGlobal("fetch", vi.fn(async () => new Response(stalledBody(), { status: 200 })));
    const response = await remoteFetch(DIRECT_BASE, "/api/v1/fs/directories");
    const read = expect(response.text()).rejects.toBeInstanceOf(RemoteRequestTimeoutError);
    await vi.advanceTimersByTimeAsync(REMOTE_REQUEST_TIMEOUT_MS);
    await read;
  });

  it("a fully read body releases its deadline", async () => {
    vi.useFakeTimers();
    vi.stubGlobal("fetch", vi.fn(async () => jsonResponse(200, { entries: [] })));
    const response = await remoteFetch(DIRECT_BASE, "/api/v1/fs/directories");
    await expect(response.json()).resolves.toEqual({ entries: [] });
    expect(vi.getTimerCount()).toBe(0);
  });

  it("remoteFetch keeps a slow streamed body that is still progressing", async () => {
    vi.useFakeTimers();
    let source!: ReadableStreamDefaultController<Uint8Array>;
    const body = new ReadableStream<Uint8Array>({ start: (controller) => { source = controller; } });
    vi.stubGlobal("fetch", vi.fn(async () => new Response(body, { status: 200 })));
    const response = await remoteFetch(DIRECT_BASE, "/api/v1/mail/attachment");
    const read = response.text();
    // A chunk every 5 s for 20 s: longer than the deadline in total, never idle for it.
    for (const part of ["1", "2", "3", "4"]) {
      await vi.advanceTimersByTimeAsync(5_000);
      source.enqueue(new TextEncoder().encode(part));
    }
    source.close();
    await expect(read).resolves.toBe("1234");
    expect(vi.getTimerCount()).toBe(0);
  });

  it("an unread body holds no timer and stays readable after the deadline", async () => {
    vi.useFakeTimers();
    vi.stubGlobal("fetch", vi.fn(async () => new Response("hello", { status: 200 })));
    const response = await remoteFetch(DIRECT_BASE, "/api/v1/fs/directories");
    expect(vi.getTimerCount()).toBe(0);
    await vi.advanceTimersByTimeAsync(REMOTE_REQUEST_TIMEOUT_MS * 2);
    await expect(response.text()).resolves.toBe("hello");
  });

  it("remoteFetch rejects an aborted streamed body", async () => {
    // A direct host answers 200 before the body is complete; a host lost mid-body aborts it.
    const body = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(new TextEncoder().encode('{"entries":[{"name":'));
        controller.error(new TypeError("network error"));
      },
    });
    vi.stubGlobal("fetch", vi.fn(async () => new Response(body, { status: 200, headers: { "content-type": "application/json" } })));
    const response = await remoteFetch(DIRECT_BASE, "/api/v1/fs/directories");
    expect(response.status).toBe(200);
    await expect(response.json()).rejects.toThrow("network error");
  });
});
