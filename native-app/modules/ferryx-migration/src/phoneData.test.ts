import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";

import { ACCOUNT_PREFIXES, type PairedComputer, PhoneData, SESSION_KEYS } from "./phoneData";
import { UpgradeStorage } from "./storage";

const RELAY = "https://relay.ferryx.dev";
const ATTIC = `${RELAY}/host/attic`;
const TOKEN = "ferryx_remote_token_account";
const sha256 = (text: string) => createHash("sha256").update(text).digest("hex");

const attic = {
  hostId: ATTIC, machineId: "attic", name: "Attic", displayName: "Attic", address: RELAY, relayOrigin: RELAY,
  transport: "relay", online: true, authStatus: "paired", deviceToken: "attic-1", lastSeenAt: 5, generation: "7",
  attachPublicKey: "attic-key", enrollmentEpoch: "3", homeOrigin: "https://eu.ferryx.dev", routeEpoch: 2, directHints: [],
};
const SIGNED_IN = {
  [TOKEN]: "account-1",
  "ferryx.account.tokenOrigin": RELAY,
  "ferryx.account.identity": JSON.stringify({ tokenHash: sha256("account-1"), origin: RELAY, accountId: "me" }),
  "ferryx.account.email": "me@example.com",
  "ferryx.account.last_target.x": "{}",
};
const TEXTS = {
  "ferryx.chatDraft.a": '{"text":"half a thought","attachments":[]}',
  "ferryx.referenceChat.queue:a": "[]",
  "ferryx.supervisorPane.outbox.bot": "[]",
  "ferryx.chat.composerStash:v1": "[]",
  "ferryx.chatDrafts.account": sha256("me"),
};
const ATTACH = { "idb:ferryx.account/ferryx.account.attachKey": '{"publicKey":"imported","privateKey":"s3cr3t"}' };
const INSTALLATION = { "ferryx.remote.installation-id": "phone-1" };

async function open(stored: Record<string, string>, coreKey: () => Promise<string> = async () => "imported") {
  const kept = new Map(Object.entries(stored));
  const record = jest.fn(async (entries: { key: string; value: string | undefined }[]) => {
    for (const { key, value } of entries) {
      if (value === undefined) kept.delete(key);
      else kept.set(key, value);
    }
  });
  const storage = new UpgradeStorage({ upgradeStoreRecord: record }, [...kept].map(([key, value]) => ({ key, value })));
  const clearCar = jest.fn(async () => undefined as void);
  const repairKey = jest.fn(async () => undefined as void);
  const data = await PhoneData.open(storage, {
    clearCar, repairKey,
    deviceName: "My phone", randomUUID: () => "new-id", sha256Hex: async (text) => sha256(text), attachPublicKey: coreKey,
  });
  // The writes without an answer are done once a later one is.
  const settle = () => storage.set({});
  const hosts = () => JSON.parse(kept.get("ferryx_remote_hosts")!) as { hosts: Record<string, Record<string, unknown>>; activeHostId: string | null };
  return { data, kept, record, settle, hosts, clearCar, repairKey };
}
const inventory = (...rows: { hostId: string }[]) => ({
  ferryx_remote_hosts: JSON.stringify({ hosts: Object.fromEntries(rows.map((row) => [row.hostId, row])), activeHostId: rows[0]?.hostId ?? null, discovering: false }),
});

