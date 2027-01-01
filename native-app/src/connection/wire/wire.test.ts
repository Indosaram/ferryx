import { createHash } from "node:crypto";

import { createLink } from "../link";
import { fakeAccess, fakeApp, fakeHosts, fakeNetwork, manualClock, SESSION, settle } from "../testing/fakes";
import { type Answer, fakeMachine, fakePeer, type Request } from "./testing/machine";
import type { LiveConnection, PairedComputer, RouteHint, RoutePreferences } from "../types";
import { createAccountOpener } from "./account";
import { createComputerList } from "./accountApi";
import { createEngine, networkOf } from "./index";
import { createPairedOpener } from "./paired";
import { standardErrors, type WirePorts } from "./ports";

type Reply = { status: number; body?: unknown; headers?: Record<string, string>; text?: string; stalls?: boolean } | Error;

const E2E = { "x-ferryx-relay-e2e": "1" };
let relayNumber = 0;

/** A phone, a relay with an account service, and one computer. */
function setup({ clock = manualClock(), access = fakeAccess(), webrtc = false }: { clock?: ReturnType<typeof manualClock>; access?: ReturnType<typeof fakeAccess>; webrtc?: boolean } = {}) {
  const machine = fakeMachine();
  const peer = fakePeer();
  const app = fakeApp();
  const network = fakeNetwork();
  // The package keeps what it learned about relays for the whole process, so each test has its own.
  const machineId = `m${(relayNumber += 1)}`;
  const calls: { method: string; url: string; auth?: string; body?: Record<string, unknown> }[] = [];
  let sessions = 0;
  const service: { epoch: number; key: string; reply(path: string): Reply | undefined } = { epoch: 3, key: "key-A", reply: () => undefined };
  const preferences: RoutePreferences = { transport: "auto", directPath: true };
  const hosts = fakeHosts();
  const warnings: string[] = [];

  function relay(path: string): Reply {
    if (path === "/api/account/v1/machines") return { status: 200, body: [{ machineId, machineRecordId: "r1", enrollmentEpoch: service.epoch }] };
    if (path === "/api/account/v1/machines/r1/grants") return { status: 200, body: { pairingToken: "grant", machineAttachPublicKey: service.key } };
    if (path.startsWith("/api/v1/attach/session")) return { status: 200, body: { sessionId: `relay-${(sessions += 1)}` }, headers: E2E };
    return { status: 404 };
  }
  const ports: WirePorts = {
    core: machine.core,
    clock,
    crypto: { randomBytes: (length) => new Uint8Array(length).fill(7), sha1: async (data) => new Uint8Array(createHash("sha1").update(data).digest()) },
    fetch: standardErrors(async (url, init) => {
      const { origin, pathname, search } = new URL(url);
      const body = typeof init?.body === "string" ? JSON.parse(init.body) : undefined;
      calls.push({ method: init?.method ?? "GET", url, auth: (init?.headers as Record<string, string> | undefined)?.Authorization, body });
      const reply = service.reply(`${origin === SESSION.origin ? "" : origin}${pathname}`) ?? relay(pathname + search);
      if (reply instanceof Error) throw reply;
      // As on the phone: the answer is there before its body.
      return new Response(reply.stalls ? new ReadableStream() : (reply.text ?? JSON.stringify(reply.body ?? {})), { status: reply.status, headers: reply.headers });
    }),
    app: app.port,
    access: access.port,
    hosts: hosts.port,
    computers: (session, by, fresh) => computers(session, by, fresh),
    preferences: () => preferences,
    createPeerConnection: webrtc ? (() => peer.create()) as never : undefined,
    clientBuild: "test",
    warn: (message) => warnings.push(message),
  };
  const computers = createComputerList(ports);
  let tokens = 0;
  /** The device tokens the computer takes. As the gateway does, it checks them everywhere but at two places. */
  const valid = new Set(["Bearer device-p"]);
  const OPEN = new Set(["/api/v1/health", "/api/v1/pair/exchange"]);
  /** What the computer answers unless a test says otherwise. */
  const normal = ({ path, headers }: Request): Answer => {
    if (path === "/api/v1/pair/exchange") {
      valid.add(`Bearer device-${(tokens += 1)}`);
      return { status: 200, body: { token: `device-${tokens}` } };
    }
    if (!OPEN.has(path.split("?")[0]!) && !valid.has(headers.authorization ?? "")) return { status: 401, body: { code: "UNAUTHORIZED" } };
    if (path === "/api/v1/capabilities") return { status: 200, body: { directWebRtcV1: webrtc, stunServers: ["stun:s.test"] } };
    if (path === "/api/v1/direct/webrtc/offer") return { status: 200, body: { sdp: "answer", sessionId: "fxw1|1" } };
    return { status: 200, body: { ok: true } };
  };
  machine.answer(normal);
  const account = createAccountOpener(machineId, ports);
  const computer = (change: Partial<PairedComputer> = {}): PairedComputer => ({
    hostId: "h1",
    machineId,
    deviceToken: "device-p",
    attachPublicKey: "key-A",
    enrollmentEpoch: "3",
    hints: [],
    ...change,
  });
  const paired = (change?: Partial<PairedComputer>) => createPairedOpener(computer(change), ports);
  const allocations = () => calls.filter(({ url }) => url.includes("/attach/session"));
  return { machine, peer, app, network, access, clock, machineId, calls, allocations, service, preferences, hosts, valid, warnings, ports, normal, account, paired };
}

