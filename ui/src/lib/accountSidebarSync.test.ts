import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  ACCOUNT_SESSION_CHANGED_EVENT,
  ACCOUNT_SIDEBAR_REQUEST_TIMEOUT_MS,
  getAccountSidebar,
  putAccountSidebar,
  type AccountSidebarDocument,
  type AccountSidebarState,
} from "../remote/accountSession";
import type { AccountProjectEntry } from "./accountProjectIdentity";
import {
  ACCOUNT_SIDEBAR_LOCK_PREFIX,
  SIDEBAR_RECONNECT_MAX_MS,
  SIDEBAR_UNSUPPORTED_REPROBE_MS,
  applySidebarIntent,
  createAccountSidebarSync,
  type AccountSidebarAccount,
  type AccountSidebarSync,
} from "./accountSidebarSync";
import {
  PROJECTS_STORAGE_KEY,
  accountSidebarDocStorageKey,
  accountSidebarPendingKeyPrefix,
  accountSidebarRejectedStorageKey,
} from "./storageKeys";
import { createLockManager } from "../test/fakeLockManager";
import { memoryStorage } from "../test/memoryStorage";

const ORIGIN = "https://account.test";
const ACCOUNT_A: AccountSidebarAccount = { accountOrigin: ORIGIN, sessionToken: "token-a", accountId: "acct-a" };
const ACCOUNT_B: AccountSidebarAccount = { accountOrigin: ORIGIN, sessionToken: "token-b", accountId: "acct-b" };
const LOCK_A = `${ACCOUNT_SIDEBAR_LOCK_PREFIX}acct-a`;

const project = (machineId: string, workspaceId: string): AccountProjectEntry => ({
  key: `${machineId}/${workspaceId}`, machineId, workspaceId, label: workspaceId,
});
const doc = (...projects: AccountProjectEntry[]): AccountSidebarDocument => ({
  schemaVersion: 1, projects, collapsedKeys: [], showWorktrees: null, importedMachines: [],
});
const keys = (document: AccountSidebarDocument | null | undefined) => document?.projects.map((row) => row.key);

const X = project("m-b", "x");
const Y = project("m-b", "y");
const Z = project("m-a", "z");

function reply(status: number, body: unknown): Response {
  return {
    ok: status >= 200 && status < 300,
    status,
    json: async () => JSON.parse(JSON.stringify(body)),
  } as unknown as Response;
}

/** One window's view of a machine's shared storage: its writes reach the other windows as `storage` events. */
function windowStorage(shared: Storage, broadcast: (init: StorageEventInit) => void): Storage {
  return {
    get length() { return shared.length; },
    key: (index: number) => shared.key(index),
    getItem: (key: string) => shared.getItem(key),
    setItem(key: string, value: string) {
      const oldValue = shared.getItem(key);
      shared.setItem(key, value);
      if (oldValue !== value) broadcast({ key, oldValue, newValue: value });
    },
    removeItem(key: string) {
      const oldValue = shared.getItem(key);
      if (oldValue === null) return;
      shared.removeItem(key);
      broadcast({ key, oldValue, newValue: null });
    },
    clear() {
      shared.clear();
      broadcast({ key: null });
    },
  } as unknown as Storage;
}