describe("the account", () => {
  it("is the session the previous app stored, for the service that gave the token out", async () => {
    const { data } = await open({ ...SIGNED_IN, ...INSTALLATION });
    expect(data.session()).toEqual({ origin: RELAY, token: "account-1", deviceName: "My phone", installationId: "phone-1" });
    expect(await data.accountId()).toBe("me");
    expect((await open({ ...SIGNED_IN, "ferryx.account.origin": "https://other.example" })).data.session()).toBeNull();
    const replaced = await open({ ...SIGNED_IN, [TOKEN]: "account-2" });
    expect(await replaced.data.accountId()).toBeNull();
  });

  it("keeps the id of the phone, and makes one for a new phone", async () => {
    const { kept, data } = await open(SIGNED_IN);
    expect(kept.get("ferryx.remote.installation-id")).toBe("new-id");
    expect(data.session()?.installationId).toBe("new-id");
    expect((await open({ ...SIGNED_IN, "orca.remote.installation-id": " old-id " })).data.session()?.installationId).toBe("old-id");
  });

  it("loses only the session when the service ends it, and only for the token that was refused", async () => {
    const { data, kept, settle } = await open({ ...SIGNED_IN, ...TEXTS, ...INSTALLATION, ...inventory(attic) });
    const heard = jest.fn();
    data.subscribe(heard);
    data.sessionEnded({ token: "account-0" });
    expect([data.session() === null, data.sessionExpired()]).toEqual([false, false]);
    data.sessionEnded(data.session()!);
    expect(data.sessionExpired()).toBe(true);
    await settle();
    expect(heard).toHaveBeenCalledTimes(1);
    expect([...kept.keys()].sort()).toEqual([...Object.keys({ ...TEXTS, ...INSTALLATION }), "ferryx_remote_hosts"].sort());
  });

  it("does not use an ended session again in this run although its removal could not be stored, and says so", async () => {
    const warnings = jest.spyOn(console, "warn").mockImplementation(() => undefined);
    const { data, kept, record, settle } = await open({ ...SIGNED_IN, ...TEXTS, ...INSTALLATION });
    const heard = jest.fn();
    data.subscribe(heard);
    record.mockRejectedValueOnce(new Error("the disk is full"));
    data.sessionEnded(data.session()!);
    await settle();
    expect(kept.get(TOKEN)).toBe("account-1");
    expect([data.session(), await data.accountId(), data.sessionExpired()]).toEqual([null, null, true]);
    expect(heard).toHaveBeenCalledTimes(1);
    await data.signIn({ origin: RELAY, token: "account-2", accountId: "me" });
    expect([data.session()?.token, data.sessionExpired()]).toEqual(["account-2", false]);
    warnings.mockRestore();
  });

  it("loses the unsent texts too when the user signs out", async () => {
    const { data, kept } = await open({ ...SIGNED_IN, ...TEXTS, ...INSTALLATION });
    await data.signOut();
    expect([...kept.keys()]).toEqual(Object.keys(INSTALLATION));
  });

  it("keeps a link that waits to be confirmed until the sign-in, and never names its handle in the log", async () => {
    const warnings = jest.spyOn(console, "warn").mockImplementation(() => undefined);
    const link = { origin: RELAY, handle: "s3cr3t", email: "me@example.com", sentAt: 5 };
    const { data, kept, record, settle } = await open(INSTALLATION);
    data.keepPendingSignIn(link);
    await settle();
    expect((await open(Object.fromEntries(kept))).data.pendingSignIn()).toEqual(link);
    data.keepPendingSignIn(null);
    await settle();
    expect([...kept.keys()]).toEqual(Object.keys(INSTALLATION));
    data.keepPendingSignIn(link);
    await data.signIn({ origin: RELAY, token: "account-2", accountId: "me" });
    expect(data.pendingSignIn()).toBeNull();
    expect([...kept.values()].join()).not.toContain("s3cr3t");
    record.mockRejectedValueOnce(new Error("s3cr3t"));
    data.keepPendingSignIn(link);
    await settle();
    expect(warnings).toHaveBeenCalledTimes(1);
    expect(JSON.stringify(warnings.mock.calls)).not.toContain("s3cr3t");
    warnings.mockRestore();
  });

  it("signs the car out with the session, and with the account before", async () => {
    const { data, clearCar, settle } = await open({ ...SIGNED_IN, ...INSTALLATION });
    data.sessionEnded({ token: "account-0" });
    expect(clearCar).not.toHaveBeenCalled();
    data.sessionEnded({ token: "account-1" });
    await settle();
    expect(clearCar).toHaveBeenCalledTimes(1);
    await data.signIn({ origin: RELAY, token: "account-2", accountId: "me" });
    expect(data.sessionExpired()).toBe(false);
    await data.signIn({ origin: RELAY, token: "other-1", accountId: "other" });
    expect(clearCar).toHaveBeenCalledTimes(3);
    await data.signOut();
    expect(clearCar).toHaveBeenCalledTimes(4);
  });

  it("signs out although the car's credentials could not be cleared", async () => {
    const warnings = jest.spyOn(console, "warn").mockImplementation(() => undefined);
    const { data, clearCar } = await open({ ...SIGNED_IN, ...INSTALLATION });
    clearCar.mockRejectedValue(new Error("s3cr3t"));
    await data.signOut();
    expect(data.session()).toBeNull();
    expect(JSON.stringify(warnings.mock.calls)).toContain("The car");
    expect(JSON.stringify(warnings.mock.calls)).not.toContain("s3cr3t");
    warnings.mockRestore();
  });

  it("gives unsent texts to the same account or to the first one, never to another", async () => {
    const other = { origin: RELAY, token: "other-1", accountId: "other" };
    const { data, kept } = await open({ ...TEXTS, ...INSTALLATION });
    await data.signIn({ origin: RELAY, token: "account-2", accountId: "me" });
    expect(kept.has("ferryx.chatDraft.a")).toBe(true);
    expect(await data.accountId()).toBe("me");
    await data.signIn(other);
    expect(Object.keys(TEXTS).filter((key) => kept.has(key))).toEqual(["ferryx.chatDrafts.account"]);
    const { "ferryx.chatDrafts.account": _, ...unowned } = TEXTS;
    const first = await open({ ...unowned, ...INSTALLATION });
    await first.data.signIn(other);
    expect(first.kept.has("ferryx.chatDraft.a")).toBe(true);
  });

  it("keeps the address of the account as long as its session", async () => {
    const { data, kept, settle } = await open({ ...SIGNED_IN, ...INSTALLATION });
    expect(data.accountEmail()).toBe("me@example.com");
    await data.signIn({ origin: RELAY, token: "other-1", accountId: "other", email: "other@example.com" });
    expect(kept.get("ferryx.account.email")).toBe("other@example.com");
    data.sessionEnded({ token: "other-1" });
    expect(data.accountEmail()).toBeNull();
    await settle();
    expect(kept.has("ferryx.account.email")).toBe(false);
  });

  it("signs in to the service that was chosen before", async () => {
    const { data } = await open({ ...INSTALLATION, "ferryx.account.origin": "https://account.example" });
    expect(data.accountOrigin()).toBe("https://account.example");
    expect((await open(INSTALLATION)).data.accountOrigin()).toBe(RELAY);
  });

  it("names the same keys as the store does", () => {
    const list = JSON.parse(readFileSync(join(__dirname, "../../../../crates/ferryx-mobile-ffi/src/upgrade_store/keys.json"), "utf8")) as
      { exported: { key?: string; prefix?: string; scope?: string }[] };
    const ofAccount = list.exported.filter(({ scope }) => scope === "session" || scope === "account");
    expect([...SESSION_KEYS, ...ACCOUNT_PREFIXES]).toEqual(ofAccount.map(({ key, prefix }) => key ?? prefix));
  });
});

