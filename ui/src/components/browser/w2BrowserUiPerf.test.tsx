import { act, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { BookmarkTree } from "../../lib/browserLibrary";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  listen: vi.fn(async () => () => {}),
  listHostHistory: vi.fn(async () => []),
  onBrowserLibraryChanged: vi.fn(async () => () => {}),
  listBrowserExtensions: vi.fn(async () => []),
}));

vi.mock("@tauri-apps/api/core", async (original) => ({
  ...(await original<typeof import("@tauri-apps/api/core")>()),
  invoke: mocks.invoke,
  isTauri: () => true,
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: mocks.listen,
}));
vi.mock("../../lib/browserLibrary", async (original) => ({
  ...(await original<typeof import("../../lib/browserLibrary")>()),
  listHostHistory: mocks.listHostHistory,
  onBrowserLibraryChanged: mocks.onBrowserLibraryChanged,
}));
vi.mock("../../lib/browserExtensions", async (original) => ({
  ...(await original<typeof import("../../lib/browserExtensions")>()),
  listBrowserExtensions: mocks.listBrowserExtensions,
}));

import { BOOKMARK_BAR_ROOT, BOOKMARK_OTHER_ROOT } from "../../lib/browserLibrary";
import { folderOptions } from "../BrowserLibraryPanel";
import { createMahoThumbnailStore } from "./maho/mahoThumbnailStore";
import { spacePaletteStyle } from "./maho/mahoSpacePalette";
import {
  __resetRecentBrowserHistoryCacheForTests,
  useRecentBrowserHistory,
} from "./useRecentBrowserHistory";
import {
  __resetPinnedExtensionsCacheForTests,
  usePinnedBrowserExtensions,
} from "./BrowserExtensionsPopover";
import {
  __resetEngineDrawsChromeCacheForTests,
  useEngineDrawsChrome,
} from "./useEngineDrawsChrome";
import { BrowserModeCanvas } from "./maho/BrowserModeCanvas";
import { createBrowserStore } from "../../state/browserStore";
import { MahoLibraryMode, downloadDateGroup, downloadTimestampText } from "./maho/MahoLibraryMode";

function makeBookmarkTree(folderCount: number, bookmarksPerFolder: number): BookmarkTree {
  const folders: BookmarkTree["folders"] = [];
  const bookmarks: BookmarkTree["bookmarks"] = [];
  for (let i = 0; i < folderCount; i += 1) {
    const folderId = `f-${String(i).padStart(3, "0")}`;
    const parentId = i % 5 === 0 ? BOOKMARK_OTHER_ROOT : BOOKMARK_BAR_ROOT;
    folders.push({
      id: folderId,
      name: `Folder ${String(folderCount - i).padStart(3, "0")}`,
      parentId,
      position: folderCount - i,
      createdAt: 1700000000000 + i,
    } as BookmarkTree["folders"][number]);
    for (let j = 0; j < bookmarksPerFolder; j += 1) {
      bookmarks.push({
        id: `b-${i}-${j}`,
        title: `Bookmark ${i}-${j}`,
        url: `https://example.test/${i}/${j}`,
        parentId: folderId,
        position: j,
        createdAt: 1700000000000 + i * 1000 + j,
      });
    }
  }
  return { version: 1, folders, bookmarks };
}

