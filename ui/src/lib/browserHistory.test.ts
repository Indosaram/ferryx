import { beforeEach, describe, expect, it, vi } from "vitest";

import {
  BROWSER_HISTORY_EVENT,
  BROWSER_HISTORY_LIMIT,
  BROWSER_SCROLL_LIMIT,
  BROWSER_SCROLL_STORAGE_KEY,
  clearBrowserHistory,
  fuzzyMatchScore,
  getBrowserScroll,
  isStrongUrlMatch,
  loadBrowserHistory,
  recordBrowserScroll,
  recordBrowserHistory,
  searchBrowserHistory,
  type BrowserHistoryEntry,
} from "./browserHistory";
import { BROWSER_HISTORY_STORAGE_KEY, BROWSER_SETTINGS_STORAGE_KEY } from "./storageKeys";

function memoryStorage(seed: Record<string, string> = {}): Storage {
  const map = new Map(Object.entries(seed));
  return {
    get length() {
      return map.size;
    },
    clear: () => map.clear(),
    getItem: (key: string) => map.get(key) ?? null,
    key: (index: number) => [...map.keys()][index] ?? null,
    removeItem: (key: string) => void map.delete(key),
    setItem: (key: string, value: string) => void map.set(key, value),
  } as Storage;
}

function entry(overrides: Partial<BrowserHistoryEntry> = {}): BrowserHistoryEntry {
  return {
    id: "b1:1000:https://example.com/",
    browserId: "b1",
    url: "https://example.com/",
    title: "Example",
    visitedAt: 1000,
    ...overrides,
  };
}

function storageWith(entries: unknown): Storage {
  return memoryStorage({ [BROWSER_HISTORY_STORAGE_KEY]: JSON.stringify(entries) });
}

describe("loadBrowserHistory", () => {
  it("returns nothing when storage is unavailable", () => {
    expect(loadBrowserHistory(null)).toEqual([]);
  });

  it("returns nothing when no history has been written", () => {
    expect(loadBrowserHistory(memoryStorage())).toEqual([]);
  });

  it("returns nothing when the stored payload is malformed JSON", () => {
    expect(loadBrowserHistory(memoryStorage({ [BROWSER_HISTORY_STORAGE_KEY]: "{oops" }))).toEqual(
      [],
    );
  });

  it("returns nothing when the stored payload is not an array", () => {
    expect(loadBrowserHistory(storageWith({ id: "b1" }))).toEqual([]);
  });

  it("orders entries by most recent visit", () => {
    const loaded = loadBrowserHistory(
      storageWith([
        entry({ id: "old", visitedAt: 10 }),
        entry({ id: "new", visitedAt: 900 }),
        entry({ id: "mid", visitedAt: 500 }),
      ]),
    );
    expect(loaded.map((item) => item.id)).toEqual(["new", "mid", "old"]);
  });

  it("drops entries whose required fields are missing or non-http", () => {
    const loaded = loadBrowserHistory(
      storageWith([
        entry({ id: "keep" }),
        entry({ id: "", browserId: "b1" }),
        entry({ id: "no-browser", browserId: "" }),
        entry({ id: "ftp", url: "ftp://example.com/file" }),
        entry({ id: "unvisited", visitedAt: 0 }),
        "not-an-object",
        null,
      ]),
    );
    expect(loaded.map((item) => item.id)).toEqual(["keep"]);
  });

  it("normalizes a blank title to null and trims a padded one", () => {
    const loaded = loadBrowserHistory(
      storageWith([
        entry({ id: "blank", title: "   ", visitedAt: 20 }),
        entry({ id: "padded", title: "  Docs  ", visitedAt: 10 }),
      ]),
    );
    expect(loaded.map((item) => item.title)).toEqual([null, "Docs"]);
  });

  it("caps the returned history at the documented limit", () => {
    const overflowing = Array.from({ length: BROWSER_HISTORY_LIMIT + 25 }, (_unused, index) =>
      entry({ id: `e${index}`, url: `https://example.com/${index}`, visitedAt: index + 1 }),
    );
    expect(loadBrowserHistory(storageWith(overflowing))).toHaveLength(BROWSER_HISTORY_LIMIT);
  });
});

