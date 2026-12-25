import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

type Store = typeof import("./themeBackgroundStore");
type Handler = (() => void) | null;

/** The IndexedDB calls the store makes, shared by every "window" of a test. */
function fakeIndexedDb() {
  const records = new Map<string, unknown>();
  const failures = { open: false, write: false };
  function transaction() {
    const tx: { oncomplete: Handler; onerror: Handler; onabort: Handler; objectStore: () => unknown } = {
      oncomplete: null,
      onerror: null,
      onabort: null,
      objectStore: () => ({
        put: (record: { themeId: string }) => finish(() => records.set(record.themeId, record)),
        delete: (themeId: string) => finish(() => records.delete(themeId)),
        get: (themeId: string) => request(() => records.get(themeId)),
        getAllKeys: () => request(() => [...records.keys()]),
      }),
    };
    function finish(change: () => void) {
      queueMicrotask(() => {
        if (failures.write) return tx.onabort?.();
        change();
        tx.oncomplete?.();
      });
    }
    return tx;
  }
  function request(read: () => unknown) {
    const pending: { result?: unknown; onsuccess: Handler; onerror: Handler } = { onsuccess: null, onerror: null };
    queueMicrotask(() => {
      pending.result = read();
      pending.onsuccess?.();
    });
    return pending;
  }
  const open = () => {
    const pending: { result?: unknown; onsuccess: Handler; onerror: Handler } = { onsuccess: null, onerror: null };
    queueMicrotask(() => {
      if (failures.open) return pending.onerror?.();
      pending.result = { transaction };
      pending.onsuccess?.();
    });
    return pending;
  };
  return { api: { open }, failures };
}

/** A fresh module instance stands for another window, or for the app after a restart. */
async function openWindow(): Promise<Store> {
  vi.resetModules();
  return import("./themeBackgroundStore");
}

const image = (text: string) => new Blob([text], { type: "image/png" });

describe("theme background store with IndexedDB", () => {
  let idb: ReturnType<typeof fakeIndexedDb>;
  const cleanups: Array<() => void> = [];

  beforeEach(() => {
    idb = fakeIndexedDb();
    vi.stubGlobal("indexedDB", idb.api);
  });
  afterEach(() => {
    for (const cleanup of cleanups.splice(0)) cleanup();
    vi.unstubAllGlobals();
  });

  function nextChange(store: Store): Promise<void> {
    return new Promise((resolve) => { cleanups.push(store.subscribeThemeBackgrounds(resolve)); });
  }

  it("makes another window reload a saved, replaced and deleted background", async () => {
    const first = await openWindow();
    const second = await openWindow();
    cleanups.push(first.subscribeThemeBackgrounds(() => undefined));
    expect(await second.loadThemeBackgroundRecord("dusk")).toBeNull();

    let changed = nextChange(second);
    await first.saveThemeBackground("dusk", image("one"), { fileName: "one.png" });
    await changed;
    expect((await second.loadThemeBackgroundRecord("dusk"))?.fileName).toBe("one.png");

    changed = nextChange(second);
    await first.saveThemeBackground("dusk", image("two"), { fileName: "two.png" });
    await changed;
    expect((await second.loadThemeBackgroundRecord("dusk"))?.fileName).toBe("two.png");

    changed = nextChange(second);
    await first.deleteThemeBackground("dusk");
    await changed;
    expect(await second.loadThemeBackgroundRecord("dusk")).toBeNull();
  });

  it("knows which backgrounds are stored after a restart without loading them", async () => {
    const before = await openWindow();
    await before.saveThemeBackground("dusk", image("one"));
    await before.saveThemeBackground("dawn", image("two"));

    const store = await openWindow();
    const listed = nextChange(store);
    await store.loadStoredThemeBackgroundIds();
    await listed;
    expect(store.hasStoredThemeBackground("dusk")).toBe(true);
    expect(store.hasCachedThemeBackground("dusk")).toBe(false);
    expect(store.hasStoredThemeBackground("noon")).toBe(false);

    await store.deleteThemeBackground("dusk");
    expect(store.hasStoredThemeBackground("dusk")).toBe(false);
    expect(store.hasStoredThemeBackground("dawn")).toBe(true);
  });

  it("reports a failed delete only for a theme that may have an image on disk", async () => {
    const store = await openWindow();
    await store.saveThemeBackground("dusk", image("one"));
    const listed = nextChange(store);
    await store.loadStoredThemeBackgroundIds();
    await listed;
    idb.failures.open = true;
    expect(await store.deleteThemeBackground("plain")).toEqual({ ok: true });
    expect(await store.deleteThemeBackground("dusk")).toMatchObject({ ok: false });
  });

  it.each(["open", "write"] as const)("reports a failed %s but keeps the image for this run", async (step) => {
    const store = await openWindow();
    const onChange = vi.fn();
    cleanups.push(store.subscribeThemeBackgrounds(onChange));
    idb.failures[step] = true;
    expect(await store.saveThemeBackground("dusk", image("one"))).toMatchObject({ ok: false });
    expect(onChange).toHaveBeenCalledOnce();
    expect(store.hasCachedThemeBackground("dusk")).toBe(true);
    expect(await store.deleteThemeBackground("dusk")).toMatchObject({ ok: false });

    idb.failures[step] = false;
    expect(await store.saveThemeBackground("dusk", image("one"))).toMatchObject({ ok: true });
    expect(await store.deleteThemeBackground("dusk")).toEqual({ ok: true });
  });
});