/** The account server's sidebar routes as `sidebar_doc.rs` answers them, behind a mocked `fetch`. */
function createServer() {
  const parked = new Set<() => void>();
  const server = {
    revision: 0,
    document: null as AccountSidebarDocument | null,
    offline: false,
    unsupported: false,
    unauthorized: false,
    eagerUnchanged: false,
    /** A parked GET answered at once with the revision it named, as a lagging replica might. */
    staleAnswer: false,
    /** A lagging replica: a parked GET is answered at once with this older state. */
    lagging: null as AccountSidebarState | null,
    /** A lagging replica: a GET without `afterRevision` is answered with this older state. */
    laggingUnconditional: null as AccountSidebarState | null,
    conflicts: 0,
    reject: (_document: AccountSidebarDocument): 400 | 413 | null => null,
    beforePut: () => {},
    requests: [] as { method: string; afterRevision: string | null }[],
    parked,
    /** A write from another machine. */
    write(document: AccountSidebarDocument) {
      server.revision += 1;
      server.document = JSON.parse(JSON.stringify(document));
      for (const wake of [...parked]) wake();
    },
    state(): AccountSidebarState {
      return { revision: server.revision, document: server.document };
    },
  };
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(String(input));
    const method = init?.method ?? "GET";
    const afterRevision = url.searchParams.get("afterRevision");
    server.requests.push({ method, afterRevision });
    if (server.offline) throw new TypeError("Failed to fetch");
    if (server.unsupported) return reply(404, { code: "NOT_FOUND", message: "no such route" });
    if (server.unauthorized) return reply(401, { code: "UNAUTHORIZED", message: "session expired" });
    if (method === "PUT") {
      server.beforePut();
      const body = JSON.parse(String(init?.body));
      const refused = server.reject(body.document);
      if (refused === 413) {
        return reply(413, { code: "SIDEBAR_TOO_LARGE", message: "the sidebar request body is limited to 65536 bytes", details: { limit: 65536 } });
      }
      if (refused === 400) return reply(400, { code: "INVALID_SIDEBAR", message: "project label is at most 200 bytes" });
      if (body.expectedRevision !== server.revision) {
        server.conflicts += 1;
        return reply(409, {
          code: "SIDEBAR_CONFLICT", message: "another device wrote a newer sidebar document", details: { current: server.state() },
        });
      }
      server.write(body.document);
      return reply(200, server.state());
    }
    if (afterRevision !== null && server.lagging) return reply(200, server.lagging);
    if (afterRevision === null && server.laggingUnconditional) return reply(200, server.laggingUnconditional);
    if (afterRevision === null || Number(afterRevision) !== server.revision) return reply(200, server.state());
    if (server.eagerUnchanged) return reply(200, { unchanged: true, revision: server.revision });
    if (server.staleAnswer) return reply(200, { revision: Number(afterRevision), document: server.document });
    return new Promise<Response>((resolve, reject) => {
      const signal = init?.signal ?? null;
      const finish = () => {
        clearTimeout(timer);
        parked.delete(wake);
        signal?.removeEventListener("abort", abort);
      };
      const wake = () => { finish(); resolve(reply(200, server.state())); };
      const abort = () => { finish(); reject(new DOMException("The operation was aborted.", "AbortError")); };
      const timer = setTimeout(() => { finish(); resolve(reply(200, { unchanged: true, revision: Number(afterRevision) })); }, 25_000);
      parked.add(wake);
      signal?.addEventListener("abort", abort, { once: true });
    });
  }));
  return server;
}

const opened: AccountSidebarSync[] = [];

/** One desktop: windows share its storage and its Web Locks, and see each other's writes as `storage` events. */
function createMachine(self: string) {
  const storage = memoryStorage();
  const locks = createLockManager();
  const targets: EventTarget[] = [];
  let account: AccountSidebarAccount | null = ACCOUNT_A;
  return {
    self,
    storage,
    locks,
    setAccount(next: AccountSidebarAccount | null) { account = next; },
    open() {
      const target = new EventTarget();
      targets.push(target);
      const store = createAccountSidebarSync({
        currentAccount: () => account,
        self,
        storage: windowStorage(storage, (init) => {
          for (const other of targets) if (other !== target) other.dispatchEvent(new StorageEvent("storage", init));
        }),
        events: target,
        locks: locks.manager,
        random: () => 0.5,
      });
      opened.push(store);
      return {
        store,
        target,
        close() {
          store.dispose();
          targets.splice(targets.indexOf(target), 1);
        },
      };
    },
  };
}

function seedCache(storage: Storage, accountId: string, base: AccountSidebarState) {
  storage.setItem(accountSidebarDocStorageKey(accountId), JSON.stringify({ base, status: "synced", reason: null }));
}

function pendingKeys(storage: Storage, accountId: string): string[] {
  const prefix = accountSidebarPendingKeyPrefix(accountId);
  return Array.from({ length: storage.length }, (_, index) => storage.key(index) ?? "").filter((key) => key.startsWith(prefix));
}

async function settle() {
  for (let round = 0; round < 40; round += 1) await vi.advanceTimersByTimeAsync(0);
}

beforeEach(() => {
  vi.useFakeTimers({ now: new Date("2026-12-16T00:00:00Z") });
});

