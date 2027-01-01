import { spawn, type ChildProcess } from "node:child_process";
import { createInterface } from "node:readline";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ isTauri: () => false, invoke }));

const TOKEN = "ferryx_remote_token_account";
const ORIGIN = "ferryx.account.tokenOrigin";
const HOSTS = "ferryx_remote_hosts";
const DRAFT = "ferryx.chatDraft.thread";
const QUEUE = "ferryx.referenceChat.queue:machine";
const MARK = "ferryx.upgrade.mark";
const ATTACH = "idb:ferryx.account/ferryx.account.attachKey";
const DUSK = "idb:ferryx.themeBackgrounds/dusk";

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


type Fields = { themeId?: string };

/** The part of IndexedDB the page and both owners use. */
function fakeIndexedDb() {
  const databases = new Map<string, Map<string, unknown>>();
  /** Databases that do not open, as after WebKit lost its IndexedDB process. */
  const failing = new Set<string>();
  /** Databases that take no writes. */
  const readOnly = new Set<string>();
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
        transaction: (_: string, mode: string) => {
          const transaction: { oncomplete?: () => void; onerror?: () => void; abort: () => void; objectStore: () => unknown } = {
            abort: () => undefined,
            objectStore: () => {
              const run = (work: () => unknown) => {
                const request: Request = {};
                queueMicrotask(() => {
                  if (mode === "readwrite" && readOnly.has(name)) {
                    transaction.onerror?.();
                    return;
                  }
                  request.result = work();
                  request.onsuccess?.();
                  transaction.oncomplete?.();
                });
                return request;
              };
              const store = records(name);
              return {
                get: (key: string) => run(() => store.get(key)),
                getAll: () => run(() => [...store.values()]),
                put: (value: Fields, key?: string) => run(() => store.set(key ?? value.themeId!, value)),
                clear: () => run(() => store.clear()),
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
  return { open, records, failing, readOnly };
}

/** The Rust store itself: the test binary of ferryx-mobile-ffi, see upgrade_store/tests/page_server.rs. */
class RealStore {
  /** Requests that fail, and the ones that get no answer. */
  readonly failing = new Set<string>();
  readonly silent = new Set<string>();
  readonly seen: string[] = [];
  onAnswer: (command: string) => void = () => undefined;
  private ended = false;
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
    const name = (args.request as { command: string } | undefined)?.command ?? command;
    this.seen.push(name);
    if (this.failing.has(name)) return Promise.reject({ code: "UPGRADE_STORAGE" });
    if (this.ended || this.silent.has(name)) return new Promise(() => undefined);
    this.id += 1;
    const id = this.id;
    const answer = new Promise((resolve, reject) => {
      this.open.set(id, { resolve, reject });
      this.process.stdin!.write(`${JSON.stringify({ id, command, args })}\n`);
    });
    this.answers = [answer];
    void answer.catch(() => undefined).then(() => this.onAnswer(name));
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
    this.ended = true;
    this.process.stdin!.end();
  }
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

describe("the page's side of the upgrade store, with the real store", () => {
  let store: RealStore;
  let idb: ReturnType<typeof fakeIndexedDb>;
  let hidden = false;
  let onWarning: (text: string) => void = () => undefined;
  let stopPage = () => undefined as void;
  /** The most one value may need with its key. */
  let room = Infinity;

  beforeEach(() => {
    const server = process.env.FERRYX_UPGRADE_STORE_SERVER;
    if (!server) {
      throw new Error("FERRYX_UPGRADE_STORE_SERVER is not set: build it with "
        + "cargo test --manifest-path crates/ferryx-mobile-ffi/Cargo.toml --lib --no-run");
    }
    vi.stubEnv("VITE_FERRYX_MOBILE", "1");
    vi.stubGlobal("__TAURI_INTERNALS__", {});
    onWarning = () => undefined;
    vi.spyOn(console, "warn").mockImplementation((text: string) => onWarning(text));
    vi.spyOn(document, "hidden", "get").mockImplementation(() => hidden);
    idb = fakeIndexedDb();
    vi.stubGlobal("indexedDB", idb);
    store = new RealStore(server);
    invoke.mockReset().mockImplementation(store.handle);
    document.body.innerHTML = '<div id="root"></div>';
    hidden = false;
    room = Infinity;
  });

  afterEach(() => {
    stopPage();
    store.stop();
    vi.useRealTimers();
    restoreStorage();
    localStorage.clear();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    vi.unstubAllEnvs();
  });

  function restoreStorage() {
    for (const name of ["setItem", "removeItem", "clear"] as const) {
      Object.defineProperty(Storage.prototype, name, original[name]!);
    }
  }

  /** A new process of the page: fresh module, same storage. */
  async function open() {
    stopPage();
    stopPage = openPage();
    restoreStorage();
    Storage.prototype.setItem = function setItem(key: string, value: string) {
      if (key.length + value.length > room) throw new DOMException("full", "QuotaExceededError");
      Reflect.apply(original.setItem!.value!, this, [key, value]);
    };
    vi.resetModules();
    const module = await import("./upgradeSnapshot");
    const started = module.startUpgradeSnapshot();
    return { module, started };
  }

  async function launch() {
    hidden = false;
    const { module, started } = await open();
    await started;
    return module;
  }

  /** The page goes away: everything that waits is copied, or the copy failed. */
  async function leave() {
    const done = new Promise<void>((resolve) => {
      store.onAnswer = (command) => void (command === "settle" && resolve());
      onWarning = (text) => void (text.includes("could not copy") && resolve());
    });
    hidden = true;
    document.dispatchEvent(new Event("visibilitychange"));
    await done;
    await store.idle();
  }

  const record = (key: string, value: string | null) => store.handle("record", { entries: [{ key, value }] });
  const takeOver = () => store.handle("takeOver");
  const values = () => store.handle("values") as Promise<Record<string, string>>;
  const pending = () => store.handle("pending");
  const signIn = (token: string) => {
    localStorage.setItem(TOKEN, token);
    localStorage.setItem(ORIGIN, "https://relay");
  };
  const page = () => Object.fromEntries(
    Object.keys(localStorage).filter((key) => key !== MARK).map((key) => [key, localStorage.getItem(key)]));
  /** Not through the page, which would take it for the user's changes. */
  const replaceStorage = (values: Record<string, string | null>) => {
    Reflect.apply(original.clear!.value!, localStorage, []);
    for (const [key, value] of Object.entries(values)) Reflect.apply(original.setItem!.value!, localStorage, [key, value]);
  };
  const all = () => Object.fromEntries(Object.keys(localStorage).map((key) => [key, localStorage.getItem(key)]));
  const notice = () => document.querySelector('[role="alert"]');
  const buttons = () => [...document.querySelectorAll("button")];
  const choices = () => vi.waitFor(() => {
    expect(buttons().length).toBeGreaterThan(0);
    return buttons();
  });
  const background = (content: string) => ({
    themeId: "dusk", mimeType: "image/png", fileName: "dusk.png", updatedAt: 1, blob: new Blob([content], { type: "image/png" }),
  });
  const attachKey = () => idb.records("ferryx.account").get("ferryx.account.attachKey");

  /** The page was used, the new app took over and changed something. */
  async function usedByTheNewApp() {
    signIn("token-1");
    localStorage.setItem(DRAFT, "old draft");
    localStorage.setItem(HOSTS, '["one"]');
    idb.records("ferryx.account").set("ferryx.account.attachKey", ADMITTED);
    idb.records("ferryx.themeBackgrounds").set("dusk", background("picture"));
    await launch();
    await leave();
    await takeOver();
    await record(HOSTS, '["one","two"]');
    await record(DRAFT, null);
  }

  it("does nothing outside the phone app", async () => {
    vi.stubEnv("VITE_FERRYX_MOBILE", "");
    localStorage.setItem(DRAFT, "text");
    await launch();
    expect(all()).toEqual({ [DRAFT]: "text" });
    expect(store.seen).toEqual([]);
  });

  it("copies the listed data of a phone that had no store, and only adds its mark", async () => {
    signIn("token-1");
    localStorage.setItem(DRAFT, "text");
    localStorage.setItem("someone.elses.key", "private");
    idb.records("ferryx.account").set("ferryx.account.attachKey", ADMITTED);
    idb.records("ferryx.themeBackgrounds").set("dusk", background("picture"));
    const before = all();
    await launch();
    await leave();
    expect(page()).toEqual(before);
    expect(localStorage.getItem(MARK)).toMatch(/^[0-9a-f-]{36}:\d+$/);
    const copy = await values();
    expect(copy).toEqual({
      [TOKEN]: "token-1", [ORIGIN]: "https://relay", [DRAFT]: "text",
      [ATTACH]: JSON.stringify(ADMITTED), [DUSK]: expect.stringContaining("dusk.png"),
    });
    expect(await pending()).toBe(false);
  });

  it("keeps every change of a page whose copies fail, over several starts", async () => {
    signIn("token-1");
    await launch();
    store.failing.add("export");
    localStorage.setItem(HOSTS, '["one"]');
    signIn("token-2");
    await leave();
    expect(await pending()).toBe(true);
    await launch();
    localStorage.setItem(DRAFT, "text");
    await leave();
    await launch();
    const truth = { [TOKEN]: "token-2", [ORIGIN]: "https://relay", [HOSTS]: '["one"]', [DRAFT]: "text" };
    expect(page()).toEqual(truth);
    store.failing.clear();
    localStorage.setItem(DRAFT, "more text");
    await leave();
    expect(await values()).toEqual({ ...truth, [DRAFT]: "more text" });
    expect(await pending()).toBe(false);
  });

  it("takes all of the new app's data before the app starts", async () => {
    await usedByTheNewApp();
    idb.records("ferryx.account").clear();
    idb.records("ferryx.themeBackgrounds").clear();
    await launch();
    expect(page()).toEqual({ [TOKEN]: "token-1", [ORIGIN]: "https://relay", [HOSTS]: '["one","two"]' });
    expect(attachKey()).toEqual(ADMITTED);
    const picture = idb.records("ferryx.themeBackgrounds").get("dusk") as ReturnType<typeof background>;
    expect(picture.fileName).toBe("dusk.png");
    expect(picture.blob.size).toBe("picture".length);
    expect(notice()).toBeNull();
    // And it is the owner again.
    localStorage.setItem(DRAFT, "after");
    await leave();
    expect((await values())[DRAFT]).toBe("after");
  });

  it.each(["begin", "blob", "commit"])("asks when the hand over fails at %s, and a second try finishes it", async (step) => {
    await usedByTheNewApp();
    store.failing.add(step);
    hidden = false;
    const { started } = await open();
    if (step === "blob") {
      // One database that cannot be restored holds nothing up. It is not copied before it is whole.
      await started;
      expect(localStorage.getItem(HOSTS)).toBe('["one","two"]');
      idb.records("ferryx.themeBackgrounds").clear();
      await leave();
      expect(await values()).toHaveProperty([DUSK]);
      store.failing.clear();
      await launch();
      expect(idb.records("ferryx.themeBackgrounds").has("dusk")).toBe(true);
      return;
    }
    const [retry, older] = await choices();
    expect(older!.textContent).toContain("older data");
    store.failing.clear();
    retry!.click();
    await started;
    expect(localStorage.getItem(HOSTS)).toBe('["one","two"]');
    expect(localStorage.getItem(DRAFT)).toBeNull();
  });

  it("goes on with the older data only when the user says so, and for good", async () => {
    await usedByTheNewApp();
    replaceStorage({ ...all(), [QUEUE]: '{"version":1,"messages":[{"id":"1","text":"waiting"}]}' });
    store.failing.add("commit");
    hidden = false;
    const { started } = await open();
    const [, older] = await choices();
    store.failing.clear();
    older!.click();
    await started;
    const truth = page();
    expect(truth).toEqual({
      [TOKEN]: "token-1", [ORIGIN]: "https://relay", [HOSTS]: '["one"]', [DRAFT]: "old draft",
      "ferryx.referenceChat.draft:machine": "waiting",
    });
    await leave();
    expect(await values()).toMatchObject(truth);
    await launch();
    expect(page()).toEqual(truth);
  });

  it("offers a fresh sign-in when the store is damaged and the phone has no session", async () => {
    await launch();
    await leave();
    await store.handle("damage");
    hidden = false;
    const { started } = await open();
    const [, fresh] = await choices();
    expect(fresh!.textContent).toBe("Sign in fresh");
    fresh!.click();
    await started;
    signIn("token-9");
    await leave();
    expect((await values())[TOKEN]).toBe("token-9");
  });

  it("lets the user in when the store does not answer", async () => {
    signIn("token-1");
    store.failing.add("state").add("olderData").add("export");
    hidden = false;
    const { started } = await open();
    const [, older] = await choices();
    older!.click();
    await started;
    expect(page()).toEqual({ [TOKEN]: "token-1", [ORIGIN]: "https://relay" });
  });

  it.each(["blob", "commit"])("fails a hand over that stands still at %s in front for ten seconds, and writes nothing after it", async (step) => {
    await usedByTheNewApp();
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    store.silent.add(step);
    hidden = false;
    const { started } = await open();
    await vi.waitFor(() => expect(store.seen).toContain(step));
    hidden = true;
    await vi.advanceTimersByTimeAsync(60_000);
    await store.idle();
    expect(store.seen.at(-1)).toBe(step);
    hidden = false;
    await vi.advanceTimersByTimeAsync(10_000);
    const [retry] = await choices();
    const standing = all();
    await store.idle();
    expect(all()).toEqual(standing);
    store.silent.clear();
    retry!.click();
    await started;
    expect(localStorage.getItem(HOSTS)).toBe('["one","two"]');
  });

  it("waits for the unlock without a choice", async () => {
    await usedByTheNewApp();
    await store.handle("lock", { locked: true });
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    hidden = false;
    const { started } = await open();
    while (!notice()) await store.idle();
    expect(notice()!.textContent).toContain("Unlock");
    expect(buttons()).toEqual([]);
    await store.handle("lock", { locked: false });
    await vi.advanceTimersByTimeAsync(1_000);
    vi.useRealTimers();
    await started;
    expect(localStorage.getItem(HOSTS)).toBe('["one","two"]');
  });

  it("moves no data while it is in the background", async () => {
    await usedByTheNewApp();
    const before = all();
    hidden = true;
    const { started } = await open();
    await store.idle();
    expect(store.seen.at(-1)).toBe("state");
    expect(all()).toEqual(before);
    hidden = false;
    document.dispatchEvent(new Event("visibilitychange"));
    await started;
    expect(localStorage.getItem(HOSTS)).toBe('["one","two"]');
  });

  it("puts the old data back when the new data does not fit", async () => {
    await usedByTheNewApp();
    const before = page();
    const huge = "x".repeat(2_000);
    await record(DRAFT, huge);
    room = 1_000;
    hidden = false;
    const { started } = await open();
    const [retry] = await choices();
    expect(page()).toEqual(before);
    room = Infinity;
    retry!.click();
    await started;
    expect(localStorage.getItem(DRAFT)).toBe(huge);
  });

  it("gives an emptied storage and one that went back everything again, but no ended session", async () => {
    signIn("token-1");
    localStorage.setItem(DRAFT, "text");
    await launch();
    await leave();
    const earlier = all();
    replaceStorage({});
    await launch();
    expect(page()).toEqual({ [TOKEN]: "token-1", [ORIGIN]: "https://relay", [DRAFT]: "text" });
    localStorage.removeItem(TOKEN);
    localStorage.removeItem(ORIGIN);
    localStorage.setItem(DRAFT, "later");
    await leave();
    replaceStorage(earlier);
    await launch();
    expect(page()).toEqual({ [DRAFT]: "later" });
  });

  it("does not bring a session back whose end was never copied", async () => {
    signIn("token-1");
    await launch();
    await leave();
    const earlier = all();
    hidden = false;
    store.failing.add("export");
    const noted = new Promise<void>((resolve) => {
      store.onAnswer = (command) => void (command === "endSession" && resolve());
    });
    localStorage.removeItem(TOKEN);
    await noted;
    replaceStorage(earlier);
    store.failing.clear();
    await launch();
    expect(localStorage.getItem(TOKEN)).toBeNull();
    await leave();
    expect(await values()).not.toHaveProperty(TOKEN);
  });

  it("copies what it can when a database is unreadable, and says that something is missing", async () => {
    idb.records("ferryx.account").set("ferryx.account.attachKey", ADMITTED);
    await launch();
    await leave();
    idb.failing.add("ferryx.account");
    await launch();
    localStorage.setItem(DRAFT, "text");
    await leave();
    expect(await values()).toEqual({ [DRAFT]: "text", [ATTACH]: JSON.stringify(ADMITTED) });
    expect(await pending()).toBe(true);
    expect(JSON.stringify(vi.mocked(console.warn).mock.calls)).not.toContain("secret-token");
  });

  it("starts without a database it cannot write and restores it later", async () => {
    await usedByTheNewApp();
    idb.records("ferryx.account").clear();
    idb.readOnly.add("ferryx.account");
    await launch();
    expect(localStorage.getItem(HOSTS)).toBe('["one","two"]');
    localStorage.setItem(DRAFT, "text");
    await leave();
    expect(await values()).toMatchObject({ [DRAFT]: "text", [ATTACH]: JSON.stringify(ADMITTED) });
    idb.readOnly.clear();
    await launch();
    expect(attachKey()).toEqual(ADMITTED);
  });

  it("copies a new attach key and background, and their removal", async () => {
    idb.records("ferryx.account").set("ferryx.account.attachKey", ADMITTED);
    const module = await launch();
    idb.records("ferryx.account").set("ferryx.account.attachKey", FRESH);
    module.noteUpgradeSnapshotChange(ATTACH);
    idb.records("ferryx.themeBackgrounds").set("dusk", background("picture"));
    module.noteUpgradeSnapshotChange(DUSK);
    await leave();
    expect(await values()).toEqual({ [ATTACH]: JSON.stringify(FRESH), [DUSK]: expect.any(String) });
    const sent = store.seen.filter((command) => command === "stageBlob").length;
    hidden = false;
    localStorage.setItem(DRAFT, "text");
    await leave();
    // An unchanged picture is not sent again.
    expect(store.seen.filter((command) => command === "stageBlob")).toHaveLength(sent);
    idb.records("ferryx.themeBackgrounds").clear();
    module.noteUpgradeSnapshotChange(DUSK);
    await leave();
    expect(await values()).toEqual({ [ATTACH]: JSON.stringify(FRESH), [DRAFT]: "text" });
  });

  it("fails an edit it has no room to mark, and keeps the old value", async () => {
    localStorage.setItem(DRAFT, "old");
    await launch();
    // Enough for the change itself.
    room = 40;
    expect(() => localStorage.setItem(DRAFT, "")).toThrow("full");
    expect(() => localStorage.removeItem(DRAFT)).toThrow("full");
    expect(localStorage.getItem(DRAFT)).toBe("old");
    room = Infinity;
  });
});
