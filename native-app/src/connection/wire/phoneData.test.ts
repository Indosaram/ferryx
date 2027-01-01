// The engine on the phone's stored state: what it learns is there after a restart.
import { createHash } from "node:crypto";

import { PhoneData, UpgradeStorage } from "../../../modules/ferryx-migration";
import { fakeApp, settle } from "../testing/fakes";
import type { LiveConnection, Target } from "../types";
import { createEngine, networkOf } from "./index";
import { fakeMachine } from "./testing/machine";

let mockMachine = fakeMachine();
jest.mock("./native", () => ({
  loadNative: () => ({
    core: mockMachine.core,
    crypto: { randomBytes: (length: number) => new Uint8Array(length), sha1: async () => new Uint8Array(20) },
    createPeerConnection: () => {
      throw new Error("no WebRTC here");
    },
  }),
}));

const RELAY = "https://relay.ferryx.dev";
const HOME = "https://home.test";
const LAN = { type: "lan", url: "http://192.168.0.5:7777", priority: 30 } as const;
const IMPORTED = { "idb:ferryx.account/ferryx.account.attachKey": '{"publicKey":"phone-key","privateKey":"p"}' };
const ACCOUNT = {
  ferryx_remote_token_account: "account-1",
  "ferryx.account.tokenOrigin": RELAY,
  "ferryx.chatDraft.a": '{"text":"half a thought","attachments":[]}',
};
const row = (change: object = {}) => ({
  hostId: "attic", machineId: "attic", name: "Attic", address: LAN.url, transport: "mdns", authStatus: "paired",
  deviceToken: "old", attachPublicKey: "attic-key", enrollmentEpoch: "1", directHints: [LAN], ...change,
});
const paired = (change?: object) => ({ ...IMPORTED, ferryx_remote_hosts: JSON.stringify({ hosts: { attic: row(change) }, activeHostId: "attic" }) });

/** What is on the disk of the phone; each start of the app reads it anew. */
function phone(stored: Record<string, string>) {
  const disk = new Map(Object.entries(stored));
  const clearCar = jest.fn(async () => {});
  const writes: { done(): void }[] = [];
  let slow = false;
  async function start({ key = async () => "phone-key", repairKey = async () => {} }: { key?: () => Promise<string>; repairKey?: () => Promise<void> } = {}) {
    const record = async (entries: { key: string; value?: string }[]) => {
      if (slow) await new Promise<void>((done) => writes.push({ done }));
      for (const { key: name, value } of entries) value === undefined ? disk.delete(name) : disk.set(name, value);
    };
    const storage = new UpgradeStorage({ upgradeStoreRecord: record }, [...disk].map(([name, value]) => ({ key: name, value })));
    const data = await PhoneData.open(storage, {
      deviceName: "Phone", randomUUID: () => "installation", clearCar, repairKey, attachPublicKey: key,
      sha256Hex: async (text) => createHash("sha256").update(text).digest("hex"),
    });
    const engine = createEngine({ access: data, hosts: data, network: networkOf(null), app: fakeApp().port, clientBuild: "1.5.0 abc" });
    const target = (): Target => {
      const { name, computer } = data.hosts()[0]!;
      return { kind: "paired", name, computer: computer! };
    };
    return { data, engine, target };
  }
  return { disk, clearCar, writes, slowDisk: (next: boolean) => void (slow = next), start };
}

type Reply = { status: number; body?: unknown };
let asked: { url: string; headers: Record<string, string> }[] = [];
let relay: (url: URL) => Reply = () => ({ status: 404 });
const realFetch = globalThis.fetch;
beforeEach(() => {
  mockMachine = fakeMachine();
  mockMachine.probes(() => 5);
  asked = [];
  relay = () => ({ status: 404 });
  globalThis.fetch = (async (url: string, init?: RequestInit) => {
    asked.push({ url, headers: init?.headers as Record<string, string> });
    const { status, body } = relay(new URL(url));
    return new Response(JSON.stringify(body ?? {}), { status, headers: { "x-ferryx-relay-e2e": "1" } });
  }) as typeof fetch;
  jest.spyOn(console, "warn").mockImplementation(() => {});
});
afterEach(() => {
  globalThis.fetch = realFetch;
  jest.restoreAllMocks();
});

const tokenOf = async (connection: LiveConnection | null) => {
  await connection!.fetch("/api/v1/thing");
  return mockMachine.requests.at(-1)!.headers.authorization;
};

