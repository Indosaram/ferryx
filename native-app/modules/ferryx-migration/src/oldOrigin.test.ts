import { AppState, type AppStateStatus } from "react-native";

import { PAGE_SCRIPT, readOldOrigin, type OldOriginAnswer, type OldOriginRequest } from "./oldOrigin";

const mockRun = jest.fn<Promise<string>, [string]>();
const mockStop = jest.fn<void, []>();
jest.mock("expo", () => ({ requireNativeModule: () => ({ runInOldOrigin: mockRun, stopOldOrigin: mockStop }) }));

const RULES = [{ key: "ferryx_remote_token_account", prefix: undefined }, { key: undefined, prefix: "ferryx.chatDraft." }];

type Databases = Record<string, Record<string, Record<string, unknown>> | "failing">;

/** The page's globals: its storage, and databases that fail when something tries to create one. */
function runPage(request: OldOriginRequest, storage: Record<string, string>, databases: Databases): Promise<OldOriginAnswer> {
  const keys = Object.keys(storage);
  const localStorage = {
    length: keys.length,
    key: (index: number) => keys[index],
    getItem: (key: string) => storage[key] ?? null,
  };
  const later = (work: () => void) => queueMicrotask(work);
  const indexedDB = {
    open(name: string) {
      const opening: Record<string, any> = {};
      later(() => {
        const stores = databases[name];
        if (!stores) {
          let aborted = false;
          opening.transaction = { abort: () => (aborted = true) };
          opening.onupgradeneeded();
          expect(aborted).toBe(true);
          opening.error = { name: "AbortError" };
          return opening.onerror();
        }
        if (stores === "failing") {
          opening.error = { name: "UnknownError", message: "secret" };
          return opening.onerror();
        }
        opening.result = {
          close: () => undefined,
          objectStoreNames: { contains: (store: string) => store in stores },
          transaction: (store: string, mode: string) => {
            expect(mode).toBe("readonly");
            const reading = (result: unknown) => {
              const pending: Record<string, any> = { result };
              later(() => pending.onsuccess());
              return pending;
            };
            const records = stores[store]!;
            return { objectStore: () => ({
              get: (key: string) => reading(records[key]),
              getAll: () => reading(Object.values(records)),
            }) };
          },
        };
        opening.onsuccess();
      });
      return opening;
    },
  };
  class FileReader {
    result = "";
    onload = () => undefined;
    readAsDataURL(blob: string) {
      this.result = `data:image/png;base64,${blob}`;
      later(() => this.onload());
    }
  }
  const read = new Function("localStorage", "indexedDB", "FileReader", `${PAGE_SCRIPT}; return readOldStorage;`) as
    (...globals: unknown[]) => (request: OldOriginRequest) => Promise<OldOriginAnswer>;
  return read(localStorage, indexedDB, FileReader)(request);
}

const background = { themeId: "dusk", mimeType: "image/png", fileName: "dusk.png", updatedAt: 5, blob: "cG5n" };
const databases: Databases = {
  "ferryx.account": { keys: { "ferryx.account.attachKey": { privateKey: "b", publicKey: "a" } } },
  "ferryx.themeBackgrounds": { backgrounds: { dusk: background } },
};

it("reads listed values, the attach key and descriptions of backgrounds as the exporter writes them", async () => {
  const storage = {
    ferryx_remote_token_account: "token",
    "ferryx.chatDraft.t": "text",
    "ferryx.chatDraft.": "no thread",
    "ferryx.projects": "desktop",
    "ferryx.upgrade.mark": "id:4",
  };
  expect(await runPage({ rules: RULES }, storage, databases)).toEqual({
    mark: "id:4",
    unread: [],
    entries: [
      { key: "ferryx_remote_token_account", value: "token" },
      { key: "ferryx.chatDraft.t", value: "text" },
      { key: "idb:ferryx.account/ferryx.account.attachKey", value: '{"publicKey":"a","privateKey":"b"}' },
      {
        key: "idb:ferryx.themeBackgrounds/dusk",
        value: '{"themeId":"dusk","mimeType":"image/png","fileName":"dusk.png","updatedAt":5}',
      },
    ],
    data: null,
  });
});

it("reads one background, and creates no database on a new phone", async () => {
  const request = { background: "idb:ferryx.themeBackgrounds/dusk" };
  expect((await runPage(request, {}, databases)).data).toBe("cG5n");
  expect((await runPage(request, {}, {})).data).toBeNull();
  expect(await runPage({ rules: RULES }, {}, {})).toEqual({ mark: null, entries: [], unread: [], data: null });
  const emptyStores = { "ferryx.account": {}, "ferryx.themeBackgrounds": {} };
  expect((await runPage({ rules: RULES }, {}, emptyStores)).entries).toEqual([]);
});