describe("recordBrowserHistory", () => {
  beforeEach(() => {
    vi.useRealTimers();
  });

  it("stores a visit and announces it on the history event", () => {
    const storage = memoryStorage();
    const listener = vi.fn();
    window.addEventListener(BROWSER_HISTORY_EVENT, listener);

    const next = recordBrowserHistory(
      { browserId: "b1", url: "https://example.com/docs", title: "Docs", visitedAt: 4242 },
      storage,
    );

    window.removeEventListener(BROWSER_HISTORY_EVENT, listener);

    expect(next).toEqual([
      {
        id: "b1:4242:https://example.com/docs",
        browserId: "b1",
        url: "https://example.com/docs",
        title: "Docs",
        visitedAt: 4242,
      },
    ]);
    expect(loadBrowserHistory(storage)).toEqual(next);
    expect(listener).toHaveBeenCalledTimes(1);
  });

  it("stamps the visit time from the clock when the caller omits it", () => {
    const storage = memoryStorage();
    vi.useFakeTimers();
    vi.setSystemTime(new Date(1_700_000_000_000));

    const [recorded] = recordBrowserHistory(
      { browserId: "b1", url: "https://example.com/", title: null },
      storage,
    );

    vi.useRealTimers();
    expect(recorded.visitedAt).toBe(1_700_000_000_000);
  });

  it("moves a repeat visit of the same url to the front instead of duplicating it", () => {
    const storage = memoryStorage();
    recordBrowserHistory(
      { browserId: "b1", url: "https://example.com/a", title: "A", visitedAt: 100 },
      storage,
    );
    recordBrowserHistory(
      { browserId: "b1", url: "https://example.com/b", title: "B", visitedAt: 200 },
      storage,
    );
    const next = recordBrowserHistory(
      { browserId: "b1", url: "https://example.com/a", title: "A again", visitedAt: 300 },
      storage,
    );

    expect(next.map((item) => item.url)).toEqual([
      "https://example.com/a",
      "https://example.com/b",
    ]);
    expect(next[0].title).toBe("A again");
  });

  it("keeps the same url recorded separately per browser", () => {
    const storage = memoryStorage();
    recordBrowserHistory(
      { browserId: "b1", url: "https://example.com/", title: null, visitedAt: 100 },
      storage,
    );
    const next = recordBrowserHistory(
      { browserId: "b2", url: "https://example.com/", title: null, visitedAt: 200 },
      storage,
    );

    expect(next.map((item) => item.browserId)).toEqual(["b2", "b1"]);
  });

  it("does not record anything when history is turned off in settings", () => {
    const storage = memoryStorage({
      [BROWSER_SETTINGS_STORAGE_KEY]: JSON.stringify({ rememberBrowsingHistory: false }),
    });

    const next = recordBrowserHistory(
      { browserId: "b1", url: "https://example.com/", title: null, visitedAt: 100 },
      storage,
    );

    expect(next).toEqual([]);
    expect(storage.getItem(BROWSER_HISTORY_STORAGE_KEY)).toBeNull();
  });

  it("refuses a non-http url and leaves existing history untouched", () => {
    const storage = memoryStorage();
    recordBrowserHistory(
      { browserId: "b1", url: "https://example.com/", title: null, visitedAt: 100 },
      storage,
    );

    const next = recordBrowserHistory(
      { browserId: "b1", url: "javascript:alert(1)", title: null, visitedAt: 200 },
      storage,
    );

    expect(next.map((item) => item.url)).toEqual(["https://example.com/"]);
  });

  it("prunes the oldest visit once the limit is exceeded", () => {
    const seeded = Array.from({ length: BROWSER_HISTORY_LIMIT }, (_unused, index) =>
      entry({ id: `e${index}`, url: `https://example.com/${index}`, visitedAt: index + 1 }),
    );
    const storage = storageWith(seeded);

    const next = recordBrowserHistory(
      { browserId: "b1", url: "https://example.com/newest", title: null, visitedAt: 10_000 },
      storage,
    );

    expect(next).toHaveLength(BROWSER_HISTORY_LIMIT);
    expect(next[0].url).toBe("https://example.com/newest");
    expect(next.some((item) => item.url === "https://example.com/0")).toBe(false);
  });

  it("still reports the recorded history when the storage write is rejected", () => {
    const storage = memoryStorage();
    storage.setItem = () => {
      throw new Error("quota exceeded");
    };

    const next = recordBrowserHistory(
      { browserId: "b1", url: "https://example.com/", title: null, visitedAt: 100 },
      storage,
    );

    expect(next.map((item) => item.url)).toEqual(["https://example.com/"]);
  });
});

