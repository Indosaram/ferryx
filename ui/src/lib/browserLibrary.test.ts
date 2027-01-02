import { act, renderHook } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
const listen = vi.hoisted(() =>
  vi.fn(
    async (_event: string, _listener: (event: { payload: { kind: "bookmarks" | "history" } }) => void): Promise<() => void> =>
      () => {},
  ),
);
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen }));

import {
  findBookmarkByUrl,
  normalizeSuggestionUrl,
  rankOmniboxSuggestions,
  useBookmarks,
  type BookmarkTree,
  type BookmarksView,
  type HostHistoryEntry,
} from "./browserLibrary";
import { BROWSER_HISTORY_STORAGE_KEY } from "./storageKeys";

function visit(url: string, frecency: number, title: string | null = null): HostHistoryEntry {
  return { url, title, visitCount: 1, lastVisitedAt: 1, frecency };
}

describe("rankOmniboxSuggestions", () => {
  it("dedupes by normalized url and keeps the best score", () => {
    const ranked = rankOmniboxSuggestions("exa", {
      history: [visit("https://example.com/", 10, "Example Domain"), visit("https://example.com", 500), visit("https://example.com/#x", 1)],
      bookmarks: [],
      tabs: [],
      searchSuggestions: [],
    });
    expect(ranked).toHaveLength(1);
    expect(ranked[0].title).toBe("Example Domain");
  });

  it("orders equally matching history by frecency", () => {
    const ranked = rankOmniboxSuggestions("site", {
      history: [visit("https://site-a.example/", 10), visit("https://site-b.example/", 900)],
      bookmarks: [],
      tabs: [],
      searchSuggestions: [],
    });
    expect(ranked.map((s) => s.url)).toEqual(["https://site-b.example/", "https://site-a.example/"]);
  });

  it("marks bookmarked history, never offers the current tab, and puts search suggestions last", () => {
    const ranked = rankOmniboxSuggestions("rust", {
      history: [visit("https://rust-lang.org/", 50)],
      bookmarks: [{ id: "b", title: "Rust", url: "https://rust-lang.org", parentId: "bar", position: 0, createdAt: 1 }],
      tabs: [{ browserId: "self", url: "https://rust-lang.org/learn", title: "Learn" }],
      searchSuggestions: ["rust async", "rust"],
      currentBrowserId: "self",
    });
    expect(ranked.map((s) => s.kind)).toEqual(["history", "search"]);
    expect(ranked[0].bookmarked).toBe(true);
    expect(ranked[1].query).toBe("rust async");
  });

  it("drops non-page urls", () => {
    expect(rankOmniboxSuggestions("", {
      history: [visit("about:blank", 1), visit("javascript:alert(1)", 1)],
      bookmarks: [],
      tabs: [],
      searchSuggestions: [],
    })).toEqual([]);
  });

  it("deduplicates search suggestions case-insensitively before slicing", () => {
    const ranked = rankOmniboxSuggestions("rust", {
      history: [],
      bookmarks: [],
      tabs: [],
      searchSuggestions: ["Rust", "Rust async", "rust async", "Rust book", "rust cli", "rust cargo"],
    });
    const searches = ranked.filter((s) => s.kind === "search");
    expect(searches.map((s) => s.query)).toEqual(["Rust async", "Rust book", "rust cli", "rust cargo"]);
    expect(new Set(searches.map((s) => s.id)).size).toBe(4);
  });

  it("normalizes scheme/host case, fragments and trailing slashes", () => {
    expect(normalizeSuggestionUrl("HTTPS://Example.COM/a/#frag")).toBe("https://example.com/a");
  });
});