const signal = () => new AbortController().signal;
const body = (bytes: Uint8Array) => JSON.parse(new TextDecoder().decode(bytes));
/** Advances a manual clock while `work` runs, for work that waits for its own timers. */
async function after<T>(clock: ReturnType<typeof manualClock>, ms: number, work: Promise<T>): Promise<T> {
  work.catch(() => {});
  await settle();
  clock.advance(ms);
  return work;
}

describe("an account computer over the relay", () => {
  test("is paired once, pinned after the handshake, and not paired again by a reconnect", async () => {
    const t = setup();
    const first = await t.account(signal());
    expect(t.machine.opened[0]).toMatchObject({ machineId: t.machineId, sessionId: "relay-1", enrollmentEpoch: "3", pinnedMachineAttachPublicKey: "key-A", relayOrigin: SESSION.origin });
    expect(t.machine.pins.get(t.machineId)).toEqual({ epoch: "3", key: "key-A" });
    const grant = t.calls.find(({ url }) => url.endsWith("/grants"))!;
    expect(grant.body).toEqual({ machineRecordId: "r1", enrollmentEpoch: "3", deviceLabel: "Phone", installationId: "install-1", grantScope: "machine", attachPublicKey: "phone-key" });
    // The account's allocation stays what every relay knows.
    expect(t.allocations()[0]).toMatchObject({ url: `${SESSION.origin}/api/v1/attach/session`, auth: "Bearer account-1", body: { machineId: t.machineId } });
    await first.fetch("/api/v1/thing");
    expect(t.machine.requests.at(-1)!.headers.authorization).toBe("Bearer device-1");
    first.close();
    await t.account(signal());
    expect(t.calls.filter(({ url }) => url.endsWith("/grants"))).toHaveLength(1);
    expect(t.calls.filter(({ url }) => url.endsWith("/machines"))).toHaveLength(1);
  });

  test("a changed key is refused before the computer is dialed", async () => {
    const t = setup({ access: fakeAccess() });
    t.machine.pins.set(t.machineId, { epoch: "3", key: "key-OLD" });
    await expect(t.account(signal())).rejects.toMatchObject({ code: "MACHINE_KEY_CHANGED" });
    expect(t.machine.opened).toEqual([]);
    expect(t.machine.pins.get(t.machineId)!.key).toBe("key-OLD");
  });

  test("a new key is taken with a later enrollment only", async () => {
    const t = setup();
    t.machine.pins.set(t.machineId, { epoch: "10", key: "key-OLD" });
    t.service.epoch = 9;
    await expect(t.account(signal())).rejects.toMatchObject({ code: "MACHINE_KEY_CHANGED" });
    t.service.epoch = 11;
    t.clock.advance(5_000);
    await t.account(signal());
    expect(t.machine.pins.get(t.machineId)).toEqual({ epoch: "11", key: "key-A" });
  });

  test("a key that fails the handshake is not pinned and no other path is tried", async () => {
    const t = setup({ webrtc: true });
    t.machine.refuse(() => "MACHINE_KEY_CHANGED");
    await expect(t.account(signal())).rejects.toMatchObject({ code: "MACHINE_KEY_CHANGED" });
    expect(t.machine.pins.size).toBe(0);
    expect(t.allocations()).toHaveLength(1);
    expect(t.machine.requests).toEqual([]);
  });

  test("a computer of another account is not asked for anything", async () => {
    const t = setup();
    t.service.reply = (path) => (path.endsWith("/machines") ? { status: 200, body: [] } : undefined);
    await expect(t.account(signal())).rejects.toMatchObject({ code: "MACHINE_NOT_FOUND" });
    expect(t.calls).toHaveLength(1);
  });

  test("an account that changes while its computer is opened leaves nothing behind", async () => {
    const t = setup();
    t.machine.answer((request) => {
      if (request.path === "/api/v1/pair/exchange") t.access.signIn({ ...SESSION, token: "account-2" });
      return t.normal(request);
    });
    await expect(t.account(signal())).rejects.toMatchObject({ code: "SESSION_CHANGED" });
    expect(t.machine.open()).toEqual([]);
  });

  test("the session token goes to an https account origin only", async () => {
    const t = setup({ access: fakeAccess({ session: { ...SESSION, origin: "http://relay.test" } }) });
    await expect(t.account(signal())).rejects.toMatchObject({ code: "INVALID_RELAY_ORIGIN" });
    expect(t.calls).toEqual([]);
  });

  test.each([
    ["a full plan", { status: 402, body: { code: "PLAN_LIMIT_REACHED" } }, { code: "PLAN_LIMIT_REACHED", status: 402 }],
    ["a suspended plan", { status: 403, body: { code: "REMOTE_SUSPENDED" } }, { code: "REMOTE_SUSPENDED", status: 403 }],
    ["a busy relay", { status: 429, body: { code: "RATE_LIMITED" }, headers: { "retry-after": "42" } }, { code: "RATE_LIMITED", retryAfterSeconds: 42 }],
    ["a sleeping computer", { status: 409, body: { code: "MACHINE_OFFLINE" } }, { code: "MACHINE_OFFLINE" }],
    ["an unknown computer", { status: 404, text: "unknown host" }, { code: "HOST_UNKNOWN" }],
  ])("%s keeps its reason", async (_name, reply, want) => {
    const t = setup();
    t.service.reply = (path) => (path.includes("/attach/session") ? reply : undefined);
    await expect(t.account(signal())).rejects.toMatchObject(want);
  });

  test("an expired session is told by the computer list, never by one computer's refusal", async () => {
    const t = setup();
    const refused = { status: 401, body: { code: "UNAUTHORIZED" }, headers: E2E };
    t.service.reply = (path) => (path.includes("/attach/session") ? refused : undefined);
    await expect(t.account(signal())).rejects.toMatchObject({ code: "UNAUTHENTICATED" });
    t.service.reply = (path) => (path.includes("/attach/session") || (path.endsWith("/machines") && t.allocations().length > 1) ? refused : undefined);
    await expect(t.account(signal())).rejects.toMatchObject({ code: "UNAUTHORIZED", status: 401 });
  });

  test("a computer that forgot this phone is paired again, on a tunnel of its own", async () => {
    const t = setup();
    (await t.account(signal())).close();
    t.valid.delete("Bearer device-1");
    const again = await t.account(signal());
    await again.fetch("/api/v1/thing");
    expect(t.machine.requests.at(-1)!.headers.authorization).toBe("Bearer device-2");
    expect(t.machine.open()).toHaveLength(1);
  });

  test("a relay that dropped the idle tunnel gets a new session, and no request is sent twice", async () => {
    const t = setup();
    const connection = await t.account(signal());
    t.machine.finish(/relay/);
    await settle();
    await connection.fetch("/api/v1/thing", { method: "POST", body: "{}" });
    expect(t.allocations()).toHaveLength(2);
    expect(t.machine.requests.filter(({ path }) => path === "/api/v1/thing")).toHaveLength(1);
  });

  test("a request that was under way when the tunnel broke fails once and is not repeated", async () => {
    const t = setup();
    const connection = await t.account(signal());
    t.machine.answer((request) => (request.path === "/api/v1/send" ? "hang" : t.normal(request)));
    const sending = connection.fetch("/api/v1/send", { method: "POST", body: "{}" });
    sending.catch(() => {});
    await settle();
    t.machine.cut(/relay/);
    await expect(sending).rejects.toBeDefined();
    await connection.fetch("/api/v1/other");
    expect(t.machine.requests.filter(({ path }) => path === "/api/v1/send")).toHaveLength(1);
  });

  test.each([["an endpoint it does not have", { status: 404 }], ["no answer", new TypeError("x")]])("a home relay with %s is passed over at once", async (_name, answer) => {
    const t = setup();
    t.service.reply = (path) => {
      if (path.startsWith("https://home.test")) return answer as Reply;
      if (path.endsWith("/grants")) return { status: 200, body: { pairingToken: "grant", machineAttachPublicKey: "key-A", relayOrigin: SESSION.origin, homeOrigin: "https://home.test", routeEpoch: 1 } };
      return undefined;
    };
    await t.account(signal());
    expect(t.machine.opened[0]!.relayOrigin).toBe(SESSION.origin);
  });

  test("the session token never goes to a relay that only a grant names", async () => {
    const t = setup();
    t.service.reply = (path) => (path.endsWith("/grants") ? { status: 200, body: { pairingToken: "grant", machineAttachPublicKey: "key-A", relayOrigin: "https://evil.test" } } : undefined);
    await expect(t.account(signal())).rejects.toMatchObject({ code: "INVALID_RELAY_ORIGIN" });
    expect(t.calls.every(({ url }) => new URL(url).origin === SESSION.origin)).toBe(true);
    expect(t.machine.opened).toEqual([]);
  });

  test("a pairing that is refused again and again stops asking for grants", async () => {
    const t = setup();
    t.machine.answer((request) => (request.path === "/api/v1/pair/exchange" ? { status: 400 } : t.normal(request)));
    for (const code of ["PAIR_EXCHANGE_FAILED", "PAIR_EXCHANGE_FAILED", "PAIRING_REFUSED"]) {
      await expect(t.account(signal())).rejects.toMatchObject({ code });
    }
  });

  test.each([
    ["a full plan", { status: 402 }, { status: 402 }],
    ["a suspended plan", { status: 403, body: { code: "REMOTE_SUSPENDED" } }, { code: "REMOTE_SUSPENDED" }],
  ])("%s refuses every grant with its own reason", async (_name, reply, want) => {
    const t = setup();
    t.service.reply = (path) => (path.endsWith("/grants") ? reply : undefined);
    for (let attempt = 0; attempt < 4; attempt += 1) await expect(t.account(signal())).rejects.toMatchObject(want);
  });

  test.each([
    ["/machines", 200, "REQUEST_TIMEOUT"],
    ["/grants", 403, "REQUEST_TIMEOUT"],
    ["/attach/session", 503, "RELAY_TIMEOUT"],
  ])("an answer of %s (%s) whose body never comes ends at the deadline", async (end, status, code) => {
    const t = setup();
    t.service.reply = (path) => (path.endsWith(end) ? { status, stalls: true } : undefined);
    const opening = t.account(signal());
    const ended = jest.fn();
    opening.catch(ended);
    await settle();
    expect(ended).not.toHaveBeenCalled();
    t.clock.advance(15_000);
    await settle();
    expect(ended).toHaveBeenCalledWith(expect.objectContaining({ code }));
  });

  test("a computer that is offline gets no grant and no session", async () => {
    const t = setup();
    t.service.reply = (path) => (path.endsWith("/machines") ? { status: 200, body: [{ machineId: t.machineId, machineRecordId: "r1", enrollmentEpoch: 3, online: false }] } : undefined);
    await expect(t.account(signal())).rejects.toMatchObject({ code: "MACHINE_OFFLINE" });
    expect(t.calls).toHaveLength(1);
  });

  test("connections that ask at the same time share one computer list", async () => {
    const t = setup();
    const gone = new AbortController();
    const first = t.account(gone.signal);
    first.catch(() => {});
    const second = createAccountOpener(t.machineId, t.ports)(signal());
    gone.abort();
    await expect(first).rejects.toBeDefined();
    await second;
    expect(t.calls.filter(({ url }) => url.endsWith("/machines"))).toHaveLength(1);
  });

  test("a computer with another schema version is not used", async () => {
    const t = setup();
    t.machine.answer((request) => (request.path === "/api/v1/capabilities" ? { status: 200, body: { schemaMajor: 2 } } : t.normal(request)));
    await expect(t.account(signal())).rejects.toMatchObject({ code: "SCHEMA_INCOMPATIBLE" });
    expect(t.machine.open()).toEqual([]);
  });

  test("a relay that broke and does not come back ends the connection", async () => {
    const t = setup();
    const connection = await t.account(signal());
    t.machine.refuse(() => "UNREACHABLE");
    t.machine.cut(/relay/);
    await connection.closed;
    expect(t.machine.open()).toEqual([]);
  });

  test("a relay tunnel that broke alone is replaced, and the connection stays", async () => {
    const t = setup();
    const connection = await t.account(signal());
    const ended = jest.fn();
    void connection.closed.then(ended);
    t.machine.cut(/relay/);
    await settle();
    await connection.fetch("/api/v1/thing");
    expect(ended).not.toHaveBeenCalled();
  });

  test("a home relay that does not answer is passed over for the account's own relay", async () => {
    const t = setup();
    const home = "https://home.test";
    t.service.reply = (path) => {
      // As Expo's fetch fails: not with the TypeError of the standard.
      if (path.startsWith(home)) return Object.assign(new Error("no answer"), { name: "FetchError" });
      if (path.endsWith("/grants")) return { status: 200, body: { pairingToken: "grant", machineAttachPublicKey: "key-A", relayOrigin: SESSION.origin, homeOrigin: home, routeEpoch: 1 } };
      return undefined;
    };
    await t.account(signal());
    expect(t.allocations().map(({ url }) => new URL(url).origin)).toEqual([home, SESSION.origin]);
    expect(t.machine.opened[0]!.relayOrigin).toBe(SESSION.origin);
  });
});