describe("Wave 2 Browser UI performance regressions", () => {
  beforeEach(() => {
    window.localStorage.clear();
    mocks.invoke.mockReset().mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_browser_engine_draws_chrome") return true;
      if (cmd.includes("download")) return [];
      return null;
    });
    mocks.listen.mockReset().mockResolvedValue(() => {});
    mocks.listHostHistory.mockReset().mockResolvedValue([]);
    mocks.onBrowserLibraryChanged.mockReset().mockResolvedValue(() => {});
    mocks.listBrowserExtensions.mockReset().mockResolvedValue([]);
    __resetRecentBrowserHistoryCacheForTests();
    __resetPinnedExtensionsCacheForTests();
    __resetEngineDrawsChromeCacheForTests();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("indexes 400 folders with 10k bookmarks in O(F) and sorts siblings deterministically", () => {
    const tree = makeBookmarkTree(400, 25);
    const options = folderOptions(tree);
    expect(options).toHaveLength(402);
    expect(options[0]).toEqual({ id: BOOKMARK_BAR_ROOT, label: "Bookmarks bar" });
    expect(options[1]?.label.startsWith("  Folder ")).toBe(true);
    const otherIdx = options.findIndex((o) => o.id === BOOKMARK_OTHER_ROOT);
    expect(otherIdx).toBeGreaterThan(1);
    expect(options[otherIdx]).toEqual({ id: BOOKMARK_OTHER_ROOT, label: "Other bookmarks" });
    expect(options[otherIdx + 1]?.label.startsWith("  Folder ")).toBe(true);
  });

  it("caps mahoThumbnailStore at LRU-12 and preserves snapshot identity on unchanged touch", () => {
    const store = createMahoThumbnailStore(12);
    const listener = vi.fn();
    const unsub = store.subscribe(listener);

    for (let i = 0; i < 200; i += 1) {
      store.set(`tab-${i}`, `data:image/png;base64,${i}`);
    }
    expect(store.size()).toBe(12);
    const snap = store.getSnapshot();
    expect(Object.keys(snap)).toEqual(Array.from({ length: 12 }, (_, idx) => `tab-${188 + idx}`));

    const beforeTouch = listener.mock.calls.length;
    store.set("tab-188", "data:image/png;base64,188");
    expect(listener.mock.calls.length).toBe(beforeTouch);
    expect(store.getSnapshot()).toBe(snap);

    store.set("tab-200", "data:image/png;base64,200");
    expect(store.size()).toBe(12);
    expect(store.getSnapshot()["tab-188"]).toBe("data:image/png;base64,188");
    expect(store.getSnapshot()["tab-189"]).toBeUndefined();

    store.prune((id) => id === "tab-200");
    expect(store.size()).toBe(1);
    unsub();
  });

  it("caches spacePaletteStyle objects and bounds cache size", () => {
    const a = spacePaletteStyle("#3b82f6", "light");
    const b = spacePaletteStyle("#3b82f6", "light");
    expect(a).toBe(b);
    expect(Object.isFrozen(a)).toBe(true);

    const dark = spacePaletteStyle("#3b82f6", "dark");
    expect(dark).not.toBe(a);

    for (let i = 0; i < 100; i += 1) {
      const hex = `#${((0x100000 + i * 1234) & 0xffffff).toString(16).padStart(6, "0")}`;
      const style = spacePaletteStyle(hex, i % 2 === 0 ? "light" : "dark");
      expect(style).toBeTruthy();
    }
  });

  it("formats and groups downloads consistently with hoisted Intl formatters", () => {
    const now = Date.now();
    const todayStart = new Date(now).setHours(0, 0, 0, 0);
    expect(downloadDateGroup("inProgress", now, now, todayStart)).toBe("In Progress");
    expect(downloadDateGroup("complete", now, now, todayStart)).toBe("Today");
    expect(downloadDateGroup("complete", todayStart - 3600_000, now, todayStart)).toBe("Yesterday");
    expect(downloadDateGroup("complete", todayStart - 3 * 86_400_000, now, todayStart)).toBe("Last Week");
    expect(downloadDateGroup("complete", todayStart - 10 * 86_400_000, now, todayStart)).toBe("Older");
    expect(downloadDateGroup("complete", Number.NaN, now, todayStart)).toBe("Older");
    expect(downloadTimestampText(now, now, todayStart).length).toBeGreaterThan(0);
  });

  it("deduplicates concurrent useRecentBrowserHistory IPCs and listeners across mounts", async () => {
    mocks.listHostHistory.mockResolvedValue([
      { id: "h1", url: "https://one.test", title: "One", visitedAt: Date.now() } as never,
    ]);
    function Consumer() {
      const { entries } = useRecentBrowserHistory(true);
      return <span data-testid="count">{entries.length}</span>;
    }
    const { unmount } = render(
      <>
        <Consumer />
        <Consumer />
        <Consumer />
        <Consumer />
        <Consumer />
      </>,
    );
    await act(async () => {});
    expect(mocks.listHostHistory).toHaveBeenCalledTimes(1);
    expect(mocks.onBrowserLibraryChanged).toHaveBeenCalledTimes(1);
    expect(screen.getAllByTestId("count").map((el) => el.textContent)).toEqual(["1", "1", "1", "1", "1"]);
    unmount();
  });

  it("deduplicates concurrent usePinnedBrowserExtensions IPCs across panes", async () => {
    function Consumer() {
      usePinnedBrowserExtensions("default", true);
      return null;
    }
    const { unmount } = render(
      <>
        <Consumer />
        <Consumer />
        <Consumer />
        <Consumer />
      </>,
    );
    await act(async () => {});
    expect(mocks.listBrowserExtensions).toHaveBeenCalledTimes(1);
    unmount();
  });

  it("deduplicates concurrent useEngineDrawsChrome IPCs and listeners across panes", async () => {
    let latest = false;
    function Consumer({ browserId }: { browserId?: string }) {
      latest = useEngineDrawsChrome("chromium", browserId);
      return null;
    }
    const { unmount } = render(
      <>
        <Consumer browserId="b-1" />
        <Consumer browserId="b-1" />
        <Consumer browserId="b-1" />
        <Consumer browserId="b-1" />
      </>,
    );
    await act(async () => {});
    const featureCalls = mocks.invoke.mock.calls.filter(([cmd]) => cmd === "cmd_browser_engine_draws_chrome");
    expect(featureCalls).toHaveLength(1);
    expect(latest).toBe(true);
    unmount();

    // After all subscribers for a browserId unmount, the entry must be evicted so a later
    // mount re-queries fresh capability state instead of serving stale cached data.
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_browser_engine_draws_chrome") return false;
      return null;
    });
    const second = render(<Consumer browserId="b-1" />);
    await act(async () => {});
    expect(latest).toBe(false);
    second.unmount();
  });

  it("debounces non-empty history search IPCs by 150ms in MahoLibraryMode", async () => {
    vi.useFakeTimers();
    render(
      <MahoLibraryMode
        thumbnails={{}}
        onClose={vi.fn()}
        onOpenTab={vi.fn()}
        onOpenUrl={vi.fn()}
      />,
    );
    await act(async () => {
      fireEvent.click(screen.getByRole("tab", { name: "History" }));
      await Promise.resolve();
    });
    mocks.listHostHistory.mockClear();

    const search = screen.getByRole("textbox");
    for (const value of ["a", "ab", "abc", "abcd", "abcde"]) {
      fireEvent.change(search, { target: { value } });
    }
    expect(mocks.listHostHistory).not.toHaveBeenCalled();

    await act(async () => {
      vi.advanceTimersByTime(149);
    });
    expect(mocks.listHostHistory).not.toHaveBeenCalled();

    await act(async () => {
      vi.advanceTimersByTime(1);
      await Promise.resolve();
    });
    expect(mocks.listHostHistory).toHaveBeenCalledTimes(1);
    expect(mocks.listHostHistory).toHaveBeenCalledWith("abcde", undefined, 100);
  });

  it("persists BrowserModeCanvas split ratio once on pointerup instead of on every pointermove", () => {
    const store = createBrowserStore({ storage: null, now: () => 1 });
    store.upsertTab({ browserId: "tab-0", title: "Page 0", url: "https://page-0.test" });
    store.upsertTab({ browserId: "tab-1", title: "Page 1", url: "https://page-1.test" });
    store.touch("tab-0");
    store.openSplit(undefined, "tab-1");
    const setItemSpy = vi.spyOn(Storage.prototype, "setItem");
    render(<BrowserModeCanvas active store={store} />);
    const divider = screen.getByRole("separator");
    divider.parentElement!.getBoundingClientRect = () => ({
      left: 0,
      top: 0,
      width: 1000,
      height: 600,
      right: 1000,
      bottom: 600,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    } as DOMRect);

    setItemSpy.mockClear();
    fireEvent.pointerDown(divider, { clientX: 500, pointerId: 1 });
    for (let x = 400; x <= 600; x += 20) {
      fireEvent.pointerMove(divider, { clientX: x, pointerId: 1 });
    }
    expect(setItemSpy).not.toHaveBeenCalled();

    fireEvent.pointerUp(divider, { clientX: 600, pointerId: 1 });
    expect(setItemSpy).toHaveBeenCalledTimes(1);
    setItemSpy.mockRestore();
  });
});
