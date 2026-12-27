import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const tauriMocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  listen: vi.fn(async () => () => undefined),
  ensureBrowser: vi.fn(),
  createBrowser: vi.fn(),
  closeBrowser: vi.fn(async () => undefined),
  listBrowsers: vi.fn(async () => []),
  setBrowserZoom: vi.fn(async (_browserId: string, zoom: number) => zoom),
  setSuspendedBrowsers: vi.fn(async () => undefined),
  onBrowserStateChanged: vi.fn(async () => () => undefined),
  onBrowserSessionResumed: vi.fn(async () => () => undefined),
}));

const toastMocks = vi.hoisted(() => ({
  info: vi.fn(),
  error: vi.fn(),
  success: vi.fn(),
  message: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: tauriMocks.invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: tauriMocks.listen }));
vi.mock("sonner", () => ({ toast: toastMocks, Toaster: () => null }));
vi.mock("../lib/browserTauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/browserTauri")>();
  return {
    ...actual,
    ensureBrowser: tauriMocks.ensureBrowser,
    createBrowser: tauriMocks.createBrowser,
    closeBrowser: tauriMocks.closeBrowser,
    listBrowsers: tauriMocks.listBrowsers,
    setBrowserZoom: tauriMocks.setBrowserZoom,
    setSuspendedBrowsers: tauriMocks.setSuspendedBrowsers,
    onBrowserStateChanged: tauriMocks.onBrowserStateChanged,
    onBrowserSessionResumed: tauriMocks.onBrowserSessionResumed,
  };
});

import {
  clearAllBrowserHistory,
} from "../lib/browserLibrary";
import {
  clearLocalProfileData,
  PAGE_STATE_WRITE_INTERVAL_MS,
  PageStateThrottle,
} from "../lib/syncedTabBehavior";
import {
  startBrowserRegistryBridge,
  type BrowserRegistryApplyResult,
  type BrowserRegistryOp,
  type BrowserRegistrySnapshot,
  type BrowserRegistryTransport,
  type ProjectedTab,
  type RawSharedTabRecord,
} from "../lib/browserRegistry";
import {
  BROWSER_SCROLL_RESTORED_EVENT,
  ensureBrowserSessionOnShow,
  hydrateGlobalBrowserStore,
  resetGlobalBrowserHydration,
} from "./browserSessionHydration";
import {
  createBrowserStore,
  DEFAULT_PROFILE_ID,
  DEFAULT_SPACE_ID,
  type BrowserArchiveEntry,
  type BrowserStore,
} from "./browserStore";

function memoryStorage(): Storage {
  const entries = new Map<string, string>();
  return {
    get length() {
      return entries.size;
    },
    clear: () => entries.clear(),
    getItem: (key: string) => entries.get(key) ?? null,
    key: (index: number) => [...entries.keys()][index] ?? null,
    removeItem: (key: string) => void entries.delete(key),
    setItem: (key: string, value: string) => void entries.set(key, String(value)),
  };
}

function makeProjectedTab(overrides: Partial<ProjectedTab> & { tabId: string; url: string }): ProjectedTab {
  return {
    spaceId: DEFAULT_SPACE_ID,
    profileId: DEFAULT_PROFILE_ID,
    section: "today",
    rank: "V",
    title: overrides.tabId,
    originMachineId: "dev-desktop",
    createdAt: 1_000,
    placementStamp: { wallMs: 1_000, counter: 0, deviceId: "dev-desktop" },
    contentStamp: { wallMs: 1_000, counter: 0, deviceId: "dev-desktop" },
    ...overrides,
  };
}

function makeSnapshot(overrides: Partial<BrowserRegistrySnapshot> = {}): BrowserRegistrySnapshot {
  return {
    revision: 1,
    unchanged: false,
    projected: {
      profiles: [
        { profileId: DEFAULT_PROFILE_ID, name: "Default", rank: "", createdAt: 100 },
        { profileId: "prof-work", name: "Work", rank: "V", createdAt: 100 },
      ],
      spaces: [
        {
          spaceId: DEFAULT_SPACE_ID,
          name: "Personal",
          color: "#6C8CFF",
          profileId: DEFAULT_PROFILE_ID,
          rank: "V",
          createdAt: 100,
        },
      ],
      folders: [],
      tabs: [],
    },
    rawState: { profiles: {}, spaces: {}, folders: {}, tabs: {} },
    instances: [],
    agentTabs: [],
    profileDirs: { [DEFAULT_PROFILE_ID]: "default", "prof-work": "work" },
    appSeen: "aware",
    ...overrides,
  };
}

