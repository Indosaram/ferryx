import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import {
  DEFAULT_SPACE_ID,
  createBrowserStore,
  selectFavoriteTabs,
  selectFolders,
  selectMruTabs,
  selectPinnedTabs,
  selectProfileList,
  selectSpaceList,
  selectTabsInSection,
  selectTodayTabs,
  shallowArrayEqual,
  useBrowserStore,
  type BrowserStore,
} from "./browserStore";
import {
  BROWSER_SCROLL_STORAGE_KEY,
  clearBrowserScroll,
  flushBrowserScroll,
  getBrowserScroll,
  recordBrowserScroll,
} from "../lib/browserHistory";
import {
  getKnownSessionAgentType,
  recordKnownSessionAgentType,
} from "../components/browser/maho/MahoBrowserChatPanel";
import {
  BROWSER_CHAT_SESSION_AGENTS_STORAGE_KEY,
  BROWSER_STORE_STORAGE_KEY,
} from "../lib/storageKeys";
import { groupAndSortDownloads } from "../components/browser/maho/MahoLibraryMode";
import { BrowserOffscreenInput } from "../components/browser/BrowserOffscreenInput";

const sendOffscreenInputMock = vi.fn().mockResolvedValue(undefined);

vi.mock("../lib/browserOffscreen", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/browserOffscreen")>();
  return {
    ...actual,
    sendOffscreenInput: (...args: unknown[]) => sendOffscreenInputMock(...args),
    onOffscreenCursor: () => Promise.resolve(() => {}),
    onOffscreenCaret: () => Promise.resolve(() => {}),
    onOffscreenContextMenu: () => Promise.resolve(() => {}),
  };
});

function createCountingMemoryStorage(initial?: Record<string, string>) {
  const data = new Map<string, string>(Object.entries(initial ?? {}));
  let getCount = 0;
  let setCount = 0;
  let failWrites = false;

  const storage: Storage = {
    get length() {
      return data.size;
    },
    clear() {
      data.clear();
    },
    getItem(key: string) {
      getCount += 1;
      return data.has(key) ? data.get(key)! : null;
    },
    key(index: number) {
      return Array.from(data.keys())[index] ?? null;
    },
    removeItem(key: string) {
      data.delete(key);
    },
    setItem(key: string, value: string) {
      setCount += 1;
      if (failWrites) {
        throw new DOMException("QuotaExceededError", "QuotaExceededError");
      }
      data.set(key, String(value));
    },
  };

  return {
    storage,
    get getCount() {
      return getCount;
    },
    get setCount() {
      return setCount;
    },
    resetCounts() {
      getCount = 0;
      setCount = 0;
    },
    setFailWrites(fail: boolean) {
      failWrites = fail;
    },
    raw(key: string) {
      return data.get(key) ?? null;
    },
  };
}

