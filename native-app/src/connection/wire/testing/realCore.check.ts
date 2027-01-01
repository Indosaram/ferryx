// The connection layer over the real Rust core, against the test peer of modules/ferryx-core: the
// real Noise handshake, pins and probe over a local WebSocket. It is not part of the unit tests:
//
//   CORE_HOST=<ferryx-core-host> TEST_PEER=<ferryx-core-test-peer> jest --testMatch '**/realCore.check.ts'
import { createHash, randomBytes } from "node:crypto";
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { type ChildProcess, spawn } from "node:child_process";

import { systemClock } from "../../../../../packages/remote-core/src/ports";

import { createFerryxCore, type CoreErrorCode, FerryxCoreError, type NativeCore } from "../../../../modules/ferryx-core/src/core";
import { createLink, type Link } from "../../link";
import type { Phase } from "../../machine";
import { fakeAccess, fakeApp, fakeHosts, fakeNetwork } from "../../testing/fakes";
import type { RouteHint } from "../../types";
import { createPairedOpener } from "../paired";
import type { WirePorts } from "../ports";

const need = (name: string) => process.env[name] ?? (() => { throw new Error(`${name} is not set`); })();
const children: ChildProcess[] = [];
const directory = () => mkdtempSync(join(tmpdir(), "ferryx-conn-"));

function coreHost() {
  const child = spawn(need("CORE_HOST"), [directory()], { stdio: ["pipe", "pipe", "inherit"] });
  children.push(child);
  const calls = new Map<number, { resolve(value: never): void; reject(error: Error): void }>();
  let last = 0;
  createInterface({ input: child.stdout! }).on("line", (line) => {
    const { id, ok, code } = JSON.parse(line) as { id: number; ok?: unknown; code?: CoreErrorCode };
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
  const opened: string[] = [];
  const native: NativeCore = {
    async openTunnel(params, timeoutMs) {
      const tunnel = await ask<number>("open", { params, timeoutMs });
      opened.push(params.directWsUrl ?? "relay");
      return {
        async read() {
          const data = await ask<string | null>("read", { tunnel });
          return data === null ? undefined : new Uint8Array(Buffer.from(data, "base64")).buffer;
        },
        write: (bytes) => ask("write", { tunnel, data: Buffer.from(bytes).toString("base64") }),
        close: () => ask("close", { tunnel }),
        uniffiDestroy() {},
      };
    },
    openTunnelOver: () => Promise.reject(new Error("the peer's WebRTC needs a phone")),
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

/** Starts the peer and returns once it listens. Port 0 lets the system choose. */
async function startPeer(address = "127.0.0.1:0") {
  const child = spawn(need("TEST_PEER"), ["serve", identity, address, "127.0.0.1:0", "127.0.0.1", "true"], { stdio: ["ignore", "pipe", "inherit"] });
  children.push(child);
  const log: string[] = [];
  const waiting: [RegExp, (line: string) => void][] = [];
  createInterface({ input: child.stdout! }).on("line", (line) => {
    log.push(line);
    for (const [pattern, tell] of waiting) if (pattern.test(line)) tell(line);
  });
  const line = (pattern: RegExp) => {
    const known = log.find((text) => pattern.test(text));
    return known ? Promise.resolve(known) : new Promise<string>((resolve) => waiting.push([pattern, resolve]));
  };
  const [, direct = "", impostor = ""] = /direct=(\S+) impostor=(\S+)/.exec(await line(/READY/)) ?? [];
  const exited = new Promise<void>((resolve) => child.once("exit", () => resolve()));
  return { direct, impostor, log, line, async kill() { child.kill("SIGKILL"); await exited; } };
}

function phone(addresses: string[], key = machineKey) {
  const { core, opened } = coreHost();
  const access = fakeAccess();
  const app = fakeApp();
  const network = fakeNetwork();
  const warnings: string[] = [];
  const ports: WirePorts = {
    core,
    clock: systemClock,
    crypto: { randomBytes: (length) => new Uint8Array(randomBytes(length)), sha1: async (data) => new Uint8Array(createHash("sha1").update(data).digest()) },
    fetch: async () => {
      throw new Error("nothing here may ask a relay");
    },
    app: app.port,
    access: access.port,
    hosts: fakeHosts().port,
    computers: async () => [],
    preferences: () => ({ transport: "auto", directPath: true }),
    createPeerConnection: undefined,
    clientBuild: "check",
    warn: (message) => warnings.push(message),
  };
  const hints = addresses.map((address): RouteHint => ({ type: "lan", url: `http://${address}`, priority: 30 }));
  const open = createPairedOpener({ hostId: "h", machineId: "test-peer", deviceToken: "device", attachPublicKey: key, enrollmentEpoch: "1", hints }, ports);
  const link = createLink(open, false, { clock: systemClock, network: network.port, app: app.port, access: access.port, random: Math.random, warn: (message) => warnings.push(message) });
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
  link.dispose();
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
  link.dispose();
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
  link.dispose();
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
  link.dispose();
}, 60_000);

test("a key that differs from the one this phone pinned is refused without dialing", async () => {
  const peer = await startPeer();
  const { link, core } = phone([peer.direct]);
  link.want();
  await reach(link, "connected");
  const params = { machineId: "test-peer", sessionId: "direct", enrollmentEpoch: "1", pinnedMachineAttachPublicKey: Buffer.alloc(32, 9).toString("base64"), directWsUrl: `ws://${peer.direct}` };
  await expect(core.openTunnel(params, { timeoutMs: 5_000 })).rejects.toMatchObject({ code: "MACHINE_KEY_CHANGED" });
  link.dispose();
}, 60_000);
