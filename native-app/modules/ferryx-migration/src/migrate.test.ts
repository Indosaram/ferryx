import { AppState } from "react-native";
import { strings } from "../../../src/strings";
import { migrate, type Migration, type MigrationChoice } from "./migrate";
import type { OldOriginAnswer, OldOriginRequest } from "./oldOrigin";
import type { StoreEntry, UpgradeStore, WebSnapshot } from "./store";

const TOKEN = "ferryx_remote_token_account";
const ACCOUNT = "idb:ferryx.account/";
const PICTURE = "idb:ferryx.themeBackgrounds/dusk";
const SECRET = "s3cr3t-token";
const ID = "0b5c8a52-1111-4222-8333-444455556666";
const SAVED = new Date(1_800_000_000_000);
const RULES = [{ key: TOKEN, prefix: undefined }];
const error = (tag: string) => Object.assign(new Error(SECRET), { tag });

/** Decides as the Rust store does, as far as this module can see. The rules themselves are tested there. */
class FakeStore implements UpgradeStore {
  readonly TakeOverChoice = { Nothing: 0, Copy: 1, WithoutMissing: 2, Fresh: 3 };
  values: Map<string, string> | null = null;
  /** The copy the previous app left. */
  copy: Map<string, string> | null = null;
  pending = false;
  oldStorage = true;
  damaged = false;
  /** A newer version of the new app wrote the values. */
  newer = false;
  pictures = new Set<string>();
  pinsPending = false;
  failing: Partial<Record<keyof UpgradeStore, Error>> = {};
  calls: string[] = [];

  private call(name: keyof UpgradeStore): void {
    this.calls.push(name);
    if (this.failing[name]) throw this.failing[name];
  }
  upgradeStoreRules() {
    return RULES;
  }
  async upgradeStoreOpen() {
    this.call("upgradeStoreOpen");
    if (this.newer) throw error("NewerFormat");
    return {
      ready: this.values !== null, unreadable: this.damaged, oldStorage: this.oldStorage,
      copySavedAt: this.copy ? BigInt(SAVED.getTime()) : undefined,
    };
  }
  private plan(snapshot: WebSnapshot | undefined) {
    if (!snapshot && !this.copy) throw error("Incomplete");
    const keys = snapshot?.entries.map(({ key }) => key) ?? [];
    return {
      wantedBlobs: keys.filter((key) => key === PICTURE && !this.pictures.has(key)),
      missing: this.copy ? [] : (snapshot?.unread ?? []),
      mayBeOld: this.damaged || (!snapshot && this.pending),
    };
  }
  async upgradeStorePlanTakeOver(snapshot: WebSnapshot | undefined) {
    this.call("upgradeStorePlanTakeOver");
    return this.plan(snapshot);
  }
  async upgradeStoreStageBlob(key: string) {
    this.call("upgradeStoreStageBlob");
    this.pictures.add(key);
  }
  async upgradeStoreTakeOver(snapshot: WebSnapshot | undefined, choice: number) {
    this.call("upgradeStoreTakeOver");
    if (choice === 3) {
      if (this.values && !this.newer) throw error("NotOwner");
      this.newer = false;
      this.values = new Map();
      return;
    }
    if (this.values) throw error("NotOwner");
    const plan = this.plan(snapshot);
    if (plan.wantedBlobs.length > 0 || (choice === 0 && (plan.mayBeOld || plan.missing.length > 0))) throw error("Incomplete");
    this.values = snapshot ? new Map(snapshot.entries.map(({ key, value }) => [key, value!])) : this.copy;
  }
  async upgradeStoreAddPins() {
    this.call("upgradeStoreAddPins");
    return { pending: this.pinsPending };
  }
  async upgradeStoreEntries(): Promise<StoreEntry[]> {
    this.call("upgradeStoreEntries");
    return [...this.values!].map(([key, value]) => ({ key, value }));
  }
  async upgradeStoreRecord() {
    this.call("upgradeStoreRecord");
  }
}

const EMPTY: OldOriginAnswer = { mark: null, entries: [], unread: [], data: null };
const old: OldOriginAnswer = {
  ...EMPTY, mark: `${ID}:7`, entries: [{ key: TOKEN, value: SECRET }, { key: PICTURE, value: '{"fileName":"dusk.png"}' }],
};
const page = async (request: OldOriginRequest): Promise<OldOriginAnswer> =>
  "background" in request ? { ...EMPTY, data: "cG5n" } : old;
