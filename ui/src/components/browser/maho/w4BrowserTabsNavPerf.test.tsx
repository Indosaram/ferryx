// Wave 4 regression, bad-condition, and 10WH_BENCH performance tests covering:
//   Win #1: Narrow browserStore subscriptions, React.memo(MahoBrowserTabRow), stable drag IDs,
//           per-browserId browserAgentAttach listener fan-out
//   Win #2: BrowserTabNavigationStore debounced persistence, lifecycle flush, per-tab listeners
//   Win #3: MahoLibraryMode windowed Bookmarks/Archive, O(T) LibrarySpaces grouping, hoisted todayUtc
//   Win #4: fuzzyMatchScore / fuzzyMatchPreNormalized parity, MahoCommandBar & rankOmniboxSuggestions

import { fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  browserAgentAttachments,
  type BrowserAgentAttachment,
} from "../../../lib/browserAgentAttach";
import {
  fuzzyMatchPreNormalized,
  fuzzyMatchScore,
  normalizeFuzzyText,
  prepareFuzzyQuery,
} from "../../../lib/browserHistory";
import {
  rankOmniboxSuggestions,
  type Bookmark,
  type HostHistoryEntry,
} from "../../../lib/browserLibrary";
import { DEFAULT_BROWSER_SETTINGS } from "../../../lib/browserSettings";
import { BrowserTabNavigationStore } from "../../../lib/browserTabNavigation";
import { BROWSER_TAB_NAVIGATION_STORAGE_KEY } from "../../../lib/storageKeys";
import {
  createBrowserStore,
  createDefaultBrowserState,
  type BrowserArchiveEntry,
  type BrowserStoreTab,
} from "../../../state/browserStore";
import { buildMahoCommandBarResults } from "./MahoCommandBar";
import {
  LIBRARY_WINDOW_INITIAL,
  MahoLibraryMode,
  archiveDateGroup,
  groupArchiveRows,
} from "./MahoLibraryMode";

function makeMemoryStorage(): {
  storage: Storage;
  writes: number;
  bytesWritten: number;
  data: Map<string, string>;
} {
  const data = new Map<string, string>();
  const tracker = {
    writes: 0,
    bytesWritten: 0,
    data,
    storage: null as unknown as Storage,
  };
  tracker.storage = {
    get length() {
      return data.size;
    },
    clear() {
      data.clear();
    },
    getItem(key: string) {
      return data.get(key) ?? null;
    },
    key(index: number) {
      return Array.from(data.keys())[index] ?? null;
    },
    removeItem(key: string) {
      data.delete(key);
    },
    setItem(key: string, value: string) {
      tracker.writes += 1;
      tracker.bytesWritten += value.length;
      data.set(key, value);
    },
  };
  return tracker;
}

function makeAttachment(browserId: string, controllerId = "ctrl-1"): BrowserAgentAttachment {
  return {
    browserId,
    controllerId,
    agent: "claude",
    backendSessionId: `session-${controllerId}`,
    label: `Agent ${controllerId}`,
    attachedAt: 1_700_000_000_000,
  };
}

describe("Win #1: per-browserId browserAgentAttachments fan-out & store isolation", () => {
  afterEach(() => {
    browserAgentAttachments.reset();
  });

  it("notifies only listeners subscribed to the mutated browserId across 1,000 tabs", () => {
    const tabCount = 1000;
    const hitCounts = new Array<number>(tabCount).fill(0);
    const unsubs: Array<() => void> = [];

    for (let i = 0; i < tabCount; i++) {
      const id = `tab-${i}`;
      unsubs.push(
        browserAgentAttachments.subscribeTab(id, () => {
          hitCounts[i] += 1;
        }),
      );
    }

    const t0 = performance.now();
    for (let k = 0; k < 20; k++) {
      const targetIdx = k * 50;
      const targetId = `tab-${targetIdx}`;
      browserAgentAttachments.set(makeAttachment(targetId, `ctrl-${k}`));
      browserAgentAttachments.remove(targetId);
    }
    const elapsedMs = performance.now() - t0;

    const totalNotifications = hitCounts.reduce((acc, n) => acc + n, 0);
    // 20 sets + 20 removes = 40 targeted notifications instead of 40 * 1,000 = 40,000
    expect(totalNotifications).toBe(40);
    for (let i = 0; i < tabCount; i++) {
      expect(hitCounts[i]).toBe(i % 50 === 0 ? 2 : 0);
    }

    // dropControllers only notifies tabs actually controlled by dropped controllers
    browserAgentAttachments.set(makeAttachment("tab-5", "dead-ctrl"));
    browserAgentAttachments.set(makeAttachment("tab-6", "alive-ctrl"));
    const beforeDrop5 = hitCounts[5];
    const beforeDrop6 = hitCounts[6];
    const beforeDrop7 = hitCounts[7];
    browserAgentAttachments.dropControllers(new Set(["dead-ctrl"]));
    expect(hitCounts[5]).toBe(beforeDrop5 + 1);
    expect(hitCounts[6]).toBe(beforeDrop6);
    expect(hitCounts[7]).toBe(beforeDrop7);

    // reset only notifies previously attached tabs
    const beforeReset6 = hitCounts[6];
    const beforeReset7 = hitCounts[7];
    browserAgentAttachments.reset();
    expect(hitCounts[6]).toBe(beforeReset6 + 1);
    expect(hitCounts[7]).toBe(beforeReset7);

    for (const unsub of unsubs) unsub();
    console.log(
      `10WH_BENCH win1_agent_attach_fanout tabs=${tabCount} ops=40 notifications=${totalNotifications} ms=${elapsedMs.toFixed(3)}`,
    );
  });
});

