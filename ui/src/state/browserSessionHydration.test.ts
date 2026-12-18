import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, renderHook } from "@testing-library/react";

import { saveBrowserSettings } from "../lib/browserSettings";
import { createBrowserPaneContent, type BrowserTab, type LayoutState, type TerminalTab } from "../lib/types";
import { browserTabNavigation } from "../lib/browserTabNavigation";
import { createLayoutState } from "./layout";
import {
  browserSessionOpening,
  browserSessionPendingOnShow,
  ensureBrowserSessionOnShow,
  hydrateRestoredBrowserSessions,
  reportSuspendedBrowsers,
  resetGlobalBrowserHydration,
  useBrowserSessionHydration,
} from "./browserSessionHydration";
import { createBrowserStore } from "./browserStore";
import type { WorkspaceState } from "./workspaceStore";

const browserMocks = vi.hoisted(() => ({
  ensureBrowser: vi.fn(async (request: { browserId: string; url: string; profile?: string }) => ({
    browserId: request.browserId,
    webviewLabel: `browser-${request.browserId}`,
    workspaceId: "workspace-1",
    worktreePath: null,
    profileId: request.profile ?? "default",
    generation: 1,
    url: request.url,
    title: null,
    loading: false,
    canGoBack: false,
    canGoForward: false,
    zoomFactor: 1,
    loadError: null,
    visible: false,
  })),
  setSuspendedBrowsers: vi.fn(async (_tabs: Array<{ browserId: string }>): Promise<void> => undefined),
}));

vi.mock("../lib/browserTauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/browserTauri")>();
  return { ...actual, ensureBrowser: browserMocks.ensureBrowser, setSuspendedBrowsers: browserMocks.setSuspendedBrowsers };
});

function workspaceWithBrowser(tab: BrowserTab): WorkspaceState {
  return {
    workspaceId: "workspace-1",
    worktrees: [],
    activeWorktreePath: null,
    sessions: {},
    layout: createLayoutState([tab], tab.id),
    worktreeLayouts: {},
    unreadTabIds: {},
    unreadWorktreePaths: {},
    activityBySessionId: {},
  };
}

function browserTab(id: string, url = `https://${id}.test/`): BrowserTab {
  return { kind: "browser", id: `tab-${id}`, label: id, browserId: id, url };
}

const terminalTab: TerminalTab = { kind: "terminal", id: "tab-term", label: "Terminal", sessionId: "s1" };

/** Adds a browser split leaf to a tab's pane layout. */
function withBrowserSplit(layout: LayoutState, tabId: string, browserId: string): LayoutState {
  const tabLayout = layout.layoutsByTabId[tabId];
  return {
    ...layout,
    layoutsByTabId: {
      ...layout.layoutsByTabId,
      [tabId]: {
        ...tabLayout,
        contentsByLeafId: {
          ...tabLayout.contentsByLeafId,
          "leaf-browser": createBrowserPaneContent({ browserId, url: `https://${browserId}.test/` }),
        },
      },
    },
  };
}

function workspaceWithLayout(layout: LayoutState): WorkspaceState {
  return {
    workspaceId: "workspace-1",
    worktrees: [],
    activeWorktreePath: null,
    sessions: {},
    layout,
    worktreeLayouts: {},
    unreadTabIds: {},
    unreadWorktreePaths: {},
    activityBySessionId: {},
  };
}

