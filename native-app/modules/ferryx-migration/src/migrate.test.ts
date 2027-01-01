import { migrate, MIGRATION_NOTICES } from "./migrate";
import type { OldOriginAnswer, OldOriginRequest } from "./oldOrigin";
import type { StoreEntry, UpgradeStore, WebSnapshot } from "./store";

const TOKEN = "ferryx_remote_token_account";
const BACKGROUND = "idb:ferryx.themeBackgrounds/dusk";
const SECRET = "s3cr3t-token";
const RULES = [{ key: TOKEN, prefix: undefined }];

/** Behaves like the Rust store as far as this module can see: durable values and the marks. */
class FakeStore implements UpgradeStore {
  values = new Map<string, string>();
  backgrounds = new Map<string, string>();
  needsWebExport = true;
  unreadable = false;
  imported = false;
  failures = 0;
  pinsPending = false;
  wanted: string[] = [];
  failing: Partial<Record<keyof UpgradeStore, unknown>> = {};
  calls: string[] = [];

  private call(name: keyof UpgradeStore): void {
    this.calls.push(name);
    if (name in this.failing) throw this.failing[name];
  }
  upgradeStoreRules() {
    this.call("upgradeStoreRules");
    return RULES;
  }
  async upgradeStoreOpen() {
    this.call("upgradeStoreOpen");
    return { needsWebExport: this.needsWebExport, unreadable: this.unreadable };
  }
  async upgradeStoreImportWeb({ entries }: WebSnapshot) {
    this.call("upgradeStoreImportWeb");
    for (const { key, value } of entries) if (value !== undefined) this.values.set(key, value);
    return this.wanted;
  }
  async upgradeStoreImportWebBlob(key: string, _value: string, data: string) {
    this.call("upgradeStoreImportWebBlob");
    this.backgrounds.set(key, data);
  }
  async upgradeStoreFinishImport(webUnread: boolean) {
    this.call("upgradeStoreFinishImport");
    this.failures = webUnread ? this.failures + 1 : 0;
    const waiting = webUnread && this.failures < 5;
    this.imported ||= !waiting;
    this.needsWebExport = waiting;
    return {
      signedIn: this.values.has(TOKEN), pinsPending: this.pinsPending,
      webWaiting: waiting, webGivenUp: webUnread && !waiting,
    };
  }
  async upgradeStoreEntries(): Promise<StoreEntry[]> {
    this.call("upgradeStoreEntries");
    return [...this.values].map(([key, value]) => ({ key, value }));
  }
  async upgradeStoreRecord() {
    this.call("upgradeStoreRecord");
  }
}

const EMPTY: OldOriginAnswer = { cursor: null, session: null, entries: [], unread: [], data: null };
const old: OldOriginAnswer = {
  ...EMPTY,
  entries: [{ key: TOKEN, value: SECRET }, { key: BACKGROUND, value: "{}" }],
};
const page = async (request: OldOriginRequest): Promise<OldOriginAnswer> =>
  "background" in request ? { ...EMPTY, data: "cG5n" } : old;
const unreadable = async (): Promise<OldOriginAnswer> => {
  throw new Error(`page failed at ${SECRET}`);
};