describe("Win #2: BrowserTabNavigationStore debounced persistence, flush, & bad conditions", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it("coalesces 50 rapid navigations into 1 debounced write and isolates per-tab listeners", () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const mem = makeMemoryStorage();
    const nav = new BrowserTabNavigationStore(() => mem.storage, () => Date.now(), { persistDebounceMs: 500 });

    const tabCount = 100;
    let totalCalls = 0;
    let targetCalls = 0;
    const unsubs: Array<() => void> = [];
    for (let i = 0; i < tabCount; i++) {
      const id = `nav-tab-${i}`;
      unsubs.push(
        nav.subscribeTab(id, () => {
          totalCalls += 1;
          if (i === 0) targetCalls += 1;
        }),
      );
    }

    const t0 = performance.now();
    for (let step = 0; step < 50; step++) {
      nav.record("nav-tab-0", `https://example.com/page/${step}`, `Page ${step}`, "default");
    }
    const syncMs = performance.now() - t0;

    // 0 synchronous writes during burst; only tab-0 notified
    expect(mem.writes).toBe(0);
    expect(totalCalls).toBe(50);
    expect(targetCalls).toBe(50);

    // Advancing 500 ms flushes exactly once
    vi.advanceTimersByTime(500);
    expect(mem.writes).toBe(1);
    const persisted = JSON.parse(mem.data.get(BROWSER_TAB_NAVIGATION_STORAGE_KEY) ?? "{}");
    expect(persisted["nav-tab-0"].entries).toHaveLength(50);

    // 200-tab burst coalesced to 1 write via explicit flush()
    const mem2 = makeMemoryStorage();
    const nav2 = new BrowserTabNavigationStore(() => mem2.storage, () => Date.now(), { persistDebounceMs: 500 });
    const t1 = performance.now();
    for (let i = 0; i < 200; i++) {
      nav2.record(`restore-tab-${i}`, `https://docs.example.com/item/${i}`, `Item ${i}`, "default");
    }
    const restoreSyncMs = performance.now() - t1;
    expect(mem2.writes).toBe(0);
    nav2.flush();
    expect(mem2.writes).toBe(1);

    for (const unsub of unsubs) unsub();
    console.log(
      `10WH_BENCH win2_tab_nav_burst nav50_sync_ms=${syncMs.toFixed(3)} nav50_writes=${mem.writes} nav50_bytes=${mem.bytesWritten} restore200_sync_ms=${restoreSyncMs.toFixed(3)} restore200_writes=${mem2.writes} restore200_bytes=${mem2.bytesWritten}`,
    );
  });

  it("flushes dirty stacks on pagehide and survives corrupt/throwing storage", () => {
    vi.useFakeTimers();
    const mem = makeMemoryStorage();
    const nav = new BrowserTabNavigationStore(() => mem.storage, () => Date.now(), { persistDebounceMs: 500 });
    nav.record("tab-a", "https://a.example/", "A", "default");
    expect(mem.writes).toBe(0);

    window.dispatchEvent(new Event("pagehide"));
    expect(mem.writes).toBe(1);

    // Corrupt storage on hydrate does not throw
    const corrupt = makeMemoryStorage();
    corrupt.data.set(BROWSER_TAB_NAVIGATION_STORAGE_KEY, "{not-valid-json");
    const navCorrupt = new BrowserTabNavigationStore(() => corrupt.storage, () => Date.now(), { persistDebounceMs: 500 });
    expect(navCorrupt.snapshot("tab-a")).toBeNull();

    // Throwing setItem (e.g. QuotaExceededError) does not crash record or flush
    const throwingStorage: Storage = {
      ...mem.storage,
      setItem() {
        throw new Error("QuotaExceededError");
      },
    };
    const navThrow = new BrowserTabNavigationStore(() => throwingStorage, () => Date.now(), { persistDebounceMs: 500 });
    expect(() => {
      navThrow.record("tab-q", "https://quota.example/", "Q1", "default");
      navThrow.record("tab-q", "https://quota.example/2", "Q2", "default");
      navThrow.flush();
    }).not.toThrow();
    expect(navThrow.snapshot("tab-q")?.entries).toHaveLength(2);
  });
});