afterEach(() => {
  for (const store of opened.splice(0)) store.dispose();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("account sidebar sync", () => {
  it("a 409 rebase keeps both machines' adds", async () => {
    const server = createServer();
    server.write(doc(X));
    const machineB = createMachine("m-b");
    const b = machineB.open();
    await settle();
    expect(b.store.status).toBe("synced");

    const machineA = createMachine("m-a");
    seedCache(machineA.storage, "acct-a", { revision: 1, document: doc(X) });
    b.store.apply({ type: "addProject", project: Y });
    await settle();
    expect(server.revision).toBe(2);

    const a = machineA.open();
    a.store.apply({ type: "addProject", project: Z });
    await settle();

    expect(server.conflicts).toBeGreaterThanOrEqual(1);
    expect(keys(server.document)).toEqual(["m-b/x", "m-b/y", "m-a/z"]);
    expect(keys(a.store.document)).toEqual(["m-b/x", "m-b/y", "m-a/z"]);
    expect(keys(b.store.document)).toEqual(["m-b/x", "m-b/y", "m-a/z"]);
    expect(a.store.pending).toEqual([]);
    expect(a.store.status).toBe("synced");
  });

  it("a remove racing an add of a different project keeps the add", async () => {
    const server = createServer();
    const W = project("m-a", "w");
    server.write(doc(X, W));
    const machineA = createMachine("m-a");
    seedCache(machineA.storage, "acct-a", { revision: 1, document: doc(X, W) });
    server.write(doc(X, W, Y));

    const a = machineA.open();
    a.store.apply({ type: "removeProject", key: W.key });
    await settle();

    expect(server.conflicts).toBeGreaterThanOrEqual(1);
    expect(keys(server.document)).toEqual(["m-b/x", "m-b/y"]);
    expect(keys(a.store.document)).toEqual(["m-b/x", "m-b/y"]);
  });

  it("a reorder racing a remove does not resurrect the removed key", async () => {
    const server = createServer();
    server.write(doc(X, Y, Z));
    const machineA = createMachine("m-a");
    seedCache(machineA.storage, "acct-a", { revision: 1, document: doc(X, Y, Z) });
    server.write(doc(X, Z));

    const a = machineA.open();
    a.store.apply({ type: "reorderProjects", keys: [Z.key, Y.key, X.key] });
    await settle();

    expect(server.conflicts).toBeGreaterThanOrEqual(1);
    expect(keys(server.document)).toEqual(["m-a/z", "m-b/x"]);
    expect(keys(a.store.document)).not.toContain("m-b/y");
    // A group drag lists its members contiguously; a key added meanwhile stays after them.
    const added = project("m-c", "n");
    expect(keys(applySidebarIntent(doc(X, Y, added), { type: "reorderProjects", keys: [Y.key, X.key] }, "m-a")))
      .toEqual(["m-b/y", "m-b/x", "m-c/n"]);
  });

  it("a 400-rejected intent does not block the next one and sets reason rejected", async () => {
    const server = createServer();
    server.write(doc(X));
    const bad = project("m-a", "bad");
    const good = project("m-a", "good");
    server.reject = (document) => document.projects.some((row) => row.key === bad.key) ? 400 : null;
    const machineA = createMachine("m-a");
    const a = machineA.open();
    await settle();

    a.store.apply({ type: "addProject", project: bad });
    a.store.apply({ type: "addProject", project: good });
    await settle();

    expect(keys(server.document)).toEqual(["m-b/x", "m-a/good"]);
    expect(a.store.reason).toBe("rejected");
    expect(a.store.pending).toEqual([]);
    expect(a.store.status).toBe("synced");
    const rejected = JSON.parse(machineA.storage.getItem(accountSidebarRejectedStorageKey("acct-a")) ?? "[]");
    expect(rejected).toHaveLength(1);
    expect(rejected[0]).toMatchObject({ code: "INVALID_SIDEBAR", status: 400, intent: { type: "addProject", project: bad } });
  });

  it("a 413-rejected intent is dead-lettered without blocking the queue", async () => {
    const server = createServer();
    server.write(doc(X));
    const huge = project("m-a", "huge");
    server.reject = (document) => document.projects.some((row) => row.key === huge.key) ? 413 : null;
    const machineA = createMachine("m-a");
    const a = machineA.open();
    await settle();

    a.store.apply({ type: "addProject", project: huge });
    a.store.apply({ type: "setShowWorktrees", value: true });
    await settle();

    expect(server.document?.showWorktrees).toBe(true);
    expect(keys(server.document)).toEqual(["m-b/x"]);
    expect(a.store.reason).toBe("rejected");
    expect(pendingKeys(machineA.storage, "acct-a")).toEqual([]);
    const rejected = JSON.parse(machineA.storage.getItem(accountSidebarRejectedStorageKey("acct-a")) ?? "[]");
    expect(rejected[0]).toMatchObject({ code: "SIDEBAR_TOO_LARGE", status: 413 });
  });

  it("a refused importLocal is dead-lettered once and remembered as importRefused across a reload", async () => {
    const server = createServer();
    server.write(doc(X));
    server.reject = (document) => document.importedMachines.includes("m-a") ? 413 : null;
    const machineA = createMachine("m-a");
    const a = machineA.open();
    await settle();
    expect(a.store.getSnapshot().importRefused).toBe(false);

    a.store.apply({ type: "importLocal", projects: [Z] });
    // Before the flush the pending import is in the document but not in the confirmed one.
    expect(keys(a.store.document)).toEqual(["m-b/x", "m-a/z"]);
    expect(keys(a.store.getSnapshot().confirmed)).toEqual(["m-b/x"]);
    await settle();

    expect(a.store.getSnapshot().importRefused).toBe(true);
    expect(server.document?.importedMachines).toEqual([]);
    const puts = server.requests.filter((request) => request.method === "PUT").length;
    expect(puts).toBe(1);
    a.close();
    const reopened = machineA.open();
    await settle();
    expect(reopened.store.getSnapshot().importRefused).toBe(true);
    expect(server.requests.filter((request) => request.method === "PUT").length).toBe(puts);
  });

  it("two windows appending at the same time both keep their intent", async () => {
    const server = createServer();
    server.write(doc(X));
    const machineA = createMachine("m-a");
    const first = machineA.open();
    const second = machineA.open();
    await settle();

    first.store.apply({ type: "addProject", project: project("m-a", "one") });
    second.store.apply({ type: "addProject", project: project("m-a", "two") });
    expect(new Set(pendingKeys(machineA.storage, "acct-a")).size).toBe(2);
    await settle();

    // The two windows queued in the same millisecond, so either order is a valid merge.
    const both = ["m-a/one", "m-a/two", "m-b/x"];
    expect(keys(server.document)?.slice().sort()).toEqual(both);
    expect(keys(first.store.document)).toEqual(keys(server.document));
    expect(keys(second.store.document)).toEqual(keys(server.document));
    expect(first.store.pending).toEqual([]);
    expect(second.store.pending).toEqual([]);
  });

  it("a machine moved offline trades places only within its group, beside another project moved or re-keyed meanwhile", async () => {
    const P = project("m-b", "p");
    const Q = project("m-b", "q");
    const server = createServer();
    server.write(doc(X, P, Y, Z));
    const machineA = createMachine("m-a");
    seedCache(machineA.storage, "acct-a", { revision: 1, document: doc(X, P, Y, Z) });
    server.offline = true;
    const before = machineA.open();
    before.store.apply({ type: "reorderWithin", keys: [Z.key, X.key] });
    expect(keys(before.store.document)).toEqual([Z, P, Y, X].map((entry) => entry.key));
    await settle();
    before.close();

    // Another desktop moved Y to the front and re-keyed P as Q.
    server.write(doc(Y, X, Q, Z));
    const after = machineA.open();
    expect(after.store.pending).toEqual([{ type: "reorderWithin", keys: [Z.key, X.key] }]);
    server.offline = false;
    await vi.advanceTimersByTimeAsync(SIDEBAR_RECONNECT_MAX_MS);
    await settle();

    expect(keys(server.document)).toEqual([Y, Z, Q, X].map((entry) => entry.key));
    expect(after.store.pending).toEqual([]);
  });

  it("a machine re-keyed meanwhile keeps its place when its group is reordered", () => {
    const Q = project("m-b", "q");
    expect(keys(applySidebarIntent(doc(Q, Y, Z), { type: "reorderWithin", keys: [Z.key, X.key, Y.key] }, "m-a")))
      .toEqual([Q, Z, Y].map((entry) => entry.key));
  });

  it("an edit made offline is queued, survives a reload of the store, and is applied on reconnect next to a concurrent edit from another machine", async () => {
    const server = createServer();
    server.write(doc(X));
    server.offline = true;
    const machineA = createMachine("m-a");
    const before = machineA.open();
    await settle();
    expect(before.store.status).toBe("offline");

    before.store.apply({ type: "addProject", project: Z });
    expect(before.store.pending).toHaveLength(1);
    expect(keys(before.store.document)).toEqual(["m-a/z"]);
    before.close();

    server.write(doc(X, Y));
    const after = machineA.open();
    expect(after.store.pending).toEqual([{ type: "addProject", project: Z }]);
    expect(keys(after.store.document)).toEqual(["m-a/z"]);
    await settle();
    expect(after.store.status).toBe("offline");

    server.offline = false;
    await vi.advanceTimersByTimeAsync(SIDEBAR_RECONNECT_MAX_MS);
    await settle();

    expect(keys(server.document)).toEqual(["m-b/x", "m-b/y", "m-a/z"]);
    expect(keys(after.store.document)).toEqual(["m-b/x", "m-b/y", "m-a/z"]);
    expect(after.store.pending).toEqual([]);
    expect(after.store.status).toBe("synced");
  });

  it("a quiet 25 s long-poll keeps status synced with an explicit 35 s request timeout", async () => {
    const server = createServer();
    server.write(doc(X));
    const a = createMachine("m-a").open();
    await settle();
    expect(a.store.status).toBe("synced");
    expect(server.requests.at(-1)).toEqual({ method: "GET", afterRevision: "1" });
    const statuses: string[] = [];
    a.store.subscribe(() => statuses.push(a.store.status));

    await vi.advanceTimersByTimeAsync(15_000);
    expect(server.parked.size).toBe(1);
    await vi.advanceTimersByTimeAsync(10_000);
    await settle();

    expect(a.store.status).toBe("synced");
    expect(statuses).toEqual([]);
    expect(server.requests.filter((request) => request.afterRevision === "1")).toHaveLength(2);
    expect(server.parked.size).toBe(1);
    a.close();

    expect(ACCOUNT_SIDEBAR_REQUEST_TIMEOUT_MS).toBe(35_000);
    vi.stubGlobal("fetch", vi.fn((_input: RequestInfo | URL, init?: RequestInit) => new Promise<Response>((_resolve, reject) => {
      init?.signal?.addEventListener("abort", () => reject(new DOMException("The operation was aborted.", "AbortError")));
    })));
    let settled = false;
    const outcome = getAccountSidebar(ORIGIN, "token-a", 1).then(() => "answered", (error: { code?: string }) => error.code);
    void outcome.finally(() => { settled = true; });
    await vi.advanceTimersByTimeAsync(34_999);
    expect(settled).toBe(false);
    await vi.advanceTimersByTimeAsync(1);
    expect(await outcome).toBe("REQUEST_TIMEOUT");
  });

  it("an unchanged answer sooner than 1 s waits 1 s before the next GET", async () => {
    const server = createServer();
    server.write(doc(X));
    server.eagerUnchanged = true;
    createMachine("m-a").open();
    await settle();
    const gets = () => server.requests.filter((request) => request.method === "GET").length;
    const count = gets();

    await vi.advanceTimersByTimeAsync(999);
    expect(gets()).toBe(count);
    await vi.advanceTimersByTimeAsync(1);
    expect(gets()).toBe(count + 1);
  });

  it("a long-poll answer updates subscribers once", async () => {
    const server = createServer();
    server.write(doc(X));
    const a = createMachine("m-a").open();
    await settle();
    const listener = vi.fn();
    a.store.subscribe(listener);

    server.write(doc(X, Y));
    await settle();

    expect(listener).toHaveBeenCalledTimes(1);
    expect(a.store.revision).toBe(2);
    expect(keys(a.store.document)).toEqual(["m-b/x", "m-b/y"]);
  });

  it("a secondary-window intent is flushed by the lock holder", async () => {
    const server = createServer();
    server.write(doc(X));
    const machineA = createMachine("m-a");
    const holder = machineA.open();
    const secondary = machineA.open();
    await settle();
    expect(machineA.locks.heldBy(LOCK_A)).toBe(1);

    secondary.store.apply({ type: "addProject", project: Z });
    expect(secondary.store.pending).toHaveLength(1);
    await settle();

    expect(keys(server.document)).toEqual(["m-b/x", "m-a/z"]);
    expect(machineA.locks.heldBy(LOCK_A)).toBe(1);
    expect(secondary.store.pending).toEqual([]);
    expect(keys(secondary.store.document)).toEqual(["m-b/x", "m-a/z"]);
    expect(secondary.store.status).toBe("synced");
    expect(keys(holder.store.document)).toEqual(["m-b/x", "m-a/z"]);
  });

  it("after the holder window closes, a remote change still reaches a remaining secondary window", async () => {
    const server = createServer();
    server.write(doc(X));
    const machineA = createMachine("m-a");
    const holder = machineA.open();
    const secondary = machineA.open();
    await settle();
    expect(machineA.locks.heldBy(LOCK_A)).toBe(1);

    holder.close();
    await settle();
    expect(machineA.locks.heldBy(LOCK_A)).toBe(2);

    server.write(doc(X, Y));
    await settle();
    expect(secondary.store.revision).toBe(2);
    expect(keys(secondary.store.document)).toEqual(["m-b/x", "m-b/y"]);
  });

  it("sign-out sets signedOut and leaves ferryx.projects unchanged", async () => {
    const server = createServer();
    server.write(doc(X));
    const machineA = createMachine("m-a");
    const ownList = JSON.stringify([{ workspaceId: "local-only", repoRoot: "/repo", gitRoot: null }]);
    machineA.storage.setItem(PROJECTS_STORAGE_KEY, ownList);
    const a = machineA.open();
    await settle();
    expect(a.store.status).toBe("synced");
    expect(server.parked.size).toBe(1);
    const cache = machineA.storage.getItem(accountSidebarDocStorageKey("acct-a"));

    machineA.setAccount(null);
    a.target.dispatchEvent(new CustomEvent(ACCOUNT_SESSION_CHANGED_EVENT));
    await settle();

    expect(a.store.status).toBe("signedOut");
    expect(a.store.document).toBeNull();
    expect(server.parked.size).toBe(0);
    expect(machineA.storage.getItem(PROJECTS_STORAGE_KEY)).toBe(ownList);
    expect(machineA.storage.getItem(accountSidebarDocStorageKey("acct-a"))).toBe(cache);
    expect(a.store.apply({ type: "addProject", project: Z })).toBe(false);
    const requests = server.requests.length;
    await vi.advanceTimersByTimeAsync(SIDEBAR_UNSUPPORTED_REPROBE_MS);
    expect(server.requests).toHaveLength(requests);
  });

  it("an account switch stops the loop and leaves the other account's cache untouched", async () => {
    const server = createServer();
    server.write(doc(X));
    server.offline = true;
    const machineA = createMachine("m-a");
    seedCache(machineA.storage, "acct-a", { revision: 1, document: doc(X) });
    const a = machineA.open();
    await settle();
    a.store.apply({ type: "addProject", project: Z });
    const cacheA = machineA.storage.getItem(accountSidebarDocStorageKey("acct-a"));
    const queuedA = pendingKeys(machineA.storage, "acct-a");
    expect(queuedA).toHaveLength(1);

    machineA.setAccount(ACCOUNT_B);
    a.target.dispatchEvent(new CustomEvent(ACCOUNT_SESSION_CHANGED_EVENT));
    server.offline = false;
    await settle();

    expect(a.store.pending).toEqual([]);
    expect(keys(a.store.document)).toEqual(["m-b/x"]);
    expect(machineA.storage.getItem(accountSidebarDocStorageKey("acct-a"))).toBe(cacheA);
    expect(pendingKeys(machineA.storage, "acct-a")).toEqual(queuedA);
    expect(keys(server.document)).toEqual(["m-b/x"]);
  });

  it("unsupported re-probes after 10 minutes", async () => {
    const server = createServer();
    server.unsupported = true;
    const a = createMachine("m-a").open();
    await settle();
    expect(a.store.status).toBe("unsupported");
    const requests = server.requests.length;

    await vi.advanceTimersByTimeAsync(SIDEBAR_UNSUPPORTED_REPROBE_MS - 1);
    expect(server.requests).toHaveLength(requests);
    server.unsupported = false;
    server.write(doc(X));
    await vi.advanceTimersByTimeAsync(1);
    await settle();

    expect(server.requests.length).toBeGreaterThan(requests);
    expect(a.store.status).toBe("synced");
    expect(keys(a.store.document)).toEqual(["m-b/x"]);
  });

  it("a flush that keeps losing the compare-and-set backs off as conflictRetrying, then lands", async () => {
    const server = createServer();
    server.write(doc(X));
    const a = createMachine("m-a").open();
    await settle();
    server.beforePut = () => server.write(server.document ?? doc());

    a.store.apply({ type: "addProject", project: Z });
    await settle();
    expect(a.store.status).toBe("conflictRetrying");
    expect(server.conflicts).toBe(5);
    expect(a.store.pending).toHaveLength(1);

    server.beforePut = () => {};
    await vi.advanceTimersByTimeAsync(SIDEBAR_RECONNECT_MAX_MS);
    await settle();
    expect(keys(server.document)).toEqual(["m-b/x", "m-a/z"]);
    expect(a.store.status).toBe("synced");
    expect(a.store.pending).toEqual([]);
  });

  it("a parked GET answered at once with no newer revision waits 1 s before the next GET", async () => {
    const server = createServer();
    server.write(doc(X));
    server.staleAnswer = true;
    createMachine("m-a").open();
    await settle();
    const gets = () => server.requests.filter((request) => request.method === "GET").length;
    const count = gets();

    await vi.advanceTimersByTimeAsync(999);
    expect(gets()).toBe(count);
    await vi.advanceTimersByTimeAsync(1);
    expect(gets()).toBe(count + 1);
  });

  it("a parked GET answered with an older revision by a lagging replica keeps the newer base", async () => {
    const server = createServer();
    server.write(doc(X));
    server.write(doc(X, Y));
    server.lagging = { revision: 1, document: doc(X) };
    const machineA = createMachine("m-a");
    const a = machineA.open();
    await settle();

    expect(server.requests.some((request) => request.method === "GET" && request.afterRevision === "2")).toBe(true);
    expect(a.store.revision).toBe(2);
    expect(keys(a.store.document)).toEqual(["m-b/x", "m-b/y"]);
    expect(a.store.status).toBe("synced");
    const cached = JSON.parse(machineA.storage.getItem(accountSidebarDocStorageKey("acct-a")) ?? "null");
    expect(cached.base.revision).toBe(2);

    // Once the replica catches up, a newer revision still lands.
    server.lagging = null;
    await vi.advanceTimersByTimeAsync(1_000);
    await settle();
    server.write(doc(X, Y, Z));
    await settle();
    expect(a.store.revision).toBe(3);
    expect(keys(a.store.document)).toEqual(["m-b/x", "m-b/y", "m-a/z"]);
  });

  it("a GET without afterRevision answered with an older revision by a lagging replica keeps the newer base", async () => {
    const server = createServer();
    server.write(doc(X));
    server.write(doc(X, Y));
    server.laggingUnconditional = { revision: 1, document: doc(X) };
    const machineA = createMachine("m-a");
    seedCache(machineA.storage, "acct-a", { revision: 2, document: doc(X, Y) });
    const a = machineA.open();
    await settle();

    // The first GET after a start from a cache names no revision.
    expect(server.requests[0]).toEqual({ method: "GET", afterRevision: null });
    expect(a.store.revision).toBe(2);
    expect(keys(a.store.document)).toEqual(["m-b/x", "m-b/y"]);
    expect(a.store.status).toBe("synced");
    expect(JSON.parse(machineA.storage.getItem(accountSidebarDocStorageKey("acct-a")) ?? "null").base.revision).toBe(2);

    // So does the first GET after a backoff.
    await vi.advanceTimersByTimeAsync(1_000);
    await settle();
    expect(server.requests.at(-1)).toEqual({ method: "GET", afterRevision: "2" });
    server.offline = true;
    await vi.advanceTimersByTimeAsync(25_000);
    await settle();
    expect(a.store.status).toBe("offline");
    server.offline = false;
    const sent = server.requests.length;
    await vi.advanceTimersByTimeAsync(SIDEBAR_RECONNECT_MAX_MS);
    await settle();
    expect(server.requests[sent]).toEqual({ method: "GET", afterRevision: null });
    expect(a.store.revision).toBe(2);
    expect(keys(a.store.document)).toEqual(["m-b/x", "m-b/y"]);
    expect(a.store.status).toBe("synced");
    expect(JSON.parse(machineA.storage.getItem(accountSidebarDocStorageKey("acct-a")) ?? "null").base.revision).toBe(2);
  });

  it("a cached synced status shows connecting until the first GET answers", async () => {
    const machineA = createMachine("m-a");
    seedCache(machineA.storage, "acct-a", { revision: 1, document: doc(X) });
    vi.stubGlobal("fetch", vi.fn((_input: RequestInfo | URL, init?: RequestInit) => new Promise<Response>((_resolve, reject) => {
      init?.signal?.addEventListener("abort", () => reject(new DOMException("The operation was aborted.", "AbortError")));
    })));
    const holder = machineA.open();
    const secondary = machineA.open();
    await settle();

    expect(holder.store.status).toBe("connecting");
    expect(secondary.store.status).toBe("connecting");
    expect(keys(holder.store.document)).toEqual(["m-b/x"]);
    await vi.advanceTimersByTimeAsync(ACCOUNT_SIDEBAR_REQUEST_TIMEOUT_MS);
    await settle();
    expect(holder.store.status).toBe("offline");
    expect(secondary.store.status).toBe("offline");
  });

  it("a 401 on the long-poll stops retrying as unauthorized and resumes only on an account session change", async () => {
    const server = createServer();
    server.write(doc(X));
    server.unauthorized = true;
    const machineA = createMachine("m-a");
    const a = machineA.open();
    await settle();
    expect(a.store.status).toBe("unauthorized");
    a.store.apply({ type: "addProject", project: Z });
    const requests = server.requests.length;

    await vi.advanceTimersByTimeAsync(2 * SIDEBAR_UNSUPPORTED_REPROBE_MS);
    await settle();
    expect(server.requests).toHaveLength(requests);
    expect(a.store.status).toBe("unauthorized");
    expect(a.store.pending).toHaveLength(1);

    server.unauthorized = false;
    machineA.setAccount({ ...ACCOUNT_A, sessionToken: "token-a2" });
    a.target.dispatchEvent(new CustomEvent(ACCOUNT_SESSION_CHANGED_EVENT));
    await settle();
    expect(a.store.status).toBe("synced");
    expect(keys(server.document)).toEqual(["m-b/x", "m-a/z"]);
    expect(a.store.pending).toEqual([]);
  });

  it("a 401 on a write stops retrying as unauthorized and keeps the intent", async () => {
    const server = createServer();
    server.write(doc(X));
    const a = createMachine("m-a").open();
    await settle();
    expect(a.store.status).toBe("synced");
    server.unauthorized = true;

    a.store.apply({ type: "addProject", project: Z });
    await settle();
    expect(server.requests.at(-1)?.method).toBe("PUT");
    expect(a.store.status).toBe("unauthorized");
    const requests = server.requests.length;
    await vi.advanceTimersByTimeAsync(SIDEBAR_RECONNECT_MAX_MS * 4);
    await settle();
    expect(server.requests).toHaveLength(requests);
    expect(a.store.pending).toEqual([{ type: "addProject", project: Z }]);
  });

  it("a refused change stops being the reason once a later flush lands every write", async () => {
    const server = createServer();
    server.write(doc(X));
    const bad = project("m-a", "bad");
    server.reject = (document) => document.projects.some((row) => row.key === bad.key) ? 400 : null;
    const a = createMachine("m-a").open();
    await settle();
    a.store.apply({ type: "addProject", project: bad });
    await settle();
    expect(a.store.reason).toBe("rejected");

    a.store.apply({ type: "addProject", project: Z });
    await settle();
    expect(keys(server.document)).toEqual(["m-b/x", "m-a/z"]);
    expect(a.store.reason).toBeNull();
  });

  it("collapse, remove and import follow the rebase rules", () => {
    const start = { ...doc(X, Y), collapsedKeys: [X.key] };
    const collapsed = applySidebarIntent(start, { type: "setCollapsed", keys: [Y.key, "m-b/gone"], collapsed: true }, "m-a");
    expect(collapsed.collapsedKeys).toEqual([X.key, Y.key]);
    expect(applySidebarIntent(collapsed, { type: "setCollapsed", keys: [X.key], collapsed: false }, "m-a").collapsedKeys).toEqual([Y.key]);
    const removed = applySidebarIntent(collapsed, { type: "removeProject", key: Y.key }, "m-a");
    expect(keys(removed)).toEqual([X.key]);
    expect(removed.collapsedKeys).toEqual([X.key]);
    const imported = applySidebarIntent(removed, { type: "importLocal", projects: [X, Z, Z] }, "m-a");
    expect(keys(imported)).toEqual([X.key, Z.key]);
    expect(imported.importedMachines).toEqual(["m-a"]);
    expect(applySidebarIntent(imported, { type: "importLocal", projects: [] }, "m-a").importedMachines).toEqual(["m-a"]);
  });

  it("a rename keeps the old key's place and does nothing once the old key was removed elsewhere", () => {
    const renamed = project("m-a", "z2");
    const start = { ...doc(X, Z, Y), collapsedKeys: [Z.key] };
    const moved = applySidebarIntent(start, { type: "renameProject", from: Z.key, project: renamed }, "m-a");
    expect(keys(moved)).toEqual([X.key, renamed.key, Y.key]);
    expect(moved.collapsedKeys).toEqual([renamed.key]);
    const removedElsewhere = applySidebarIntent(start, { type: "removeProject", key: Z.key }, "m-b");
    expect(applySidebarIntent(removedElsewhere, { type: "renameProject", from: Z.key, project: renamed }, "m-a"))
      .toBe(removedElsewhere);
    const alreadyThere = applySidebarIntent(doc(Z, renamed), { type: "renameProject", from: Z.key, project: renamed }, "m-a");
    expect(keys(alreadyThere)).toEqual([renamed.key]);
  });
});

describe("account sidebar wire", () => {
  let responses: Response[];
  let calls: { url: string; init?: RequestInit }[];

  beforeEach(() => {
    responses = [];
    calls = [];
    vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      calls.push({ url: String(input), init });
      const next = responses.shift();
      if (!next) throw new Error("unexpected request");
      return next;
    }));
  });

  it("reads and writes the sidebar with the server's shapes", async () => {
    responses.push(reply(200, { revision: 3, document: doc(X) }), reply(200, { unchanged: true, revision: 3 }),
      reply(200, { revision: 4, document: doc(X, Y) }));
    await expect(getAccountSidebar(ORIGIN, "token-a", null)).resolves.toEqual({ kind: "state", revision: 3, document: doc(X) });
    await expect(getAccountSidebar(ORIGIN, "token-a", 3)).resolves.toEqual({ kind: "unchanged", revision: 3 });
    await expect(putAccountSidebar(ORIGIN, "token-a", 3, "m-a", doc(X, Y))).resolves.toEqual({ revision: 4, document: doc(X, Y) });
    expect(calls.map((call) => call.url)).toEqual([
      `${ORIGIN}/api/account/v1/sidebar`,
      `${ORIGIN}/api/account/v1/sidebar?afterRevision=3`,
      `${ORIGIN}/api/account/v1/sidebar`,
    ]);
    expect(calls[1].init).toMatchObject({ cache: "no-store", headers: { Authorization: "Bearer token-a" } });
    expect(calls[2].init?.method).toBe("PUT");
    expect(JSON.parse(String(calls[2].init?.body))).toEqual({ expectedRevision: 3, machineId: "m-a", document: doc(X, Y) });
  });

  it("maps 404 to unsupported and keeps the server's error codes and conflict state", async () => {
    responses.push(reply(404, { code: "NOT_FOUND" }), reply(404, {}),
      reply(503, { code: "SIDEBAR_UNAVAILABLE", message: "this account store has no sidebar table yet" }),
      reply(409, { code: "SIDEBAR_CONFLICT", message: "newer", details: { current: { revision: 9, document: null } } }));
    await expect(getAccountSidebar(ORIGIN, "token-a", 0)).resolves.toEqual({ kind: "unsupported" });
    await expect(putAccountSidebar(ORIGIN, "token-a", 0, "m-a", doc())).rejects.toMatchObject({ status: 404, code: "SIDEBAR_UNSUPPORTED" });
    await expect(getAccountSidebar(ORIGIN, "token-a", 0)).rejects.toMatchObject({ status: 503, code: "SIDEBAR_UNAVAILABLE" });
    await expect(putAccountSidebar(ORIGIN, "token-a", 0, "m-a", doc())).rejects.toMatchObject({
      status: 409, code: "SIDEBAR_CONFLICT", details: { current: { revision: 9, document: null } },
    });
  });

  it("refuses a malformed answer as INVALID_RESPONSE", async () => {
    const notJson = { ok: true, status: 200, json: async () => { throw new SyntaxError("Unexpected token <"); } } as unknown as Response;
    responses.push(notJson, reply(200, { revision: 2, document: { ...doc(X), schemaVersion: 2 } }),
      reply(200, { revision: 2 }), reply(200, { unchanged: true }),
      reply(200, { revision: 2, document: { ...doc(), projects: [{ key: "a/b", machineId: "a" }] } }));
    for (let attempt = 0; attempt < 5; attempt += 1) {
      await expect(getAccountSidebar(ORIGIN, "token-a", 1)).rejects.toMatchObject({ code: "INVALID_RESPONSE" });
    }
  });
});