describe("migrateLegacyBrowserHistory", () => {
  beforeEach(() => {
    vi.resetModules();
    invoke.mockReset();
    localStorage.clear();
  });

  it("moves the localStorage history to the host once and removes the local copy", async () => {
    localStorage.setItem(BROWSER_HISTORY_STORAGE_KEY, JSON.stringify([
      { id: "1", browserId: "b", url: "https://a.example/", title: "A", visitedAt: 1000 },
      { id: "2", browserId: "b", url: "about:blank", title: null, visitedAt: 2000 },
    ]));
    invoke.mockResolvedValue({ imported: 1, alreadyMigrated: false });
    const { migrateLegacyBrowserHistory } = await import("./browserLibrary");

    await expect(migrateLegacyBrowserHistory()).resolves.toBe(1);
    expect(invoke).toHaveBeenCalledWith("cmd_browser_history_migrate_legacy", {
      visits: [{ url: "https://a.example/", title: "A", visitedAt: 1000, visitCount: 1 }],
    });
    expect(localStorage.getItem(BROWSER_HISTORY_STORAGE_KEY)).toBeNull();

    await migrateLegacyBrowserHistory();
    expect(invoke).toHaveBeenCalledTimes(1);
  });

  it("keeps the local copy when the host refuses, so a later launch retries", async () => {
    localStorage.setItem(BROWSER_HISTORY_STORAGE_KEY, JSON.stringify([
      { id: "1", browserId: "b", url: "https://a.example/", title: "A", visitedAt: 1000 },
    ]));
    invoke.mockRejectedValue({ code: "IO_ERROR", message: "disk" });
    const { migrateLegacyBrowserHistory } = await import("./browserLibrary");

    await expect(migrateLegacyBrowserHistory()).rejects.toMatchObject({ code: "IO_ERROR" });
    expect(localStorage.getItem(BROWSER_HISTORY_STORAGE_KEY)).not.toBeNull();
  });

  it("does nothing without legacy history", async () => {
    const { migrateLegacyBrowserHistory } = await import("./browserLibrary");
    await expect(migrateLegacyBrowserHistory()).resolves.toBe(0);
    expect(invoke).not.toHaveBeenCalled();
  });
});