describe("the session that was open last", () => {
  const key = (scope: string, origin = RELAY) => `ferryx.account.last_target.v2.${encodeURIComponent(origin)}.${scope}`;
  const old = { machineId: "attic", workspaceId: "w1", worktreeSlug: "fix", worktreeLabel: "Fix", worktreePath: "/w/fix", sessionId: "s1" };
  const expected = { machineId: "attic", workspaceId: "w1", worktreeSlug: "fix", worktreeLabel: "Fix", sessionId: "s1" };

  it.each([
    ["plain", JSON.stringify(old)],
    ["with the mark of its cache", JSON.stringify({ accountCacheIntent: 1, id: "a", value: JSON.stringify(old) })],
  ])("is the one the previous app stored %s", async (_name, stored) => {
    const { data } = await open({ ...SIGNED_IN, [key("s-hash")]: stored, [key("empty")]: "" });
    expect(data.lastTarget()).toEqual(expected);
  });

  it("is not taken from another account service or from a damaged record", async () => {
    const { data } = await open({ ...SIGNED_IN, [key("s", "https://other.example")]: JSON.stringify(old), [key("b")]: '{"machineId":"attic"}', [key("c")]: "{" });
    expect(data.lastTarget()).toBeNull();
  });

  it("replaces the older one and goes with the account", async () => {
    const { data, kept, settle } = await open({ ...SIGNED_IN, ...INSTALLATION, [key("s-hash")]: JSON.stringify(old) });
    data.setLastTarget({ ...expected, sessionId: "s2" });
    await settle();
    expect(data.lastTarget()?.sessionId).toBe("s2");
    expect(kept.has(key("s-hash"))).toBe(false);
    await data.signOut();
    expect(data.lastTarget()).toBeNull();
  });
});

