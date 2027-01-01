// A phone with version 1.4.0 gets this app: its data is taken over by the real store, and its computers
// are reached through the real Rust core with the key they know, on both paths, without pairing again.
// It runs like realCore.check.ts.
import { createHash, generateKeyPairSync } from "node:crypto";
import { cpSync, writeFileSync } from "node:fs";
import { join } from "node:path";

import { migrate, PhoneData } from "../../../../modules/ferryx-migration";
import { type Databases, runPage } from "../../../../modules/ferryx-migration/src/testing/oldPage";
import type { KeyRule, Opened, StoreEntry, TakeOverPlan, UpgradeStore, WebSnapshot } from "../../../../modules/ferryx-migration/src/store";
import type { Engine } from "../../engine";
import { fakeApp } from "../../testing/fakes";
import type { Target } from "../../types";
import { createEngine, networkOf } from "../index";
import { accountFetch, coreHost, directory, endAll, freePort, httpFetch, machineKey, makeMachine, nodeCrypto as mockCrypto, reach, startDirect, startRelay } from "./peers";

let mockCore: ReturnType<typeof coreHost>["core"];
jest.mock("../native", () => ({
  loadNative: () => ({
    core: mockCore,
    crypto: mockCrypto,
    createPeerConnection: () => {
      throw new Error("no WebRTC here");
    },
  }),
}));

const DRAFT = { hostId: "den", sessionId: "s1" };
const ATTACH_KEY = "idb:ferryx.account/ferryx.account.attachKey";

/** A key pair as the page of 1.4.0 makes and keeps it. */
function pageKey() {
  const { d, x } = generateKeyPairSync("x25519").privateKey.export({ format: "jwk" });
  const text = (part: string) => Buffer.from(part, "base64url").toString("base64");
  return { publicKey: text(x!), privateKey: text(d!) };
}

/** What 1.4.0 left behind: an account, one computer paired straight and one through a relay. */
function pageOf140(key: ReturnType<typeof pageKey>, direct: string, relay: string) {
  const row = { machineId: "test-peer", authStatus: "paired", deviceToken: "device", attachPublicKey: machineKey, enrollmentEpoch: "1", online: true };
  const hosts = {
    den: { ...row, hostId: "den", displayName: "Den", transport: "mdns", address: `http://${direct}`, directHints: [{ type: "lan", url: `http://${direct}`, priority: 30 }] },
    [`${relay}/host/test-peer`]: { ...row, hostId: `${relay}/host/test-peer`, displayName: "Attic", transport: "relay", address: relay, relayOrigin: relay, directHints: [] },
  };
  const storage: Record<string, string> = {
    ferryx_remote_token_account: "session",
    "ferryx.account.tokenOrigin": relay,
    "ferryx.account.origin": relay,
    "ferryx.remote.installation-id": "phone-1",
    "ferryx.remote.directPath": "0",
    "ferryx.account.machine_attach_key_pin.test-peer": JSON.stringify({ enrollmentEpoch: "1", attachPublicKey: machineKey }),
    ferryx_remote_hosts: JSON.stringify({ hosts, activeHostId: "den", discovering: false }),
  };
  const databases: Databases = { "ferryx.account": { keys: { "ferryx.account.attachKey": key } } };
  return { storage, databases };
}
type Page = ReturnType<typeof pageOf140>;

/** The generated bindings of the store, over the process that has it. */
async function bindingsOf({ store }: ReturnType<typeof coreHost>): Promise<UpgradeStore> {
  const rules = await store<KeyRule[]>("rules");
  const page = (snapshot: WebSnapshot | undefined) => ({ page: snapshot && { ...snapshot, edit: Number(snapshot.edit) } });
  return {
    TakeOverChoice: { Nothing: 0, Copy: 1, WithoutMissing: 2, Fresh: 3 },
    upgradeStoreRules: () => rules,
    async upgradeStoreOpen() {
      const opened = await store<Omit<Opened, "copySavedAt"> & { copySavedAt: number | null }>("open");
      return { ...opened, copySavedAt: opened.copySavedAt === null ? undefined : BigInt(opened.copySavedAt) };
    },
    upgradeStorePlanTakeOver: (snapshot) => store<TakeOverPlan>("plan", page(snapshot)),
    upgradeStoreStageBlob: async () => {
      throw new Error("this phone has no theme pictures");
    },
    async upgradeStoreTakeOver(snapshot, choice) {
      expect(choice).toBe(0);
      await store("takeOver", page(snapshot));
    },
    upgradeStoreAddPins: () => store("addPins"),
    upgradeStoreEntries: () => store<StoreEntry[]>("entries"),
    upgradeStoreRecord: (entries) => store("record", { entries }),
  };
}