function seedTabs(store: BrowserStore, count: number): void {
  const now = 1_760_000_000_000;
  for (let i = 0; i < count; i += 1) {
    const section = i < 8 ? "favorite" : i < 60 ? "pinned" : "today";
    store.upsertTab({
      browserId: `tab-${i}`,
      url: `https://example-${i % 25}.com/path/${i}`,
      title: `Tab ${i}`,
      spaceId: DEFAULT_SPACE_ID,
      section,
      order: i,
      lastActiveAt: now - i * 1_000,
    });
  }
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("10WH Wave 3 Browser UI Store & Remote Perf — Regressions & Bad Conditions", () => {
  it("Win #1: memoized selectors keep stable references across unrelated state updates and useBrowserStore re-evaluates on prop/state changes", () => {
    const mem = createCountingMemoryStorage();
    const store = createBrowserStore({ storage: mem.storage, persistDebounceMs: 0 });
    seedTabs(store, 200);

    const s0 = store.getState();
    const profiles0 = selectProfileList(s0);
    const spaces0 = selectSpaceList(s0);
    const favs0 = selectFavoriteTabs(s0);
    const pinned0 = selectPinnedTabs(s0, DEFAULT_SPACE_ID);
    const today0 = selectTodayTabs(s0, DEFAULT_SPACE_ID);
    const folders0 = selectFolders(s0, DEFAULT_SPACE_ID);
    const mru0 = selectMruTabs(s0);
    const section0 = selectTabsInSection(s0, DEFAULT_SPACE_ID, "today");

    // Repeated calls on the same state hit WeakMap cache immediately
    expect(selectProfileList(s0)).toBe(profiles0);
    expect(selectSpaceList(s0)).toBe(spaces0);
    expect(selectFavoriteTabs(s0)).toBe(favs0);
    expect(selectPinnedTabs(s0, DEFAULT_SPACE_ID)).toBe(pinned0);
    expect(selectTodayTabs(s0, DEFAULT_SPACE_ID)).toBe(today0);
    expect(selectFolders(s0, DEFAULT_SPACE_ID)).toBe(folders0);
    expect(selectMruTabs(s0)).toBe(mru0);
    expect(selectTabsInSection(s0, DEFAULT_SPACE_ID, "today")).toBe(section0);

    // Updating a live-only field on tab-100 mutates state.tabs, but NOT profiles/spaces/folders/mru
    store.upsertTab({ browserId: "tab-100", agentControlled: true });
    const s1 = store.getState();
    expect(s1).not.toBe(s0);
    expect(selectProfileList(s1)).toBe(profiles0);
    expect(selectSpaceList(s1)).toBe(spaces0);
    expect(selectFolders(s1, DEFAULT_SPACE_ID)).toBe(folders0);

    // Test useBrowserStore equality suppression + prop/state stale-closure safety
    let childRenders = 0;
    function Harness() {
      const [showTabs, setShowTabs] = useState(false);
      const selected = useBrowserStore(
        (state) => (showTabs ? selectTodayTabs(state, DEFAULT_SPACE_ID) : []),
        store,
        shallowArrayEqual,
      );
      childRenders += 1;
      return (
        <div>
          <span data-testid="count">{selected.length}</span>
          <button type="button" onClick={() => setShowTabs((v) => !v)}>
            toggle
          </button>
        </div>
      );
    }

    render(<Harness />);
    expect(screen.getByTestId("count").textContent).toBe("0");
    const rendersBeforeNoise = childRenders;

    // Unrelated live update when showTabs is false must NOT re-render Harness
    act(() => {
      store.upsertTab({ browserId: "tab-100", agentControlled: false });
      store.setTabRuntimeFlags("tab-101", { playingMedia: true });
    });
    expect(childRenders).toBe(rendersBeforeNoise);

    // Flipping local React state WITHOUT a store commit must re-evaluate selector immediately
    fireEvent.click(screen.getByText("toggle"));
    expect(screen.getByTestId("count").textContent).toBe("140");
  });

  it("Win #2: skips localStorage persistence on live-only updates, coalesces bursts, flushes on unload, and survives QuotaExceededError", () => {
    vi.useFakeTimers();
    const mem = createCountingMemoryStorage();
    const store = createBrowserStore({ storage: mem.storage, persistDebounceMs: 120 });
    store.upsertTab({
      browserId: "live-tab",
      url: "https://example.com",
      title: "Live",
      spaceId: DEFAULT_SPACE_ID,
      section: "today",
    });
    store.flushPersist();
    mem.resetCounts();

    // 50 live-only commits must perform ZERO localStorage.setItem calls
    for (let i = 0; i < 50; i += 1) {
      store.upsertTab({
        browserId: "live-tab",
        agentControlled: i % 2 === 0,
      });
      store.setTabRuntimeFlags("live-tab", {
        playingMedia: i % 5 === 0,
        hasUnsavedInput: i % 2 === 1,
      });
    }
    vi.advanceTimersByTime(500);
    expect(mem.setCount).toBe(0);

    // Private tab mutations must also skip persistence
    store.upsertTab({
      browserId: "priv-1",
      url: "https://secret.example",
      title: "Private",
      spaceId: DEFAULT_SPACE_ID,
      section: "today",
      private: true,
    });
    vi.advanceTimersByTime(500);
    expect(mem.setCount).toBe(0);

    // 50 persisted commits within the debounce window coalesce to 1 write
    for (let i = 0; i < 50; i += 1) {
      store.upsertTab({
        browserId: `burst-${i}`,
        url: `https://burst.example/${i}`,
        title: `Burst ${i}`,
        spaceId: DEFAULT_SPACE_ID,
        section: "today",
      });
    }
    expect(mem.setCount).toBe(0);
    vi.advanceTimersByTime(120);
    expect(mem.setCount).toBe(1);

    // Unload (pagehide) synchronously flushes pending writes
    store.upsertTab({
      browserId: "before-unload-tab",
      url: "https://unload.example",
      title: "Unload",
      spaceId: DEFAULT_SPACE_ID,
      section: "today",
    });
    expect(mem.setCount).toBe(1);
    window.dispatchEvent(new Event("pagehide"));
    expect(mem.setCount).toBe(2);
    expect(mem.raw(BROWSER_STORE_STORAGE_KEY)).toContain("before-unload-tab");

    // QuotaExceededError must not crash store mutations
    mem.setFailWrites(true);
    expect(() => {
      store.upsertTab({
        browserId: "quota-tab",
        url: "https://quota.example",
        title: "Quota",
        spaceId: DEFAULT_SPACE_ID,
        section: "today",
      });
      store.flushPersist();
    }).not.toThrow();
    expect(store.getState().tabs["quota-tab"]?.title).toBe("Quota");
  });

  it("Win #3: browserHistory scroll cache avoids repeated JSON.parse, coalesces burst writes, and invalidates on external clear/corrupt JSON", () => {
    vi.useFakeTimers();
    const mem = createCountingMemoryStorage();

    // Debounced 50-scroll burst writes once after debounceMs
    for (let i = 1; i <= 50; i += 1) {
      recordBrowserScroll("b1", "https://docs.example/page", { x: 0, y: i * 10 }, mem.storage, {
        debounceMs: 100,
      });
    }
    expect(mem.setCount).toBe(0);
    // In-memory cache serves latest value immediately even before flush
    expect(getBrowserScroll("b1", "https://docs.example/page", mem.storage)).toEqual({ x: 0, y: 500 });

    flushBrowserScroll(mem.storage);
    expect(mem.setCount).toBe(1);

    // Subsequent reads hit memory cache without calling JSON.parse
    const parseSpy = vi.spyOn(JSON, "parse");
    for (let i = 0; i < 20; i += 1) {
      expect(getBrowserScroll("b1", "https://docs.example/page", mem.storage)).toEqual({ x: 0, y: 500 });
    }
    expect(parseSpy).not.toHaveBeenCalled();

    // External storage.clear() invalidates the cache safely
    mem.storage.clear();
    expect(getBrowserScroll("b1", "https://docs.example/page", mem.storage)).toBeNull();

    // Corrupt JSON in storage recovers gracefully
    mem.storage.setItem(BROWSER_SCROLL_STORAGE_KEY, "{not valid json");
    expect(getBrowserScroll("b1", "https://docs.example/page", mem.storage)).toBeNull();
    clearBrowserScroll(mem.storage);
  });

  it("Win #4: MahoBrowserChatPanel session agent map caches reads, enforces 64-entry LRU, and handles corrupt JSON + storage events", () => {
    window.localStorage.removeItem(BROWSER_CHAT_SESSION_AGENTS_STORAGE_KEY);
    recordKnownSessionAgentType("sess-alpha", "claude");
    expect(getKnownSessionAgentType("sess-alpha")).toBe("claude");

    // Repeated reads hit the in-memory Map with zero JSON.parse calls
    const parseSpy = vi.spyOn(JSON, "parse");
    for (let i = 0; i < 50; i += 1) {
      expect(getKnownSessionAgentType("sess-alpha")).toBe("claude");
    }
    expect(parseSpy).not.toHaveBeenCalled();

    // Writing 70 distinct sessions trims persisted storage to 64 (evicting oldest)
    for (let i = 0; i < 70; i += 1) {
      recordKnownSessionAgentType(`sess-${i}`, `agent-${i}`);
    }
    const persistedAfterLru = JSON.parse(
      window.localStorage.getItem(BROWSER_CHAT_SESSION_AGENTS_STORAGE_KEY) ?? "{}",
    ) as Record<string, string>;
    expect(Object.keys(persistedAfterLru).length).toBe(64);
    expect(persistedAfterLru["sess-0"]).toBeUndefined();
    expect(persistedAfterLru["sess-69"]).toBe("agent-69");
    expect(getKnownSessionAgentType("sess-69")).toBe("agent-69");

    // Cross-tab storage event invalidates cache
    window.localStorage.setItem(
      BROWSER_CHAT_SESSION_AGENTS_STORAGE_KEY,
      JSON.stringify({ "sess-external": "codex" }),
    );
    window.dispatchEvent(
      new StorageEvent("storage", { key: BROWSER_CHAT_SESSION_AGENTS_STORAGE_KEY }),
    );
    expect(getKnownSessionAgentType("sess-external")).toBe("codex");

    // Corrupt JSON recovers without throwing
    window.localStorage.setItem(BROWSER_CHAT_SESSION_AGENTS_STORAGE_KEY, "{{corrupt");
    window.dispatchEvent(
      new StorageEvent("storage", { key: BROWSER_CHAT_SESSION_AGENTS_STORAGE_KEY }),
    );
    expect(getKnownSessionAgentType("sess-external")).toBeUndefined();
  });

  it("Win #5: groupAndSortDownloads preserves exact bucket & descending timestamp order across edge cases", () => {
    const now = new Date("2026-12-30T15:00:00Z").getTime();
    const todayStart = new Date(now).setHours(0, 0, 0, 0);
    const records = [
      { id: "older", status: "completed", createdAtMs: todayStart - 10 * 86_400_000, filePath: "/tmp/report-2025.pdf", url: "https://a.com/report-2025.pdf" },
      { id: "in-prog-1", status: "inProgress", createdAtMs: todayStart - 5 * 86_400_000, filePath: null, url: "https://a.com/report-2026-live.pdf" },
      { id: "today-1", status: "completed", createdAtMs: todayStart + 1000, filePath: "/tmp/report-2026-a.pdf", url: "https://a.com/a" },
      { id: "today-2", status: "completed", createdAtMs: todayStart + 5000, filePath: "/tmp/report-2026-b.pdf", url: "https://a.com/b" },
      { id: "yesterday", status: "completed", createdAtMs: todayStart - 1000, filePath: "/tmp/report-2026-y.pdf", url: "https://a.com/y" },
      { id: "last-week", status: "completed", createdAtMs: todayStart - 3 * 86_400_000, filePath: "/tmp/report-2026-w.pdf", url: "https://a.com/w" },
      { id: "non-match", status: "completed", createdAtMs: todayStart + 9000, filePath: "/tmp/photo.png", url: "https://a.com/photo.png" },
    ];

    const res = groupAndSortDownloads(records, "report 2026", now);
    expect(res.totalMatched).toBe(5);
    expect(res.sections.map((s) => s.title)).toEqual([
      "In Progress",
      "Today",
      "Yesterday",
      "Last Week",
    ]);
    expect(res.sections[1]!.records.map((r) => r.id)).toEqual(["today-2", "today-1"]);
  });

  it("Win #6: BrowserOffscreenInput coalesces rapid wheel ticks per rAF, flushes on modifier change, and caches getBoundingClientRect", () => {
    sendOffscreenInputMock.mockClear();
    const rafQueue: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafQueue.push(cb);
      return rafQueue.length;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {});

    render(<BrowserOffscreenInput browserId="osr-1" />);

    const layer = screen.getByTestId("browser-offscreen-input");
    const rectSpy = vi.spyOn(layer, "getBoundingClientRect").mockReturnValue({
      left: 10,
      top: 20,
      width: 800,
      height: 600,
      right: 810,
      bottom: 620,
      x: 10,
      y: 20,
      toJSON: () => ({}),
    });

    // 10 rapid wheel ticks within one animation frame -> 1 coalesced IPC + 1 rect read
    for (let i = 0; i < 10; i += 1) {
      fireEvent.wheel(layer, { clientX: 110, clientY: 120, deltaX: 2, deltaY: 15 });
    }
    expect(sendOffscreenInputMock).not.toHaveBeenCalled();
    expect(rectSpy).toHaveBeenCalledTimes(1);

    // Flush animation frame
    act(() => {
      const cb = rafQueue.shift();
      cb?.(16);
    });
    expect(sendOffscreenInputMock).toHaveBeenCalledTimes(1);
    expect(sendOffscreenInputMock).toHaveBeenCalledWith(
      "osr-1",
      expect.objectContaining({
        kind: "wheel",
        x: 100,
        y: 100,
        deltaX: -20,
        deltaY: -150,
        modifiers: 0,
      }),
    );

    // Modifier change flushes previous pending wheel immediately before accumulating new modifier
    fireEvent.wheel(layer, { clientX: 110, clientY: 120, deltaX: 0, deltaY: 30, ctrlKey: false });
    fireEvent.wheel(layer, { clientX: 110, clientY: 120, deltaX: 0, deltaY: 40, ctrlKey: true });
    expect(sendOffscreenInputMock).toHaveBeenCalledTimes(2);
    expect(sendOffscreenInputMock).toHaveBeenLastCalledWith(
      "osr-1",
      expect.objectContaining({ kind: "wheel", deltaY: -30, modifiers: 0 }),
    );

    // Window resize invalidates cached rect
    window.dispatchEvent(new Event("resize"));
    fireEvent.wheel(layer, { clientX: 110, clientY: 120, deltaX: 0, deltaY: 5, ctrlKey: true });
    expect(rectSpy).toHaveBeenCalledTimes(2);
  });
});

