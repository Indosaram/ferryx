import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import cases from "../lib/__fixtures__/homeRelay.cases.json";
import {
  accountHomeRelayRoute,
  HOME_ATTEMPT_MS,
  HOME_HOLD_MS,
  homeRelayOf,
  hostRouteKind,
  isRelayOrigin,
  nextHomeRelay,
  normalizeAccountOrigin,
  type HomeRelay,
  type HomeRelayRoute,
} from "../lib/homeRelay";
import {
  createRemoteHostStore,
  hostHomeRelayRoute,
  REMOTE_HOST_STORAGE_KEY,
  remoteHostKey,
  remoteHostStore,
  setHostHomeRelay,
  type HostEndpoint,
} from "../state/remoteHostStore";
import {
  createAccountConnection,
  listMachines,
  openAccountDirectLink,
  openAccountWebSocket,
  requestGrant,
  type AccountMachineView,
  type OpenTunnelParams,
} from "./accountSession";
import * as attachTunnelModule from "./attachTunnel";
import { TunnelError, type TunnelTransport, type TunnelWebSocket } from "./attachTunnel";
import { E2E_ALLOCATION_BACKOFF_INITIAL_MS, openRelayE2ETransport, RELAY_E2E_AWARE_HEADER, registerRelayE2E, relayE2EState, REPAIR_REQUIRED } from "./relayE2E";
import { hostTransportUrl, remoteFetch, remoteOpenSocket } from "./remoteClient";
import * as tunnelMuxModule from "./tunnelMux";
import * as webrtcCarrierModule from "./webrtcCarrier";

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

type Answer = (init?: RequestInit) => Response | Promise<Response>;

/** A relay whose packets are dropped: the request ends only when the caller gives up. */
const silent: Answer = (init) => new Promise((_, reject) => {
  init?.signal?.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")));
});

/** Relays that answer an allocation as `answers` says; everything a client sends to one is kept. */
function relays(answers: Record<string, Answer>) {
  const requests: { url: string; init?: RequestInit }[] = [];
  const fetchImpl = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    requests.push({ url: String(input), init });
    const answer = answers[new URL(String(input)).origin];
    if (!answer) throw new Error(`request to an origin outside the test: ${String(input)}`);
    return answer(init);
  });
  return {
    requests,
    fetch: fetchImpl as unknown as typeof fetch,
    origins: () => requests.map(({ url }) => new URL(url).origin),
  };
}

/** Only what the client times itself with; reading a response body still runs on the real loop. */
const fakeClock = () => vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });

function tunnels(serve: (path: string) => Promise<void> = async () => {}, open: (origin: string) => void | Promise<void> = () => {}) {
  const opened: { origin: string; sessionId: string }[] = [];
  const paths: string[] = [];
  const closers: (() => void)[] = [];
  const signals: (AbortSignal | undefined)[] = [];
  const silences: ((() => void) | undefined)[] = [];
  const closed: string[] = [];
  const openTunnel = vi.fn(async (
    { relayOrigin, sessionId, signal, onSilent }: Pick<OpenTunnelParams, "relayOrigin" | "sessionId" | "signal" | "onSilent">,
  ) => {
    opened.push({ origin: relayOrigin, sessionId });
    signals.push(signal);
    silences.push(onSilent);
    await open(relayOrigin);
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
    return { transport: transport as TunnelTransport, close: () => void closed.push(relayOrigin) };
  });
  return { opened, paths, signals, silences, closed, openTunnel, dropAll: () => closers.splice(0).forEach((close) => close()) };
}