describe("clearBrowserHistory", () => {
  it("removes stored history and announces an empty list", () => {
    const storage = storageWith([entry()]);
    const listener = vi.fn();
    window.addEventListener(BROWSER_HISTORY_EVENT, listener);

    clearBrowserHistory(storage);

    window.removeEventListener(BROWSER_HISTORY_EVENT, listener);

    expect(storage.getItem(BROWSER_HISTORY_STORAGE_KEY)).toBeNull();
    expect(loadBrowserHistory(storage)).toEqual([]);
    expect(listener).toHaveBeenCalledTimes(1);
    expect((listener.mock.calls[0][0] as CustomEvent<BrowserHistoryEntry[]>).detail).toEqual([]);
  });

  it("also clears the URL-keyed scroll positions", () => {
    const storage = storageWith([entry()]);
    recordBrowserScroll("b1", "https://example.com/", { x: 0, y: 420 }, storage);
    expect(getBrowserScroll("b1", "https://example.com/", storage)).toEqual({ x: 0, y: 420 });

    clearBrowserHistory(storage);

    expect(storage.getItem(BROWSER_SCROLL_STORAGE_KEY)).toBeNull();
    expect(getBrowserScroll("b1", "https://example.com/", storage)).toBeNull();
  });

  it("still announces an empty list when storage rejects the removal", () => {
    const storage = memoryStorage();
    storage.removeItem = () => {
      throw new Error("storage disabled");
    };
    const listener = vi.fn();
    window.addEventListener(BROWSER_HISTORY_EVENT, listener);

    clearBrowserHistory(storage);

    window.removeEventListener(BROWSER_HISTORY_EVENT, listener);
    expect(listener).toHaveBeenCalledTimes(1);
  });
});

describe("recordBrowserScroll", () => {
  it("keeps the scroll map at its cap and evicts the least recently written keys", () => {
    const storage = memoryStorage();
    recordBrowserScroll("b1", "https://example.com/keep", { x: 0, y: 1 }, storage);
    for (let index = 0; index < BROWSER_SCROLL_LIMIT / 2; index += 1) {
      recordBrowserScroll("b1", `https://example.com/page-${index}`, { x: 0, y: index }, storage);
      if (index === BROWSER_SCROLL_LIMIT / 2 - 2) {
        // Rewriting an old URL makes it recent again, so it must survive later evictions.
        recordBrowserScroll("b1", "https://example.com/keep", { x: 0, y: 2 }, storage);
      }
    }

    const map = JSON.parse(storage.getItem(BROWSER_SCROLL_STORAGE_KEY) ?? "{}") as Record<string, unknown>;
    expect(Object.keys(map)).toHaveLength(BROWSER_SCROLL_LIMIT);
    expect(getBrowserScroll("b1", "https://example.com/keep", storage)).toEqual({ x: 0, y: 2 });
    expect(getBrowserScroll("b1", "https://example.com/page-0", storage)).toBeNull();
    expect(getBrowserScroll("b1", `https://example.com/page-${BROWSER_SCROLL_LIMIT / 2 - 1}`, storage))
      .toEqual({ x: 0, y: BROWSER_SCROLL_LIMIT / 2 - 1 });
  });
});