describe("browserStore synced tab handoff lifecycle", () => {
  beforeEach(() => {
    resetGlobalBrowserHydration();
    tauriMocks.invoke.mockReset().mockResolvedValue(undefined);
    tauriMocks.listen.mockReset().mockResolvedValue(() => undefined);
    tauriMocks.ensureBrowser.mockReset().mockImplementation(
      async (req: { browserId: string; url: string; profile?: string; zoomFactor?: number }) => ({
        browserId: req.browserId,
        webviewLabel: `wv-${req.browserId}`,
        workspaceId: null,
        worktreePath: null,
        profileId: req.profile ?? DEFAULT_PROFILE_ID,
        generation: 1,
        url: req.url,
        title: "Loaded",
        loading: false,
        canGoBack: false,
        canGoForward: false,
        zoomFactor: req.zoomFactor ?? 1.0,
        loadError: null,
        visible: false,
        engine: "chromium" as const,
      }),
    );
    tauriMocks.createBrowser.mockReset();
    tauriMocks.closeBrowser.mockReset().mockResolvedValue(undefined);
    tauriMocks.listBrowsers.mockReset().mockResolvedValue([]);
    tauriMocks.setBrowserZoom.mockReset().mockImplementation(async (_id: string, zoom: number) => zoom);
    tauriMocks.setSuspendedBrowsers.mockReset().mockResolvedValue(undefined);
    toastMocks.info.mockReset();
    toastMocks.error.mockReset();
    toastMocks.success.mockReset();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("receiving_200_synced_tabs_creates_zero_sessions", async () => {
    const store = createBrowserStore({ storage: memoryStorage(), now: () => 5_000 });
    const apply = vi.fn<
      (ops: BrowserRegistryOp[], baseRevision?: number) => Promise<BrowserRegistryApplyResult>
    >();
    store.attachRegistry({
      apply,
      localDeviceId: "dev-laptop",
      getDeviceNames: () => ({ "dev-laptop": "MacBook", "dev-desktop": "Mac Studio" }),
    });

    const tabs200: ProjectedTab[] = Array.from({ length: 200 }, (_, index) =>
      makeProjectedTab({
        tabId: `synced-tab-${String(index).padStart(3, "0")}`,
        url: `https://site-${index}.example.com/page`,
        title: `Synced Tab ${index}`,
        profileId: index % 2 === 0 ? "prof-work" : DEFAULT_PROFILE_ID,
        originMachineId: "dev-desktop",
      }),
    );

    store.hydrateFromRegistrySnapshot(
      makeSnapshot({
        revision: 10,
        projected: {
          ...makeSnapshot().projected!,
          tabs: tabs200,
        },
        instances: [],
      }),
    );

    // Run global hydration too to guarantee launch/sync hydration spawns zero sessions.
    await hydrateGlobalBrowserStore(store);

    expect(Object.keys(store.getState().tabs)).toHaveLength(200);
    for (const tab of Object.values(store.getState().tabs)) {
      expect(tab.state).toBe("asleep");
      expect(tab.suspended).toBe(true);
      expect(tab.liveBrowserId).toBeUndefined();
    }
    expect(tauriMocks.ensureBrowser).toHaveBeenCalledTimes(0);
    expect(tauriMocks.createBrowser).toHaveBeenCalledTimes(0);
    expect(tauriMocks.invoke).toHaveBeenCalledTimes(0);
  });

  it("selecting_asleep_tab_loads_in_same_profile_and_restores_page_state_only_when_url_matches", async () => {
    const appliedOps: BrowserRegistryOp[][] = [];
    let currentRev = 2;
    const store = createBrowserStore({ storage: memoryStorage(), now: () => 20_000 });
    store.attachRegistry({
      apply: vi.fn(async (ops: BrowserRegistryOp[]) => {
        appliedOps.push(ops);
        currentRev += 1;
        return {
          revision: currentRev,
          rebased: false,
          appliedCount: ops.length,
          snapshot: makeSnapshot({ revision: currentRev, unchanged: true }),
        };
      }),
      localDeviceId: "dev-laptop",
    });

    store.hydrateFromRegistrySnapshot(
      makeSnapshot({
        revision: 2,
        projected: {
          ...makeSnapshot().projected!,
          tabs: [
            makeProjectedTab({
              tabId: "tab-match",
              url: "https://docs.example.com/v2",
              profileId: "prof-work",
              pageState: {
                scrollX: 12,
                scrollY: 840,
                zoom: 1.5,
                forUrl: "https://docs.example.com/v2",
              },
            }),
            makeProjectedTab({
              tabId: "tab-mismatch",
              url: "https://docs.example.com/v3",
              profileId: "prof-work",
              pageState: {
                scrollX: 12,
                scrollY: 840,
                zoom: 1.5,
                forUrl: "https://docs.example.com/old",
              },
            }),
          ],
        },
      }),
    );

    const scrollEvents: Array<{ browserId: string; url: string; scrollX: number; scrollY: number }> = [];
    const onScrollRestored = (event: Event) => {
      scrollEvents.push((event as CustomEvent).detail);
    };
    window.addEventListener(BROWSER_SCROLL_RESTORED_EVENT, onScrollRestored);

    try {
      // 1. Selecting `tab-match` loads in `prof-work` with matching pageState zoom + scroll.
      await ensureBrowserSessionOnShow("tab-match", store);
      expect(tauriMocks.ensureBrowser).toHaveBeenCalledTimes(1);
      expect(tauriMocks.ensureBrowser).toHaveBeenLastCalledWith(
        expect.objectContaining({
          browserId: "tab-match",
          url: "https://docs.example.com/v2",
          profile: "prof-work",
          zoomFactor: 1.5,
        }),
      );
      expect(scrollEvents).toHaveLength(1);
      expect(scrollEvents[0]).toMatchObject({
        browserId: "tab-match",
        url: "https://docs.example.com/v2",
        scrollX: 12,
        scrollY: 840,
      });

      // 2. Selecting `tab-mismatch` loads in `prof-work` WITHOUT applying mismatched pageState!
      await ensureBrowserSessionOnShow("tab-mismatch", store);
      expect(tauriMocks.ensureBrowser).toHaveBeenCalledTimes(2);
      const mismatchCall = tauriMocks.ensureBrowser.mock.calls[1][0] as Record<string, unknown>;
      expect(mismatchCall.profile).toBe("prof-work");
      expect(mismatchCall.zoomFactor).toBeUndefined();
      expect(scrollEvents).toHaveLength(1);
    } finally {
      window.removeEventListener(BROWSER_SCROLL_RESTORED_EVENT, onScrollRestored);
    }

    // 3. Throttled pageState updates emit `updateTabPageState` at most once every 5 s.
    let clock = 50_000;
    const throttle = new PageStateThrottle({
      now: () => clock,
      onEmit: (op) => {
        store.updateTabPageState(op.tabId, op.pageState ?? null);
      },
    });
    appliedOps.length = 0;
    throttle.record("tab-match", { scrollX: 0, scrollY: 100, zoom: 1.5, forUrl: "https://docs.example.com/v2" });
    clock += 1_000;
    throttle.record("tab-match", { scrollX: 0, scrollY: 250, zoom: 1.5, forUrl: "https://docs.example.com/v2" });
    await store.flushRegistryOps();
    const pageStateWritesBeforeWindow = appliedOps.flat().filter((op) => op.op === "updateTabPageState");
    expect(pageStateWritesBeforeWindow).toHaveLength(1);

    clock += PAGE_STATE_WRITE_INTERVAL_MS;
    throttle.flushDue();
    await store.flushRegistryOps();
    const pageStateWritesAfterWindow = appliedOps.flat().filter((op) => op.op === "updateTabPageState");
    expect(pageStateWritesAfterWindow).toHaveLength(2);
    expect(pageStateWritesAfterWindow[1]).toEqual({
      op: "updateTabPageState",
      tabId: "tab-match",
      pageState: { scrollX: 0, scrollY: 250, zoom: 1.5, forUrl: "https://docs.example.com/v2" },
    });
    throttle.dispose();
  });

  it("remote_navigation_never_navigates_live_page_and_shows_newer_address_banner_with_go", () => {
    const store = createBrowserStore({ storage: memoryStorage(), now: () => 30_000 });
    store.attachRegistry({
      apply: vi.fn(),
      localDeviceId: "dev-laptop",
      getDeviceNames: () => ({ "dev-laptop": "MacBook", "dev-desktop": "Mac Studio" }),
    });

    // Hydrate one LIVE tab and one ASLEEP tab.
    store.hydrateFromRegistrySnapshot(
      makeSnapshot({
        revision: 1,
        projected: {
          ...makeSnapshot().projected!,
          tabs: [
            makeProjectedTab({
              tabId: "tab-live",
              url: "https://docs.example.com/page-1",
              title: "Page 1",
            }),
            makeProjectedTab({
              tabId: "tab-asleep",
              url: "https://blog.example.com/post-1",
              title: "Post 1",
            }),
          ],
        },
        instances: [
          {
            tabId: "tab-live",
            browserId: "local-wv-1",
            owner: "desktop",
            state: "live",
            updatedAt: 1_000,
          },
        ],
      }),
    );

    // Mac Studio navigates both tabs to newer URLs.
    store.hydrateFromRegistrySnapshot(
      makeSnapshot({
        revision: 2,
        projected: {
          ...makeSnapshot().projected!,
          tabs: [
            makeProjectedTab({
              tabId: "tab-live",
              url: "https://docs.example.com/page-2",
              title: "Page 2",
              contentStamp: { wallMs: 31_000, counter: 1, deviceId: "dev-desktop" },
            }),
            makeProjectedTab({
              tabId: "tab-asleep",
              url: "https://blog.example.com/post-2",
              title: "Post 2",
              contentStamp: { wallMs: 31_000, counter: 2, deviceId: "dev-desktop" },
            }),
          ],
        },
        instances: [
          {
            tabId: "tab-live",
            browserId: "local-wv-1",
            owner: "desktop",
            state: "live",
            updatedAt: 1_000,
          },
        ],
      }),
    );

    // Sleeping tab updates silently while staying asleep.
    expect(store.getState().tabs["tab-asleep"].url).toBe("https://blog.example.com/post-2");
    expect(store.getState().tabs["tab-asleep"].state).toBe("asleep");
    expect(store.getState().tabs["tab-asleep"].pendingRemoteNavigation).toBeUndefined();

    // Live tab keeps its current URL and shows non-blocking "Newer address from Mac Studio" banner!
    const liveTab = store.getState().tabs["tab-live"];
    expect(liveTab.url).toBe("https://docs.example.com/page-1");
    expect(liveTab.pendingRemoteNavigation).toMatchObject({
      url: "https://docs.example.com/page-2",
      machineName: "Mac Studio",
      label: "Newer address from Mac Studio",
    });

    // Dismissing hides the banner until a newer URL arrives.
    store.dismissRemoteNavigation("tab-live");
    expect(store.getState().tabs["tab-live"].pendingRemoteNavigation).toBeUndefined();
    expect(store.getState().tabs["tab-live"].url).toBe("https://docs.example.com/page-1");

    // Re-hydrating same URL keeps it dismissed; a newer URL surfaces the banner again.
    store.hydrateFromRegistrySnapshot(
      makeSnapshot({
        revision: 3,
        projected: {
          ...makeSnapshot().projected!,
          tabs: [
            makeProjectedTab({
              tabId: "tab-live",
              url: "https://docs.example.com/page-2",
              title: "Page 2",
              contentStamp: { wallMs: 31_000, counter: 1, deviceId: "dev-desktop" },
            }),
          ],
        },
        instances: [
          { tabId: "tab-live", browserId: "local-wv-1", owner: "desktop", state: "live", updatedAt: 1_000 },
        ],
      }),
    );
    expect(store.getState().tabs["tab-live"].pendingRemoteNavigation).toBeUndefined();

    store.hydrateFromRegistrySnapshot(
      makeSnapshot({
        revision: 4,
        projected: {
          ...makeSnapshot().projected!,
          tabs: [
            makeProjectedTab({
              tabId: "tab-live",
              url: "https://docs.example.com/page-3",
              title: "Page 3",
              contentStamp: { wallMs: 32_000, counter: 1, deviceId: "dev-desktop" },
            }),
          ],
        },
        instances: [
          { tabId: "tab-live", browserId: "local-wv-1", owner: "desktop", state: "live", updatedAt: 1_000 },
        ],
      }),
    );
    expect(store.getState().tabs["tab-live"].pendingRemoteNavigation?.url).toBe("https://docs.example.com/page-3");

    // Clicking Go applies the new URL cleanly.
    const accepted = store.acceptRemoteNavigation("tab-live");
    expect(accepted.ok).toBe(true);
    if (accepted.ok) {
      expect(accepted.value.url).toBe("https://docs.example.com/page-3");
    }
    expect(store.getState().tabs["tab-live"].url).toBe("https://docs.example.com/page-3");
    expect(store.getState().tabs["tab-live"].pendingRemoteNavigation).toBeUndefined();
  });

  it("remote_close_removes_sleeping_or_hidden_with_undo_toast_creating_new_tab_id", async () => {
    const appliedOps: BrowserRegistryOp[][] = [];
    let rev = 1;
    const remoteClosedCallbacks: Array<{ entry: BrowserArchiveEntry; liveBrowserId?: string }> = [];
    const storage = memoryStorage();
    const store = createBrowserStore({ storage, now: () => 40_000 });

    const initialTabSleeping = makeProjectedTab({
      tabId: "tab-sleeping-1",
      url: "https://sleeping.example.com/",
      title: "Sleeping",
      profileId: "prof-work",
      section: "pinned",
      rank: "V",
    });
    const initialTabHidden = makeProjectedTab({
      tabId: "tab-hidden-live",
      url: "https://hidden.example.com/",
      title: "Hidden Live",
      profileId: "prof-work",
      section: "today",
      rank: "W",
    });

    let changedListener: ((ev: { revision: number }) => void) | null = null;
    let currentSnapshot = makeSnapshot({
      revision: 1,
      projected: {
        ...makeSnapshot().projected!,
        tabs: [initialTabSleeping, initialTabHidden],
      },
      instances: [
        {
          tabId: "tab-hidden-live",
          browserId: "hidden-wv-7",
          owner: "desktop",
          state: "live",
          updatedAt: 2_000,
        },
      ],
    });

    const transport: BrowserRegistryTransport = {
      get: vi.fn(async () => currentSnapshot),
      apply: vi.fn(async (ops: BrowserRegistryOp[]) => {
        appliedOps.push(ops);
        rev += 1;
        return {
          revision: rev,
          rebased: false,
          appliedCount: ops.length,
          snapshot: makeSnapshot({ revision: rev, unchanged: true }),
        };
      }),
      subscribe: vi.fn(async (listener) => {
        changedListener = listener;
        return () => {
          changedListener = null;
        };
      }),
      fetchDeviceNames: vi.fn(async () => ({
        localDeviceId: "dev-laptop",
        deviceNames: { "dev-laptop": "MacBook", "dev-desktop": "Mac Studio" },
      })),
    };

    const closedLocalSessions: string[] = [];
    const stop = startBrowserRegistryBridge(store, {
      transport,
      storage,
      deviceSeed: "dev-laptop",
      onCloseLocalSession: (liveId) => closedLocalSessions.push(liveId),
      onRemoteTabClosed: undefined,
    });
    await vi.waitFor(() => expect(store.getState().tabs["tab-sleeping-1"]).toBeDefined());

    // Neither tab is active/visible, playing media, dirty, or agent-driven.
    const rawClosed = (ptab: ProjectedTab): RawSharedTabRecord => ({
      ...ptab,
      closedStamp: { wallMs: 41_000, counter: 1, deviceId: "dev-desktop" },
    });
    currentSnapshot = makeSnapshot({
      revision: 2,
      projected: { ...makeSnapshot().projected!, tabs: [] },
      rawState: {
        profiles: {},
        spaces: {},
        folders: {},
        tabs: {
          "tab-sleeping-1": rawClosed(initialTabSleeping),
          "tab-hidden-live": rawClosed(initialTabHidden),
        },
      },
      instances: [],
    });

    (changedListener as ((ev: { revision: number }) => void) | null)?.({ revision: 2 });
    await vi.waitFor(() => expect(store.getState().tabs["tab-sleeping-1"]).toBeUndefined());
    expect(store.getState().tabs["tab-hidden-live"]).toBeUndefined();
    expect(closedLocalSessions).toEqual(["hidden-wv-7"]);
    expect(store.getState().archive.map((e) => e.tab.browserId).sort()).toEqual([
      "tab-hidden-live",
      "tab-sleeping-1",
    ]);

    // Undo toast was shown for remote close; clicking Undo creates a BRAND-NEW tabId
    // preserving URL, space, profile, section, and rank!
    expect(toastMocks.info).toHaveBeenCalledWith(
      "Closed on Mac Studio",
      expect.objectContaining({
        action: expect.objectContaining({ label: "Undo" }),
      }),
    );
    const undoAction = toastMocks.info.mock.calls[0][1].action as { label: string; onClick: () => void };
    undoAction.onClick();
    await store.flushRegistryOps();

    const openOps = appliedOps.flat().filter(
      (op): op is Extract<BrowserRegistryOp, { op: "openTab" }> => op.op === "openTab",
    );
    expect(openOps).toHaveLength(1);
    expect(openOps[0].tabId).toBeDefined();
    expect(openOps[0].tabId).not.toBe("tab-sleeping-1");
    expect(openOps[0].tabId).not.toBe("tab-hidden-live");
    expect(openOps[0]).toMatchObject({
      url: "https://sleeping.example.com/",
      spaceId: DEFAULT_SPACE_ID,
      profileId: "prof-work",
      section: "pinned",
      rank: "V",
    });
    expect(remoteClosedCallbacks).toHaveLength(0);
    stop();
  });

  it("remote_close_keeps_visible_media_unsaved_input_or_agent_driven_tab_marked_closed_on_machine_until_left", async () => {
    const appliedOps: BrowserRegistryOp[][] = [];
    let rev = 10;
    const reapedEvents: Array<{ entry: BrowserArchiveEntry; liveBrowserId?: string }> = [];
    const store: BrowserStore = createBrowserStore({ storage: memoryStorage(), now: () => 60_000 });
    store.attachRegistry({
      apply: vi.fn(async (ops: BrowserRegistryOp[]) => {
        appliedOps.push(ops);
        rev += 1;
        return {
          revision: rev,
          rebased: false,
          appliedCount: ops.length,
          snapshot: makeSnapshot({ revision: rev, unchanged: true }),
        };
      }),
      localDeviceId: "dev-laptop",
      getDeviceNames: () => ({ "dev-laptop": "MacBook", "dev-desktop": "Mac Studio" }),
      onRemoteTabClosed: (entry, liveBrowserId) => reapedEvents.push({ entry, liveBrowserId }),
    });

    const visibleTab = makeProjectedTab({ tabId: "tab-visible", url: "https://visible.example/" });
    const mediaTab = makeProjectedTab({ tabId: "tab-media", url: "https://music.example/" });
    const formTab = makeProjectedTab({ tabId: "tab-form", url: "https://form.example/checkout" });
    const agentTab = makeProjectedTab({ tabId: "tab-agent", url: "https://agent.example/task" });
    const otherTab = makeProjectedTab({ tabId: "tab-other", url: "https://other.example/" });

    store.hydrateFromRegistrySnapshot(
      makeSnapshot({
        revision: 1,
        projected: {
          ...makeSnapshot().projected!,
          tabs: [visibleTab, mediaTab, formTab, agentTab, otherTab],
        },
        instances: [
          { tabId: "tab-visible", browserId: "wv-vis", owner: "desktop", state: "live", updatedAt: 1 },
          { tabId: "tab-media", browserId: "wv-med", owner: "desktop", state: "live", updatedAt: 1 },
          { tabId: "tab-form", browserId: "wv-frm", owner: "desktop", state: "live", updatedAt: 1 },
          { tabId: "tab-agent", browserId: "wv-agt", owner: "desktop", state: "live", updatedAt: 1 },
          { tabId: "tab-other", browserId: "wv-oth", owner: "desktop", state: "live", updatedAt: 1 },
        ],
      }),
    );

    // Arm the four distinct protection conditions:
    store.touch("tab-visible"); // 1. Visible active tab
    store.setTabRuntimeFlags("tab-media", { playingMedia: true }); // 2. Playing media in background
    store.setTabRuntimeFlags("tab-form", { hasUnsavedInput: true }); // 3. User typing in a form in background
    store.setState((prev) => ({
      ...prev,
      tabs: { ...prev.tabs, "tab-agent": { ...prev.tabs["tab-agent"], agentControlled: true } },
    })); // 4. Agent-driven tab

    // Mac Studio closes all 4 protected tabs!
    const rawClosed = (ptab: ProjectedTab): RawSharedTabRecord => ({
      ...ptab,
      closedStamp: { wallMs: 61_000, counter: 1, deviceId: "dev-desktop" },
    });
    store.hydrateFromRegistrySnapshot(
      makeSnapshot({
        revision: 2,
        projected: {
          ...makeSnapshot().projected!,
          tabs: [otherTab],
        },
        rawState: {
          profiles: {},
          spaces: {},
          folders: {},
          tabs: {
            "tab-visible": rawClosed(visibleTab),
            "tab-media": rawClosed(mediaTab),
            "tab-form": rawClosed(formTab),
            "tab-agent": rawClosed(agentTab),
          },
        },
        instances: [
          { tabId: "tab-other", browserId: "wv-oth", owner: "desktop", state: "live", updatedAt: 1 },
        ],
      }),
    );

    // ALL FOUR stay open marked "Closed on Mac Studio", preserving unsaved form text/media/agent work!
    for (const id of ["tab-visible", "tab-media", "tab-form", "tab-agent"]) {
      expect(store.getState().tabs[id], `${id} must stay open`).toBeDefined();
      expect(store.getState().tabs[id].remotelyClosed).toMatchObject({ machineName: "Mac Studio" });
    }
    expect(store.getState().tabs["tab-form"].hasUnsavedInput).toBe(true);
    expect(reapedEvents).toHaveLength(0);

    // Switching away from `tab-visible` cleanly closes & archives it, while form/media/agent still stay!
    store.touch("tab-other");
    expect(store.getState().tabs["tab-visible"]).toBeUndefined();
    expect(store.getState().tabs["tab-media"]).toBeDefined();
    expect(store.getState().tabs["tab-form"]).toBeDefined();
    expect(store.getState().tabs["tab-agent"]).toBeDefined();
    expect(reapedEvents.map((e) => e.entry.tab.browserId)).toEqual(["tab-visible"]);

    // Stopping media playback closes & archives `tab-media`.
    store.setTabRuntimeFlags("tab-media", { playingMedia: false });
    expect(store.getState().tabs["tab-media"]).toBeUndefined();

    // User clicks "Keep open (Undo)" on `tab-form`: keeps the live webview and opens a NEW `tabId`!
    const keptForm = store.undoRemoteClose("tab-form");
    expect(keptForm.ok).toBe(true);
    if (keptForm.ok) {
      expect(keptForm.value.browserId).not.toBe("tab-form");
      expect(keptForm.value.url).toBe("https://form.example/checkout");
      expect(keptForm.value.remotelyClosed).toBeUndefined();
      expect(keptForm.value.liveBrowserId).toBe("wv-frm");
    }
    expect(store.getState().tabs["tab-form"]).toBeUndefined();

    // Clearing agent control and reaping finishes closing `tab-agent`.
    store.setState((prev) => ({
      ...prev,
      tabs: { ...prev.tabs, "tab-agent": { ...prev.tabs["tab-agent"], agentControlled: false } },
    }));
    const reaped = store.reapRemotelyClosedTabs();
    expect(reaped.map((e) => e.tab.browserId)).toEqual(["tab-agent"]);
    expect(store.getState().tabs["tab-agent"]).toBeUndefined();

    await store.flushRegistryOps();
    expect(appliedOps.flat().some((op) => op.op === "openTab" && op.url === "https://form.example/checkout")).toBe(true);
  });

  it("clearing_history_or_profile_data_stays_local_without_mutating_shared_registry", async () => {
    const applySpy = vi.fn();
    const store = createBrowserStore({ storage: memoryStorage(), now: () => 70_000 });
    store.attachRegistry({
      apply: applySpy,
      localDeviceId: "dev-laptop",
    });
    store.hydrateFromRegistrySnapshot(
      makeSnapshot({
        revision: 1,
        projected: {
          ...makeSnapshot().projected!,
          tabs: [
            makeProjectedTab({
              tabId: "tab-synced-work",
              url: "https://work.example/",
              profileId: "prof-work",
            }),
          ],
        },
      }),
    );

    // Clearing browsing history and clearing local profile data NEVER emit closeTab/deleteProfile ops.
    await clearAllBrowserHistory();
    await clearLocalProfileData("prof-work", {
      storage: memoryStorage(),
      profileTabIds: ["tab-synced-work"],
    });
    await store.flushRegistryOps();

    expect(applySpy).not.toHaveBeenCalled();
    expect(store.getState().tabs["tab-synced-work"]).toBeDefined();
    expect(store.getState().profiles?.["prof-work"]).toBeDefined();
  });
});