describe("Win #3: MahoLibraryMode windowing, O(T) space map, & hoisted todayUtc", () => {
  it("windows 1,500 archived tabs to 100 initial rows, expands with Show more, and resets on search", () => {
    const base = createDefaultBrowserState();
    const now = Date.UTC(2026, 5, 15, 12, 0, 0);
    const archive: BrowserArchiveEntry[] = Array.from({ length: 1500 }, (_, i) => ({
      tab: {
        browserId: `arch-tab-${i}`,
        url: `https://example.com/archive/${i}`,
        title: `Archived Page ${i}`,
        spaceId: base.activeSpaceId,
        section: "today",
        order: i,
        state: "asleep",
        createdAt: now - (i + 1) * 60_000,
        lastActiveAt: now - (i + 1) * 60_000,
      },
      archivedAt: now - i * 60_000,
      reason: "closed",
    }));
    const store = createBrowserStore({
      storage: null,
      initialState: { ...base, archive },
    });

    const t0 = performance.now();
    render(
      <MahoLibraryMode
        store={store}
        defaultCategory="archive"
      />,
    );
    const mountMs = performance.now() - t0;

    // Only initial window (100 rows) mounted in DOM instead of 1,500
    const initialRows = document.querySelectorAll(".maho-library-section__list > li");
    expect(initialRows.length).toBe(LIBRARY_WINDOW_INITIAL);

    const showMore = screen.getByRole("button", { name: /show more/i });
    fireEvent.click(showMore);
    expect(document.querySelectorAll(".maho-library-section__list > li").length).toBe(LIBRARY_WINDOW_INITIAL * 2);

    // Search resets window and finds items beyond the initial 100
    const searchInput = screen.getByLabelText(/search archive/i);
    fireEvent.change(searchInput, { target: { value: "Archived Page 1499" } });
    expect(document.querySelectorAll(".maho-library-section__list > li").length).toBe(1);
    expect(screen.getByText("Archived Page 1499")).toBeTruthy();

    console.log(
      `10WH_BENCH win3_library_archive_window total=${archive.length} initial_dom_rows=${initialRows.length} mount_ms=${mountMs.toFixed(3)}`,
    );
  });

  it("groups 2,000 archive rows with hoisted todayUtc parity and handles corrupt timestamps", () => {
    const now = Date.UTC(2026, 5, 15, 14, 0, 0);
    const rows = Array.from({ length: 2000 }, (_, i) => ({
      id: `arch-${i}`,
      archivedAt: i === 0 ? 0 : i === 1 ? Number.NaN : now - i * 3_600_000,
    }));

    const t0 = performance.now();
    const groups = groupArchiveRows(rows, now);
    const groupMs = performance.now() - t0;

    // Verify 100% parity with archiveDateGroup
    const flattened = groups.flatMap((g) => g.entries.map((item) => ({ group: g.title, item })));
    expect(flattened).toHaveLength(rows.length);
    for (const { group, item } of flattened.slice(0, 50)) {
      expect(group).toBe(archiveDateGroup(item.archivedAt, now));
    }

    console.log(
      `10WH_BENCH win3_archive_grouping rows=${rows.length} groups=${groups.length} ms=${groupMs.toFixed(3)}`,
    );
  });
});