describe("isStrongUrlMatch", () => {
  it("matches host and URL prefixes after stripping scheme and www", () => {
    expect(isStrongUrlMatch("exam", "https://example.com/deeper")).toBe(true);
    expect(isStrongUrlMatch("github.c", "https://github.com/ferryx/ferryx")).toBe(true);
    expect(isStrongUrlMatch("git", "https://github.com/ferryx/ferryx")).toBe(true);
    expect(isStrongUrlMatch("git", "https://www.github.com/ferryx")).toBe(true);
    expect(isStrongUrlMatch("www.github.c", "https://www.github.com/ferryx")).toBe(true);
    expect(isStrongUrlMatch("https://git", "https://github.com/ferryx")).toBe(true);
    expect(isStrongUrlMatch("EXAMPLE.COM/Path", "https://example.com/Path")).toBe(true);
    expect(isStrongUrlMatch("example.com", "https://example.com/")).toBe(true);
    expect(isStrongUrlMatch("ko.wikipedia.org/wiki/한글", "https://ko.wikipedia.org/wiki/%ED%95%9C%EA%B8%80")).toBe(true);
  });

  it("enforces case-sensitive paths, host boundaries for complete hosts, and rejects deeper pages or loose matches", () => {
    expect(isStrongUrlMatch("example.com/Path", "https://example.com/path")).toBe(false);
    expect(isStrongUrlMatch("example.com", "https://example.com.evil.com/")).toBe(false);
    expect(isStrongUrlMatch("example.com", "https://example.com/deeper")).toBe(false);
    expect(isStrongUrlMatch("ghub", "https://github.com")).toBe(false);
    expect(isStrongUrlMatch("f3pub", "http://127.0.0.1:5000/target?f3pub")).toBe(false);
    expect(isStrongUrlMatch("rust", "https://doc.rust-lang.org/book/")).toBe(false);
    expect(isStrongUrlMatch("www", "https://www.reddit.com")).toBe(false);
    expect(isStrongUrlMatch("http", "https://example.com")).toBe(false);
    expect(isStrongUrlMatch("git hub", "https://github.com")).toBe(false);
  });

  it("matches Korean NFC and NFD forms consistently in fuzzyMatchScore and searchBrowserHistory", () => {
    const nfc = "\ud55c\uae00";
    const nfd = "\u1112\u1161\u11ab\u1100\u1173\u11af";
    expect(fuzzyMatchScore(nfc, nfd)).toBe(100);
    const hits = searchBrowserHistory([
      entry({ url: "https://ko.wikipedia.org/wiki/%ED%95%9C%EA%B8%80", title: "" }),
    ], nfc);
    expect(hits).toHaveLength(1);
  });

  it("keeps exact scoring parity across ASCII fast-path, boundary delimiters, and Unicode NFC/NFD inputs", () => {
    // Exact (100), prefix (80), word-boundary (60: /, ., -, _, space, tab), substring (40), subsequence (20).
    expect(fuzzyMatchScore("github", "github")).toBe(100);
    expect(fuzzyMatchScore("git", "github.com")).toBe(80);
    expect(fuzzyMatchScore("ferryx", "https://github.com/ferryx/app")).toBe(60);
    expect(fuzzyMatchScore("api", "docs.api.example.com")).toBe(60);
    expect(fuzzyMatchScore("bar", "foo-bar-baz")).toBe(60);
    expect(fuzzyMatchScore("bar", "foo_bar_baz")).toBe(60);
    expect(fuzzyMatchScore("bar", "foo\tbar")).toBe(60);
    expect(fuzzyMatchScore("hub", "github.com")).toBe(40);
    expect(fuzzyMatchScore("ghb", "github")).toBe(20);
    expect(fuzzyMatchScore("zzz", "github.com")).toBe(0);

    // Unicode NFC vs NFD (Latin accented + Korean Hangul) must score identically.
    const cafeNfc = "caf\u00e9";
    const cafeNfd = "cafe\u0301";
    expect(fuzzyMatchScore(cafeNfc, cafeNfd)).toBe(100);
    expect(fuzzyMatchScore(cafeNfd, `${cafeNfc} latte`)).toBe(80);
    expect(fuzzyMatchScore(cafeNfc, `best/${cafeNfd}`)).toBe(60);
  });
});