describe("WebRTC", () => {
  async function direct(t: ReturnType<typeof setup>): Promise<LiveConnection> {
    const connection = await t.account(signal());
    await settle();
    return connection;
  }

  test("carries requests once its own handshake proved the same pin, and the relay closes after a minute", async () => {
    const t = setup({ webrtc: true });
    const connection = await direct(t);
    expect(connection.route).toBe("webrtc");
    expect(t.machine.opened.at(-1)).toMatchObject({ sessionId: "fxw1|1", pinnedMachineAttachPublicKey: "key-A", enrollmentEpoch: "3" });
    await connection.fetch("/api/v1/thing");
    expect(t.machine.requests.at(-1)!.via).toBe("fxw1|1");
    expect(t.machine.open()).toContain("relay-1");
    // In steps, so that the computer's answers to the keepalive pings arrive between them.
    for (let second = 0; second < 60; second += 5) {
      t.clock.advance(5_000);
      await settle();
    }
    expect(t.machine.open()).toEqual(["fxw1|1"]);
  });

  test("an offer carries nothing that an old daemon refuses", async () => {
    const t = setup({ webrtc: true });
    await direct(t);
    const offer = t.machine.requests.find(({ path }) => path.endsWith("/offer"))!;
    expect(Object.keys(JSON.parse(offer.body)).sort()).toEqual(["sdp", "sessionNonce"]);
  });

  test("a key it cannot prove leaves the traffic on the relay, and it is tried again after 30 seconds", async () => {
    const t = setup({ webrtc: true });
    t.machine.refuse(({ sessionId }) => (sessionId.startsWith("fxw1") ? "MACHINE_KEY_CHANGED" : null));
    const connection = await direct(t);
    expect(connection.route).toBe("relay");
    await connection.fetch("/api/v1/thing");
    expect(t.machine.requests.at(-1)!.via).toBe("relay-1");
    t.machine.refuse(() => null);
    t.clock.advance(30_000);
    await settle();
    expect(connection.route).toBe("webrtc");
  });

  test("a drop during the upgrade never moves the traffic", async () => {
    const t = setup({ webrtc: true });
    let answerOffer!: (answer: Answer) => void;
    t.machine.answer((request) => (request.path.endsWith("/offer") ? new Promise((resolve) => void (answerOffer = resolve)) : t.normal(request)));
    const connection = await direct(t);
    const routes: string[] = [];
    connection.onRoute((route) => routes.push(route));
    t.machine.cut(/relay/);
    await settle();
    answerOffer({ status: 200, body: { sdp: "answer", sessionId: "fxw1|1" } });
    await settle();
    expect(routes).toEqual([]);
    await connection.fetch("/api/v1/thing");
    expect(t.machine.requests.at(-1)!.via).toBe("relay-2");
  });

  test("when it drops in the middle of a transfer the relay carries on, and nothing is sent twice", async () => {
    const t = setup({ webrtc: true });
    const connection = await direct(t);
    t.machine.answer((request) => (request.path === "/api/v1/send" ? "hang" : t.normal(request)));
    const sending = connection.fetch("/api/v1/send", { method: "POST", body: "{}" });
    sending.catch(() => {});
    await settle();
    t.peer.channels[0]!.end();
    await expect(sending).rejects.toBeDefined();
    await settle();
    expect(connection.route).toBe("relay");
    await connection.fetch("/api/v1/thing");
    expect(t.machine.requests.at(-1)!.via).toMatch(/^relay/);
    expect(t.machine.requests.filter(({ path }) => path === "/api/v1/send")).toHaveLength(1);
  });

  test("terminals move with the traffic; other sockets stay where they are", async () => {
    const t = setup({ webrtc: true });
    let answerOffer!: (answer: Answer) => void;
    t.machine.answer((request) => (request.path.endsWith("/offer") ? new Promise((resolve) => void (answerOffer = resolve)) : t.normal(request)));
    const connection = await direct(t);
    const ends: string[] = [];
    for (const path of ["/api/v1/terminal/s", "/api/v1/events"]) {
      const socket = await connection.openSocket(path);
      socket.onclose = ({ code }) => ends.push(`${path} ${code}`);
    }
    answerOffer({ status: 200, body: { sdp: "answer", sessionId: "fxw1|1" } });
    await settle();
    expect(connection.route).toBe("webrtc");
    expect(ends).toEqual(["/api/v1/terminal/s 1012"]);
    await connection.openSocket("/api/v1/terminal/s");
    expect(t.machine.sockets.at(-1)!.via).toBe("fxw1|1");
  });

  test("a closed connection closes a direct path that arrives late", async () => {
    const t = setup({ webrtc: true });
    let answerOffer!: (answer: Answer) => void;
    t.machine.answer((request) => (request.path.endsWith("/offer") ? new Promise((resolve) => void (answerOffer = resolve)) : t.normal(request)));
    const connection = await direct(t);
    connection.close();
    answerOffer({ status: 200, body: { sdp: "answer", sessionId: "fxw1|1" } });
    await settle();
    expect(t.machine.open()).toEqual([]);
  });
});