/** A start of this app on the phone whose files are in `home`. */
async function startApp(home: string, page: Page) {
  const host = coreHost(home);
  mockCore = host.core;
  const store = await bindingsOf(host);
  const migration = await migrate(store, (request) => runPage(request, page.storage, page.databases));
  if (migration.state !== "ready") throw new Error(`the take-over stopped: ${migration.notice}`);
  expect([migration.notice, migration.machineKeysPending]).toEqual([null, false]);
  const data = await PhoneData.open(migration.storage, {
    deviceName: "Phone",
    randomUUID: () => "another-phone",
    sha256Hex: async (text) => createHash("sha256").update(text).digest("hex"),
    attachPublicKey: () => host.core.attachPublicKey(),
    repairKey: async () => void (await host.store("open")),
    clearCar: async () => {},
  });
  const engine = createEngine({ access: data, hosts: data, network: networkOf(null), app: fakeApp().port, clientBuild: "check" });
  engines.push(engine);
  const target = (name: string): Target => ({ kind: "paired", name, computer: data.hosts().find((saved) => saved.name === name)!.computer! });
  const close = async () => {
    engine.dispose();
    await host.end();
  };
  return { host, data, engine, target, close };
}

const engines: Engine[] = [];
const asked: string[] = [];
beforeAll(async () => {
  await makeMachine();
  // The allocation of a pairing names what it wants in its query; everything else is the account's.
  globalThis.fetch = ((url: string, init?: RequestInit) => {
    asked.push(url);
    return url.endsWith("?e2e=1") ? httpFetch(url, init) : accountFetch(url, init);
  }) as typeof fetch;
});
afterEach(() => {
  for (const engine of engines.splice(0)) engine.dispose();
});
afterAll(endAll);

async function report(engine: Engine, target: Target, text: string) {
  const { link, release } = engine.take(target);
  await reach(link, "connected");
  await link.connection()!.fetch("/report", { method: "POST", body: text });
  const { route } = link.connection()!;
  release();
  return route;
}

async function setup() {
  const home = directory();
  // 1.4.0 had a key of its own in the Rust core too, for the car. No computer was paired with it.
  const before = coreHost(home);
  const native = await before.core.attachPublicKey();
  await before.end();
  const key = pageKey();
  const bound = join(directory(), "keys");
  writeFileSync(bound, key.publicKey);
  const direct = await startDirect("127.0.0.1:0", bound);
  const relay = await startRelay(await freePort(), bound);
  return { home, native, key, direct, relay, page: pageOf140(key, direct.address, relay.origin) };
}

test("the computers of 1.4.0 are reached with its key, straight and through the relay, without pairing again", async () => {
  const t = await setup();
  const { host, data, engine, target } = await startApp(t.home, t.page);
  expect(await host.core.attachPublicKey()).toBe(t.key.publicKey);
  expect(t.key.publicKey).not.toBe(t.native);
  expect(data.attachIdentity()).toBe("ready");

  asked.length = 0;
  expect(await report(engine, target("Den"), "to the den")).toBe("lan");
  await t.direct.line(/REPORT direct to the den/);
  expect(await report(engine, target("Attic"), "to the attic")).toBe("relay");
  await t.relay.machine.line(/REPORT relay to the attic/);
  // Only the allocation of the relay session was asked for: no account call, and no pairing.
  expect(asked.map((url) => new URL(url).pathname.startsWith("/api/v1/attach/session"))).toEqual([true]);

  const exchanges = () => [...t.direct.log, ...t.relay.machine.log].filter((line) => line.startsWith("PAIR EXCHANGE"));
  expect(exchanges()).toEqual([]);

  expect(data.session()).toMatchObject({ token: "session", origin: t.relay.origin, installationId: "phone-1" });
  expect(await report(engine, { kind: "account", machineId: "test-peer", name: "Attic" }, "for the account")).toBe("relay");
  await t.relay.machine.line(/REPORT relay for the account/);
  // The account is the one that redeems a grant, so the computer does tell of an exchange.
  expect(exchanges()).toEqual(["PAIR EXCHANGE relay"]);
  expect([...t.direct.log, ...t.relay.machine.log].filter((line) => line.includes("REFUSED"))).toEqual([]);
}, 60_000);

