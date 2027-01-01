// The connection layer over the real Rust core, against the test peer of modules/ferryx-core: the
// real Noise handshake, pins and probe over a local WebSocket. It is not part of the unit tests:
//
//   CORE_HOST=<ferryx-core-host> TEST_PEER=<ferryx-core-test-peer> RELAY=<ferryx-relay> \
//     WERIFT=<node_modules/werift of a throwaway directory> jest --testMatch '**/realCore.check.ts'
//
// The relay is the real one, without TLS. WebRTC is the daemon's driver on one side and werift, a
// WebRTC in TypeScript, in place of react-native-webrtc on the other.
import { createHash, randomBytes } from "node:crypto";
import { mkdtempSync, writeFileSync } from "node:fs";
import { request } from "node:http";
import { networkInterfaces, tmpdir } from "node:os";
import { createServer } from "node:net";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { type ChildProcess, spawn } from "node:child_process";

import { systemClock } from "../../../../../packages/remote-core/src/ports";
import type { CreatePeerConnection } from "../../../../../packages/remote-core/src/webrtcCarrier";

import { createFerryxCore, type CoreErrorCode, FerryxCoreError, type NativeByteCarrier, type NativeCore, type NativeTunnel } from "../../../../modules/ferryx-core/src/core";
import { createLink, type Link } from "../../link";
import type { Phase } from "../../machine";
import { fakeAccess, fakeApp, fakeHosts, fakeNetwork } from "../../testing/fakes";
import type { PairedComputer, RouteHint } from "../../types";
import { createAccountOpener } from "../account";
import { createComputerList } from "../accountApi";
import { createPairedOpener } from "../paired";
import type { WirePorts } from "../ports";

const need = (name: string) => process.env[name] ?? (() => { throw new Error(`${name} is not set`); })();
/** What happens in a run, for one that fails: VERBOSE=1. */
const say = (text: string) => void (process.env.VERBOSE && process.stderr.write(`${text}\n`));
const children: ChildProcess[] = [];
const links: Link[] = [];
const directory = () => mkdtempSync(join(tmpdir(), "ferryx-conn-"));

function coreHost() {
  const child = spawn(need("CORE_HOST"), [directory()], { stdio: ["pipe", "pipe", "inherit"] });
  children.push(child);
  const calls = new Map<number, { resolve(value: never): void; reject(error: Error): void }>();
  let last = 0;
  createInterface({ input: child.stdout! }).on("line", (line) => {
    const message = JSON.parse(line);
    if (message.channel !== undefined) return void serveChannel(message);
    const { id, ok, code } = message as { id: number; ok?: unknown; code?: CoreErrorCode };
    const call = calls.get(id)!;
    calls.delete(id);
    if (code) call.reject(new FerryxCoreError(code, code));
    else call.resolve(ok as never);
  });
  const ask = <T>(op: string, body: object = {}) =>
    new Promise<T>((resolve, reject) => {
      calls.set((last += 1), { resolve, reject });
      child.stdin!.write(`${JSON.stringify({ id: last, op, ...body })}\n`);
    });
  const channels = new Map<number, NativeByteCarrier>();
  /** One call of the core to a channel that belongs to this side. */
  async function serveChannel({ channel, what, ask: asked, data }: { channel: number; what: string; ask?: number; data?: string }) {
    const carrier = channels.get(channel)!;
    if (what === "close") return carrier.close();
    const answer = (body: object) => child.stdin!.write(`${JSON.stringify({ op: "channel", ask: asked, ...body })}\n`);
    try {
      if (what === "send") {
        await carrier.send(new Uint8Array(Buffer.from(data!, "base64")).buffer);
        return answer({ data: null });
      }
      const bytes = await carrier.receive();
      answer({ data: bytes ? Buffer.from(bytes).toString("base64") : null });
    } catch (error) {
      say(`${what} on the channel: ${error}`);
      answer({ error: String(error) });
    }
  }
  const opened: string[] = [];
  const tunnelOf = (tunnel: number): NativeTunnel => ({
    async read() {
      const data = await ask<string | null>("read", { tunnel });
      return data === null ? undefined : new Uint8Array(Buffer.from(data, "base64")).buffer;
    },
    write: (bytes) => ask("write", { tunnel, data: Buffer.from(bytes).toString("base64") }),
    close: () => ask("close", { tunnel }),
    uniffiDestroy() {},
  });
  const native: NativeCore = {
    async openTunnel(params, timeoutMs) {
      const tunnel = await ask<number>("open", { params, timeoutMs });
      opened.push(params.directWsUrl ?? "relay");
      return tunnelOf(tunnel);
    },
    async openTunnelOver(params, carrier, timeoutMs) {
      const channel = channels.size;
      channels.set(channel, carrier);
      const tunnel = await ask<number>("open", { params, timeoutMs, channel }).catch((error: Error) => {
        say(`over the channel: ${error.message}`);
        throw error;
      });
      opened.push("webrtc");
      return tunnelOf(tunnel);
    },
    probeDirectRoute: (request) => ask("probe", { request }),
    attachPublicKey: () => ask("key"),
    forgetMachineKey: (machineId) => ask("forget", { machineId }),
    x25519: () => {
      throw new Error("not used here");
    },
    errorCode: (error) => (error instanceof FerryxCoreError ? error.code : null),
  };
  return { core: createFerryxCore(native), opened };
}