describe("a paired computer", () => {
  const LAN: RouteHint = { type: "lan", url: "http://192.168.0.5:7777", priority: 30 };
  const TAIL: RouteHint = { type: "tailscale", url: "http://100.100.1.2:7777", priority: 20 };
  const RELAY = { relayOrigin: SESSION.origin };

  test("uses the fastest address that proves the pinned key, whatever its priority", async () => {
    const t = setup();
    t.machine.probes(({ origin }) => (origin === LAN.url ? 30 : 5));
    const connection = await t.paired({ hints: [LAN, TAIL] })(signal());
    expect(connection.route).toBe("tailscale");
    expect(t.machine.opened[0]).toMatchObject({ sessionId: "direct", directWsUrl: "ws://100.100.1.2:7777", pinnedMachineAttachPublicKey: "key-A" });
    expect(t.hosts.of("route")).toEqual([["h1", { kind: "tailscale", url: TAIL.url, rttMs: 5, at: t.clock.now() }]]);
    expect(t.calls).toEqual([]);
  });

  test("of two equally fast addresses the local one wins", async () => {
    const t = setup();
    t.machine.probes(() => 5);
    expect((await t.paired({ hints: [TAIL, LAN] })(signal())).route).toBe("lan");
  });

  test("one paired through a relay never leaves it for an address without encryption of its own", async () => {
    const t = setup();
    t.machine.probes(() => 5);
    const connection = await t.paired({ ...RELAY, hints: [LAN] })(signal());
    expect(connection.route).toBe("relay");
    expect(t.machine.probed).toEqual([]);
    expect(t.allocations()[0]).toMatchObject({ url: `${SESSION.origin}/api/v1/attach/session?e2e=1`, auth: "Bearer device-p" });
  });

  test("goes through the relay when no address proves the key", async () => {
    const t = setup();
    t.machine.probes(() => "MACHINE_KEY_CHANGED");
    const connection = await t.paired({ ...RELAY, hints: [TAIL] })(signal());
    expect(connection.route).toBe("relay");
    expect(t.machine.opened.every(({ pinnedMachineAttachPublicKey }) => pinnedMachineAttachPublicKey === "key-A")).toBe(true);
  });

  test("set to direct only, it stays off the relay", async () => {
    const t = setup();
    t.preferences.transport = "direct";
    await expect(t.paired({ ...RELAY, hints: [TAIL] })(signal())).rejects.toMatchObject({ code: "DIRECT_ROUTE_UNAVAILABLE" });
    t.machine.probes(() => "MACHINE_KEY_CHANGED");
    await expect(t.paired({ ...RELAY, hints: [TAIL] })(signal())).rejects.toMatchObject({ code: "MACHINE_KEY_CHANGED" });
    expect(t.calls).toEqual([]);
  });

  test("set to relay, no address is asked", async () => {
    const t = setup();
    t.preferences.transport = "relay";
    expect((await t.paired({ ...RELAY, hints: [TAIL] })(signal())).route).toBe("relay");
    expect(t.machine.probed).toEqual([]);
  });

  test("without a stored key nothing is sent at all", async () => {
    const t = setup();
    await expect(t.paired({ ...RELAY, hints: [LAN], attachPublicKey: undefined })(signal())).rejects.toMatchObject({ code: "REPAIR_REQUIRED" });
    expect([t.calls, t.machine.probed, t.machine.opened]).toEqual([[], [], []]);
  });

  test.each([
    ["auto", {}],
    ["direct", RELAY],
  ] as const)("a computer that removed this phone says so when no relay may be used (%s)", async (transport, relay) => {
    const t = setup();
    t.preferences.transport = transport;
    t.machine.probes(({ origin }) => (origin === LAN.url ? "UNREACHABLE" : "UNAUTHENTICATED"));
    await expect(t.paired({ ...relay, hints: [LAN, TAIL] })(signal())).rejects.toMatchObject({ code: "UNAUTHENTICATED" });
    expect(t.machine.opened).toEqual([]);
  });

  test("a changed key is told before a refusal of another address", async () => {
    const t = setup();
    t.machine.probes(({ origin }) => (origin === LAN.url ? "MACHINE_KEY_CHANGED" : "UNAUTHENTICATED"));
    await expect(t.paired({ hints: [LAN, TAIL] })(signal())).rejects.toMatchObject({ code: "MACHINE_KEY_CHANGED" });
  });

  test("addresses that all fail the handshake say that, and not that the computer is offline", async () => {
    const t = setup();
    t.machine.probes(() => "HANDSHAKE_FAILED");
    await expect(t.paired({ hints: [LAN, TAIL] })(signal())).rejects.toMatchObject({ code: "HANDSHAKE_FAILED" });
    t.machine.probes(({ origin }) => (origin === LAN.url ? "HANDSHAKE_FAILED" : "UNREACHABLE"));
    await expect(t.paired({ hints: [LAN, TAIL] })(signal())).rejects.toMatchObject({ code: "MACHINE_OFFLINE" });
  });

  test.each([["auto", {}], ["direct", RELAY]] as const)("a key store that gives no answer is named, and not taken for a handshake (%s)", async (transport, relay) => {
    const t = setup();
    t.preferences.transport = transport;
    t.machine.probes(() => "ATTACH_STORE_FAILED");
    await expect(t.paired({ ...relay, hints: [LAN, TAIL] })(signal())).rejects.toMatchObject({ code: "ATTACH_STORE_FAILED" });
  });

  test("a pin that differs from the record is refused before any address or tunnel is dialed", async () => {
    const t = setup();
    t.machine.pins.set(t.machineId, { epoch: "3", key: "key-B" });
    await expect(t.paired({ ...RELAY, hints: [LAN] })(signal())).rejects.toMatchObject({ code: "MACHINE_KEY_CHANGED" });
    expect([t.machine.opened, t.machine.probed]).toEqual([[], []]);
  });

  test.each([
    ["an old relay without end-to-end sessions", { status: 404 }, "E2E_UNSUPPORTED"],
    ["a relay that asks for a new pairing", { status: 426, body: { code: "E2E_REQUIRED" } }, "REPAIR_REQUIRED"],
    ["a revoked pairing at the relay", { status: 401, body: { code: "UNAUTHORIZED" }, headers: E2E }, "DEVICE_REVOKED"],
  ])("%s is never used without encryption", async (_name, reply, code) => {
    const t = setup();
    t.service.reply = (path) => (path.includes("/attach/session") ? reply : undefined);
    await expect(t.paired(RELAY)(signal())).rejects.toMatchObject({ code });
    expect(t.calls).toHaveLength(1);
    expect(t.machine.opened).toEqual([]);
    expect(t.access.ended).toEqual([]);
  });

  test("a token the computer revoked ends the connection", async () => {
    const t = setup();
    t.valid.clear();
    await expect(t.paired(RELAY)(signal())).rejects.toMatchObject({ code: "DEVICE_REVOKED" });
    expect(t.machine.open()).toEqual([]);
  });

  test("a new token is used only after it is stored", async () => {
    const t = setup();
    let stored!: () => void;
    t.hosts.storeTokens(new Promise((resolve) => void (stored = resolve)));
    t.valid.add("Bearer device-new");
    t.machine.answer((request) =>
      request.path === "/api/v1/capabilities" && request.headers.authorization === "Bearer device-p" ? { status: 200, headers: { "X-Ferryx-Rotated-Token": "device-new" } } : t.normal(request),
    );
    const connection = await t.paired(RELAY)(signal());
    const used = async () => {
      await connection.fetch("/api/v1/thing");
      return t.machine.requests.at(-1)!.headers.authorization;
    };
    expect(t.hosts.of("token")).toEqual([["h1", "device-p", "device-new"]]);
    expect(await used()).toBe("Bearer device-p");
    stored();
    await settle();
    expect(await used()).toBe("Bearer device-new");
    t.machine.finish(/relay/);
    await settle();
    await used();
    expect(t.allocations().at(-1)!.auth).toBe("Bearer device-new");
  });

  test("a new token that cannot be stored is not used", async () => {
    const t = setup();
    const full = Promise.reject(new Error("full"));
    full.catch(() => {});
    t.hosts.storeTokens(full);
    t.machine.answer((request) => (request.path === "/api/v1/capabilities" ? { status: 200, headers: { "x-ferryx-rotated-token": "device-new" } } : t.normal(request)));
    const connection = await t.paired(RELAY)(signal());
    await settle();
    await connection.fetch("/api/v1/thing");
    expect(t.machine.requests.at(-1)!.headers.authorization).toBe("Bearer device-p");
  });

  test("a busy relay says when to ask again", async () => {
    const t = setup();
    t.service.reply = (path) => (path.includes("/attach/session") ? { status: 429, body: { code: "RATE_LIMITED" }, headers: { "retry-after": "42" } } : undefined);
    await expect(t.paired(RELAY)(signal())).rejects.toMatchObject({ code: "RATE_LIMITED", retryAfterSeconds: 42 });
  });

  test("its stored home relay is asked first", async () => {
    const t = setup();
    await t.paired({ ...RELAY, homeOrigin: "https://home.test", routeEpoch: 4 })(signal());
    expect(new URL(t.allocations()[0]!.url).origin).toBe("https://home.test");
  });

  test("leaving the local network moves it to the relay, and it returns when an address answers again", async () => {
    const t = setup();
    t.machine.probes(() => 5);
    const connection = await t.paired({ ...RELAY, hints: [TAIL] })(signal());
    expect(connection.route).toBe("tailscale");
    t.machine.probes(() => "UNREACHABLE");
    t.machine.refuse(({ directWsUrl }) => (directWsUrl ? "UNREACHABLE" : null));
    t.machine.cut(/direct/);
    await settle();
    // The request that finds the address gone is not sent; the next one takes the relay.
    await expect(connection.fetch("/api/v1/thing")).rejects.toBeDefined();
    await settle();
    await connection.fetch("/api/v1/thing");
    expect(connection.route).toBe("relay");
    expect(t.machine.requests.filter(({ path }) => path === "/api/v1/thing")).toHaveLength(1);
    t.machine.probes(() => 5);
    t.machine.refuse(() => null);
    t.clock.advance(30_000);
    await settle();
    expect(connection.route).toBe("tailscale");
  });

  test("its addresses are read again every five minutes while it is on screen", async () => {
    const t = setup();
    t.machine.probes(() => 5);
    t.machine.answer((request) =>
      request.path === "/api/v1/capabilities"
        ? { status: 200, body: { publishedOrigins: [{ kind: "lan", origin: "http://192.168.0.9:7777", observedAt: 1 }, { kind: "tailnet", origin: TAIL.url, observedAt: 1 }, { kind: "lan", origin: "http://example.com", observedAt: 1 }] } }
        : t.normal(request),
    );
    const connection = await t.paired({ hints: [LAN] })(signal());
    t.clock.advance(300_000);
    await settle();
    expect((t.hosts.of("hints")[0]![1] as RouteHint[]).map(({ type, url }) => [type, url])).toEqual(expect.arrayContaining([["lan", "http://192.168.0.9:7777"], ["tailscale", TAIL.url]]));
    t.app.show(false);
    t.clock.advance(300_000);
    await settle();
    expect(t.hosts.of("hints")).toHaveLength(1);
    connection.close();
  });
});