const unreadable = async (): Promise<OldOriginAnswer> => {
  throw new Error(`page failed at ${SECRET}`);
};
const partly = async () => ({ ...old, entries: [{ key: TOKEN, value: SECRET }], unread: [ACCOUNT] });
const token = (result: Migration) => (result.state === "ready" ? result.storage.get(TOKEN) : undefined);
const choicesOf = (result: Migration) => (result.state === "blocked" ? result.choices : []);

describe("taking over the previous app's data", () => {
  let warnings: jest.SpyInstance;
  beforeEach(() => {
    AppState.currentState = "active";
    warnings = jest.spyOn(console, "warn").mockImplementation(() => undefined);
  });
  afterEach(() => {
    expect(JSON.stringify(warnings.mock.calls)).not.toContain(SECRET);
    warnings.mockRestore();
  });

  it("reads the old storage once, also when there is a copy, and never again", async () => {
    const store = new FakeStore();
    store.copy = new Map([[TOKEN, "older"]]);
    const planned = jest.spyOn(store, "upgradeStorePlanTakeOver");
    const read = jest.fn(page);
    const result = await migrate(store, read);
    expect(result).toMatchObject({ state: "ready", machineKeysPending: false, notice: null });
    expect(token(result)).toBe(SECRET);
    expect(planned.mock.calls[0]![0]).toMatchObject({ id: ID, edit: 7n, unread: [] });
    expect(read.mock.calls).toEqual([[{ rules: RULES }], [{ background: PICTURE }]]);
    await migrate(store, read);
    expect(read).toHaveBeenCalledTimes(2);
  });

  it("uses the copy when the old storage cannot be read and nothing is newer", async () => {
    const store = new FakeStore();
    store.copy = new Map([[TOKEN, SECRET]]);
    expect(token(await migrate(store, unreadable))).toBe(SECRET);
  });

  it("asks before it uses a copy that may be older, and a new try reads the page", async () => {
    const store = new FakeStore();
    store.copy = new Map([[TOKEN, "older"]]);
    store.pending = true;
    const asked = await migrate(store, unreadable);
    expect(asked).toEqual({
      state: "blocked", notice: "oldDataUnread", choices: [{ kind: "copy", savedAt: SAVED }, { kind: "fresh" }],
    });
    expect(store.values).toBeNull();
    expect(token(await migrate(store, unreadable, choicesOf(asked)[0]))).toBe("older");

    const again = new FakeStore();
    again.copy = store.copy;
    again.pending = true;
    await migrate(again, unreadable);
    expect(token(await migrate(again, page))).toBe(SECRET);
  });

  it("offers only a new sign-in when there is neither page nor copy", async () => {
    const store = new FakeStore();
    expect(await migrate(store, unreadable)).toEqual({ state: "blocked", notice: "oldDataUnread", choices: [{ kind: "fresh" }] });
    expect(store.values).toBeNull();
    expect(token(await migrate(store, unreadable, { kind: "fresh" }))).toBeNull();
  });

  it("asks before it goes on without a database, and only without the one it named", async () => {
    const store = new FakeStore();
    const without: MigrationChoice = { kind: "without", missing: [ACCOUNT], pictures: [] };
    expect(choicesOf(await migrate(store, partly))).toEqual([without, { kind: "fresh" }]);
    const more = async () => ({ ...(await partly()), unread: [ACCOUNT, "idb:ferryx.themeBackgrounds/"] });
    expect(await migrate(store, more, without)).toMatchObject({ state: "blocked" });
    expect(await migrate(store, unreadable, without)).toMatchObject({ state: "blocked" });
    expect(token(await migrate(store, partly, without))).toBe(SECRET);
    expect(strings.migration.choice(without).loses).toContain("pair your computers again");
  });

  it("asks before it uses the page when the store cannot say whose the data is", async () => {
    const store = new FakeStore();
    store.damaged = true;
    const older: MigrationChoice = { kind: "older", missing: [], pictures: [] };
    expect(choicesOf(await migrate(store, page))).toEqual([older, { kind: "fresh" }]);
    expect(choicesOf(await migrate(store, partly, older))).toEqual([{ ...older, missing: [ACCOUNT] }, { kind: "fresh" }]);
    expect(token(await migrate(store, page, older))).toBe(SECRET);
    expect(strings.migration.choice({ ...older, missing: [ACCOUNT] }).loses).toContain("the key your computers know this phone by");
  });

  it("says nothing on a new phone and reads no old storage", async () => {
    const store = new FakeStore();
    store.oldStorage = false;
    const read = jest.fn(unreadable);
    expect(await migrate(store, read)).toMatchObject({ state: "ready", notice: null });
    expect(read).not.toHaveBeenCalled();
  });

  it("asks to sign in again when this app's own store was damaged", async () => {
    const store = new FakeStore();
    store.values = new Map();
    store.damaged = true;
    expect(await migrate(store, unreadable)).toMatchObject({ state: "ready", notice: "signInAgain" });
  });

  it("starts without the machine keys it could not save, and reports them", async () => {
    const store = new FakeStore();
    store.pinsPending = true;
    expect(await migrate(store, page)).toMatchObject({ state: "ready", machineKeysPending: true });
    store.failing.upgradeStoreAddPins = error("Storage");
    expect(await migrate(store, page)).toMatchObject({ state: "ready", machineKeysPending: true });
  });

  it("names a picture it cannot read, and leaves it out only when the user says so", async () => {
    const store = new FakeStore();
    const read = (request: OldOriginRequest) => ("background" in request ? unreadable() : page(request));
    const without: MigrationChoice = { kind: "without", missing: [], pictures: ["dusk.png"] };
    expect(await migrate(store, read)).toEqual({
      state: "blocked", notice: "oldDataUnread", choices: [without, { kind: "fresh" }],
    });
    expect(store.values).toBeNull();
    expect(strings.migration.choice(without).label).toBe("Continue without the theme picture dusk.png");
    expect(token(await migrate(store, read, { ...without, pictures: ["dawn.png"] }))).toBeUndefined();
    expect(token(await migrate(store, read, without))).toBe(SECRET);

    const again = new FakeStore();
    await migrate(again, read);
    await migrate(again, page);
    expect(again.values?.has(PICTURE)).toBe(true);
  });

  it("takes nothing over while the app is in the background", async () => {
    const store = new FakeStore();
    AppState.currentState = "background";
    const read = jest.fn(page);
    expect(await migrate(store, read)).toEqual({ state: "blocked", notice: "background", choices: [] });
    expect(read).not.toHaveBeenCalled();
    store.values = new Map([[TOKEN, SECRET]]);
    expect(token(await migrate(store, read))).toBe(SECRET);
  });

  it.each([
    ["NewerFormat", "newerVersion", [{ kind: "fresh" }]],
    ["KeyUnavailable", "locked", []],
    ["Storage", "storageFailed", []],
  ])("changes nothing when the store answers %s", async (tag, notice, choices) => {
    const store = new FakeStore();
    store.failing.upgradeStoreOpen = error(tag);
    expect(await migrate(store, page)).toEqual({ state: "blocked", notice, choices });
    expect(store.calls).toEqual(["upgradeStoreOpen"]);
  });

  it("can start fresh next to the data of a newer version", async () => {
    const store = new FakeStore();
    store.values = new Map([[TOKEN, SECRET]]);
    store.newer = true;
    expect(await migrate(store, page)).toEqual({ state: "blocked", notice: "newerVersion", choices: [{ kind: "fresh" }] });
    expect(store.values.size).toBe(1);
    expect(token(await migrate(store, page, { kind: "fresh" }))).toBeNull();
    expect(token(await migrate(store, page))).toBeNull();
  });

  it.each(["upgradeStorePlanTakeOver", "upgradeStoreStageBlob", "upgradeStoreTakeOver", "upgradeStoreEntries"] as const)(
    "completes the take-over once at the next start after it stopped at %s",
    async (step) => {
      const store = new FakeStore();
      store.failing[step] = error("Storage");
      expect(await migrate(store, page)).toMatchObject({ state: "blocked" });
      store.failing = {};
      expect(token(await migrate(store, page))).toBe(SECRET);
      const read = jest.fn(page);
      await migrate(store, read);
      expect(read).not.toHaveBeenCalled();
    },
  );
});
