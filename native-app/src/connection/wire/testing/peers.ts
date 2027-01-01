// What the checks over the real Rust core run against: the core of a phone, the computer and the relay,
// each a program of its own. See realCore.check.ts for what they need.
import { createHash, randomBytes } from "node:crypto";
import { mkdtempSync } from "node:fs";
import { request } from "node:http";
import { networkInterfaces, tmpdir } from "node:os";
import { createServer } from "node:net";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { type ChildProcess, spawn } from "node:child_process";

import type { CreatePeerConnection } from "../../../../../packages/remote-core/src/webrtcCarrier";

import { createFerryxCore, type CoreErrorCode, FerryxCoreError, type NativeByteCarrier, type NativeCore, type NativeTunnel } from "../../../../modules/ferryx-core/src/core";
import type { Link } from "../../link";
import type { Phase } from "../../machine";
import type { WirePorts } from "../ports";

const need = (name: string) => process.env[name] ?? (() => { throw new Error(`${name} is not set`); })();
/** What happens in a run, for one that fails: VERBOSE=1. */
export const say = (text: string) => void (process.env.VERBOSE && process.stderr.write(`${text}\n`));
const children: ChildProcess[] = [];

export function endAll(): void {
  for (const child of children) child.kill("SIGKILL");
}

export const nodeCrypto = { randomBytes: (length: number) => new Uint8Array(randomBytes(length)), sha1: async (data: Uint8Array) => new Uint8Array(createHash("sha1").update(data).digest()) };
export const directory = () => mkdtempSync(join(tmpdir(), "ferryx-conn-"));


/** The core of a phone that keeps its files in `home`. */
export function coreHost(home = directory()) {
  const child = spawn(need("CORE_HOST"), [home], { stdio: ["pipe", "pipe", "inherit"] });
  children.push(child);
  const calls = new Map<number, { resolve(value: never): void; reject(error: Error): void }>();
  let last = 0;
  createInterface({ input: child.stdout! }).on("line", (line) => {
    const message = JSON.parse(line);
    if (message.channel !== undefined) return void serveChannel(message);
    const { id, ok, code } = message as { id: number; ok?: unknown; code?: CoreErrorCode };
    const call = calls.get(id)!;
    calls.delete(id);
    if (code) call.reject(code.startsWith("UPGRADE_") ? Object.assign(new Error(code), { tag: code }) : new FerryxCoreError(code, code));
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
  return {
    core: createFerryxCore(native),
    opened,
    store: <T>(call: string, args: object = {}) => ask<T>("store", { call, args }),
    /** The phone's process ends, as when the app is closed. */
    async end() {
      const gone = new Promise((resolve) => child.once("close", resolve));
      child.kill("SIGKILL");
      await gone;
    },
  };
}

/** What the one computer of these runs is known by. */
const identity = join(directory(), "identity");
export let machineKey = "";

export async function makeMachine(): Promise<void> {
  const child = spawn(need("TEST_PEER"), ["keygen", identity], { stdio: ["ignore", "pipe", "inherit"] });
  for await (const line of createInterface({ input: child.stdout! })) machineKey = line.trim();
}

/** The test environment of the app replaces `fetch`, so the relay is asked with node's own client. */
export const httpFetch = ((input: string, init: RequestInit = {}) =>
  new Promise((resolve, reject) => {
    const asked = request(input, { method: init.method, headers: init.headers as Record<string, string>, signal: init.signal ?? undefined }, async (answer) => {
      let body = "";
      for await (const chunk of answer) body += chunk;
      const status = answer.statusCode ?? 0;
      if (status >= 400) say(`${status} ${body}`);
      const headers = Object.entries(answer.headers).map(([name, value]) => [name, String(value)] as [string, string]);
      resolve(new Response(body || null, { status, headers }));
    });
    asked.on("error", () => reject(new TypeError("the relay cannot be reached")));
    asked.end(init.body as string | undefined);
  })) as unknown as WirePorts["fetch"];

/** Starts a program whose output tells what happened in it. */
export function startWatched(program: string, args: string[], env: Record<string, string> = {}) {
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
export const hostAddress = () => Object.values(networkInterfaces()).flat().find((entry) => entry?.family === "IPv4" && !entry.internal)?.address ?? "127.0.0.1";

/** Starts the peer and returns once it listens. Port 0 lets the system choose. */
export async function startPeer(address = "127.0.0.1:0") {
  const peer = startWatched(need("TEST_PEER"), ["serve", identity, address, "127.0.0.1:0", hostAddress(), "true"]);
  const [, direct = "", impostor = ""] = /direct=(\S+) impostor=(\S+)/.exec(await peer.line(/READY/)) ?? [];
  return { ...peer, direct, impostor };
}

export const freePort = () =>
  new Promise<number>((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const { port } = server.address() as { port: number };
      server.close(() => resolve(port));
    });
  });

/** The real relay on a port of its own, with one computer behind it, which knows the phone keys in `bound`. */
export async function startRelay(port: number, bound?: string) {
  const origin = `http://127.0.0.1:${port}`;
  const relay = startWatched(need("RELAY"), ["--port", String(port), "--machine-token", "machine-secret"], {
    FERRYX_ACCOUNT_DATA_DIR: directory(),
    FERRYX_ACCOUNT_ORIGIN: origin,
    FERRYX_DEPLOYMENT_MODE: "selfhost",
    RUST_LOG: "info",
    NO_COLOR: "1",
  });
  await relay.line(/listening on/);
  const machine = startWatched(need("CORE_HOST"), ["machine", identity, origin, "machine-secret", hostAddress(), ...(bound ? [bound] : [])], { RUST_LOG: "info,ferryx_remote_direct=debug,ferryx_remote_core=debug", NO_COLOR: "1" });
  await machine.line(/JOINED/);
  return { origin, machine, async kill() { await relay.kill(); await machine.line(/LEFT/); } };
}

export const createPeerConnection = ((configuration) => {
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

/** A computer that phones reach at `address` if their key is in the file `bound`. */
export async function startDirect(address: string, bound: string) {
  const machine = startWatched(need("CORE_HOST"), ["direct", identity, address, bound]);
  return { ...machine, address: (await machine.line(/READY/)).slice("READY ".length) };
}

/**
 * The relay knows no account here, so the three account calls are answered in its place: the list,
 * the grant, and the allocation, which the relay gets as the one of a paired phone.
 */
export const accountFetch = ((input: string, init: RequestInit = {}) => {
  const { pathname } = new URL(input);
  const answer = (body: unknown) => Promise.resolve(new Response(JSON.stringify(body)));
  if (pathname === "/api/account/v1/machines") return answer([{ machineId: "test-peer", machineRecordId: "r1", enrollmentEpoch: "1" }]);
  if (pathname === "/api/account/v1/machines/r1/grants") return answer({ pairingToken: "grant", machineAttachPublicKey: machineKey });
  return httpFetch(`${input}?e2e=1`, { ...init, headers: { ...(init.headers as Record<string, string>), Authorization: "Bearer device" } });
}) as unknown as WirePorts["fetch"];

export const reach = (link: Link, name: Phase["name"]) =>
  new Promise<void>((resolve) => {
    const look = () => {
      if (link.state().phase.name !== name) return;
      stop();
      resolve();
    };
    const stop = link.subscribe(look);
    look();
  });
