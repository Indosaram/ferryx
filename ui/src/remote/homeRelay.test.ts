import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { hostRouteKind, isRelayOrigin, nextHomeRelay, type HomeRelay, type HomeRelayRoute } from "../lib/homeRelay";
import {
  createRemoteHostStore,
  hostHomeRelayRoute,
  REMOTE_HOST_STORAGE_KEY,
  remoteHostKey,
  remoteHostStore,
  setHostHomeRelay,
  type HostEndpoint,
} from "../state/remoteHostStore";
import { listMachines, openAccountWebSocket, type AccountMachineView, type OpenTunnelParams } from "./accountSession";
import * as attachTunnelModule from "./attachTunnel";
import { TunnelError, type TunnelTransport, type TunnelWebSocket } from "./attachTunnel";
import { openRelayE2ETransport, RELAY_E2E_AWARE_HEADER, registerRelayE2E, relayE2EState, REPAIR_REQUIRED } from "./relayE2E";
import { hostTransportUrl, remoteFetch, remoteOpenSocket } from "./remoteClient";

const RELAY = "https://relay.example.test";
const NODE = "https://node-1.relay.example.test";
const NEXT_NODE = "https://node-2.relay.example.test";
const STALE_NODE = "https://node-0.relay.example.test";
const UNKNOWN = "https://unlisted.example.net";
const LAN = "https://192.168.1.20:7777";
const MACHINE = "machine-1";
const BASE = `${RELAY}/host/${MACHINE}`;
const HOME: HomeRelay = { homeOrigin: NODE, routeEpoch: 7 };
const SECRET = "FERRYX_PLAINTEXT_SENTINEL";
const TOKEN = "device-token";

const host = (home: Partial<HomeRelay> = HOME): HostEndpoint => ({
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
  ...home,
});

const json = (status: number, body: unknown, headers: Record<string, string> = {}) =>
  new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json", ...headers } });

function fakeSocket(): TunnelWebSocket {
  return {
    send: vi.fn(), close: vi.fn(), readyState: 1, binaryType: "arraybuffer",
    onopen: null, onmessage: null, onerror: null, onclose: null,
  };
}

/** A route kept in memory, like the ones the host store and the account keep. */
function memoryRoute(saved: HomeRelay | null): HomeRelayRoute {
  let current = saved;
  return {
    current: () => current,
    answered: (home) => { current = nextHomeRelay(current, home); },
  };
}

type Answer = () => Response | Promise<Response>;

/** Relays that answer an allocation as `answers` says; everything a client sends to one is kept. */
function relays(answers: Record<string, Answer>) {
  const requests: { url: string; init?: RequestInit }[] = [];
  const fetchImpl = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    requests.push({ url: String(input), init });
    const answer = answers[new URL(String(input)).origin];
    if (!answer) throw new Error(`request to an origin outside the test: ${String(input)}`);
    return answer();
  });
  return {
    requests,
    fetch: fetchImpl as unknown as typeof fetch,
    origins: () => requests.map(({ url }) => new URL(url).origin),
  };
}

function tunnels(serve: (path: string) => Promise<void> = async () => {}, open: (origin: string) => void = () => {}) {
  const opened: { origin: string; sessionId: string }[] = [];
  const paths: string[] = [];
  const closers: (() => void)[] = [];
  const openTunnel = vi.fn(async ({ relayOrigin, sessionId }: Pick<OpenTunnelParams, "relayOrigin" | "sessionId">) => {
    opened.push({ origin: relayOrigin, sessionId });
    open(relayOrigin);
    const transport = {
      fetchLike: vi.fn(async (path: string) => {
        paths.push(path);
        await serve(path);
        return { status: 200, headers: {}, body: new TextEncoder().encode("[]") };
      }),
      openWebSocket: vi.fn(async (path: string) => {
        paths.push(path);
        return fakeSocket();
      }),
      close: vi.fn(),
      isClosed: false,
    };
    closers.push(() => { transport.isClosed = true; });
    return { transport: transport as TunnelTransport, close: vi.fn() };
  });
  return { opened, paths, openTunnel, dropAll: () => closers.splice(0).forEach((close) => close()) };
}