describe("the key of this phone", () => {
  let warnings: jest.SpyInstance;
  beforeEach(() => void (warnings = jest.spyOn(console, "warn").mockImplementation(() => undefined)));
  afterEach(() => {
    expect(JSON.stringify(warnings.mock.calls)).not.toMatch(/s3cr3t|imported/);
    warnings.mockRestore();
  });
  it("is ready only when the core holds the imported one", async () => {
    expect((await open(ATTACH)).data.attachIdentity()).toBe("ready");
    expect((await open({})).data.attachIdentity()).toBe("ready");
    expect((await open(ATTACH, async () => "another")).data.attachIdentity()).toBe("importing");
    const locked = async () => Promise.reject(new Error("s3cr3t"));
    expect((await open(ATTACH, locked)).data.attachIdentity()).toBe("importing");
  });

  it("becomes ready in the same run once it could be repaired, and says so once", async () => {
    let used = "another";
    const { data, repairKey } = await open(ATTACH, async () => used);
    const heard = jest.fn();
    data.subscribe(heard);
    repairKey.mockRejectedValueOnce(Object.assign(new Error("s3cr3t"), { tag: "KeyUnavailable" }));
    await data.retryIdentity();
    await data.retryIdentity();
    expect([data.attachIdentity(), heard.mock.calls.length]).toEqual(["importing", 0]);
    repairKey.mockImplementation(async () => void (used = "imported"));
    await Promise.all([data.retryIdentity(), data.retryIdentity()]);
    expect([data.attachIdentity(), heard.mock.calls.length]).toEqual(["ready", 1]);
    // Tunnels can be open now, and the key must not change below them.
    repairKey.mockClear();
    await data.retryIdentity();
    expect(repairKey).not.toHaveBeenCalled();
  });
});