const identity = join(directory(), "identity");
let machineKey = "";

/** The test environment of the app replaces `fetch`, so the relay is asked with node's own client. */
const httpFetch = ((input: string, init: RequestInit = {}) =>
  new Promise((resolve, reject) => {
    const asked = request(input, { method: init.method, headers: init.headers as Record<string, string>, signal: init.signal ?? undefined }, async (answer) => {
      let body = "";
      for await (const chunk of answer) body += chunk;
      const status = answer.statusCode ?? 0;
      if (status >= 400) say(`${status} ${body}`);
      resolve({
        ok: status >= 200 && status < 300,
        status,
        headers: { get: (name: string) => answer.headers[name.toLowerCase()] ?? null },
        text: async () => body,
        json: async () => JSON.parse(body),
      });
    });
    asked.on("error", () => reject(new TypeError("the relay cannot be reached")));
    asked.end(init.body as string | undefined);
  })) as unknown as WirePorts["fetch"];

/** Starts a program whose output tells what happened in it. */
function startWatched(program: string, args: string[], env: Record<string, string> = {}) {
  const child = spawn(program, args, { stdio: ["ignore", "pipe", "pipe"], env: { ...process.env, ...env } });
  children.push(child);
  const log: string[] = [];
  const waiting: [RegExp, (line: string) => void, (error: Error) => void][] = [];
  // The relay tells what it does on stderr.
  for (const input of [child.stdout!, child.stderr!]) {
    createInterface({ input }).on("line", (line) => {
      log.push(line);
      say(line.slice(0, 200));
      for (const [pattern, tell] of waiting) if (pattern.test(line)) tell(line);
    });
  }
  const line = (pattern: RegExp) => {
    const known = log.find((text) => pattern.test(text));
    return known ? Promise.resolve(known) : new Promise<string>((resolve, reject) => waiting.push([pattern, resolve, reject]));
  };
  const exited = new Promise<void>((resolve) =>
    child.once("close", () => {
      resolve();
      for (const [pattern, , fail] of waiting) fail(new Error(`${program} ended without ${pattern}: ${log.slice(-15).join("\n")}`));
    }),
  );
  return { log, line, async kill() { child.kill("SIGKILL"); await exited; } };
}

/** WebRTC leaves loopback out of its candidates, so both ends meet on an address of this host. */
const hostAddress = () => Object.values(networkInterfaces()).flat().find((entry) => entry?.family === "IPv4" && !entry.internal)?.address ?? "127.0.0.1";

/** Starts the peer and returns once it listens. Port 0 lets the system choose. */
async function startPeer(address = "127.0.0.1:0") {
  const peer = startWatched(need("TEST_PEER"), ["serve", identity, address, "127.0.0.1:0", hostAddress(), "true"]);
  const [, direct = "", impostor = ""] = /direct=(\S+) impostor=(\S+)/.exec(await peer.line(/READY/)) ?? [];
  return { ...peer, direct, impostor };
}

const freePort = () =>
  new Promise<number>((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const { port } = server.address() as { port: number };
      server.close(() => resolve(port));
    });
  });

