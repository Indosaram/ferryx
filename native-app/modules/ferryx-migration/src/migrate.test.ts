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
  async upgradeStoreFinishImport() {
    this.call("upgradeStoreFinishImport");
    const alreadyImported = this.imported;
    this.imported = true;
    this.needsWebExport = false;
    return { signedIn: this.values.has(TOKEN), alreadyImported };
  }
  async upgradeStoreEntries(): Promise<StoreEntry[]> {
    this.call("upgradeStoreEntries");
    return [...this.values].map(([key, value]) => ({ key, value }));
  }
  async upgradeStoreRecord() {
    this.call("upgradeStoreRecord");
  }
}

const old: OldOriginAnswer = {
  cursor: null,
  entries: [{ key: TOKEN, value: SECRET }, { key: BACKGROUND, value: "{}" }],
  data: null,
};
const page = async (request: OldOriginRequest): Promise<OldOriginAnswer> =>
  "background" in request ? { cursor: null, entries: [], data: "cG5n" } : old;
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
    expect(result).toMatchObject({ state: "ready", signedIn: true, notice: null });
    expect(result.state === "ready" && result.storage.get(TOKEN)).toBe(SECRET);
    expect(read).not.toHaveBeenCalled();
  });

  it("reads the old origin once for a user who skipped the bridge", async () => {
    const store = new FakeStore();
    store.wanted = [BACKGROUND];
    const read = jest.fn(page);
    expect(await migrate(store, read)).toMatchObject({ state: "ready", signedIn: true, notice: null });
    expect(read.mock.calls).toEqual([[{ rules: RULES }], [{ background: BACKGROUND }]]);
    expect(store.backgrounds.get(BACKGROUND)).toBe("cG5n");
    await migrate(store, read);
    expect(read).toHaveBeenCalledTimes(2);
  });

  it("asks to sign in again when the old origin cannot be read, and says so once", async () => {
    const store = new FakeStore();
    expect(await migrate(store, unreadable)).toMatchObject({ state: "ready", signedIn: false, notice: "signInAgain" });
    expect(MIGRATION_NOTICES.signInAgain).toContain("Mail on this phone is still here");
    expect(await migrate(store, unreadable)).toMatchObject({ state: "ready", notice: null });
  });

  it("says nothing on a new phone", async () => {
    const empty = async () => ({ cursor: null, entries: [], data: null });
    expect(await migrate(new FakeStore(), empty)).toMatchObject({ state: "ready", signedIn: false, notice: null });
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
    expect(await migrate(store, read)).toMatchObject({ state: "ready", signedIn: true, notice: null });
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
      expect(await migrate(store, page)).toMatchObject({ state: "ready", signedIn: true, notice: null });
      const read = jest.fn(page);
      await migrate(store, read);
      expect(read).not.toHaveBeenCalled();
    },
  );
});