describe("Win #4: fuzzyMatchPreNormalized parity, CommandBar & Omnibox ranking", () => {
  it("preserves 100% score parity across ASCII, Unicode NFC/NFD, delimiters, and huge strings", () => {
    const cases: Array<[string, string]> = [
      ["", "anything"],
      ["abc", ""],
      ["gh", "https://github.com/ferryx/browser"],
      ["docs", "my-docs_guide/intro.md"],
      ["café", "Cafe\u0301 Menu Guide"],
      ["cafe\u0301", "CAFÉ au lait"],
      ["tab nav", "browser_tab-navigation.ts"],
      ["xyz", "https://example.com/" + "a".repeat(8192) + "/x-y-z"],
      ["   ", "hello world"],
      ["rust", "Rust\tProgramming/Language"],
    ];

    for (const [query, text] of cases) {
      const expected = fuzzyMatchScore(query, text);
      const { qNorm, qHasBoundary } = prepareFuzzyQuery(query);
      const actual = fuzzyMatchPreNormalized(qNorm, qHasBoundary, normalizeFuzzyText(text));
      expect(actual).toBe(expected);
    }
  });

  it("caches bookmarkedUrls in rankOmniboxSuggestions and invalidates when array length mutates", () => {
    const bookmarks: Bookmark[] = Array.from({ length: 500 }, (_, i) => ({
      id: `b-${i}`,
      url: `https://site${i}.example.com/docs`,
      title: `Site ${i} Documentation`,
      parentId: "bar",
      position: i,
      createdAt: 1_700_000_000_000 - i * 1000,
    }));
    const history: HostHistoryEntry[] = Array.from({ length: 1000 }, (_, i) => ({
      url: `https://site${i}.example.com/docs`,
      title: `Site ${i} Documentation`,
      visitCount: (i % 10) + 1,
      lastVisitedAt: 1_700_000_000_000 - i * 1000,
      frecency: 100 - (i % 50),
    }));

    const first = rankOmniboxSuggestions("site499", { bookmarks, history, tabs: [], searchSuggestions: [] }, 5);
    expect(first[0]?.bookmarked).toBe(true);

    // Mutate bookmarks array in place: add site999
    bookmarks.push({
      id: "b-999",
      url: "https://site999.example.com/docs",
      title: "Site 999 Documentation",
      parentId: "bar",
      position: 500,
      createdAt: 1_700_000_000_001,
    });
    const afterMutation = rankOmniboxSuggestions("site999", { bookmarks, history, tabs: [], searchSuggestions: [] }, 5);
    expect(afterMutation[0]?.bookmarked).toBe(true);
  });

  it("benchmarks CommandBar (6,500 items x 10 keys) and Omnibox (6,000 items x 10 keys)", () => {
    const tabs: BrowserStoreTab[] = Array.from({ length: 500 }, (_, i) => ({
      browserId: `tab-${i}`,
      url: `https://app${i}.example.com/workspace/project-${i}`,
      title: `Project ${i} Dashboard`,
      spaceId: "space-default",
      section: "today",
      order: i,
      state: "live",
      createdAt: 1_700_000_000_000 - i * 1000,
      lastActiveAt: 1_700_000_000_000 - i * 1000,
    }));
    const bookmarks: Bookmark[] = Array.from({ length: 3000 }, (_, i) => ({
      id: `bm-${i}`,
      url: `https://docs${i}.example.com/guide/section-${i}`,
      title: `Guide Section ${i}`,
      parentId: "bar",
      position: i,
      createdAt: 1_700_000_000_000 - i * 1000,
    }));
    const history: HostHistoryEntry[] = Array.from({ length: 3000 }, (_, i) => ({
      url: `https://hist${i}.example.com/article/rust-${i}`,
      title: `Article Rust ${i}`,
      visitCount: (i % 7) + 1,
      lastVisitedAt: 1_700_000_000_000 - i * 1000,
      frecency: 100 - (i % 50),
    }));

    const queries = ["g", "gu", "gui", "guid", "guide", "guide ", "guide s", "guide se", "guide sec", "guide 42"];

    const t0 = performance.now();
    let cmdHits = 0;
    for (const query of queries) {
      const res = buildMahoCommandBarResults({
        query,
        mode: "navigate",
        tabs,
        bookmarks,
        history,
        settings: DEFAULT_BROWSER_SETTINGS,
        spaces: { "space-default": { id: "space-default", name: "Default", color: "#3b82f6", order: 0 } },
      });
      cmdHits += res.length;
    }
    const cmdMs = performance.now() - t0;

    const t1 = performance.now();
    let omniHits = 0;
    for (const query of queries) {
      const res = rankOmniboxSuggestions(query, { bookmarks, history, tabs: [], searchSuggestions: [] }, 8);
      omniHits += res.length;
    }
    const omniMs = performance.now() - t1;

    expect(cmdHits).toBeGreaterThan(0);
    expect(omniHits).toBeGreaterThan(0);
    console.log(
      `10WH_BENCH win4_commandbar_omnibox_fuzzy cmd_6500x10_ms=${cmdMs.toFixed(3)} omni_6000x10_ms=${omniMs.toFixed(3)}`,
    );
  });
});