/** The real relay on a port of its own, with one computer behind it. */
async function startRelay(port: number) {
  const origin = `http://127.0.0.1:${port}`;
  const relay = startWatched(need("RELAY"), ["--port", String(port), "--machine-token", "machine-secret"], {
    FERRYX_ACCOUNT_DATA_DIR: directory(),
    FERRYX_ACCOUNT_ORIGIN: origin,
    FERRYX_DEPLOYMENT_MODE: "selfhost",
    RUST_LOG: "info",
    NO_COLOR: "1",
  });
  await relay.line(/listening on/);
  const machine = startWatched(need("CORE_HOST"), ["machine", identity, origin, "machine-secret", hostAddress()], { RUST_LOG: "info,ferryx_remote_direct=debug,ferryx_remote_core=debug", NO_COLOR: "1" });
  await machine.line(/JOINED/);
  return { origin, machine, async kill() { await relay.kill(); await machine.line(/LEFT/); } };
}

const createPeerConnection = ((configuration) => {
  const { RTCPeerConnection } = require(need("WERIFT"));
  const peer = new RTCPeerConnection(configuration);
  for (const name of ["iceconnectionstatechange", "connectionstatechange", "icegatheringstatechange"]) {
    peer.addEventListener(name, () => say(`${name}: ice ${peer.iceConnectionState}, peer ${peer.connectionState}, gathering ${peer.iceGatheringState}`));
  }
  // werift knows node's Buffer where a phone's WebRTC takes and gives ArrayBuffers.
  const create = peer.createDataChannel.bind(peer);
  peer.createDataChannel = (label: string, init: object) => {
    const channel = create(label, init);
    const listen = channel.addEventListener.bind(channel);
    const send = channel.send.bind(channel);
    channel.send = (data: Uint8Array) => send(Buffer.from(data));
    for (const name of ["open", "close", "error"]) listen(name, ({ error }: { error?: { errorDetail?: string; sctpCauseCode?: number } }) => say(`channel ${name}, ${channel.bufferedAmount} bytes waiting ${error?.errorDetail ?? ""} ${error?.sctpCauseCode ?? ""}`));
    channel.addEventListener = (name: string, listener: (event: object) => void) =>
      listen(name, name !== "message" ? listener : ({ data }: { data: Buffer | string }) => listener({ data: typeof data === "string" ? data : new Uint8Array(data).buffer }));
    return channel;
  };
  return peer;
}) as CreatePeerConnection;

/**
 * The relay knows no account here, so the three account calls are answered in its place: the list,
 * the grant, and the allocation, which the relay gets as the one of a paired phone.
 */
const accountFetch = ((input: string, init: RequestInit = {}) => {
  const { pathname } = new URL(input);
  const answer = (body: unknown) => Promise.resolve({ ok: true, status: 200, headers: { get: () => null }, json: async () => body, text: async () => JSON.stringify(body) });
  if (pathname === "/api/account/v1/machines") return answer([{ machineId: "test-peer", machineRecordId: "r1", enrollmentEpoch: "1" }]);
  if (pathname === "/api/account/v1/machines/r1/grants") return answer({ pairingToken: "grant", machineAttachPublicKey: machineKey });
  return httpFetch(`${input}?e2e=1`, { ...init, headers: { ...(init.headers as Record<string, string>), Authorization: "Bearer device" } });
}) as unknown as WirePorts["fetch"];

/** `account` is the origin of a relay whose account the computer belongs to; such a phone has WebRTC. */
function phone(addresses: string[], change: Partial<PairedComputer> = {}, account?: string) {
  const { core, opened } = coreHost();
  const access = fakeAccess(account ? { session: { token: "session", origin: account, deviceName: "phone", installationId: "i1" } } : undefined);
  const app = fakeApp();
  const network = fakeNetwork();
  const warnings: string[] = [];
  const warn = (message: string) => {
    warnings.push(message);
    say(message);
  };
  const ports: WirePorts = {
    core,
    clock: systemClock,
    crypto: { randomBytes: (length) => new Uint8Array(randomBytes(length)), sha1: async (data) => new Uint8Array(createHash("sha1").update(data).digest()) },
    fetch: account
      ? accountFetch
      : change.relayOrigin
      ? httpFetch
      : async () => {
          throw new Error("nothing here may ask a relay");
        },
    app: app.port,
    access: access.port,
    hosts: fakeHosts().port,
    computers: (session, by, fresh) => computers(session, by, fresh),
    preferences: () => ({ transport: "auto", directPath: true }),
    createPeerConnection: account ? createPeerConnection : undefined,
    clientBuild: "check",
    warn,
  };
  const hints = addresses.map((address): RouteHint => ({ type: "lan", url: `http://${address}`, priority: 30 }));
  const computers = createComputerList(ports);
  const open = account ? createAccountOpener("test-peer", ports) : createPairedOpener({ hostId: "h", machineId: "test-peer", deviceToken: "device", attachPublicKey: machineKey, enrollmentEpoch: "1", hints, ...change }, ports);
  const link = createLink(open, account !== undefined, { clock: systemClock, network: network.port, app: app.port, access: access.port, random: Math.random, warn });
  links.push(link);
  link.subscribe(() => say(JSON.stringify(link.state())));
  return { link, app, network, opened, warnings, core };
}

