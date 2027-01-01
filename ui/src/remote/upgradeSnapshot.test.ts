import { spawn, type ChildProcess } from "node:child_process";
import { createInterface } from "node:readline";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ isTauri: () => false, invoke }));

const TOKEN = "ferryx_remote_token_account";
const ORIGIN = "ferryx.account.tokenOrigin";
const DRAFT = "ferryx.chatDraft.thread";
const CURSOR = "ferryx.upgrade.cursor";
const SESSION = "ferryx.upgrade.session";
const ATTACH = "idb:ferryx.account/ferryx.account.attachKey";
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
  /** Databases that do not open, as after WebKit lost its IndexedDB process. */
  const failing = new Set<string>();
  const records = (name: string) => {
    if (!databases.has(name)) databases.set(name, new Map());
    return databases.get(name)!;
  };
  type Request = { result?: unknown; error?: Error; onsuccess?: () => void; onerror?: () => void };
  const open = (name: string) => {
    const opening: Request = {};
    queueMicrotask(() => {
      if (failing.has(name)) {
        opening.error = new Error("secret-token in UnknownError");
        opening.onerror?.();
        return;
      }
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
  return { open, records, failing };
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

/** Ends with the returned call: a page that went away hears no more events. */
function openPage(): () => void {
  const added: Array<() => void> = [];
  const spies = [document, window].map((target: EventTarget) => {
    const add = target.addEventListener;
    return vi.spyOn(target, "addEventListener").mockImplementation((type, listener, options) => {
      add.call(target, type, listener, options);
      added.push(() => target.removeEventListener(type, listener, options));
    });
  });
  return () => {
    for (const spy of spies) spy.mockRestore();
    for (const remove of added.splice(0)) remove();
  };
}

const original = { ...Object.getOwnPropertyDescriptors(Storage.prototype) };

describe("the copy of the phone app's storage", () => {
  let native: Native;
  let idb: ReturnType<typeof fakeIndexedDb>;
  let hidden = false;
  let closePage: () => void;

  beforeEach(() => {
    closePage = openPage();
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
    closePage();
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
      session: null,
      held: null,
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
    expect(await recorded).toEqual({ changes: {
      cursor: "s:1",
      entries: [{ key: TOKEN, value: "token-1", base: null }, { key: ORIGIN, value: "https://relay", base: null }],
    } });
    recorded = native.next("upgrade_store_record");
    localStorage.removeItem(TOKEN);
    localStorage.removeItem(ORIGIN);
    expect(await recorded).toEqual({ changes: {
      cursor: "s:2",
      entries: [{ key: TOKEN, value: null, base: "token-1" }, { key: ORIGIN, value: null, base: "https://relay" }],
    } });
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
    expect(await recorded).toEqual({ changes: { cursor: "s:1", entries: [{ key: DRAFT, value: "ab", base: null }] } });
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
    expect(await again).toEqual({
      changes: { cursor: "s:1", entries: [{ key: TOKEN, value: "secret-token", base: null }] },
    });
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

  /** Starts the app with a native side that answers the launch sync too late. */
  async function startLate(answer: Promise<unknown>) {
    native.answers.upgrade_store_sync = () => answer;
    const module = await import("./upgradeSnapshot");
    const asked = native.next("upgrade_store_sync");
    vi.useFakeTimers();
    const started = module.startUpgradeSnapshot();
    await asked;
    await vi.advanceTimersByTimeAsync(3_000);
    await started;
    vi.useRealTimers();
  }

  it("stops waiting after its budget and lets the store decide before it copies a sign-out", async () => {
    localStorage.setItem(TOKEN, "token-1");
    localStorage.setItem(DRAFT, "mine");
    localStorage.setItem(CURSOR, "s:3");
    const { promise: answer, resolve } = deferred<unknown>();
    await startLate(answer);
    const theirs = { cursor: "s:7", apply: [{ key: DRAFT, value: "theirs" }], wantedBlobs: [] };
    resolve(theirs);

    native.answers.upgrade_store_sync = () => theirs;
    const merged = native.next("upgrade_store_sync");
    localStorage.removeItem(TOKEN);
    expect((await merged).snapshot).toMatchObject({ cursor: "s:3", session: "signedOut", held: "token-1" });
    expect(native.of("upgrade_store_record")).toEqual([]);

    const recorded = native.next("upgrade_store_record");
    localStorage.setItem(ORIGIN, "https://relay");
    // Still from where its storage is: the page did not take what the other app changed.
    expect(await recorded).toEqual({
      changes: { cursor: "s:3", entries: [{ key: ORIGIN, value: "https://relay", base: null }] },
    });
    expect(localStorage.getItem(DRAFT)).toBe("mine");
    expect(localStorage.getItem(CURSOR)).toBe("s:3");
    expect(localStorage.getItem(SESSION)).toBeNull();
  });

  it("keeps a sign-in marked until the store has it", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => undefined);
    await start();
    native.answers.upgrade_store_record = () => {
      throw { code: "UPGRADE_STORAGE" };
    };
    const tried = native.next("upgrade_store_record");
    localStorage.setItem(TOKEN, "token-2");
    await tried;
    expect(localStorage.getItem(SESSION)).toBe("signedIn");
  });

  it("copies localStorage when a database cannot be read, and does not say it has everything", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    localStorage.setItem(TOKEN, "secret-token");
    idb.failing.add("ferryx.account");
    idb.failing.add("ferryx.themeBackgrounds");
    native.sync = { cursor: "s:4", apply: [{ key: ATTACH, value: '{"publicKey":"a","privateKey":"b"}' }], wantedBlobs: [] };
    await start();
    const [{ snapshot }] = native.of("upgrade_store_sync");
    expect(snapshot.entries).toEqual([{ key: TOKEN, value: "secret-token" }]);
    expect(localStorage.getItem(CURSOR)).toBe("s:4");

    const recorded = native.next("upgrade_store_record");
    hidden = true;
    localStorage.setItem(DRAFT, "text");
    document.dispatchEvent(new Event("visibilitychange"));
    expect((await recorded).changes.entries).toEqual([{ key: DRAFT, value: "text", base: null }]);
    const unsettled = native.next("upgrade_store_settle");
    hidden = false;
    document.dispatchEvent(new Event("visibilitychange"));
    expect(await unsettled).toEqual({ settled: false });
    expect(native.of("upgrade_store_settle")).toEqual([{ settled: false }]);
    expect(JSON.stringify(warn.mock.calls)).not.toContain("secret-token");
  });

  it("copies a new attach key and background, and their removal", async () => {
    await start();
    const { storeAttachKey } = await import("./accountAttach");
    const themes = await import("../lib/themeBackgroundStore");
    let recorded = native.next("upgrade_store_record");
    await storeAttachKey({ publicKey: "a", privateKey: "b" });
    expect(await recorded).toEqual({
      changes: { cursor: "s:1", entries: [{ key: ATTACH, value: '{"publicKey":"a","privateKey":"b"}' }] },
    });

    vi.spyOn(Date, "now").mockReturnValue(7);
    const put = native.next("upgrade_store_put_blob");
    await themes.saveThemeBackground("dusk", new Blob(["png"], { type: "image/png" }), { fileName: "dusk.png" });
    document.dispatchEvent(new Event("visibilitychange"));
    window.dispatchEvent(new Event("pagehide"));
    expect(await put).toEqual({
      cursor: "s:2",
      key: "idb:ferryx.themeBackgrounds/dusk",
      value: '{"themeId":"dusk","mimeType":"image/png","fileName":"dusk.png","updatedAt":7}',
      data: btoa("png"),
    });

    recorded = native.next("upgrade_store_record");
    await themes.deleteThemeBackground("dusk");
    window.dispatchEvent(new Event("pagehide"));
    expect(await recorded).toEqual({
      changes: { cursor: "s:3", entries: [{ key: "idb:ferryx.themeBackgrounds/dusk", value: null }] },
    });
  });

  it("shows the appearance the other app chose", async () => {
    const appearance = "ferryx.settings.appearance";
    vi.stubEnv("VITE_DISABLE_REACT_DEVTOOLS", "1");
    document.body.innerHTML = '<div id="root"></div>';
    vi.doMock("./upgradeSnapshot", () => ({
      startUpgradeSnapshot: async () => localStorage.setItem(appearance, "chosen elsewhere"),
      noteUpgradeSnapshotChange: () => undefined,
    }));
    const { promise: rendered, resolve: render } = deferred<void>();
    vi.doMock("./RemoteApp", () => ({
      RemoteApp: () => {
        render();
        return null;
      },
    }));
    const shown = new Promise<string | null>((resolve) => {
      window.addEventListener("ferryx:appearance-settings", () => resolve(localStorage.getItem(appearance)), { once: true });
    });
    try {
      await import("../main");
      expect(await shown).toBe("chosen elsewhere");
      await rendered;
    } finally {
      vi.doUnmock("./upgradeSnapshot");
      vi.doUnmock("./RemoteApp");
    }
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

const server = process.env.FERRYX_UPGRADE_STORE_SERVER;
// Key pairs of RFC 7748, section 6.1: the store checks that both halves belong together.
const base64 = (hex: string) => Buffer.from(hex, "hex").toString("base64");
const ADMITTED = {
  publicKey: base64("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"),
  privateKey: base64("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a"),
};
const FRESH = {
  publicKey: base64("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f"),
  privateKey: base64("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb"),
};

/** The Rust store itself: the test binary of ferryx-mobile-ffi, see upgrade_store/tests/page_server.rs. */
class RealStore {
  failing: string | null = null;
  private readonly process: ChildProcess;
  private readonly open = new Map<number, { resolve: (value: any) => void; reject: (error: unknown) => void }>();
  private answers: Array<Promise<unknown>> = [];
  private id = 0;

  constructor(binary: string) {
    this.process = spawn(binary, ["--ignored", "--exact", "--nocapture", "upgrade_store::tests::page_server::serve"],
      { stdio: ["pipe", "pipe", "inherit"] });
    createInterface({ input: this.process.stdout! }).on("line", (line) => {
      if (!line.startsWith("STORE ")) return;
      const answer = JSON.parse(line.slice("STORE ".length));
      const request = this.open.get(answer.id)!;
      this.open.delete(answer.id);
      if (answer.code) request.reject({ code: answer.code });
      else request.resolve(answer.value);
    });
  }

  handle = (command: string, args: Record<string, unknown> = {}): Promise<any> => {
    if (command === this.failing) return Promise.reject({ code: "UPGRADE_STORAGE" });
    this.id += 1;
    const id = this.id;
    const answer = new Promise((resolve, reject) => {
      this.open.set(id, { resolve, reject });
      this.process.stdin!.write(`${JSON.stringify({ id, command, args })}\n`);
    });
    this.answers = [answer];
    return answer;
  };

  /** Done when the page asks for nothing more. Its own work between two requests is microtasks only. */
  async idle(): Promise<void> {
    do {
      await Promise.allSettled(this.answers);
      await new Promise((resolve) => setImmediate(resolve));
    } while (this.open.size > 0);
  }

  stop(): void {
    this.process.stdin!.end();
  }
}

describe.skipIf(!server)("the exporter with the real store", () => {
  let store: RealStore;
  let idb: ReturnType<typeof fakeIndexedDb>;
  let hidden = false;
  let stopPage = () => undefined as void;

  beforeEach(() => {
    vi.stubEnv("VITE_FERRYX_MOBILE", "1");
    vi.stubGlobal("__TAURI_INTERNALS__", {});
    vi.spyOn(console, "warn").mockImplementation(() => undefined);
    vi.spyOn(document, "hidden", "get").mockImplementation(() => hidden);
    idb = fakeIndexedDb();
    vi.stubGlobal("indexedDB", idb);
    store = new RealStore(server!);
    invoke.mockReset().mockImplementation(store.handle);
  });

  afterEach(() => {
    stopPage();
    store.stop();
    for (const name of ["setItem", "removeItem", "clear"] as const) {
      Object.defineProperty(Storage.prototype, name, original[name]!);
    }
    localStorage.clear();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    vi.unstubAllEnvs();
  });

  /** A new process of the page: fresh module, same storage. */
  async function launch() {
    stopPage();
    stopPage = openPage();
    for (const name of ["setItem", "removeItem", "clear"] as const) {
      Object.defineProperty(Storage.prototype, name, original[name]!);
    }
    vi.resetModules();
    hidden = false;
    const module = await import("./upgradeSnapshot");
    await module.startUpgradeSnapshot();
    return module;
  }

  /** The page goes away: everything that waits is copied. Done when the page's last answer is in. */
  async function leave() {
    hidden = true;
    document.dispatchEvent(new Event("visibilitychange"));
    await store.idle();
  }

  const native = (entries: Array<{ key: string; value: string | null }>) => store.handle("native", { entries });
  const values = () => store.handle("values") as Promise<Record<string, string>>;
  const signIn = (token: string) => {
    localStorage.setItem(TOKEN, token);
    localStorage.setItem(ORIGIN, "https://relay");
  };

  it("does not undo the new app's changes after a failed launch sync", async () => {
    signIn("token-1");
    localStorage.setItem(DRAFT, "old");
    await launch();
    await leave();
    await native([{ key: TOKEN, value: "token-2" }, { key: DRAFT, value: "newer" }]);

    store.failing = "upgrade_store_sync";
    await launch();
    store.failing = null;
    localStorage.removeItem(DRAFT);
    localStorage.removeItem(TOKEN);
    await leave();
    expect(await values()).toMatchObject({ [TOKEN]: "token-2", [DRAFT]: "newer" });
    // The running page was left as it is; the next launch takes the newer side.
    expect(localStorage.getItem(TOKEN)).toBeNull();
    expect(await store.handle("pending")).toBe(true);
    await launch();
    expect(localStorage.getItem(TOKEN)).toBe("token-2");
    expect(localStorage.getItem(DRAFT)).toBe("newer");
    await leave();
    expect(await store.handle("pending")).toBe(false);
  });

  it("keeps a sign-in made after a failed launch sync", async () => {
    signIn("token-1");
    await launch();
    await leave();
    await native([{ key: TOKEN, value: null }]);
    store.failing = "upgrade_store_sync";
    await launch();
    signIn("token-3");
    await leave();
    store.failing = null;
    await launch();
    expect(localStorage.getItem(TOKEN)).toBe("token-3");
    expect((await values())[TOKEN]).toBe("token-3");
  });

  it("restores the admitted attach key over one made after a failed launch sync", async () => {
    idb.records("ferryx.account").set("ferryx.account.attachKey", ADMITTED);
    await launch();
    await leave();
    idb.records("ferryx.account").clear();
    store.failing = "upgrade_store_sync";
    const module = await launch();
    store.failing = null;
    idb.records("ferryx.account").set("ferryx.account.attachKey", FRESH);
    module.noteUpgradeSnapshotChange(ATTACH);
    await leave();
    await launch();
    expect(idb.records("ferryx.account").get("ferryx.account.attachKey")).toEqual(ADMITTED);
  });

  it("gives an emptied storage everything back", async () => {
    signIn("token-1");
    localStorage.setItem(DRAFT, "text");
    await launch();
    await leave();
    // Not through the page, which would take it for the user's removals.
    Reflect.apply(original.clear!.value!, localStorage, []);
    await launch();
    expect(localStorage.getItem(TOKEN)).toBe("token-1");
    expect(localStorage.getItem(DRAFT)).toBe("text");
  });
});