describe("10WH Wave 3 Browser UI Store & Remote Perf — Benchmarks", () => {
  it("prints 10WH_BENCH measurements across all 6 wins", () => {
    // Bench 1: Memoized selectors on 1,000 tabs (100 repeated lookups after 1 live update)
    const mem1 = createCountingMemoryStorage();
    const store1 = createBrowserStore({ storage: mem1.storage, persistDebounceMs: 0 });
    seedTabs(store1, 1000);
    // Warm up caches
    const sWarm = store1.getState();
    selectProfileList(sWarm);
    selectSpaceList(sWarm);
    selectFavoriteTabs(sWarm);
    selectPinnedTabs(sWarm, DEFAULT_SPACE_ID);
    selectTodayTabs(sWarm, DEFAULT_SPACE_ID);
    selectFolders(sWarm, DEFAULT_SPACE_ID);
    selectMruTabs(sWarm);

    const b1Start = performance.now();
    for (let i = 0; i < 100; i += 1) {
      const s = store1.getState();
      selectProfileList(s);
      selectSpaceList(s);
      selectFavoriteTabs(s);
      selectPinnedTabs(s, DEFAULT_SPACE_ID);
      selectTodayTabs(s, DEFAULT_SPACE_ID);
      selectFolders(s, DEFAULT_SPACE_ID);
      selectMruTabs(s);
    }
    const b1UsPerPass = ((performance.now() - b1Start) * 1000) / 100;

    // Bench 2: 100 live-only commits on 1,000-tab store (persistence skipped)
    const mem2 = createCountingMemoryStorage();
    const store2 = createBrowserStore({ storage: mem2.storage, persistDebounceMs: 150 });
    seedTabs(store2, 1000);
    store2.flushPersist();
    mem2.resetCounts();

    const b2Start = performance.now();
    for (let i = 0; i < 100; i += 1) {
      store2.setTabRuntimeFlags(`tab-${i % 100}`, { playingMedia: i % 2 === 0 });
    }
    const b2UsPerCommit = ((performance.now() - b2Start) * 1000) / 100;
    expect(mem2.setCount).toBe(0);

    // Bench 3: 100 scroll updates (debounced burst + 1 flush) on 200-entry scroll map
    const mem3 = createCountingMemoryStorage();
    for (let i = 0; i < 200; i += 1) {
      recordBrowserScroll(`b-${i}`, `https://site-${i}.example/p`, { x: 0, y: i }, mem3.storage, {
        debounceMs: 150,
      });
    }
    flushBrowserScroll(mem3.storage);
    mem3.resetCounts();

    const b3Start = performance.now();
    for (let i = 0; i < 100; i += 1) {
      recordBrowserScroll("b-0", "https://site-0.example/p", { x: 0, y: i * 12 }, mem3.storage, {
        debounceMs: 150,
      });
    }
    flushBrowserScroll(mem3.storage);
    const b3TotalMs = performance.now() - b3Start;
    expect(mem3.setCount).toBe(1);

    // Bench 4: 1,000 cached session agent lookups (64 entries)
    for (let i = 0; i < 64; i += 1) {
      recordKnownSessionAgentType(`bench-sess-${i}`, "claude");
    }
    const b4Start = performance.now();
    for (let i = 0; i < 1000; i += 1) {
      getKnownSessionAgentType(`bench-sess-${i % 64}`);
    }
    const b4TotalMs = performance.now() - b4Start;

    // Bench 5: Filter + date-group + sort 10,000 downloads (query 'report 2026')
    const now = Date.now();
    const downloads: Array<{ status: string; createdAtMs: number; filePath: string | null; url: string }> = [];
    for (let i = 0; i < 10_000; i += 1) {
      downloads.push({
        status: i % 500 === 0 ? "in_progress" : "completed",
        createdAtMs: now - (i % 14) * 86_400_000 - i,
        filePath: i % 3 === 0 ? `/Users/me/Downloads/report-2026-${i}.pdf` : `/Users/me/Downloads/asset-${i}.zip`,
        url: `https://cdn.example.com/files/${i % 3 === 0 ? "report-2026" : "asset"}-${i}`,
      });
    }
    const b5Start = performance.now();
    const b5Res = groupAndSortDownloads(downloads, "report 2026", now);
    const b5TotalMs = performance.now() - b5Start;
    expect(b5Res.totalMatched).toBeGreaterThan(3000);

    // Bench 6: 120 wheel ticks coalesced into 1 rAF frame (1 IPC, 1 getBoundingClientRect)
    sendOffscreenInputMock.mockClear();
    const rafQueue: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafQueue.push(cb);
      return rafQueue.length;
    });
    render(<BrowserOffscreenInput browserId="osr-bench" />);
    const layer = screen.getByTestId("browser-offscreen-input");
    const rectSpy = vi.spyOn(layer, "getBoundingClientRect").mockReturnValue({
      left: 0,
      top: 0,
      width: 1280,
      height: 800,
      right: 1280,
      bottom: 800,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });
    for (let i = 0; i < 120; i += 1) {
      fireEvent.wheel(layer, { clientX: 400, clientY: 300, deltaX: 0, deltaY: 4 });
    }
    act(() => {
      rafQueue.shift()?.(16);
    });
    expect(sendOffscreenInputMock).toHaveBeenCalledTimes(1);
    expect(rectSpy).toHaveBeenCalledTimes(1);

    // Emit structured 10WH_BENCH summary lines
    console.log(
      `10WH_BENCH win1_memoized_selectors_1000_tabs us_per_7_selector_pass=${b1UsPerPass.toFixed(2)} baseline_us=869.6`,
    );
    console.log(
      `10WH_BENCH win2_live_only_commit_1000_tabs us_per_commit=${b2UsPerCommit.toFixed(2)} setItem_calls=${mem2.setCount} baseline_us=228.9`,
    );
    console.log(
      `10WH_BENCH win3_browser_scroll_100_updates total_ms=${b3TotalMs.toFixed(3)} setItem_calls=${mem3.setCount} baseline_ms=21.71`,
    );
    console.log(
      `10WH_BENCH win4_chat_session_agent_1000_lookups total_ms=${b4TotalMs.toFixed(3)} baseline_ms=9.79`,
    );
    console.log(
      `10WH_BENCH win5_downloads_10k_filter_sort total_ms=${b5TotalMs.toFixed(2)} matched=${b5Res.totalMatched} baseline_ms=70.53`,
    );
    console.log(
      `10WH_BENCH win6_wheel_120_ticks_coalesced ipc_calls=${sendOffscreenInputMock.mock.calls.length} rect_reads=${rectSpy.mock.calls.length} baseline_ipc=120`,
    );
  });
});
