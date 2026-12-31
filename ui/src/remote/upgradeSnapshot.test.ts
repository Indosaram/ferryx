import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

const TOKEN = "ferryx_remote_token_account";
const ORIGIN = "ferryx.account.tokenOrigin";
const DRAFT = "ferryx.chatDraft.thread";
const CURSOR = "ferryx.upgrade.cursor";
const RULES = [
  { key: TOKEN, scope: "session" },
  { key: ORIGIN, scope: "session" },
  { prefix: "ferryx.chatDraft.", scope: "other" },
  { key: "idb:ferryx.account/ferryx.account.attachKey", scope: "attachKey" },
  { prefix: "idb:ferryx.themeBackgrounds/", scope: "blob" },
];

/** The part of IndexedDB the exporter and both owners use. */
function fakeIndexedDb() {
  const databases = new Map<string, Map<string, unknown>>();
  const records = (name: string) => {
    if (!databases.has(name)) databases.set(name, new Map());
    return databases.get(name)!;
  };
  type Request = { result?: unknown; onsuccess?: () => void };
  const open = (name: string) => {
    const opening: Request = {};
    queueMicrotask(() => {
      opening.result = {
        close: () => undefined,
        transaction: () => {
          const transaction: { oncomplete?: () => void; objectStore: () => unknown } = {
            objectStore: () => {
              const run = (work: () => unknown) => {
                const request: Request = {};
                queueMicrotask(() => {
                  request.result = work();
                  request.onsuccess?.();
                  transaction.oncomplete?.();
                });
                return request;
              };
              const store = records(name);
              return {
                get: (key: string) => run(() => store.get(key)),
                getAllKeys: () => run(() => [...store.keys()]),
                put: (value: { themeId?: string }, key?: string) => run(() => store.set(key ?? value.themeId!, value)),
                delete: (key: string) => run(() => store.delete(key)),
              };
            },
          };
          return transaction;
        },
      };
      opening.onsuccess?.();
    });
    return opening;
  };
  return { open, records };
}

/** The native side: answers each command, and lets a test wait for one. */
class Native {
  sync: unknown = { cursor: "s:1", apply: [], wantedBlobs: [] };
  readonly calls: Array<{ command: string; args: Record<string, any> }> = [];
  readonly answers: Record<string, (args: Record<string, any>) => unknown> = {};
  private waiting: Array<{ command: string; resolve: (args: any) => void }> = [];
  private generation = 1;

  handle = async (command: string, args: Record<string, any> = {}): Promise<unknown> => {
    this.calls.push({ command, args });
    for (const waiter of this.waiting.filter((entry) => entry.command === command)) waiter.resolve(args);
    this.waiting = this.waiting.filter((entry) => entry.command !== command);
    if (this.answers[command]) return this.answers[command](args);
    if (command === "upgrade_store_rules") return RULES;
    if (command === "upgrade_store_sync") return this.sync;
    if (command === "upgrade_store_settle") return undefined;
    this.generation += 1;
    return `s:${this.generation}`;
  };

  next(command: string): Promise<any> {
    return new Promise((resolve) => this.waiting.push({ command, resolve }));
  }

  of(command: string): Array<Record<string, any>> {
    return this.calls.filter((call) => call.command === command).map((call) => call.args);
  }
}

function deferred<T>(): { promise: Promise<T>; resolve: (value: T) => void } {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((settle) => {
    resolve = settle;
  });
  return { promise, resolve };
}

const original = { ...Object.getOwnPropertyDescriptors(Storage.prototype) };