describe("paired computers", () => {
  const ROUTE = `ferryx.remote.directCandidates.${ATTIC}`;
  const lan = { type: "lan", url: "https://192.168.0.9:7443", priority: 30 } as const;

  it("reads them as the previous app stored them", async () => {
    const shed = { machineId: "shed", relayOrigin: RELAY, displayName: "Shed", directHints: [] };
    const { data } = await open({
      ...inventory(attic, { ...shed, hostId: "old-shed" }),
      [ROUTE]: JSON.stringify({ v: 1, candidates: [lan, { type: "relay", url: RELAY }], cachedDirectRoute: { origin: lan.url, kind: "lan", rttMs: 4, observedAtMs: 9 } }),
      "ferryx_remote_token_old-shed": "shed-1",
    });
    expect(data.hosts()).toEqual([
      {
        hostId: ATTIC, name: "Attic", active: true,
        computer: {
          hostId: ATTIC, machineId: "attic", deviceToken: "attic-1", relayOrigin: RELAY, homeOrigin: "https://eu.ferryx.dev", routeEpoch: 2,
          attachPublicKey: "attic-key", enrollmentEpoch: "3", hints: [lan], lastRoute: { kind: "lan", url: lan.url, rttMs: 4, at: 9 },
        },
      },
      expect.objectContaining({ hostId: `${RELAY}/host/shed`, name: "Shed", computer: expect.objectContaining({ deviceToken: "shed-1" }) }),
    ]);
  });

  it("reads the one pairing of an early version, and one without a relay by its address", async () => {
    const row = { hostId: "garage", name: "Garage", address: lan.url, transport: "mdns", authStatus: "paired", online: false, deviceToken: "garage-1" };
    const [host] = (await open({ ferryx_remote_hosts: JSON.stringify(row) })).data.hosts();
    expect(host).toMatchObject({ active: true, computer: { machineId: "garage", hints: [lan] } });
    const revoked = (await open(inventory({ ...row, deviceToken: null } as never))).data.hosts();
    expect(revoked).toMatchObject([{ name: "Garage", computer: null }]);
    expect((await open({ ferryx_remote_hosts: "{damaged" })).data.hosts()).toEqual([]);
  });

  it("changes only what was learned and keeps the rest of the row", async () => {
    const { data, hosts, kept, settle } = await open(inventory(attic));
    data.setTransport(ATTIC, "direct");
    data.replaceHints(ATTIC, [lan]);
    data.rememberRoute(ATTIC, { kind: "lan", url: lan.url, rttMs: 4, at: 9 });
    data.rememberHome(ATTIC, null);
    await settle();
    const { homeOrigin: _, routeEpoch: __, ...rest } = attic;
    expect(hosts().hosts[ATTIC]).toEqual({ ...rest, directHints: [lan] });
    expect(JSON.parse(kept.get(ROUTE)!)).toEqual({
      v: 1, candidates: [lan], transportPreference: "direct", cachedDirectRoute: { origin: lan.url, kind: "lan", rttMs: 4, observedAtMs: 9 },
    });
    expect([data.transport(ATTIC), data.transport("new")]).toEqual(["direct", "auto"]);
    data.replaceHints(ATTIC, []);
    expect(data.hosts()[0]!.computer).not.toHaveProperty("lastRoute");
  });

  it("replaces a token only once it is stored, and never a newer one", async () => {
    const { data, hosts, kept, record } = await open(inventory(attic));
    record.mockRejectedValueOnce(new Error("full"));
    await expect(data.replaceToken(ATTIC, "attic-1", "attic-2")).rejects.toThrow("full");
    expect(data.hosts()[0]!.computer!.deviceToken).toBe("attic-1");
    await data.replaceToken(ATTIC, "attic-1", "attic-2");
    expect([hosts().hosts[ATTIC]!.deviceToken, kept.get(`ferryx_remote_token_${ATTIC}`)]).toEqual(["attic-2", "attic-2"]);
    await expect(data.replaceToken(ATTIC, "attic-1", "attic-3")).rejects.toThrow("meanwhile");
    expect(data.hosts()[0]!.computer!.deviceToken).toBe("attic-2");
  });

  it("adds, opens and forgets a computer", async () => {
    const { data, hosts, kept } = await open({});
    const computer: PairedComputer = { hostId: ATTIC, machineId: "attic", deviceToken: "t", relayOrigin: RELAY, attachPublicKey: "k", enrollmentEpoch: "1", hints: [lan] };
    await data.savePaired("Attic", computer);
    await data.setActiveHost(ATTIC);
    expect(data.hosts()).toEqual([{ hostId: ATTIC, name: "Attic", active: true, computer }]);
    expect(hosts().hosts[ATTIC]).toMatchObject({ address: RELAY, authStatus: "paired", displayName: "Attic" });
    await data.forgetHost(ATTIC);
    expect([...kept.keys()].filter((key) => key.includes("attic"))).toEqual([]);
    expect(hosts()).toMatchObject({ hosts: {}, activeHostId: null });
  });
});

it("keeps the approver of the previous app, and writes a new one as that app reads it", async () => {
  const { data, kept } = await open({ "ferryx.vaultApprover": '{"id":"approver-1","publicKey":"key"}' });
  expect(data.preference("vaultApprover")).toEqual({ id: "approver-1", publicKey: "key" });
  await data.setPreference("vaultApprover", { id: "approver-2", publicKey: "other" });
  expect(JSON.parse(kept.get("ferryx.vaultApprover")!)).toEqual({ id: "approver-2", publicKey: "other" });
  await data.setPreference("vaultApprover", null);
  expect([kept.has("ferryx.vaultApprover"), data.preference("vaultApprover")]).toEqual([false, null]);
});