it("keeps what it could read when a database fails, and names the database", async () => {
  const storage = { ferryx_remote_token_account: "token" };
  const entries = [{ key: "ferryx_remote_token_account", value: "token" }];
  const both = { "ferryx.account": "failing", "ferryx.themeBackgrounds": "failing" } as const;
  expect(await runPage({ rules: RULES }, storage, both)).toMatchObject({
    entries, unread: ["idb:ferryx.account/", "idb:ferryx.themeBackgrounds/"],
  });
  const one = await runPage({ rules: RULES }, storage, { ...databases, "ferryx.account": "failing" });
  expect(one.unread).toEqual(["idb:ferryx.account/"]);
  expect(one.entries).toHaveLength(2);
});

it("puts the request into the page safely and hides why a page failed", async () => {
  mockRun.mockResolvedValueOnce(JSON.stringify({ mark: null, entries: [], data: null }));
  await readOldOrigin({ background: "idb:ferryx.themeBackgrounds/</script><b>" });
  const html = mockRun.mock.calls[0]![0];
  expect(html.match(/<\/script>/g)).toHaveLength(1);
  expect(html).toContain("\\u003c/script>");
  const script = html.slice(html.indexOf("<script>") + 8, html.lastIndexOf("</script>"));
  expect(() => new Function(script)).not.toThrow();

  mockRun.mockResolvedValueOnce(JSON.stringify({ failed: "token at /private" }));
  await expect(readOldOrigin({ rules: RULES })).rejects.toThrow("The old app's storage could not be read");
});

describe("the time limit of a page", () => {
  const answer = JSON.stringify({ mark: null, entries: [], unread: [], data: null });
  let change: (state: AppStateStatus) => void;
  /** Pages that wait for an answer, in the order they were loaded. */
  let pages: { resolve(text: string): void; reject(error: Error): void }[];

  beforeEach(() => {
    jest.useFakeTimers();
    pages = [];
    mockRun.mockReset().mockImplementation(() => new Promise((resolve, reject) => pages.push({ resolve, reject })));
    mockStop.mockReset().mockImplementation(() => pages.at(-1)!.reject(new Error("stopped")));
    const listeners = new Set<(state: AppStateStatus) => void>();
    jest.spyOn(AppState, "addEventListener").mockImplementation((_, listener) => {
      listeners.add(listener as (state: AppStateStatus) => void);
      return { remove: () => listeners.delete(listener as (state: AppStateStatus) => void) };
    });
    change = (state) => {
      AppState.currentState = state;
      for (const listener of [...listeners]) listener(state);
    };
    change("active");
  });
  afterEach(() => {
    jest.useRealTimers();
    jest.restoreAllMocks();
  });
  const settled = async (work: Promise<unknown>) => {
    let state = "pending";
    void work.then(() => (state = "read"), () => (state = "failed"));
    await jest.advanceTimersByTimeAsync(0);
    return state;
  };

  it("stops a page that gives no answer in 15 s on screen", async () => {
    const reading = readOldOrigin({ rules: RULES });
    reading.catch(() => undefined);
    await jest.advanceTimersByTimeAsync(14_999);
    expect(mockStop).not.toHaveBeenCalled();
    await jest.advanceTimersByTimeAsync(1);
    expect(await settled(reading)).toBe("failed");
    expect(mockRun).toHaveBeenCalledTimes(1);
  });

  it("does not count the time in the background", async () => {
    const reading = readOldOrigin({ rules: RULES });
    await jest.advanceTimersByTimeAsync(10_000);
    change("background");
    await jest.advanceTimersByTimeAsync(600_000);
    change("active");
    await jest.advanceTimersByTimeAsync(4_999);
    expect(mockStop).not.toHaveBeenCalled();
    pages[0]!.resolve(answer);
    expect(await settled(reading)).toBe("read");
  });

  it("reads again after the app returns when it failed while the app was away", async () => {
    const reading = readOldOrigin({ rules: RULES });
    change("background");
    pages[0]!.reject(new Error("the web view was ended"));
    expect(await settled(reading)).toBe("pending");
    expect(mockRun).toHaveBeenCalledTimes(1);
    change("active");
    await jest.advanceTimersByTimeAsync(0);
    expect(mockRun).toHaveBeenCalledTimes(2);
    pages[1]!.reject(new Error("broken"));
    expect(await settled(reading)).toBe("failed");
  });

  it("reads again when a database could not be read while the app was away", async () => {
    const reading = readOldOrigin({ rules: RULES });
    change("background");
    change("active");
    pages[0]!.resolve(JSON.stringify({ mark: null, entries: [], unread: ["idb:ferryx.account/"], data: null }));
    await jest.advanceTimersByTimeAsync(0);
    expect(mockRun).toHaveBeenCalledTimes(2);
    pages[1]!.resolve(answer);
    expect(await settled(reading)).toBe("read");
  });
});