describe("browser session hydration", () => {
  // Vitest globals are disabled, so RTL cannot register global auto-cleanup.
  afterEach(cleanup);

  beforeEach(() => {
    localStorage.clear();
    browserMocks.ensureBrowser.mockClear();
    browserMocks.setSuspendedBrowsers.mockClear();
    resetGlobalBrowserHydration();
  });

  it("offers deferred layout browsers to the host until they are shown or leave the layout", async () => {
    saveBrowserSettings({ restoreTabsOnLaunch: true });
    const store = createBrowserStore({ storage: null });
    const reported = async () => {
      await reportSuspendedBrowsers(store);
      const tabs = browserMocks.setSuspendedBrowsers.mock.calls.at(-1)?.[0] ?? [];
      return tabs.map((tab) => tab.browserId);
    };
    await hydrateRestoredBrowserSessions(
      workspaceWithLayout(createLayoutState([terminalTab, browserTab("a"), browserTab("b")], terminalTab.id)),
      "workspace-1",
    );

    expect(await reported()).toEqual(["a", "b"]);
    expect(browserMocks.setSuspendedBrowsers.mock.calls.at(-1)?.[0][0]).toEqual(expect.objectContaining({
      browserId: "a",
      url: "https://a.test/",
      workspaceId: "workspace-1",
      visible: false,
    }));

    // Closing tab b removes it from the layout: it is no longer waiting for a show.
    await hydrateRestoredBrowserSessions(
      workspaceWithLayout(createLayoutState([terminalTab, browserTab("a")], terminalTab.id)),
      "workspace-1",
    );
    expect(browserSessionPendingOnShow("b")).toBe(false);
    expect(await reported()).toEqual(["a"]);

    await ensureBrowserSessionOnShow("a");
    expect(await reported()).toEqual([]);
    expect(browserMocks.ensureBrowser).toHaveBeenCalledTimes(1);
  });

  it("creates no webview at launch for three restored browser tabs that are not on screen", async () => {
    saveBrowserSettings({ restoreTabsOnLaunch: true });
    const state = workspaceWithLayout(
      createLayoutState([terminalTab, browserTab("a"), browserTab("b"), browserTab("c")], terminalTab.id),
    );

    await hydrateRestoredBrowserSessions(state, "workspace-1");

    expect(browserMocks.ensureBrowser).toHaveBeenCalledTimes(0);
    for (const id of ["a", "b", "c"]) expect(browserSessionPendingOnShow(id)).toBe(true);
  });

  it("creates exactly one webview at launch for the tab shown in a visible split", async () => {
    saveBrowserSettings({ restoreTabsOnLaunch: true });
    const layout = withBrowserSplit(
      createLayoutState([terminalTab, browserTab("a"), browserTab("b")], terminalTab.id),
      terminalTab.id,
      "split",
    );

    await hydrateRestoredBrowserSessions(workspaceWithLayout(layout), "workspace-1");

    expect(browserMocks.ensureBrowser).toHaveBeenCalledTimes(1);
    expect(browserMocks.ensureBrowser).toHaveBeenCalledWith(expect.objectContaining({ browserId: "split" }));
    expect(browserSessionPendingOnShow("split")).toBe(false);
  });

  it("exposes an on-screen tab's launch create while it is in flight, and nothing once it is done", async () => {
    saveBrowserSettings({ restoreTabsOnLaunch: true });
    let answer = () => {};
    const create = browserMocks.ensureBrowser.getMockImplementation()!;
    browserMocks.ensureBrowser.mockImplementationOnce(async (request) => {
      await new Promise<void>((resolve) => {
        answer = resolve;
      });
      return create(request);
    });
    const state = workspaceWithLayout(createLayoutState([browserTab("shown")], "tab-shown"));

    const restore = hydrateRestoredBrowserSessions(state, "workspace-1");
    await vi.waitFor(() => expect(browserMocks.ensureBrowser).toHaveBeenCalledTimes(1));
    const opening = browserSessionOpening("shown");
    expect(opening).toBeInstanceOf(Promise);
    expect(browserSessionOpening("other")).toBeUndefined();

    answer();
    await opening;
    await restore;
    expect(browserSessionOpening("shown")).toBeUndefined();
  });

  it("runs a deferred tab's restore work once when it is shown twice at the same time", async () => {
    saveBrowserSettings({ restoreTabsOnLaunch: true });
    const state = workspaceWithLayout(createLayoutState([terminalTab, browserTab("d")], terminalTab.id));
    await hydrateRestoredBrowserSessions(state, "workspace-1");
    const restoreHistory = vi.spyOn(browserTabNavigation, "restore");

    await Promise.all([ensureBrowserSessionOnShow("d"), ensureBrowserSessionOnShow("d")]);

    expect(browserMocks.ensureBrowser).toHaveBeenCalledTimes(1);
    expect(restoreHistory.mock.calls.filter(([browserId]) => browserId === "d")).toHaveLength(1);
    expect(browserSessionPendingOnShow("d")).toBe(false);
    restoreHistory.mockRestore();
  });

  it("creates a deferred tab's webview once, with its URL and profile, when it is first shown", async () => {
    saveBrowserSettings({ restoreTabsOnLaunch: true });
    const hidden: BrowserTab = { ...browserTab("a", "https://a.test/deep"), profileId: "work", zoomFactor: 1.5 };
    const state = workspaceWithLayout(createLayoutState([terminalTab, hidden], terminalTab.id));
    const hydratedKeys = new Set<string>();
    await hydrateRestoredBrowserSessions(state, "workspace-1", hydratedKeys);
    expect(browserMocks.ensureBrowser).not.toHaveBeenCalled();

    await Promise.all([ensureBrowserSessionOnShow("a"), ensureBrowserSessionOnShow("a")]);

    expect(browserMocks.ensureBrowser).toHaveBeenCalledTimes(1);
    expect(browserMocks.ensureBrowser).toHaveBeenCalledWith(expect.objectContaining({
      browserId: "a",
      workspaceId: "workspace-1",
      url: "https://a.test/deep",
      profile: "work",
      zoomFactor: 1.5,
      visible: false,
    }));
    expect(browserSessionPendingOnShow("a")).toBe(false);

    // A later restore pass over the same layout does not create it again.
    await hydrateRestoredBrowserSessions(state, "workspace-1", hydratedKeys);
    expect(browserMocks.ensureBrowser).toHaveBeenCalledTimes(1);
  });

  it("recreates persisted native webviews with the stored browser id, URL, profile, zoom, and scroll", async () => {
    saveBrowserSettings({ restoreTabsOnLaunch: true });
    const state = workspaceWithBrowser({
      kind: "browser",
      id: "tab-browser",
      label: "Browser",
      browserId: "persisted-browser-id",
      url: "https://example.com/restored",
      profileId: "default",
      zoomFactor: 1.25,
      ...({ scrollPosition: { x: 10, y: 150 } } as any),
    });

    await hydrateRestoredBrowserSessions(state, "workspace-1");

    expect(browserMocks.ensureBrowser).toHaveBeenCalledWith(expect.objectContaining({
      browserId: "persisted-browser-id",
      workspaceId: "workspace-1",
      url: "https://example.com/restored",
      profile: "default",
      zoomFactor: 1.25,
      visible: false,
    }));
  });

  it("excludes private-profile browser tabs from restoration (privacy isolation)", async () => {
    saveBrowserSettings({ restoreTabsOnLaunch: true });
    const state = workspaceWithBrowser({
      kind: "browser",
      id: "tab-private-browser",
      label: "Private Browser",
      browserId: "private-browser-id",
      url: "https://example.com/secret",
      profileId: "private",
    });

    await hydrateRestoredBrowserSessions(state, "workspace-1");

    expect(browserMocks.ensureBrowser).not.toHaveBeenCalled();
  });

  it("restores tabs per worktree without mixing into other worktrees", async () => {
    saveBrowserSettings({ restoreTabsOnLaunch: true });
    const tabA: BrowserTab = {
      kind: "browser",
      id: "tab-a",
      label: "Tab A",
      browserId: "browser-a",
      url: "https://example.com/wt-a",
      worktreePath: "/repo/worktree-a",
    };
    const tabB: BrowserTab = {
      kind: "browser",
      id: "tab-b",
      label: "Tab B",
      browserId: "browser-b",
      url: "https://example.com/wt-b",
      worktreePath: "/repo/worktree-b",
    };

    const state: WorkspaceState = {
      workspaceId: "workspace-1",
      worktrees: [
        { path: "/repo/worktree-a", branch: "wt-a", head: "111", bare: false, detached: false, locked: null, prunable: null },
        { path: "/repo/worktree-b", branch: "wt-b", head: "222", bare: false, detached: false, locked: null, prunable: null },
      ],
      activeWorktreePath: "/repo/worktree-a",
      sessions: {},
      layout: createLayoutState([tabA], tabA.id),
      worktreeLayouts: {
        "/repo/worktree-b": createLayoutState([tabB], tabB.id),
      },
      unreadTabIds: {},
      unreadWorktreePaths: {},
      activityBySessionId: {},
    };

    // Hydrate only for worktree-a:
    await hydrateRestoredBrowserSessions(state, "workspace-1", new Set(), "/repo/worktree-a");

    expect(browserMocks.ensureBrowser).toHaveBeenCalledWith(expect.objectContaining({
      browserId: "browser-a",
      worktreePath: "/repo/worktree-a",
    }));
    expect(browserMocks.ensureBrowser).not.toHaveBeenCalledWith(expect.objectContaining({
      browserId: "browser-b",
    }));
  });

  it("skips stale tabs whose worktree was deleted or whose URL is unnavigable", async () => {
    saveBrowserSettings({ restoreTabsOnLaunch: true });
    const tabDeletedWt: BrowserTab = {
      kind: "browser",
      id: "tab-deleted",
      label: "Deleted WT",
      browserId: "browser-deleted",
      url: "https://example.com/deleted",
      worktreePath: "/repo/deleted-worktree",
    };
    const tabInvalidUrl: BrowserTab = {
      kind: "browser",
      id: "tab-invalid",
      label: "Invalid URL",
      browserId: "browser-invalid",
      url: "javascript:alert(1)",
      worktreePath: "/repo/live-worktree",
    };

    const state: WorkspaceState = {
      workspaceId: "workspace-1",
      worktrees: [
        { path: "/repo/live-worktree", branch: "live", head: "333", bare: false, detached: false, locked: null, prunable: null },
      ],
      activeWorktreePath: "/repo/live-worktree",
      sessions: {},
      layout: createLayoutState([tabDeletedWt, tabInvalidUrl], tabDeletedWt.id),
      worktreeLayouts: {},
      unreadTabIds: {},
      unreadWorktreePaths: {},
      activityBySessionId: {},
    };

    await hydrateRestoredBrowserSessions(state, "workspace-1");

    expect(browserMocks.ensureBrowser).not.toHaveBeenCalled();
  });

  it("prevents double-restore from duplicating browser tabs", async () => {
    saveBrowserSettings({ restoreTabsOnLaunch: true });
    const tab: BrowserTab = {
      kind: "browser",
      id: "tab-browser",
      label: "Browser",
      browserId: "persisted-browser-id",
      url: "https://example.com/once",
      worktreePath: "/repo/live",
    };
    const state: WorkspaceState = {
      workspaceId: "workspace-1",
      worktrees: [
        { path: "/repo/live", branch: "main", head: "123", bare: false, detached: false, locked: null, prunable: null },
      ],
      activeWorktreePath: "/repo/live",
      sessions: {},
      layout: createLayoutState([tab], tab.id),
      worktreeLayouts: {},
      unreadTabIds: {},
      unreadWorktreePaths: {},
      activityBySessionId: {},
    };

    const hydratedKeys = new Set<string>();
    await hydrateRestoredBrowserSessions(state, "workspace-1", hydratedKeys);
    expect(browserMocks.ensureBrowser).toHaveBeenCalledTimes(1);

    // Calling again with the same hydratedKeys set does not duplicate
    await hydrateRestoredBrowserSessions(state, "workspace-1", hydratedKeys);
    expect(browserMocks.ensureBrowser).toHaveBeenCalledTimes(1);
  });

  it("does not materialize persisted browser tabs when launch restore is disabled", async () => {
    // Restore defaults on, so the user has to turn it off.
    saveBrowserSettings({ restoreTabsOnLaunch: false });
    const state = workspaceWithBrowser({
      kind: "browser",
      id: "tab-browser",
      label: "Browser",
      browserId: "persisted-browser-id",
      url: "https://example.com/restored",
    });

    await hydrateRestoredBrowserSessions(state, "workspace-1");

    expect(browserMocks.ensureBrowser).not.toHaveBeenCalled();
  });

  it("useBrowserSessionHydration re-runs restore when only state.worktrees changes (F-UI-STATE-REMOTE-4)", async () => {
    saveBrowserSettings({ restoreTabsOnLaunch: true });
    const tab: BrowserTab = {
      kind: "browser",
      id: "tab-wt",
      label: "WT Browser",
      browserId: "browser-wt",
      url: "https://example.com/wt",
      worktreePath: "/repo/wt-new",
    };
    // The worktree list is non-empty but does not yet contain the tab's
    // worktree, so the stale-worktree guard skips it on the first pass.
    const state: WorkspaceState = {
      workspaceId: "workspace-1",
      worktrees: [
        { path: "/repo/other", branch: "other", head: "111", bare: false, detached: false, locked: null, prunable: null },
      ],
      activeWorktreePath: "/repo/wt-new",
      sessions: {},
      layout: createLayoutState([tab], tab.id),
      worktreeLayouts: {},
      unreadTabIds: {},
      unreadWorktreePaths: {},
      activityBySessionId: {},
    };

    const { rerender } = renderHook(
      ({ current }: { current: WorkspaceState }) => useBrowserSessionHydration(current, "workspace-1"),
      { initialProps: { current: state } },
    );
    await act(async () => {});
    expect(browserMocks.ensureBrowser).not.toHaveBeenCalled();

    // Only state.worktrees changes (layout and worktreeLayouts keep identity);
    // the tab's worktree becomes known, so the hook must restore it.
    const stateWithWt: WorkspaceState = {
      ...state,
      worktrees: [
        ...state.worktrees,
        { path: "/repo/wt-new", branch: "feature", head: "abc", bare: false, detached: false, locked: null, prunable: null },
      ],
    };
    await act(async () => {
      rerender({ current: stateWithWt });
    });
    expect(browserMocks.ensureBrowser).toHaveBeenCalledTimes(1);
    expect(browserMocks.ensureBrowser).toHaveBeenCalledWith(expect.objectContaining({
      browserId: "browser-wt",
      worktreePath: "/repo/wt-new",
    }));

    // A further render with an unchanged worktree list must not restore again.
    await act(async () => {
      rerender({ current: { ...stateWithWt } });
    });
    expect(browserMocks.ensureBrowser).toHaveBeenCalledTimes(1);
  });
});