describe("the copy of the phone app's storage", () => {
  let native: Native;
  let idb: ReturnType<typeof fakeIndexedDb>;
  let hidden = false;

  beforeEach(() => {
    vi.resetModules();
    vi.stubEnv("VITE_FERRYX_MOBILE", "1");
    vi.stubGlobal("__TAURI_INTERNALS__", {});
    idb = fakeIndexedDb();
    vi.stubGlobal("indexedDB", idb);
    native = new Native();
    invoke.mockReset().mockImplementation(native.handle);
    hidden = false;
    vi.spyOn(document, "hidden", "get").mockImplementation(() => hidden);
  });

  afterEach(() => {
    for (const name of ["setItem", "removeItem", "clear"] as const) {
      Object.defineProperty(Storage.prototype, name, original[name]!);
    }
    localStorage.clear();
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    vi.unstubAllEnvs();
  });

  async function start() {
    const module = await import("./upgradeSnapshot");
    await module.startUpgradeSnapshot();
    return module;
  }

  it("does nothing outside the phone app", async () => {
    vi.stubEnv("VITE_FERRYX_MOBILE", "");
    await start();
    localStorage.setItem(TOKEN, "t");
    expect(invoke).not.toHaveBeenCalled();
  });

  it("sends listed keys only, changes nothing itself and keeps the cursor", async () => {
    localStorage.setItem(TOKEN, "token-1");
    localStorage.setItem("ferryx.projects", "desktop");
    localStorage.setItem("someone.else", "x");
    idb.records("ferryx.account").set("ferryx.account.attachKey", { privateKey: "b", publicKey: "a" });
    idb.records("ferryx.themeBackgrounds").set("dusk", {
      themeId: "dusk", mimeType: "image/png", fileName: "dusk.png", updatedAt: 5, blob: new Blob(["png"]),
    });
    await start();
    const [{ snapshot }] = native.of("upgrade_store_sync");
    expect(snapshot).toEqual({
      cursor: null,
      entries: [
        { key: TOKEN, value: "token-1" },
        { key: "idb:ferryx.account/ferryx.account.attachKey", value: '{"publicKey":"a","privateKey":"b"}' },
        {
          key: "idb:ferryx.themeBackgrounds/dusk",
          value: '{"themeId":"dusk","mimeType":"image/png","fileName":"dusk.png","updatedAt":5}',
        },
      ],
    });
    expect(localStorage.getItem(CURSOR)).toBe("s:1");
    expect(localStorage.length).toBe(4);
  });

  it("takes the other app's changes before the app starts, without copying them back", async () => {
    localStorage.setItem(TOKEN, "old");
    localStorage.setItem(DRAFT, "old");
    native.sync = {
      cursor: "s:9",
      apply: [
        { key: TOKEN, value: null },
        { key: DRAFT, value: "new" },
        { key: "idb:ferryx.account/ferryx.account.attachKey", value: '{"publicKey":"a","privateKey":"b"}' },
        {
          key: "idb:ferryx.themeBackgrounds/dusk",
          value: '{"themeId":"dusk","mimeType":"image/png","fileName":"dusk.png","updatedAt":5}',
        },
      ],
      wantedBlobs: [],
    };
    native.answers.upgrade_store_blob = () => btoa("png");
    await start();
    expect(localStorage.getItem(TOKEN)).toBeNull();
    expect(localStorage.getItem(DRAFT)).toBe("new");
    expect(localStorage.getItem(CURSOR)).toBe("s:9");
    expect(idb.records("ferryx.account").get("ferryx.account.attachKey")).toEqual({ publicKey: "a", privateKey: "b" });
    const background = idb.records("ferryx.themeBackgrounds").get("dusk") as { blob: Blob };
    expect(background).toMatchObject({ themeId: "dusk", updatedAt: 5 });
    expect(background.blob.size).toBe(3);
    expect(native.of("upgrade_store_record")).toEqual([]);
  });

  it("copies a sign-in as one change and a sign-out at once", async () => {
    await start();
    let recorded = native.next("upgrade_store_record");
    localStorage.setItem(TOKEN, "token-1");
    localStorage.setItem(ORIGIN, "https://relay");
    expect(await recorded).toEqual({
      entries: [{ key: TOKEN, value: "token-1" }, { key: ORIGIN, value: "https://relay" }],
    });
    recorded = native.next("upgrade_store_record");
    localStorage.removeItem(TOKEN);
    localStorage.removeItem(ORIGIN);
    expect(await recorded).toEqual({ entries: [{ key: TOKEN, value: null }, { key: ORIGIN, value: null }] });
  });

  it("copies only the last text of a draft, also when the app goes away before the delay", async () => {
    await start();
    vi.useFakeTimers();
    localStorage.setItem(DRAFT, "a");
    localStorage.setItem(DRAFT, "ab");
    localStorage.setItem("ferryx.projects", "desktop");
    sessionStorage.setItem(DRAFT, "another storage");
    expect(native.of("upgrade_store_record")).toEqual([]);
    const recorded = native.next("upgrade_store_record");
    const settled = native.next("upgrade_store_settle");
    hidden = true;
    document.dispatchEvent(new Event("visibilitychange"));
    expect(await recorded).toEqual({ entries: [{ key: DRAFT, value: "ab" }] });
    expect(await settled).toEqual({ settled: true });
    expect(localStorage.getItem(CURSOR)).toBe("s:2");

    const unsettled = native.next("upgrade_store_settle");
    hidden = false;
    document.dispatchEvent(new Event("visibilitychange"));
    expect(await unsettled).toEqual({ settled: false });
  });

  it("keeps a change that could not be copied and does not say it has", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    await start();
    native.answers.upgrade_store_record = () => {
      throw { code: "UPGRADE_STORAGE", message: "secret-token /private/path" };
    };
    const { promise: warned, resolve } = deferred<void>();
    warn.mockImplementation(() => resolve());
    localStorage.setItem(TOKEN, "secret-token");
    await warned;
    expect(localStorage.getItem(TOKEN)).toBe("secret-token");
    expect(localStorage.getItem(CURSOR)).toBe("s:1");
    expect(native.of("upgrade_store_settle")).toEqual([]);
    expect(JSON.stringify(warn.mock.calls)).not.toMatch(/secret|private/);

    delete native.answers.upgrade_store_record;
    const again = native.next("upgrade_store_record");
    hidden = true;
    document.dispatchEvent(new Event("visibilitychange"));
    expect(await again).toEqual({ entries: [{ key: TOKEN, value: "secret-token" }] });
  });

  it.each(["upgrade_store_rules", "upgrade_store_sync"])("starts the app when %s fails", async (command) => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    localStorage.setItem(TOKEN, "secret-token");
    native.answers[command] = () => {
      throw new Error("secret-token");
    };
    await start();
    expect(localStorage.getItem(TOKEN)).toBe("secret-token");
    expect(localStorage.getItem(CURSOR)).toBeNull();
    expect(JSON.stringify(warn.mock.calls)).not.toContain("secret-token");
  });

  it("stops waiting after its budget, changes nothing later and still copies a sign-out", async () => {
    localStorage.setItem(TOKEN, "token-1");
    localStorage.setItem(DRAFT, "mine");
    const { promise: answer, resolve } = deferred<unknown>();
    native.answers.upgrade_store_sync = () => answer;
    const module = await import("./upgradeSnapshot");
    const asked = native.next("upgrade_store_sync");
    vi.useFakeTimers();
    const started = module.startUpgradeSnapshot();
    await asked;
    await vi.advanceTimersByTimeAsync(3_000);
    await started;
    resolve({ cursor: "s:7", apply: [{ key: DRAFT, value: "theirs" }], wantedBlobs: [] });

    const recorded = native.next("upgrade_store_record");
    localStorage.removeItem(TOKEN);
    expect(await recorded).toEqual({ entries: [{ key: TOKEN, value: null }] });
    expect(localStorage.getItem(DRAFT)).toBe("mine");
    expect(localStorage.getItem(CURSOR)).toBeNull();
  });

  it("copies a new attach key and background, and their removal", async () => {
    await start();
    const { storeAttachKey } = await import("./accountAttach");
    const themes = await import("../lib/themeBackgroundStore");
    let recorded = native.next("upgrade_store_record");
    await storeAttachKey({ publicKey: "a", privateKey: "b" });
    expect(await recorded).toEqual({
      entries: [{ key: "idb:ferryx.account/ferryx.account.attachKey", value: '{"publicKey":"a","privateKey":"b"}' }],
    });

    vi.spyOn(Date, "now").mockReturnValue(7);
    const put = native.next("upgrade_store_put_blob");
    await themes.saveThemeBackground("dusk", new Blob(["png"], { type: "image/png" }), { fileName: "dusk.png" });
    document.dispatchEvent(new Event("visibilitychange"));
    window.dispatchEvent(new Event("pagehide"));
    expect(await put).toEqual({
      key: "idb:ferryx.themeBackgrounds/dusk",
      value: '{"themeId":"dusk","mimeType":"image/png","fileName":"dusk.png","updatedAt":7}',
      data: btoa("png"),
    });

    recorded = native.next("upgrade_store_record");
    await themes.deleteThemeBackground("dusk");
    window.dispatchEvent(new Event("pagehide"));
    expect(await recorded).toEqual({ entries: [{ key: "idb:ferryx.themeBackgrounds/dusk", value: null }] });
  });

  it("sends a background the store asks for", async () => {
    idb.records("ferryx.themeBackgrounds").set("dusk", {
      themeId: "dusk", mimeType: "image/png", fileName: "dusk.png", updatedAt: 5, blob: new Blob(["png"]),
    });
    native.sync = { cursor: "s:1", apply: [], wantedBlobs: ["idb:ferryx.themeBackgrounds/dusk"] };
    await start();
    const put = native.next("upgrade_store_put_blob");
    window.dispatchEvent(new Event("pagehide"));
    expect((await put).data).toBe(btoa("png"));
  });
});