test("a new token is on the disk before it is used, and the next start uses it", async () => {
  const device = phone(paired());
  const first = await device.start();
  device.slowDisk(true);
  mockMachine.answer(({ headers }) => ({ status: 200, headers: headers.authorization === "Bearer old" ? { "x-ferryx-rotated-token": "fresh" } : undefined }));
  const held = first.engine.take(first.target());
  await settle();
  expect(device.disk.get("ferryx_remote_hosts")).not.toContain("fresh");
  expect(await tokenOf(held.link.connection())).toBe("Bearer old");
  while (device.writes.length) {
    device.writes.shift()!.done();
    await settle();
  }
  expect(JSON.parse(device.disk.get("ferryx_remote_hosts")!).hosts.attic.deviceToken).toBe("fresh");
  const connection = held.link.connection();
  expect(await tokenOf(connection)).toBe("Bearer fresh");
  // The record with the new token is not a new pairing.
  held.update(first.target());
  expect(held.link.connection()).toBe(connection);
  first.engine.dispose();

  device.slowDisk(false);
  const second = await device.start();
  const again = second.engine.take(second.target());
  await settle();
  expect(await tokenOf(again.link.connection())).toBe("Bearer fresh");
  second.engine.dispose();
});

test("the address that worked and the home relay are known after a restart", async () => {
  const device = phone(paired({ relayOrigin: RELAY, address: RELAY, hostId: `${RELAY}/host/attic`, directHints: [] }));
  const first = await device.start();
  relay = () => ({ status: 200, body: { sessionId: "s1", homeOrigin: HOME, routeEpoch: 3 } });
  first.engine.take(first.target());
  await settle();
  expect(new URL(asked[0]!.url).origin).toBe(RELAY);
  expect(asked[0]!.headers["X-Ferryx-Client-Build"]).toBe("1.5.0 abc");
  first.engine.dispose();
  asked = [];
  const second = await device.start();
  expect(second.target()).toMatchObject({ computer: { homeOrigin: HOME, routeEpoch: 3 } });
  second.engine.take(second.target());
  await settle();
  expect(new URL(asked[0]!.url).origin).toBe(HOME);
  second.engine.dispose();

  const near = phone(paired());
  const third = await near.start();
  third.engine.take(third.target());
  await settle();
  third.engine.dispose();
  expect((await near.start()).target()).toMatchObject({ computer: { lastRoute: { kind: "lan", url: LAN.url, rttMs: 5 } } });
});

test("a session that the service refuses ends here and in the car, and the drafts stay", async () => {
  const device = phone({ ...IMPORTED, ...ACCOUNT });
  const { data, engine } = await device.start();
  relay = () => ({ status: 401, body: { code: "UNAUTHORIZED" } });
  const { link } = engine.take({ kind: "account", machineId: "attic", name: "Attic" });
  await settle();
  expect(link.state().phase).toEqual({ name: "stopped", fault: { code: "UNAUTHORIZED" } });
  expect([data.session(), data.sessionExpired()]).toEqual([null, true]);
  await settle();
  expect(device.clearCar).toHaveBeenCalledTimes(1);
  expect(device.disk.has("ferryx_remote_token_account")).toBe(false);
  expect(device.disk.get("ferryx.chatDraft.a")).toBe(ACCOUNT["ferryx.chatDraft.a"]);
  engine.dispose();
});

test("a computer that refused this phone is connected once it was paired again", async () => {
  const { data, engine, target } = await phone(paired()).start();
  mockMachine.answer(({ headers }) => ({ status: headers.authorization === "Bearer new" ? 200 : 401 }));
  const held = engine.take(target());
  await settle();
  expect(held.link.state().phase).toEqual({ name: "stopped", fault: { code: "REPAIR_REQUIRED" } });
  const { computer } = data.hosts()[0]!;
  await data.savePaired("Attic", { ...computer!, deviceToken: "new" });
  held.update(target());
  await settle();
  expect(held.link.state().phase.name).toBe("connected");
  engine.dispose();
});

test("nothing reaches the core before the imported key is its own, and then the connection follows by itself", async () => {
  let used = "native-key";
  const { data, engine, target } = await phone(paired()).start({ key: async () => used, repairKey: async () => void (used = "phone-key") });
  const calls = jest.spyOn(mockMachine.core, "openTunnel");
  const { link } = engine.take(target());
  await settle();
  expect(link.state().phase).toEqual({ name: "paused", reason: "identity" });
  await expect(engine.forget("attic")).rejects.toMatchObject({ code: "IDENTITY_NOT_READY" });
  expect([mockMachine.probed, calls.mock.calls]).toEqual([[], []]);
  await data.retryIdentity();
  await settle();
  expect(link.state().phase.name).toBe("connected");
  engine.dispose();
});