const reach = (link: Link, name: Phase["name"]) =>
  new Promise<void>((resolve) => {
    const look = () => {
      if (link.state().phase.name !== name) return;
      stop();
      resolve();
    };
    const stop = link.subscribe(look);
    look();
  });

beforeAll(async () => {
  const child = spawn(need("TEST_PEER"), ["keygen", identity], { stdio: ["ignore", "pipe", "inherit"] });
  for await (const line of createInterface({ input: child.stdout! })) machineKey = line.trim();
});
// A test that fails leaves nothing that goes on asking.
afterEach(() => {
  for (const link of links.splice(0)) link.dispose();
});
afterAll(() => {
  for (const child of children) child.kill("SIGKILL");
});

test("proves the pinned key, then carries requests of every size", async () => {
  const peer = await startPeer();
  const { link } = phone([peer.direct]);
  const began = performance.now();
  link.want();
  await reach(link, "connected");
  console.log(`connected after ${Math.round(performance.now() - began)} ms (probe, handshake and token check, on loopback)`);
  const connection = link.connection()!;
  expect(connection.route).toBe("lan");
  const body = JSON.stringify({ text: "x".repeat(3 * 1024 * 1024) });
  expect((await connection.fetch("/report", { method: "POST", body, timeoutMs: 60_000 })).status).toBe(200);
  await peer.line(/REPORT/);
  const reports = peer.log.filter((line) => line.includes("REPORT"));
  expect(reports).toHaveLength(1);
  expect(reports[0]!.endsWith(body)).toBe(true);
  expect(await connection.probe()).toBe("alive");
}, 60_000);

test("a daemon that is killed and started again is found again without anyone asking", async () => {
  const first = await startPeer();
  const { link, app, opened } = phone([first.direct]);
  link.want();
  await reach(link, "connected");
  await first.kill();
  const second = await startPeer(first.direct);
  // What the phone does when it comes back from the background.
  app.show(false);
  app.show(true);
  await reach(link, "connected");
  await link.connection()!.fetch("/report", { method: "POST", body: "once" });
  await second.line(/REPORT once/);
  expect(second.log.filter((line) => line.endsWith("REPORT once"))).toHaveLength(1);
  expect(opened.length).toBeGreaterThan(1);
}, 60_000);

test("a move to another network in the middle of a request fails it once and never repeats it", async () => {
  const peer = await startPeer();
  const { link, network } = phone([peer.direct]);
  link.want();
  await reach(link, "connected");
  const old = link.connection()!;
  const sending = old.fetch("/report", { method: "POST", body: "y".repeat(8 * 1024 * 1024), timeoutMs: 60_000 });
  sending.catch(() => {});
  network.change(true, true);
  await expect(sending).rejects.toBeDefined();
  await reach(link, "connected");
  expect(link.connection()).not.toBe(old);
  await link.connection()!.fetch("/report", { method: "POST", body: "after" });
  await peer.line(/REPORT after/);
  expect(peer.log.filter((line) => line.includes("REPORT y")).length).toBeLessThanOrEqual(1);
}, 60_000);

test("a computer that removed this phone, and has no relay, stops it", async () => {
  const bound = join(mkdtempSync(join(tmpdir(), "bound-")), "keys");
  const start = async (address: string) => {
    const machine = startWatched(need("CORE_HOST"), ["direct", identity, address, bound]);
    return { ...machine, address: (await machine.line(/READY/)).slice("READY ".length) };
  };
  writeFileSync(bound, "");
  const first = await start("127.0.0.1:0");
  const { link, app, core } = phone([first.address]);
  writeFileSync(bound, await core.attachPublicKey());
  link.want();
  await reach(link, "connected");
  await first.kill();
  writeFileSync(bound, "");
  const second = await start(first.address);
  app.show(false);
  app.show(true);
  await reach(link, "stopped");
  expect(link.state().phase).toEqual({ name: "stopped", fault: { code: "REPAIR_REQUIRED" } });
  expect(second.log).toContain("REFUSED ATTACH_KEY_NOT_BOUND");
}, 60_000);