test("the former key of the Rust core is refused by the same computers", async () => {
  const t = await setup();
  const former = directory();
  cpSync(t.home, former, { recursive: true });
  const { engine, target } = await startApp(t.home, t.page);
  // The same records, but a core that did not take the key over.
  const unchanged = coreHost(former);
  mockCore = unchanged.core;
  expect(await unchanged.core.attachPublicKey()).toBe(t.native);
  const den = engine.take(target("Den"));
  await reach(den.link, "stopped");
  expect(den.link.state().phase).toEqual({ name: "stopped", fault: { code: "REPAIR_REQUIRED" } });
  expect(t.direct.log).toContain("REFUSED ATTACH_KEY_NOT_BOUND");
  const attic = engine.take(target("Attic"));
  await t.relay.machine.line(/REFUSED ATTACH_KEY_NOT_BOUND/);
  expect(attic.link.connection()).toBeNull();
  expect([...t.direct.log, ...t.relay.machine.log].filter((line) => line.startsWith("REPORT"))).toEqual([]);
}, 60_000);

test("going back to the previous app and returning keeps the key, the pairing and what was written on both sides", async () => {
  const t = await setup();
  const first = await startApp(t.home, t.page);
  expect(await report(first.engine, first.target("Den"), "before")).toBe("lan");
  const link = { origin: "https://account.test", handle: "a-credential", email: "me@example.com", sentAt: 5 };
  first.data.keepPendingSignIn(link);
  await first.data.setDraft(DRAFT, { text: "from the new app", attachments: [] });
  await first.close();
  const restarted = await startApp(t.home, t.page);
  expect(restarted.data.pendingSignIn()).toEqual(link);
  await restarted.close();

  // The page of the previous app takes everything, works on it, and copies it to the store.
  const old = coreHost(t.home);
  const entriesOf = (storage: Record<string, string>) => Object.entries(storage).map(([key, value]) => ({ key, value }));
  const taken = await old.store<{ id: string; edit: number; entries: { key: string; value: string }[] }>("pageBegins", { page: { entries: entriesOf(t.page.storage) } });
  expect(JSON.stringify(taken)).not.toContain(link.handle);
  await old.store("pageOwns", { id: taken.id });
  const values = Object.fromEntries(taken.entries.map(({ key, value }) => [key, value]));
  expect(JSON.parse(values[ATTACH_KEY]!)).toEqual(t.key);
  const draft = Object.keys(values).find((key) => key.startsWith("ferryx.chatDraft."))!;
  expect(values[draft]).toContain("from the new app");
  values[draft] = JSON.stringify({ text: "from the previous app", attachments: [] });
  await old.store("pageExports", { page: { id: taken.id, edit: taken.edit + 1, entries: entriesOf(values) } });
  await old.end();

  const { [ATTACH_KEY]: key, ...storage } = values;
  const page: Page = { storage: { ...storage, "ferryx.upgrade.mark": `${taken.id}:${taken.edit + 1}` }, databases: { "ferryx.account": { keys: { "ferryx.account.attachKey": JSON.parse(key!) } } } };
  const again = await startApp(t.home, page);
  expect(again.data.draft(DRAFT).text).toBe("from the previous app");
  expect(await again.host.core.attachPublicKey()).toBe(t.key.publicKey);
  expect(await report(again.engine, again.target("Den"), "after")).toBe("lan");
  expect(await report(again.engine, again.target("Attic"), "after")).toBe("relay");
  expect(t.direct.log.filter((line) => line.startsWith("REPORT"))).toEqual(["REPORT direct before", "REPORT direct after"]);
  expect([...t.direct.log, ...t.relay.machine.log].filter((line) => line.startsWith("PAIR EXCHANGE"))).toEqual([]);
}, 60_000);