describe("a home node is a relay", () => {
  const cleanup: (() => void)[] = [];
  const globalFetch = vi.fn<typeof fetch>(async () => json(500, {}));
  const GlobalSocket = vi.fn();
  // The page remembers a failed home per machine, so every test dials a machine of its own.
  let dialed = MACHINE;
  let machines = 0;

  beforeEach(() => {
    dialed = `machine-${++machines}`;
    vi.stubGlobal("fetch", globalFetch);
    vi.stubGlobal("WebSocket", GlobalSocket);
    globalFetch.mockClear();
    GlobalSocket.mockClear();
  });

  afterEach(() => {
    vi.useRealTimers();
    for (const close of cleanup.splice(0)) close();
    remoteHostStore.reset();
    localStorage.clear();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  function connect(route: HomeRelayRoute, relay: ReturnType<typeof relays>, tunnel: ReturnType<typeof tunnels>) {
    const connection = openRelayE2ETransport({
      relayOrigin: RELAY, route, machineId: dialed, enrollmentEpoch: "7", machineAttachPublicKey: "key",
      attachKey: { publicKey: "pub", privateKey: "priv" }, bearer: TOKEN,
      deps: { fetch: relay.fetch, openTunnel: tunnel.openTunnel },
    });
    cleanup.push(registerRelayE2E(BASE, connection), () => connection.close());
  }

  /** Dials an account machine as `connect` and `remoteOpenSocket` dial a paired host. */
  function accountDial(relay: ReturnType<typeof relays>, tunnel: ReturnType<typeof tunnels>) {
    vi.stubGlobal("fetch", relay.fetch);
    vi.spyOn(attachTunnelModule, "openAccountTunnel").mockImplementation(({ socketUrl, sessionId, signal, onSilent }) =>
      tunnel.openTunnel({ relayOrigin: new URL(socketUrl!).origin.replace(/^ws/, "http"), sessionId, signal, onSilent }));
    return () => openAccountWebSocket({
      relayUrl: RELAY, accountSessionToken: "account-session", machine: accountMachine(), deviceToken: TOKEN,
      pathAndQuery: "/api/v1/events", attachKey: { publicKey: "k1", privateKey: "k2" },
    });
  }

  /** Dials a machine of either kind with `home` as its route. */
  function dialer(kind: "paired" | "account", home: HomeRelay | null, relay: ReturnType<typeof relays>, tunnel: ReturnType<typeof tunnels>) {
    if (kind === "account") {
      accountHomeRelayRoute(RELAY, dialed).answered(home);
      return accountDial(relay, tunnel);
    }
    connect(memoryRoute(home), relay, tunnel);
    return () => remoteOpenSocket(BASE, "/api/v1/events", TOKEN);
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

  it("never names a node in the base of a request, and sends none without an encrypted transport", async () => {
    expect(hostTransportUrl(host(), NODE)).toBe(BASE);
    expect(hostTransportUrl(host(), RELAY)).toBe(BASE);

    const refused = remoteFetch(hostTransportUrl(host(), NODE), "/api/v1/sessions", { headers: { Authorization: `Bearer ${TOKEN}` } });
    await expect(refused).rejects.toMatchObject({ code: REPAIR_REQUIRED });
    expect(globalFetch).not.toHaveBeenCalled();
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
      expect(init?.body).toBe(JSON.stringify({ machineId: dialed }));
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
    ["is no relay any more", () => new Response("not found", { status: 404 })],
    ["is cut off from control", refusal(503, "ACCOUNT_UNAVAILABLE")],
    ["fails without a body", () => new Response(null, { status: 502 })],
    ["answers without a session", () => json(200, {})],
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

  it.each([[401, "UNAUTHORIZED"], [402, "PLAN_LIMIT_REACHED"], [403, "FORBIDDEN"], [429, "RATE_LIMITED"]] as const)(
    "takes a %i from the home as the answer",
    async (status, code) => {
      const relay = relays({ [NODE]: refusal(status, code), [RELAY]: () => json(200, { sessionId: "c" }) });
      connect(memoryRoute(HOME), relay, tunnels());
      await expect(remoteFetch(BASE, "/api/v1/sessions")).rejects.toMatchObject({ code, status });
      expect(relay.origins()).toEqual([NODE]);
    },
  );

  it("gives a silent home one budget, then passes it over until a canonical answer names it after the hold", async () => {
    fakeClock();
    // The canonical relay keeps naming the node: only this client cannot reach it.
    const relay = relays({ [NODE]: silent, [RELAY]: () => json(200, { sessionId: "c", ...HOME }) });
    const tunnel = tunnels();
    connect(memoryRoute(HOME), relay, tunnel);
    const dial = () => remoteOpenSocket(BASE, "/api/v1/events", TOKEN);

    const first = dial();
    await vi.advanceTimersByTimeAsync(HOME_ATTEMPT_MS - 1);
    expect(relay.origins()).toEqual([NODE]);
    await vi.advanceTimersByTimeAsync(1);
    await first;
    expect(relay.requests[0].init?.signal?.aborted).toBe(true);
    await dial();
    await vi.advanceTimersByTimeAsync(HOME_HOLD_MS - 1);
    await dial();
    expect(relay.origins()).toEqual([NODE, RELAY, RELAY, RELAY]);

    // The first answer after the hold names the node again, so the dial after it tries the node.
    await vi.advanceTimersByTimeAsync(1);
    await dial();
    const retried = dial();
    await vi.advanceTimersByTimeAsync(HOME_ATTEMPT_MS);
    await retried;
    expect(relay.origins().slice(4)).toEqual([RELAY, NODE, RELAY]);
    expect(new Set(tunnel.opened.map(({ origin }) => origin))).toEqual(new Set([RELAY]));
  });

  it("passes over a home whose open connection went silent, and watches no canonical connection", async () => {
    // The node still gives sessions, and the canonical relay still names it.
    const relay = relays({ [NODE]: () => json(200, { sessionId: "n" }), [RELAY]: () => json(200, { sessionId: "c", ...HOME }) });
    const tunnel = tunnels();
    connect(memoryRoute(HOME), relay, tunnel);
    const dial = () => remoteOpenSocket(BASE, "/api/v1/events", TOKEN);

    await dial();
    tunnel.silences[0]!();
    await dial();
    expect(tunnel.opened.map(({ origin }) => origin)).toEqual([NODE, RELAY]);
    expect(tunnel.silences[1]).toBeUndefined();
  });

  const unreachable: Answer = () => { throw new TypeError("Failed to fetch"); };

  it.each<["paired" | "account", string, Answer]>([
    ["paired", "cannot be reached", unreachable],
    ["paired", "is dead behind its proxy", () => new Response("bad gateway", { status: 502 })],
    ["account", "cannot be reached", unreachable],
  ])("lets a %s client back to its home at the next dial when the canonical relay %s", async (kind, _name, canonical) => {
    let nodeAlive = false;
    const relay = relays({
      [NODE]: (init) => nodeAlive ? json(200, { sessionId: "n" }) : unreachable(init),
      [RELAY]: canonical,
    });
    const tunnel = tunnels();
    const dial = dialer(kind, HOME, relay, tunnel);

    // Two dead relays are each asked once in a dial, however often the caller dials.
    await expect(dial()).rejects.toThrow();
    await expect(dial()).rejects.toThrow();
    expect(relay.origins()).toEqual([NODE, RELAY, NODE, RELAY]);
    nodeAlive = true;
    await dial();
    expect(relay.origins().slice(4)).toEqual([NODE]);
    expect(tunnel.opened).toEqual([{ origin: NODE, sessionId: "n" }]);
  });

  it("goes back to a home whose connection went silent once the canonical relay gave no answer in time", async () => {
    fakeClock();
    const relay = relays({ [NODE]: () => json(200, { sessionId: "n" }), [RELAY]: silent });
    const tunnel = tunnels();
    const dial = dialer("paired", HOME, relay, tunnel);
    await dial();
    tunnel.silences[0]!();

    const refused = expect(dial()).rejects.toMatchObject({ code: "RELAY_TIMEOUT" });
    await vi.advanceTimersByTimeAsync(15_000);
    await refused;
    await dial();
    expect(relay.origins()).toEqual([NODE, RELAY, NODE]);
  });

  it("keeps passing a home over while the canonical relay answers, and takes that answer", async () => {
    fakeClock();
    const relay = relays({ [NODE]: refusal(503, "ACCOUNT_UNAVAILABLE"), [RELAY]: refusal(503, "MACHINE_OFFLINE") });
    const dial = dialer("paired", HOME, relay, tunnels());
    await expect(dial()).rejects.toMatchObject({ code: "MACHINE_OFFLINE" });
    // The transport repeats this answer for a while without asking.
    await vi.advanceTimersByTimeAsync(E2E_ALLOCATION_BACKOFF_INITIAL_MS);
    await expect(dial()).rejects.toMatchObject({ code: "MACHINE_OFFLINE" });
    expect(relay.origins()).toEqual([NODE, RELAY, RELAY]);
  });

  it.each(["paired", "account"] as const)("tells a %s client that its account cannot be checked when only the node says so", async (kind) => {
    const relay = relays({ [NODE]: refusal(503, "ACCOUNT_UNAVAILABLE"), [RELAY]: unreachable });
    const dial = dialer(kind, HOME, relay, tunnels());
    for (let attempt = 0; attempt < 2; attempt += 1) {
      await expect(dial()).rejects.toMatchObject({ code: "ACCOUNT_UNAVAILABLE", status: 503 });
    }
  });

  it.each(["paired", "account"] as const)("closes a home tunnel that opens for a %s client after its time", async (kind) => {
    fakeClock();
    const relay = relays({ [NODE]: () => json(200, { sessionId: "n" }), [RELAY]: () => json(200, { sessionId: "c" }) });
    let shaking = () => {};
    const handshake = new Promise<void>((resolve) => { shaking = resolve; });
    let finish = () => {};
    const tunnel = tunnels(undefined, (origin) => {
      if (origin !== NODE) return;
      shaking();
      return new Promise<void>((resolve) => { finish = resolve; });
    });
    const opened = dialer(kind, HOME, relay, tunnel)();
    await handshake;
    await vi.advanceTimersByTimeAsync(HOME_ATTEMPT_MS);
    await opened;
    expect(tunnel.closed).toEqual([]);

    finish();
    await vi.advanceTimersByTimeAsync(0);
    expect(tunnel.closed).toEqual([NODE]);
    expect(tunnel.opened.map(({ origin }) => origin)).toEqual([NODE, RELAY]);
  });

  it.each(["paired", "account"] as const)("watches no connection of a %s client whose machine has one relay", async (kind) => {
    const relay = relays({ [RELAY]: () => json(200, { sessionId: "c" }) });
    const tunnel = tunnels();
    await dialer(kind, null, relay, tunnel)();
    if (kind === "paired") await remoteFetch(BASE, "/api/v1/sessions");
    expect(new Set(tunnel.opened.map(({ origin }) => origin))).toEqual(new Set([RELAY]));
    expect(new Set(tunnel.silences)).toEqual(new Set([undefined]));
  });

  it("watches no connection of the direct path", async () => {
    vi.spyOn(webrtcCarrierModule, "negotiateWebRtcCarrier").mockResolvedValue(
      { sessionId: "direct", carrier: {}, closed: new Promise(() => {}), close: vi.fn() } as never,
    );
    vi.spyOn(tunnelMuxModule, "openTunnelMux").mockResolvedValue(
      { openChannel: () => ({}), closed: new Promise(() => {}), close: vi.fn(), isClosed: false } as never,
    );
    const openTunnel = vi.spyOn(attachTunnelModule, "openAccountTunnel").mockResolvedValue({ stream: {} } as never);
    const createTransport = vi.spyOn(attachTunnelModule, "createTunnelTransport").mockReturnValue(
      { openWebSocket: async () => fakeSocket() } as never,
    );
    const link = await openAccountDirectLink({
      relay: { fetchLike: vi.fn() }, deviceToken: TOKEN, machine: accountMachine(),
      attachKey: { publicKey: "k1", privateKey: "k2" }, stunServers: [],
    });
    await link.openWebSocket("/api/v1/events");

    expect(openTunnel.mock.calls.map(([params]) => params.onSilent)).toEqual([undefined]);
    // One for requests and one for the socket.
    expect(createTransport.mock.calls.map(([, onSilent]) => onSilent)).toEqual([undefined, undefined]);
  });

  it("tries a passed over home at once when its route changes", async () => {
    const moved = { ...HOME, routeEpoch: 8 };
    let nodeAlive = false;
    const relay = relays({
      [NODE]: () => {
        if (!nodeAlive) throw new TypeError("Failed to fetch");
        return json(200, { sessionId: "n" });
      },
      [RELAY]: () => json(200, { sessionId: "c", ...moved }),
    });
    connect(memoryRoute(HOME), relay, tunnels());
    await remoteOpenSocket(BASE, "/api/v1/events", TOKEN);
    nodeAlive = true;
    await remoteOpenSocket(BASE, "/api/v1/events", TOKEN);
    expect(relay.origins()).toEqual([NODE, RELAY, NODE]);
  });

  it("counts the handshake into the budget of the allocation", async () => {
    fakeClock();
    const relay = relays({
      [NODE]: () => new Promise((resolve) => {
        setTimeout(() => resolve(json(200, { sessionId: "n" })), HOME_ATTEMPT_MS - 1_000);
      }),
      [RELAY]: () => json(200, { sessionId: "c" }),
    });
    let shaking = () => {};
    const handshake = new Promise<void>((resolve) => { shaking = resolve; });
    // The node takes the socket and then says nothing.
    const tunnel = tunnels(undefined, (origin) => {
      if (origin !== NODE) return;
      shaking();
      return new Promise<void>(() => {});
    });
    connect(memoryRoute(HOME), relay, tunnel);

    const opened = remoteOpenSocket(BASE, "/api/v1/events", TOKEN);
    await vi.advanceTimersByTimeAsync(HOME_ATTEMPT_MS - 1_000);
    await handshake;
    await vi.advanceTimersByTimeAsync(1_000);
    await opened;
    expect(relay.origins()).toEqual([NODE, RELAY]);
    expect(tunnel.signals.map((signal) => signal?.aborted)).toEqual([true, undefined]);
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

  it.each(cases)("judges a home as Rust does: $name", ({ canonical, origin, epoch, home }) => {
    expect(homeRelayOf({ homeOrigin: origin, routeEpoch: epoch }, canonical)).toEqual(home && { homeOrigin: home, routeEpoch: epoch });
    // The account client sends its bearer only to an origin this accepts, and to the default relay otherwise.
    if (home) expect(normalizeAccountOrigin(home)).toBe(home);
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

    it("keeps the newer route when an older answer arrives late", () => {
      const newer = { homeOrigin: NEXT_NODE, routeEpoch: 8 };
      remoteHostStore.upsertHost(paired);
      setHostHomeRelay(key, newer);
      setHostHomeRelay(key, HOME);
      expect(hostHomeRelayRoute(key).current()).toEqual(newer);
    });

    it("takes no home from a caller that writes the host", () => {
      const written = { ...host({ homeOrigin: NEXT_NODE, routeEpoch: 99 }), deviceToken: TOKEN };
      remoteHostStore.upsertHost(written);
      expect(hostHomeRelayRoute(key).current()).toBeNull();
      setHostHomeRelay(key, HOME);
      remoteHostStore.upsertHost(written);
      expect(hostHomeRelayRoute(key).current()).toEqual(HOME);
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

  const accountMachine = (): AccountMachineView => ({
    machineRecordId: "rec-1", machineId: dialed, displayName: "Laptop", publicKey: "pk", attachPublicKey: "apk",
    relayOrigin: RELAY, platform: "macos", online: true, enrollmentEpoch: "1", lastSeenAt: 1,
  } as AccountMachineView);

  it("takes an account machine's route from a grant, and keeps it when an older answer arrives late", async () => {
    const newer = { homeOrigin: NEXT_NODE, routeEpoch: 8 };
    const route = accountHomeRelayRoute(RELAY, dialed);
    vi.stubGlobal("fetch", async () => json(200, {
      relayOrigin: RELAY, pairingToken: "pair", machineAttachPublicKey: "apk", ...newer,
    }));
    await requestGrant(RELAY, "account-session", accountMachine(), "key");
    expect(route.current()).toEqual(newer);
    route.answered(HOME);
    expect(route.current()).toEqual(newer);
  });

  it("does not send an account request again when its tunnel is lost", async () => {
    const relay = relays({ [RELAY]: () => json(200, { sessionId: "c" }) });
    vi.stubGlobal("fetch", relay.fetch);
    let isLost = false;
    const lost = {
      get isClosed() { return isLost; }, openWebSocket: vi.fn(), close: vi.fn(),
      fetchLike: vi.fn(async () => {
        isLost = true;
        throw new TunnelError("STREAM_CLOSED", "lost while the answer was awaited");
      }),
    };
    const connection = createAccountConnection({
      relayUrl: RELAY, accountSessionToken: "account-session", machine: accountMachine(), deviceToken: TOKEN,
      httpTransport: lost, httpClose: vi.fn(), attachKey: { publicKey: "k1", privateKey: "k2" }, directPath: false,
    });
    cleanup.push(() => connection.close());
    await expect(connection.transport.fetchLike("/api/v1/sessions/s1/input", { method: "POST", body: "rm" }))
      .rejects.toMatchObject({ code: "STREAM_CLOSED" });
    expect(lost.fetchLike).toHaveBeenCalledTimes(1);
    expect(relay.requests).toEqual([]);
  });

  it("gives a silent home of an account machine the same budget", async () => {
    fakeClock();
    accountHomeRelayRoute(RELAY, dialed).answered(HOME);
    const relay = relays({ [NODE]: silent, [RELAY]: () => json(200, { sessionId: "c", ...HOME }) });
    vi.stubGlobal("fetch", relay.fetch);
    const tunnel = tunnels();
    vi.spyOn(attachTunnelModule, "openAccountTunnel").mockImplementation(({ socketUrl, sessionId }) =>
      tunnel.openTunnel({ relayOrigin: new URL(socketUrl!).origin.replace(/^ws/, "http"), sessionId }));
    const opened = openAccountWebSocket({
      relayUrl: RELAY, accountSessionToken: "account-session", machine: accountMachine(), deviceToken: TOKEN,
      pathAndQuery: "/api/v1/events", attachKey: { publicKey: "k1", privateKey: "k2" },
    });
    await vi.advanceTimersByTimeAsync(HOME_ATTEMPT_MS);
    await opened;
    expect(relay.origins()).toEqual([NODE, RELAY]);
    expect(tunnel.opened).toEqual([{ origin: RELAY, sessionId: "c" }]);
  });

  it("opens an account machine's socket on the home the machine list named, then recovers", async () => {
    const machine = accountMachine();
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