describe("useBookmarks", () => {
  beforeEach(() => {
    invoke.mockReset();
    listen.mockReset();
    listen.mockImplementation(async () => () => {});
  });

  it("ignores stale responses when an older refresh resolves after a newer one", async () => {
    const resolvers: Array<(view: BookmarksView) => void> = [];
    invoke.mockImplementation((command: string) => {
      if (command === "cmd_browser_bookmarks_get") {
        return new Promise<BookmarksView>((resolve) => {
          resolvers.push(resolve);
        });
      }
      return Promise.resolve(undefined);
    });

    const { result, unmount } = renderHook(() => useBookmarks());
    await act(async () => {});
    expect(resolvers).toHaveLength(1);

    // Trigger a newer refresh before the first response returns.
    await act(async () => {
      result.current.refresh();
    });
    expect(resolvers).toHaveLength(2);

    // Newer response arrives first.
    await act(async () => {
      resolvers[1]({
        tree: {
          version: 1,
          folders: [],
          bookmarks: [{ id: "new", title: "Newer", url: "https://new.test", parentId: "bar", position: 0, createdAt: 2 }],
        },
        recovery: null,
      });
    });
    expect(result.current.tree.bookmarks.map((b) => b.title)).toEqual(["Newer"]);

    // Older response arrives later: must NOT overwrite the newer state.
    await act(async () => {
      resolvers[0]({
        tree: {
          version: 1,
          folders: [],
          bookmarks: [{ id: "old", title: "Stale", url: "https://old.test", parentId: "bar", position: 0, createdAt: 1 }],
        },
        recovery: "recoveredFromBackup",
      });
    });
    expect(result.current.tree.bookmarks.map((b) => b.title)).toEqual(["Newer"]);
    expect(result.current.error).toBeNull();
    unmount();
  });

  it("ignores bookmark-changed events received after unmount while listener cleanup is pending", async () => {
    // Asserted, not annotated: assignments inside the mock are invisible to narrowing.
    let capturedListener = null as ((event: { payload: { kind: "bookmarks" | "history" } }) => void) | null;
    let resolveListen = null as ((cleanup: () => void) => void) | null;
    const unlisten = vi.fn();
    listen.mockImplementation((_event: string, listener: (event: { payload: { kind: "bookmarks" | "history" } }) => void) => {
      capturedListener = listener;
      return new Promise<() => void>((resolve) => {
        resolveListen = resolve;
      });
    });
    invoke.mockResolvedValue({ tree: { version: 1, folders: [], bookmarks: [] }, recovery: null });

    const { unmount } = renderHook(() => useBookmarks());
    await act(async () => {});
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(capturedListener).not.toBeNull();

    unmount();
    capturedListener?.({ payload: { kind: "bookmarks" } });
    await act(async () => {});
    expect(invoke).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveListen?.(unlisten);
    });
    expect(unlisten).toHaveBeenCalledTimes(1);
  });

  it("maps bookmark load rejections to plain text without exposing raw codes or messages", async () => {
    invoke.mockRejectedValueOnce({ code: "IO_ERROR", message: "raw disk path /secret" });
    const { result, unmount } = renderHook(() => useBookmarks());
    await act(async () => {});
    expect(result.current.error).toBe("Couldn't read or write the saved browser data.");
    expect(result.current.error).not.toContain("IO_ERROR");
    expect(result.current.error).not.toContain("/secret");
    expect(result.current.errorDetail).toBe("IO_ERROR: raw disk path /secret");

    invoke.mockRejectedValueOnce({ code: "BRAND_NEW_CODE", message: "raw host detail" });
    await act(async () => {
      result.current.refresh();
    });
    expect(result.current.error).toBe("Something went wrong.");
    expect(result.current.error).not.toContain("BRAND_NEW_CODE");
    expect(result.current.error).not.toContain("raw host detail");
    expect(result.current.errorDetail).toBe("BRAND_NEW_CODE: raw host detail");

    invoke.mockResolvedValueOnce({ tree: { version: 1, folders: [], bookmarks: [] }, recovery: "recoveredFromBackup" });
    await act(async () => {
      result.current.refresh();
    });
    expect(result.current.error).toBe("recoveredFromBackup");
    expect(result.current.errorDetail).toBeNull();
    unmount();
  });
});

describe("findBookmarkByUrl", () => {
  it("indexes large bookmark trees and invalidates on array or bookmark url mutations", () => {
    const bookmarks = Array.from({ length: 5000 }, (_, index) => ({
      id: `bm-${index}`,
      title: `Bookmark ${index}`,
      url: `https://site-${index}.example.com/path`,
      parentId: "bar",
      position: index,
      createdAt: index + 1,
    }));
    const tree: BookmarkTree = { version: 1, folders: [], bookmarks };

    expect(findBookmarkByUrl(tree, "https://site-4999.example.com/path/")?.id).toBe("bm-4999");
    expect(findBookmarkByUrl(tree, "https://missing.example.com")).toBeNull();

    // Mutate array via push -> index must rebuild and find the new bookmark.
    bookmarks.push({
      id: "bm-5000",
      title: "Bookmark 5000",
      url: "https://pushed.example.com/",
      parentId: "bar",
      position: 5000,
      createdAt: 5001,
    });
    expect(findBookmarkByUrl(tree, "https://pushed.example.com")?.id).toBe("bm-5000");

    // Mutate an existing bookmark's url in place -> stale URL must miss and new URL must hit.
    bookmarks[10].url = "https://mutated-10.example.com/new";
    expect(findBookmarkByUrl(tree, "https://site-10.example.com/path")).toBeNull();
    expect(findBookmarkByUrl(tree, "https://mutated-10.example.com/new")?.id).toBe("bm-10");

    // Remove bookmark via splice -> index must rebuild and miss removed URL.
    bookmarks.splice(bookmarks.length - 1, 1);
    expect(findBookmarkByUrl(tree, "https://pushed.example.com")).toBeNull();
  });
});