describe("a check of an open connection", () => {
  test("tells an answering, a dead and a refusing computer apart", async () => {
    const t = setup();
    const connection = await t.account(signal());
    expect(await connection.probe()).toBe("alive");
    t.machine.answer(() => ({ status: 401 }));
    expect(await connection.probe()).toBe("refused");
    t.machine.answer(() => "hang");
    expect(await after(t.clock, 5_000, connection.probe())).toBe("dead");
  });

  test("waiting behind a long request is not taken for death", async () => {
    const t = setup();
    const connection = await t.account(signal());
    let finish!: (answer: Answer) => void;
    t.machine.answer((request) => (request.path === "/big" ? new Promise((resolve) => void (finish = resolve)) : t.normal(request)));
    const transfer = connection.fetch("/big", { timeoutMs: 120_000 });
    expect(await after(t.clock, 5_000, connection.probe())).toBe("alive");
    finish({ status: 200, body: { all: true } });
    expect(body((await transfer).body)).toEqual({ all: true });
  });
});

describe("a socket", () => {
  test("has a tunnel of its own on the relay, and its text arrives in order", async () => {
    const t = setup();
    const connection = await t.account(signal());
    const socket = await connection.openSocket("/api/v1/events");
    const heard: unknown[] = [];
    t.machine.sockets[0]!.say("one");
    socket.onmessage = ({ data }) => heard.push(data);
    t.machine.sockets[0]!.say("two");
    socket.send("hello");
    await settle();
    expect(heard).toEqual(["one", "two"]);
    expect(t.machine.sockets[0]!.received).toEqual(["hello"]);
    expect(t.machine.open()).toEqual(["relay-1", "relay-2"]);
    connection.close();
    await settle();
    expect(t.machine.open()).toEqual([]);
  });
});

