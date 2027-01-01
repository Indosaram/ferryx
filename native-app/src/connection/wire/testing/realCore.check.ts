// The connection layer over the real Rust core, against the test peer of modules/ferryx-core: the
// real Noise handshake, pins and probe over a local WebSocket. It is not part of the unit tests:
//
//   CORE_HOST=<ferryx-core-host> TEST_PEER=<ferryx-core-test-peer> RELAY=<ferryx-relay> \
//     WERIFT=<node_modules/werift of a throwaway directory> jest --testMatch '**/*.check.ts'
//
// The relay is the real one, without TLS. WebRTC is the daemon's driver on one side and werift, a
// WebRTC in TypeScript, in place of react-native-webrtc on the other.
import { writeFileSync } from "node:fs";
import { join } from "node:path";

import { systemClock } from "../../../../../packages/remote-core/src/ports";

import { createLink, type Link } from "../../link";
import { fakeAccess, fakeApp, fakeHosts, fakeNetwork } from "../../testing/fakes";
import type { PairedComputer, RouteHint } from "../../types";
import { createAccountOpener } from "../account";
import { createComputerList } from "../accountApi";
import { createPairedOpener } from "../paired";
import type { WirePorts } from "../ports";
import { accountFetch, coreHost, createPeerConnection, directory, endAll, freePort, httpFetch, machineKey, makeMachine, nodeCrypto, reach, say, startDirect, startPeer, startRelay } from "./peers";

const links: Link[] = [];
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
    crypto: nodeCrypto,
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

beforeAll(makeMachine);
// A test that fails leaves nothing that goes on asking.
afterEach(() => {
  for (const link of links.splice(0)) link.dispose();
});
afterAll(endAll);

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
  const bound = join(directory(), "keys");
  writeFileSync(bound, "");
  const first = await startDirect("127.0.0.1:0", bound);
  const { link, app, core } = phone([first.address]);
  writeFileSync(bound, await core.attachPublicKey());
  link.want();
  await reach(link, "connected");
  await first.kill();
  writeFileSync(bound, "");
  const second = await startDirect(first.address, bound);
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