describe("a home node is a relay", () => {
  const cleanup: (() => void)[] = [];
  const globalFetch = vi.fn<typeof fetch>(async () => json(500, {}));
  const GlobalSocket = vi.fn();

  beforeEach(() => {
    vi.stubGlobal("fetch", globalFetch);
    vi.stubGlobal("WebSocket", GlobalSocket);
    globalFetch.mockClear();
    GlobalSocket.mockClear();
  });

  afterEach(() => {
    for (const close of cleanup.splice(0)) close();
    remoteHostStore.reset();
    localStorage.clear();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  function connect(route: HomeRelayRoute, relay: ReturnType<typeof relays>, tunnel: ReturnType<typeof tunnels>) {
    const connection = openRelayE2ETransport({
      relayOrigin: RELAY, route, machineId: MACHINE, enrollmentEpoch: "7", machineAttachPublicKey: "key",
      attachKey: { publicKey: "pub", privateKey: "priv" }, bearer: TOKEN,
      deps: { fetch: relay.fetch, openTunnel: tunnel.openTunnel },
    });
    cleanup.push(registerRelayE2E(BASE, connection), () => connection.close());
  }

  it("accepts the canonical relay and the current home, and nothing that resembles them", () => {
    expect([RELAY, NODE].map((origin) => isRelayOrigin(host(), origin))).toEqual([true, true]);
    for (const origin of [
      STALE_NODE, NEXT_NODE, UNKNOWN, LAN, NODE.replace("https:", "http:"), `${NODE}:8443`, `${NODE}.evil.test`, "null", "",
    ]) {
      expect(isRelayOrigin(host(), origin), origin).toBe(false);
    }
    // A pair that is not a home at all adds no origin.
    expect(isRelayOrigin(host({ homeOrigin: NODE }), NODE)).toBe(false);
    expect(isRelayOrigin(host({ homeOrigin: "http://node-1.relay.example.test", routeEpoch: 7 }), "http://node-1.relay.example.test")).toBe(false);
    expect(isRelayOrigin(host({}), NODE)).toBe(false);
  });

  it("encrypts to canonical and home, reaches a verified LAN route directly and refuses the rest", () => {
    expect(relayE2EState(host(), RELAY)).toBe("e2e");
    expect(relayE2EState(host(), NODE)).toBe("e2e");
    expect(relayE2EState({ ...host(), attachPublicKey: undefined }, NODE)).toBe(REPAIR_REQUIRED);
    expect(relayE2EState(host(), LAN, LAN)).toBe("direct");
    expect(hostTransportUrl(host(), LAN, LAN)).toBe(LAN);

    const refused = expect.objectContaining({ code: "RELAY_ORIGIN_REFUSED" });
    for (const [url, verified] of [
      [LAN, null], [UNKNOWN, null], [UNKNOWN, LAN], [STALE_NODE, null], ["not a url", null], ["not a url", "null"],
    ] as const) {
      expect(() => relayE2EState(host(), url, verified), url).toThrow(refused);
      expect(() => hostTransportUrl(host(), url, verified), url).toThrow(refused);
      expect(() => hostRouteKind(host(), url, verified), url).toThrow(refused);
    }
    // A host that was not paired through a relay has only its own address.
    expect(relayE2EState({ ...host({}), relayOrigin: undefined }, UNKNOWN)).toBe("direct");
  });

  it("never names a node in the base of a request that could travel in plaintext", async () => {
    expect(hostTransportUrl(host(), NODE)).toBe(BASE);
    expect(hostTransportUrl(host(), RELAY)).toBe(BASE);

    // Without a registered encrypted transport the request goes to the canonical relay only.
    await remoteFetch(hostTransportUrl(host(), NODE), "/api/v1/sessions", { headers: { Authorization: `Bearer ${TOKEN}` } });
    expect(globalFetch.mock.calls.map(([url]) => String(url))).toEqual([`${BASE}/api/v1/sessions`]);
  });

  it("sends a home node nothing but the allocation, whatever the application sends", async () => {
    const relay = relays({ [NODE]: () => json(200, { sessionId: "s" }) });
    const tunnel = tunnels();
    connect(memoryRoute(HOME), relay, tunnel);

    const response = await remoteFetch(BASE, "/api/v1/terminal/t1/input", {
      method: "POST", headers: { Authorization: `Bearer ${TOKEN}` }, body: SECRET,
    });
    expect(response.status).toBe(200);
    await remoteOpenSocket(BASE, `/api/v1/events?q=${SECRET}`, TOKEN);

    expect(tunnel.paths).toEqual(["/api/v1/terminal/t1/input", `/api/v1/events?q=${SECRET}`]);
    expect(tunnel.opened.map(({ origin }) => origin)).toEqual([NODE, NODE]);
    expect(relay.requests).toHaveLength(2);
    for (const { url, init } of relay.requests) {
      expect(url).toBe(`${NODE}/api/v1/attach/session?e2e=1`);
      expect(init?.body).toBe(JSON.stringify({ machineId: MACHINE }));
      expect(JSON.stringify([url, init])).not.toContain(SECRET);
    }
    // No plaintext request, socket or socket ticket next to the tunnel.
    expect(globalFetch).not.toHaveBeenCalled();
    expect(GlobalSocket).not.toHaveBeenCalled();
  });

  const refusal = (status: number, code: string, details: unknown = {}) => () =>
    json(status, { code, message: code, details }, { [RELAY_E2E_AWARE_HEADER]: "1" });

  it.each<[string, Answer]>([
    ["cannot be reached", () => { throw new TypeError("Failed to fetch"); }],
    ["was moved", refusal(409, "HOME_RELAY_MOVED", { homeOrigin: UNKNOWN, routeEpoch: 99 })],
    ["has no channel to the machine", refusal(503, "MACHINE_OFFLINE")],
    ["refuses the bearer", refusal(401, "UNAUTHORIZED")],
    ["is no relay any more", () => new Response("not found", { status: 404 })],
  ])("asks the canonical relay once when the home %s, and dials nothing the node named", async (_name, answer) => {
    const route = memoryRoute(HOME);
    const relay = relays({
      [NODE]: answer,
      [RELAY]: () => json(200, { sessionId: "canonical", homeOrigin: NEXT_NODE, routeEpoch: 8 }),
      [NEXT_NODE]: () => json(200, { sessionId: "next" }),
    });
    const tunnel = tunnels();
    connect(route, relay, tunnel);

    expect((await remoteFetch(BASE, "/api/v1/sessions")).status).toBe(200);
    expect(relay.origins()).toEqual([NODE, RELAY]);
    // The session belongs to the relay that was asked; the new home serves the next dial.
    expect(tunnel.opened).toEqual([{ origin: RELAY, sessionId: "canonical" }]);
    expect(route.current()).toEqual({ homeOrigin: NEXT_NODE, routeEpoch: 8 });

    await remoteOpenSocket(BASE, "/api/v1/events", TOKEN);
    expect(relay.origins()).toEqual([NODE, RELAY, NEXT_NODE]);
    expect(tunnel.opened[1]).toEqual({ origin: NEXT_NODE, sessionId: "next" });
  });

  it.each(["WEBSOCKET_ERROR", "PREMATURE_CLOSE", "HANDSHAKE_TIMEOUT"])(
    "clears the route when the home's tunnel fails with %s and the canonical answer names none",
    async (code) => {
      const route = memoryRoute(HOME);
      const relay = relays({ [NODE]: () => json(200, { sessionId: "n" }), [RELAY]: () => json(200, { sessionId: "c" }) });
      const tunnel = tunnels(undefined, (origin) => {
        if (origin === NODE) throw new TunnelError(code, "node is gone");
      });
      connect(route, relay, tunnel);

      expect((await remoteFetch(BASE, "/api/v1/sessions")).status).toBe(200);
      expect(relay.origins()).toEqual([NODE, RELAY]);
      expect(route.current()).toBeNull();
    },
  );

  it("does not ask twice when the canonical relay fails too", async () => {
    const relay = relays({ [NODE]: refusal(503, "MACHINE_OFFLINE"), [RELAY]: refusal(503, "MACHINE_OFFLINE") });
    connect(memoryRoute(HOME), relay, tunnels());
    await expect(remoteFetch(BASE, "/api/v1/sessions")).rejects.toMatchObject({ code: "MACHINE_OFFLINE" });
    expect(relay.origins()).toEqual([NODE, RELAY]);
  });

  it("never sends a mutation again after its tunnel was lost; only the next request reopens", async () => {
    const relay = relays({ [NODE]: () => json(200, { sessionId: "n" }), [RELAY]: () => json(200, { sessionId: "c" }) });
    let nodeAlive = true;
    const tunnel = tunnels(async (path) => {
      if (path !== "/api/v1/sessions/s1/input") return;
      nodeAlive = false;
      tunnel.dropAll();
      throw new TunnelError("STREAM_CLOSED", "lost while the answer was awaited");
    }, (origin) => {
      if (origin === NODE && !nodeAlive) throw new TunnelError("WEBSOCKET_ERROR", "node is gone");
    });
    connect(memoryRoute(HOME), relay, tunnel);

    await expect(remoteFetch(BASE, "/api/v1/sessions/s1/input", { method: "POST", body: "rm" })).rejects.toThrow();
    expect(relay.origins()).toEqual([NODE]);

    expect((await remoteFetch(BASE, "/api/v1/sessions")).status).toBe(200);
    expect(tunnel.paths).toEqual(["/api/v1/sessions/s1/input", "/api/v1/sessions"]);
    expect(relay.origins()).toEqual([NODE, NODE, RELAY]);
  });

  it("takes a route from the canonical relay only", async () => {
    const route = memoryRoute(HOME);
    const relay = relays({ [NODE]: () => json(200, { sessionId: "n", homeOrigin: UNKNOWN, routeEpoch: 99 }) });
    connect(route, relay, tunnels());
    await remoteFetch(BASE, "/api/v1/sessions");
    expect(route.current()).toEqual(HOME);
  });

  it("keeps the newer route, takes a higher epoch and clears without one", () => {
    const newer = { homeOrigin: NEXT_NODE, routeEpoch: 8 };
    expect(nextHomeRelay(HOME, newer)).toEqual(newer);
    expect(nextHomeRelay(newer, HOME)).toEqual(newer);
    expect(nextHomeRelay(HOME, { homeOrigin: UNKNOWN, routeEpoch: 7 })).toEqual(HOME);
    expect(nextHomeRelay(HOME, null)).toBeNull();
    expect(nextHomeRelay(null, HOME)).toEqual(HOME);
  });

  describe("in the stored host", () => {
    const paired = {
      machineId: MACHINE, displayName: "Machine", relayOrigin: RELAY, deviceToken: TOKEN, lastSeenAt: 1, directHints: [],
      attachPublicKey: "key", enrollmentEpoch: "7",
    };
    const key = remoteHostKey(RELAY, MACHINE);

    it("keeps its canonical identity and gains the route only while a home is published", () => {
      remoteHostStore.upsertHost(paired);
      const without = localStorage.getItem(REMOTE_HOST_STORAGE_KEY)!;
      expect(without).not.toMatch(/homeOrigin|routeEpoch/);

      setHostHomeRelay(key, HOME);
      const stored = JSON.parse(localStorage.getItem(REMOTE_HOST_STORAGE_KEY)!).hosts[key];
      expect(stored).toMatchObject({ ...HOME, hostId: key, relayOrigin: RELAY, address: RELAY, deviceToken: TOKEN });
      expect(createRemoteHostStore(undefined, localStorage).getState().hosts[key]).toMatchObject(HOME);

      // A token rotation or a re-pair writes the host without touching its route.
      remoteHostStore.upsertHost({ ...remoteHostStore.getState().hosts[key], deviceToken: "rotated" });
      remoteHostStore.upsertHost({ ...paired, deviceToken: TOKEN });
      expect(hostHomeRelayRoute(key).current()).toEqual(HOME);

      hostHomeRelayRoute(key).answered(null);
      expect(localStorage.getItem(REMOTE_HOST_STORAGE_KEY)).toBe(without);
    });

    it("drops a stored home that is not one", () => {
      remoteHostStore.upsertHost(paired);
      const raw = JSON.parse(localStorage.getItem(REMOTE_HOST_STORAGE_KEY)!);
      for (const bad of [
        { homeOrigin: "http://node-1.relay.example.test", routeEpoch: 7 }, { homeOrigin: NODE }, { homeOrigin: RELAY, routeEpoch: 7 },
      ]) {
        localStorage.setItem(REMOTE_HOST_STORAGE_KEY, JSON.stringify({ ...raw, hosts: { [key]: { ...raw.hosts[key], ...bad } } }));
        const restored = createRemoteHostStore(undefined, localStorage).getState().hosts[key];
        expect([restored.homeOrigin, restored.routeEpoch]).toEqual([undefined, undefined]);
      }
    });
  });

  it("opens an account machine's socket on the home the machine list named, then recovers", async () => {
    const machine = {
      machineRecordId: "rec-1", machineId: "account-machine", displayName: "Laptop", publicKey: "pk", attachPublicKey: "apk",
      relayOrigin: RELAY, platform: "macos", online: true, enrollmentEpoch: "1", lastSeenAt: 1,
    } as AccountMachineView;
    let nodeAlive = true;
    const relay = relays({
      [NODE]: () => {
        if (!nodeAlive) throw new TypeError("Failed to fetch");
        return json(200, { sessionId: "n" });
      },
      [RELAY]: () => relay.requests[relay.requests.length - 1].url.endsWith("/machines")
        ? json(200, [{ ...machine, ...HOME }])
        : json(200, { sessionId: "c" }),
    });
    vi.stubGlobal("fetch", relay.fetch);
    const tunnel = tunnels();
    vi.spyOn(attachTunnelModule, "openAccountTunnel").mockImplementation(({ socketUrl, sessionId }) =>
      tunnel.openTunnel({ relayOrigin: new URL(socketUrl!).origin.replace(/^ws/, "http"), sessionId }));
    const [listed] = await listMachines(RELAY, "account-session");
    const open = () => openAccountWebSocket({
      relayUrl: RELAY, accountSessionToken: "account-session", machine: listed, deviceToken: TOKEN,
      pathAndQuery: "/api/v1/events", attachKey: { publicKey: "k1", privateKey: "k2" },
    });

    await open();
    nodeAlive = false;
    await open();
    await open();
    expect(tunnel.opened).toEqual([
      { origin: NODE, sessionId: "n" }, { origin: RELAY, sessionId: "c" }, { origin: RELAY, sessionId: "c" },
    ]);
    // The canonical answer without a home cleared the route, so the dead node is not asked again.
    expect(relay.origins()).toEqual([RELAY, NODE, NODE, RELAY, RELAY]);
  });
});