describe("the whole engine", () => {
  test("a daemon restart is one reconnect with the same pairing", async () => {
    const t = setup();
    const link = createLink(t.account, true, { clock: t.clock, network: t.network.port, app: t.app.port, access: t.access.port, random: () => 0, warn: () => {} });
    link.want();
    await settle();
    expect(link.state().phase.name).toBe("connected");
    t.clock.advance(10_000);
    t.machine.cut(/.*/);
    t.machine.refuse(() => "UNREACHABLE");
    link.suspect(link.connection()!);
    await settle();
    await settle();
    expect(link.state().phase).toMatchObject({ name: "retrying" });
    t.machine.refuse(() => null);
    t.clock.advance(6_000);
    await settle();
    expect(link.state().phase.name).toBe("connected");
    expect(t.calls.filter(({ url }) => url.endsWith("/grants"))).toHaveLength(1);
  });

  test("no call reaches the core before the phone's identity is imported", async () => {
    const access = fakeAccess({ identity: "importing" });
    const engine = createEngine({
      access: access.port,
      hosts: fakeHosts().port,
      network: networkOf(null),
      app: fakeApp().port,
      clientBuild: "test",
    });
    const held = engine.take({ kind: "account", machineId: "m", name: "Mac" });
    expect(held.link.state().phase).toEqual({ name: "paused", reason: "identity" });
    await expect(engine.forget("m")).rejects.toMatchObject({ code: "IDENTITY_NOT_READY" });
    held.release();
    expect(held.link.state().phase.name).toBe("idle");
    engine.dispose();
  });

  test("a phone that changes from Wi-Fi to cellular has moved", async () => {
    let tell!: (state: { type?: string; isConnected?: boolean }) => void;
    const network = networkOf({
      getNetworkStateAsync: async () => ({ type: "WIFI", isConnected: true }),
      addNetworkStateListener: (listener) => {
        tell = listener;
        return { remove() {} };
      },
    });
    await settle();
    const seen: unknown[] = [];
    network.subscribe((change) => seen.push(change));
    tell({ type: "WIFI", isConnected: true });
    tell({ type: "NONE", isConnected: false });
    tell({ type: "CELLULAR", isConnected: true });
    expect(seen).toEqual([{ online: false, moved: false }, { online: true, moved: true }]);
  });
});