test("a computer that cannot prove the pinned key gets no request", async () => {
  const peer = await startPeer();
  const { link, warnings } = phone([peer.impostor]);
  link.want();
  await reach(link, "stopped");
  expect(link.state().phase).toEqual({ name: "stopped", fault: { code: "MACHINE_KEY_CHANGED" } });
  expect(link.connection()).toBeNull();
  const seen = await peer.line(/IMPOSTOR/);
  // Only the first message of the handshake ever left the phone.
  expect(seen).toMatch(/messages from the phone: \[\d+\] bytes/);
  expect(warnings.length).toBeGreaterThan(0);
}, 60_000);

test("a key that differs from the one this phone pinned is refused without dialing", async () => {
  const peer = await startPeer();
  const { link, core } = phone([peer.direct]);
  link.want();
  await reach(link, "connected");
  const params = { machineId: "test-peer", sessionId: "direct", enrollmentEpoch: "1", pinnedMachineAttachPublicKey: Buffer.alloc(32, 9).toString("base64"), directWsUrl: `ws://${peer.direct}` };
  await expect(core.openTunnel(params, { timeoutMs: 5_000 })).rejects.toMatchObject({ code: "MACHINE_KEY_CHANGED" });
}, 60_000);

describe("over a real relay", () => {
  test("a request goes through once, and a relay that is started again is found again", async () => {
    const port = await freePort();
    const first = await startRelay(port);
    const { link, app } = phone([], { relayOrigin: first.origin });
    link.want();
    await reach(link, "connected");
    expect(link.connection()!.route).toBe("relay");
    const body = "z".repeat(3 * 1024 * 1024);
    await link.connection()!.fetch("/report", { method: "POST", body, timeoutMs: 60_000 });
    await first.machine.line(/REPORT/);
    expect(first.machine.log.filter((line) => line === `REPORT relay ${body}`)).toHaveLength(1);

    const old = link.connection();
    await first.kill();
    const second = await startRelay(port);
    await reach(link, "connected");
    // The link may not have noticed yet; a person who comes back makes it look.
    app.show(false);
    app.show(true);
    await new Promise<void>((resolve) => {
      const look = () => {
        if (link.connection() && link.connection() !== old) resolve(stop());
      };
      const stop = link.subscribe(look);
      look();
    });
    await link.connection()!.fetch("/report", { method: "POST", body: "after" });
    await second.machine.line(/REPORT relay after/);
  }, 60_000);

  test("a token that the computer does not take stops the phone", async () => {
    const relay = await startRelay(await freePort());
    const { link } = phone([], { relayOrigin: relay.origin, deviceToken: "revoked" });
    link.want();
    await reach(link, "stopped");
    expect(link.state().phase).toEqual({ name: "stopped", fault: { code: "REPAIR_REQUIRED" } });
    expect(relay.machine.log.some((line) => line.includes("REPORT"))).toBe(false);
  }, 60_000);

  test("a WebRTC channel takes over and carries the requests", async () => {
    const relay = await startRelay(await freePort());
    const { link } = phone([], {}, relay.origin);
    link.want();
    await reach(link, "connected");
    const connection = link.connection()!;
    connection.onRoute((route) => say(`route ${route}`));
    await new Promise<void>((resolve) => {
      const stop = connection.onRoute((route) => route === "webrtc" && resolve(stop()));
      if (connection.route === "webrtc") resolve();
    });
    const body = "w".repeat(2 * 1024 * 1024);
    await connection.fetch("/report", { method: "POST", body, timeoutMs: 60_000 });
    await relay.machine.line(/REPORT/);
    expect(relay.machine.log.filter((line) => line.startsWith("REPORT"))).toEqual([`REPORT webrtc ${body}`]);

    say("the large request came over the channel");
    // The computer's end of the channel goes away; the relay is still there.
    connection.fetch("/lose-channels", { timeoutMs: 1_000 }).catch(() => {});
    await new Promise<void>((resolve) => {
      const stop = connection.onRoute((route) => route === "relay" && resolve(stop()));
      if (connection.route === "relay") resolve();
    });
    await connection.fetch("/report", { method: "POST", body: "back", timeoutMs: 60_000 });
    await relay.machine.line(/REPORT relay back/);
    expect(relay.machine.log.filter((line) => line.endsWith("back"))).toHaveLength(1);
  }, 120_000);
});