describe("taking over the previous app's data", () => {
  let warnings: jest.SpyInstance;
  beforeEach(() => {
    warnings = jest.spyOn(console, "warn").mockImplementation(() => undefined);
  });
  afterEach(() => {
    expect(JSON.stringify(warnings.mock.calls)).not.toContain(SECRET);
    warnings.mockRestore();
  });

  it("uses the bridge's copy without opening the old origin", async () => {
    const store = new FakeStore();
    store.needsWebExport = false;
    store.values.set(TOKEN, SECRET);
    const read = jest.fn(page);
    const result = await migrate(store, read);
    expect(result).toMatchObject({ state: "ready", session: "confirmed", notice: null });
    expect(result.state === "ready" && result.storage.get(TOKEN)).toBe(SECRET);
    expect(read).not.toHaveBeenCalled();
  });

  it("reads the old origin once for a user who skipped the bridge", async () => {
    const store = new FakeStore();
    store.wanted = [BACKGROUND];
    const read = jest.fn(page);
    expect(await migrate(store, read)).toMatchObject({ state: "ready", session: "confirmed", notice: null });
    expect(read.mock.calls).toEqual([[{ rules: RULES }], [{ background: BACKGROUND }]]);
    expect(store.backgrounds.get(BACKGROUND)).toBe("cG5n");
    await migrate(store, read);
    expect(read).toHaveBeenCalledTimes(2);
  });

  it("asks to sign in again while the old origin cannot be read, and takes it once it can", async () => {
    const store = new FakeStore();
    for (let start = 0; start < 2; start += 1) {
      expect(await migrate(store, unreadable)).toMatchObject({ state: "ready", session: "none", notice: "signInAgain" });
    }
    expect(MIGRATION_NOTICES.signInAgain).toContain("Mail on this phone is still here");
    expect(await migrate(store, page)).toMatchObject({ state: "ready", session: "confirmed", notice: null });
  });

  it("does not trust the stored session, and says so, while the old origin is unread", async () => {
    const store = new FakeStore();
    store.values.set(TOKEN, SECRET);
    expect(await migrate(store, unreadable)).toMatchObject({ session: "unconfirmed", notice: "olderChangesWait" });
  });

  it("stops asking after the last attempt, says it once and goes on", async () => {
    const store = new FakeStore();
    store.values.set(TOKEN, SECRET);
    for (let start = 1; start < 5; start += 1) await migrate(store, unreadable);
    expect(await migrate(store, unreadable)).toMatchObject({ session: "unconfirmed", notice: "olderChangesLost" });
    const read = jest.fn(unreadable);
    expect(await migrate(store, read)).toMatchObject({ session: "confirmed", notice: null });
    expect(read).not.toHaveBeenCalled();
  });

  it("takes what could be read and asks again for the rest", async () => {
    const store = new FakeStore();
    const partly = async () => ({ ...old, unread: ["idb:ferryx.account/"] });
    expect(await migrate(store, partly)).toMatchObject({ session: "unconfirmed", notice: "olderChangesWait" });
    expect(store.values.get(TOKEN)).toBe(SECRET);
    expect(store.needsWebExport).toBe(true);
  });

  it("starts without the machine keys it could not save, and reports them", async () => {
    const store = new FakeStore();
    store.pinsPending = true;
    expect(await migrate(store, page)).toMatchObject({ state: "ready", session: "confirmed", machineKeysPending: true });
  });

  it("says nothing on a new phone", async () => {
    const empty = async () => ({ ...EMPTY });
    expect(await migrate(new FakeStore(), empty)).toMatchObject({ state: "ready", session: "none", notice: null });
  });

  it("asks to sign in again when the copy was damaged", async () => {
    const store = new FakeStore();
    store.needsWebExport = false;
    store.unreadable = true;
    expect(await migrate(store, unreadable)).toMatchObject({ state: "ready", notice: "signInAgain" });
  });

  it("goes on without a background it cannot read", async () => {
    const store = new FakeStore();
    store.wanted = [BACKGROUND];
    const read = (request: OldOriginRequest) => ("background" in request ? unreadable() : page(request));
    expect(await migrate(store, read)).toMatchObject({ state: "ready", session: "confirmed", notice: null });
  });

  it.each([
    ["NewerFormat", "newerVersion"],
    ["KeyUnavailable", "locked"],
    ["Storage", "storageFailed"],
  ])("changes nothing when the store answers %s", async (tag, notice) => {
    const store = new FakeStore();
    store.failing.upgradeStoreOpen = Object.assign(new Error(SECRET), { tag });
    expect(await migrate(store, page)).toEqual({ state: "blocked", notice });
    expect(store.calls).toEqual(["upgradeStoreOpen"]);
  });

  it.each(["upgradeStoreImportWeb", "upgradeStoreFinishImport", "upgradeStoreEntries"] as const)(
    "completes the import once at the next start after it stopped at %s",
    async (step) => {
      const store = new FakeStore();
      store.failing[step] = Object.assign(new Error(SECRET), { tag: "Storage" });
      expect(await migrate(store, page)).toMatchObject({ state: "blocked" });
      store.failing = {};
      expect(await migrate(store, page)).toMatchObject({ state: "ready", session: "confirmed", notice: null });
      const read = jest.fn(page);
      await migrate(store, read);
      expect(read).not.toHaveBeenCalled();
    },
  );
});
