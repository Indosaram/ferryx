import { spawn, type ChildProcess } from "node:child_process";
import { createInterface } from "node:readline";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { claimAccountDrafts, removeAccountDrafts } from "./chat/composer/accountDrafts";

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
    return this.send(name, command, args);
  };

  private send(name: string, command: string, args: Record<string, unknown>): Promise<any> {
    this.id += 1;
    const id = this.id;
    const answer = new Promise((resolve, reject) => {
      this.open.set(id, { resolve, reject });
      this.process.stdin!.write(`${JSON.stringify({ id, command, args })}\n`);
    });
    this.answers = [answer];
    void answer.catch(() => undefined).then(() => this.onAnswer(name));
    return answer;
  }

  /** What the shell reads at the start of a process, also when nothing else answers. */
  shell = () => this.send("shell", "shell", {});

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
  /** The size of the storage. */
  let room = Infinity;
  const used = () => Object.keys(localStorage).reduce((sum, key) => sum + key.length + localStorage.getItem(key)!.length, 0);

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

  /** A new process of the page: fresh module, same storage. `reload`: of the page only. */
  async function open({ reload = false } = {}) {
    if (!reload) vi.stubGlobal("__FERRYX_UPGRADE__", await store.shell());
    stopPage();
    stopPage = openPage();
    restoreStorage();
    Storage.prototype.setItem = function setItem(key: string, value: string) {
      const old = this.getItem(key);
      const grows = value.length - (old === null ? -key.length : old.length);
      if (this === localStorage && grows > 0 && used() + grows > room) throw new DOMException("full", "QuotaExceededError");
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
    // Nothing but the question whose the data is comes before the app.
    expect(store.seen.slice(0, 1)).toEqual(["state"]);
    await leave();
    expect(page()).toEqual(before);
    expect(localStorage.getItem(MARK)).toMatch(/^[0-9a-f-]{36}:\d{16}$/);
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

  it.each(["fails", "gets no answer"])("offers only a new try when the question for older data %s", async (how) => {
    await usedByTheNewApp();
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    store.failing.add("begin");
    (how === "fails" ? store.failing : store.silent).add("olderData");
    hidden = false;
    const before = page();
    const { started } = await open();
    await vi.waitFor(() => expect(store.seen).toContain("olderData"));
    if (how !== "fails") await vi.advanceTimersByTimeAsync(10_000);
    const shown = await choices();
    expect(shown.map((button) => button.textContent)).toEqual(["Try again"]);
    expect(page()).toEqual(before);
    expect((await store.shell()).owner).toBe("native");
    store.failing.clear();
    store.silent.clear();
    shown[0]!.click();
    await started;
    expect(localStorage.getItem(HOSTS)).toBe('["one","two"]');
  });

  it.each(["no store", "its own mark"])("starts a page with %s from its own data when the store does not answer", async (which) => {
    signIn("token-1");
    if (which !== "no store") {
      await launch();
      localStorage.setItem(DRAFT, "text");
      await leave();
    }
    const before = page();
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    store.silent.add("state").add("export").add("settle");
    hidden = false;
    let done = false;
    const { started } = await open();
    void started.then(() => (done = true));
    await vi.advanceTimersByTimeAsync(2_500);
    await store.idle();
    expect(done).toBe(false);
    await vi.advanceTimersByTimeAsync(500);
    await started;
    expect(page()).toEqual(before);
    expect(buttons()).toEqual([]);
    localStorage.setItem(HOSTS, '["one"]');
    // The store answers again at the next start, and the page is still the truth.
    stopPage();
    store.silent.clear();
    vi.useRealTimers();
    await launch();
    expect(page()).toEqual({ ...before, [HOSTS]: '["one"]' });
    await leave();
    expect(await values()).toEqual({ ...before, [HOSTS]: '["one"]' });
  });

  it("starts at once from its own data when the store only answers with an error", async () => {
    signIn("token-1");
    store.failing.add("state");
    await launch();
    expect(page()).toEqual({ [TOKEN]: "token-1", [ORIGIN]: "https://relay" });
  });

  it.each(["the new app owns the data", "the page was emptied", "the store is damaged"])("does not start a page without an answer when %s", async (why) => {
    await usedByTheNewApp();
    if (why !== "the new app owns the data") {
      await launch();
      await leave();
      if (why === "the page was emptied") replaceStorage({});
      else await store.handle("damage");
    }
    const before = page();
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    store.silent.add("state").add("olderData");
    hidden = false;
    await open();
    for (const call of ["state", "olderData"]) {
      await vi.waitFor(() => expect(store.seen.slice(store.seen.lastIndexOf("values") + 1)).toContain(call));
      expect(buttons()).toEqual([]);
      await vi.advanceTimersByTimeAsync(10_000);
    }
    expect((await choices()).map((button) => button.textContent)).toEqual(["Try again"]);
    expect(page()).toEqual(before);
  });

  it("waits for the store when what the shell read is out of date after a reload", async () => {
    await usedByTheNewApp();
    // This process was told that the new app owns the data. The page took it back since.
    await launch();
    localStorage.setItem(DRAFT, "after");
    await leave();
    const before = page();
    store.failing.add("state").add("olderData");
    hidden = false;
    const { started } = await open({ reload: true });
    const [retry] = await choices();
    expect(page()).toEqual(before);
    store.failing.clear();
    retry!.click();
    await started;
    expect(page()).toEqual(before);
  });

  it("starts over the copy of a newer version, and writes it again", async () => {
    signIn("token-1");
    await launch();
    await leave();
    await store.handle("makeNewer");
    await launch();
    expect(buttons()).toEqual([]);
    localStorage.setItem(DRAFT, "text");
    await leave();
    expect(await values()).toEqual({ [TOKEN]: "token-1", [ORIGIN]: "https://relay", [DRAFT]: "text" });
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
    room = used() + 1_000;
    hidden = false;
    const { started } = await open();
    const [retry] = await choices();
    expect(page()).toEqual(before);
    room = Infinity;
    retry!.click();
    await started;
    expect(localStorage.getItem(DRAFT)).toBe(huge);
  });

  it("puts the old data back when only the mark has no room", async () => {
    await usedByTheNewApp();
    await record(DRAFT, "x".repeat(500));
    const before = page();
    const needed = Object.entries(await values()).filter(([key]) => !key.startsWith("idb:"))
      .reduce((sum, [key, value]) => sum + key.length + value.length, 0);
    room = needed + MARK.length;
    hidden = false;
    const { started } = await open();
    const [retry] = await choices();
    expect(page()).toEqual(before);
    room = Infinity;
    retry!.click();
    await started;
    expect(localStorage.getItem(DRAFT)).toBe("x".repeat(500));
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

  it("lets the user sign out and free space in a full storage, whatever number the mark has", async () => {
    signIn("token-1");
    localStorage.setItem(DRAFT, "old");
    await launch();
    await leave();
    hidden = false;
    room = used();
    // Enough changes for a longer number.
    for (let change = 0; change < 12; change += 1) localStorage.setItem(DRAFT, change % 2 ? "one" : "two");
    expect(() => localStorage.setItem(DRAFT, "longer than before")).toThrow("full");
    expect(localStorage.getItem(DRAFT)).toBe("one");
    localStorage.removeItem(TOKEN);
    localStorage.removeItem(ORIGIN);
    localStorage.removeItem(DRAFT);
    expect(page()).toEqual({});
    await leave();
    expect(await values()).toEqual({});
    await launch();
    expect(page()).toEqual({});
  });

  it("removes a value also when the mark cannot be written", async () => {
    signIn("token-1");
    await launch();
    await leave();
    hidden = false;
    Reflect.apply(original.removeItem!.value!, localStorage, [MARK]);
    room = used();
    localStorage.removeItem(TOKEN);
    expect(localStorage.getItem(TOKEN)).toBeNull();
  });

  /**
   * The real page and the real store through both apps, with fixed seeds. There is one true state, and
   * the page or the new app must start with exactly that. Only a choice may replace it.
   */
  it("loses nothing in random use", async () => {
    const STASH = "ferryx.chat.composerStash:v1";
    const LISTED = [TOKEN, ORIGIN, HOSTS, DRAFT, STASH, "ferryx.chatDrafts.account"];
    for (let seed = 1; seed <= 40; seed += 1) {
      vi.useRealTimers();
      store.stop();
      store = new RealStore(process.env.FERRYX_UPGRADE_STORE_SERVER!);
      invoke.mockReset().mockImplementation(store.handle);
      replaceStorage({});
      room = Infinity;
      let state = seed;
      const below = (limit: number) => {
        state = Math.imul(state ^ (state >>> 15), 0x2c1b3c6d) + 0x9e3779b9 | 0;
        return ((state ^ (state >>> 13)) >>> 0) % limit;
      };
      const log = [`seed ${seed}`];
      let app: "closed" | "page" | "new" = "closed";
      let native = false;
      let truth: Record<string, string> = {};
      const ended = new Set<string>();
      const check = (have: Record<string, string | null>) => {
        expect(have, log.join("\n")).toEqual(truth);
        expect(ended.has(have[TOKEN] ?? ""), log.join("\n")).toBe(false);
      };
      const close = async () => {
        if (app === "page") {
          if (below(3) === 0) {
            log.push("killed before its copy");
            store.failing.add("export");
          }
          await leave();
          store.failing.clear();
        }
        app = "closed";
      };
      const startPage = async () => {
        await close();
        const silent = below(3) === 0;
        const noOlder = below(2) === 0;
        log.push(`page${silent ? ", no answer" : ""}${noOlder ? ", no older data" : ""}`);
        vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
        if (silent) store.silent.add("state");
        if (noOlder) store.failing.add("olderData");
        hidden = false;
        const { started } = await open();
        let done = false;
        void started.then(() => (done = true));
        while (!done && buttons().length === 0) {
          await vi.advanceTimersByTimeAsync(500);
          await store.idle();
        }
        if (!done) {
          expect(native, log.join("\n")).toBe(true);
          const shown = buttons();
          expect(shown, log.join("\n")).toHaveLength(noOlder ? 1 : 2);
          store.silent.clear();
          store.failing.clear();
          if (!noOlder && below(2) === 0) {
            log.push("CHOICE: older data");
            shown[1]!.click();
            await started;
            truth = page() as Record<string, string>;
          } else {
            shown[0]!.click();
            await started;
          }
        }
        store.silent.clear();
        store.failing.clear();
        vi.useRealTimers();
        app = "page";
        native = false;
        check(page());
      };
      const startNew = async () => {
        await close();
        log.push("new app");
        if (!native) {
          const [, id, edit] = /^(.{36}):(\d+)$/.exec(localStorage.getItem(MARK) ?? "") ?? [];
          const entries = Object.entries(page()).map(([key, value]) => ({ key, value }));
          await store.handle("takeOver", { snapshot: { id, edit: Number(edit ?? 0), entries } });
        }
        app = "new";
        native = true;
        check(await values());
      };
      /** A change as the app makes it, on the true state first. */
      const change = async (work: (storage: Storage) => void) => {
        const before = { ...truth };
        sessionStorage.clear();
        for (const [key, value] of Object.entries(truth)) sessionStorage.setItem(key, value);
        work(sessionStorage);
        truth = Object.fromEntries(Object.keys(sessionStorage).map((key) => [key, sessionStorage.getItem(key)!]));
        if (before[TOKEN] && before[TOKEN] !== truth[TOKEN]) ended.add(before[TOKEN]);
        if (app === "page") {
          work(localStorage);
          check(page());
        } else {
          const changed = LISTED.filter((key) => before[key] !== truth[key]);
          await store.handle("record", { entries: changed.map((key) => ({ key, value: truth[key] ?? null })) });
          check(await values());
        }
      };
      for (let step = 0; step < 30; step += 1) {
        const pick = below(10);
        if (app === "closed" || pick < 2) await (below(2) ? startPage() : startNew());
        else if (pick < 6) {
          const key = [HOSTS, DRAFT, STASH][below(3)]!;
          const value = below(4) === 0 ? null : `value ${step}`;
          log.push(`${app}: ${key} = ${value}`);
          await change((storage) => (value === null ? storage.removeItem(key) : storage.setItem(key, value)));
        } else if (pick < 8) {
          const account = ["a", "b"][below(2)]!;
          log.push(`${app}: signs in to ${account}`);
          const unowned = truth["ferryx.chatDrafts.account"] === undefined;
          const texts = [truth[DRAFT], truth[STASH]];
          await change((storage) => {
            storage.setItem(TOKEN, `token-${step}`);
            storage.setItem(ORIGIN, "https://relay");
            claimAccountDrafts(storage, account);
          });
          if (unowned) expect([truth[DRAFT], truth[STASH]], log.join("\n")).toEqual(texts);
        } else {
          const deliberate = below(2) === 0;
          log.push(`${app}: ${deliberate ? "signs out" : "is signed out"}, the storage is full`);
          if (app === "page") room = used();
          await change((storage) => {
            storage.removeItem(TOKEN);
            storage.removeItem(ORIGIN);
            if (deliberate) removeAccountDrafts(storage);
          });
          room = Infinity;
        }
      }
      await close();
    }
  }, 120_000);
});