it("keeps the alert registrations as the previous app does, until the account or the computer goes", async () => {
  const of = (hostId: string) => ({
    [`ferryx.remote.phoneAlerts.${hostId}`]: "1", [`ferryx.remote.pushGrant.${hostId}`]: `grant-${hostId}`,
    [`ferryx.remote.phoneAlertPrefs.${hostId}`]: '{"phoneFinishedMode":"everyTurn","phoneLoudness":{"error":"passive","finished":"shout"}}',
  });
  const { data, kept } = await open({
    ...SIGNED_IN, ...INSTALLATION, ...of("studio"), ...of(ATTIC), "ferryx.settings.notifications:v1": '{"privacySilence":false,"volume":3}',
    ferryx_remote_hosts: JSON.stringify({ activeHostId: null, hosts: { [ATTIC]: { hostId: ATTIC, name: "Attic" } } }),
  });
  expect(data.alertHosts().sort()).toEqual([ATTIC, "studio"].sort());
  expect(data.alerts("studio")).toEqual({ on: true, grant: "grant-studio", token: null });
  expect(data.alertChoices("studio")).toEqual({
    phoneNeedsInput: true, phoneFinishedMode: "everyTurn", phoneErrorEnabled: true, phoneLoudness: { decision: null, finished: null, error: "passive" },
  });
  await data.setAlerts("studio", { on: false, grant: "grant-studio", token: null });
  expect(kept.has("ferryx.remote.phoneAlerts.studio")).toBe(false);
  await data.setPrivacySilence(true);
  expect(JSON.parse(kept.get("ferryx.settings.notifications:v1")!)).toEqual({ privacySilence: true, volume: 3 });
  await data.signOut();
  expect(data.alertHosts()).toEqual([ATTIC]);
  await data.forgetHost(ATTIC);
  expect([...kept.keys()].filter((key) => /alert|push/i.test(key))).toEqual([]);
});

it("reads and writes settings and drafts as the previous app does", async () => {
  const draft = `ferryx.chatDraft.${encodeURIComponent(JSON.stringify([ATTIC, "session:s1", ""]))}`;
  const { data, kept } = await open({
    "ferryx.remote.terminalFontSize": "14.5", "ferryx.remote.keepScreenOn": "true", "ferryx.remote.directPath": "0",
    "ferryx.mobile.favoriteModels.v1": '["a",1]', "ferryx.mobile.keyDockConfig:v1": '{"version":1}', [draft]: '{"text":"hi","attachments":[{"attachmentId":"1"}]}',
  });
  expect([data.preference("terminalFontSize"), data.preference("keepScreenOn"), data.preference("terminalInputMode"), data.directPath()])
    .toEqual([14.5, true, "direct", false]);
  expect(data.preference("favoriteModels")).toEqual(["a"]);
  await data.setPreference("terminalFontSize", null);
  await data.setPreference("keepScreenOn", false);
  expect(data.preference("keyDock")).toBe('{"version":1}');
  await data.setPreference("keyDock", '{"version":1,"favorites":[]}');
  expect(kept.get("ferryx.mobile.keyDockConfig:v1")).toBe('{"version":1,"favorites":[]}');
  expect([kept.has("ferryx.remote.terminalFontSize"), kept.get("ferryx.remote.keepScreenOn")]).toEqual([false, "false"]);
  const target = { hostId: ATTIC, sessionId: "s1" };
  expect(data.draft(target)).toEqual({ text: "hi", attachments: [{ attachmentId: "1" }] });
  await data.setDraft(target, { text: "", attachments: [] });
  expect(kept.has(draft)).toBe(false);
  expect(data.draft({ hostId: ATTIC, supervisorId: "b" })).toEqual({ text: "", attachments: [] });
});

test("keeps what the previous app stored about mail, and writes it the same way", async () => {
  const stored = '{"provider":"byok","defaultTargetLang":"ko","alwaysTranslateFrom":["ja"]}';
  const { data, kept } = await open({ "ferryx.mail.onboardingCompleted": "true", "ferryx.mail.translationConfig": stored });
  expect([data.preference("mailTourDone"), data.preference("mailTranslation")]).toEqual([true, JSON.parse(stored)]);
  await data.setPreference("mailTranslation", { provider: "skip", defaultTargetLang: "en", alwaysTranslateFrom: [] });
  expect(kept.get("ferryx.mail.translationConfig")).toBe('{"provider":"skip","defaultTargetLang":"en","alwaysTranslateFrom":[]}');
});
