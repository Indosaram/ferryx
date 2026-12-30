import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, renderHook } from "@testing-library/react";

import { saveBrowserSettings } from "../lib/browserSettings";
import type { BrowserAgentOverview } from "../lib/browserAgent";
import { BROWSER_STORE_STORAGE_KEY } from "../lib/storageKeys";
import type { BrowserState } from "../lib/types";
import {
  applyAgentOverviewToStore,
  applyBrowserStateChangedToStore,
  browserSessionPendingOnShow,
  ensureBrowserSessionOnShow,
  suspendBrowserSession,
  hydrateGlobalBrowserStore,
  resetGlobalBrowserHydration,
  useGlobalBrowserStoreSync,
} from "./browserSessionHydration";
import { createBrowserStore, type BrowserStore } from "./browserStore";

const tauriMocks = vi.hoisted(() => ({
  ensureBrowser: vi.fn(async (request: { browserId: string; url: string }): Promise<BrowserState> => ({
    browserId: request.browserId,
    webviewLabel: `browser-${request.browserId}`,
    workspaceId: null,
    worktreePath: null,
    profileId: "default",
    generation: 1,
    url: request.url,
    title: "",
    loading: false,
    canGoBack: false,
    canGoForward: false,
    zoomFactor: 1,
    loadError: null,
    visible: false,
    engine: "system",
  })),
  closeBrowser: vi.fn(async (_browserId: string): Promise<void> => undefined),
  listBrowsers: vi.fn(async (): Promise<Array<{ browserId: string; url: string; title: string | null }>> => []),
  stateChangedListener: null as null | ((payload: { browserId: string; url: string; title?: string | null }) => void),
  onBrowserStateChanged: vi.fn(async (listener: (payload: unknown) => void) => {
    tauriMocks.stateChangedListener = listener as typeof tauriMocks.stateChangedListener;
    return () => {
      tauriMocks.stateChangedListener = null;
    };
  }),
  reports: [] as string[][],
  reportListener: null as null | ((browserIds: string[]) => void),
  setSuspendedBrowsers: vi.fn(async (tabs: Array<{ browserId: string }>): Promise<void> => {
    const browserIds = tabs.map((tab) => tab.browserId);
    tauriMocks.reports.push(browserIds);
    tauriMocks.reportListener?.(browserIds);
  }),
  resumedListener: null as null | ((payload: { browserId: string }) => void),
  onBrowserSessionResumed: vi.fn(async (listener: (payload: { browserId: string }) => void) => {
    tauriMocks.resumedListener = listener;
    return () => {
      tauriMocks.resumedListener = null;
    };
  }),
}));

/** Resolves with the first report (already sent or still to come) that lists exactly `browserIds`. */
function reportOf(browserIds: string[]): Promise<string[]> {
  const matches = (reported: string[]) => reported.join() === browserIds.join();
  const sent = tauriMocks.reports.find(matches);
  if (sent) return Promise.resolve(sent);
  return new Promise((resolve) => {
    tauriMocks.reportListener = (reported) => {
      if (!matches(reported)) return;
      tauriMocks.reportListener = null;
      resolve(reported);
    };
  });
}

const agentMocks = vi.hoisted(() => ({
  overview: vi.fn(async (): Promise<BrowserAgentOverview> => ({ settings: { requirePairing: true }, pending: [], controllers: [] })),
  approvalsListener: null as null | ((pending: unknown[]) => void),
  onBrowserAgentApprovals: vi.fn(async (listener: (pending: unknown[]) => void) => {
    agentMocks.approvalsListener = listener;
    return () => {
      agentMocks.approvalsListener = null;
    };
  }),
}));

vi.mock("../lib/browserTauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/browserTauri")>();
  return {
    ...actual,
    ensureBrowser: tauriMocks.ensureBrowser,
    listBrowsers: tauriMocks.listBrowsers,
    closeBrowser: tauriMocks.closeBrowser,
    onBrowserStateChanged: tauriMocks.onBrowserStateChanged,
    setSuspendedBrowsers: tauriMocks.setSuspendedBrowsers,
    onBrowserSessionResumed: tauriMocks.onBrowserSessionResumed,
  };
});

vi.mock("../lib/browserAgent", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/browserAgent")>();
  return {
    ...actual,
    getBrowserAgentOverview: agentMocks.overview,
    onBrowserAgentApprovals: agentMocks.onBrowserAgentApprovals,
  };
});

function browserState(browserId: string, url: string, title = ""): BrowserState {
  return {
    browserId,
    webviewLabel: `browser-${browserId}`,
    workspaceId: null,
    worktreePath: null,
    profileId: "default",
    generation: 1,
    url,
    title,
    loading: false,
    canGoBack: false,
    canGoForward: false,
    zoomFactor: 1,
    loadError: null,
    visible: false,
    engine: "system",
  };
}

function testStore(): BrowserStore {
  return createBrowserStore({ storage: null });
}

/** jsdom's `localStorage` is not writable everywhere, so persistence tests get their own Storage. */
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

/** Three Spaces, three tabs each; the first tab of every Space is that Space's active tab. */
function nineTabsAcrossThreeSpaces(store: BrowserStore) {
  const spaces = ["space-default"];
  for (const name of ["Work", "Research"]) {
    const created = store.createSpace({ name });
    if (!created.ok) throw new Error("space create failed");
    spaces.push(created.value.id);
  }
  const active: string[] = [];
  const background: string[] = [];
  spaces.forEach((spaceId, spaceIndex) => {
    for (let index = 0; index < 3; index += 1) {
      const browserId = `b-${spaceIndex}-${index}`;
      store.upsertTab({ browserId, spaceId, url: `https://tab-${spaceIndex}-${index}.test/` });
      if (index === 0) {
        store.touch(browserId);
        active.push(browserId);
      } else {
        background.push(browserId);
      }
    }
  });
  return { spaces, active, background };
}

describe("global browser session hydration", () => {
  // Vitest globals are disabled, so RTL cannot register global auto-cleanup.
  afterEach(cleanup);

  beforeEach(() => {
    localStorage.clear();
    saveBrowserSettings({ restoreTabsOnLaunch: true });
    tauriMocks.ensureBrowser.mockReset();
    tauriMocks.ensureBrowser.mockImplementation(async (request: { browserId: string; url: string }) =>
      browserState(request.browserId, request.url));
    tauriMocks.closeBrowser.mockReset();
    tauriMocks.closeBrowser.mockResolvedValue(undefined);
    tauriMocks.listBrowsers.mockReset();
    tauriMocks.listBrowsers.mockResolvedValue([]);
    tauriMocks.onBrowserStateChanged.mockClear();
    tauriMocks.stateChangedListener = null;
    tauriMocks.setSuspendedBrowsers.mockClear();
    tauriMocks.reports = [];
    tauriMocks.reportListener = null;
    tauriMocks.resumedListener = null;
    agentMocks.overview.mockClear();
    agentMocks.onBrowserAgentApprovals.mockClear();
    agentMocks.approvalsListener = null;
    resetGlobalBrowserHydration();
  });

  it("creates no webview at launch: three Spaces' active tabs are suspended and stay selected", async () => {
    const store = testStore();
    const { active, background } = nineTabsAcrossThreeSpaces(store);

    const result = await hydrateGlobalBrowserStore(store);

    expect(tauriMocks.ensureBrowser).not.toHaveBeenCalled();
    expect([...result.suspended].sort()).toEqual([...active, ...background].sort());
    for (const browserId of active) {
      expect(store.getState().tabs[browserId].suspended).toBe(true);
      // The active tab keeps its Space selection, URL and profile.
      expect(Object.values(store.getState().activeBrowserIdBySpace)).toContain(browserId);
    }
    expect(store.getState().tabs[active[0]].url).toBe("https://tab-0-0.test/");
  });

  it("leaves a tab whose session is still alive in the host untouched", async () => {
    const store = testStore();
    store.upsertTab({ browserId: "alive", url: "https://alive.test/" });
    store.upsertTab({ browserId: "gone", url: "https://gone.test/" });
    tauriMocks.listBrowsers.mockResolvedValueOnce([{ browserId: "alive", url: "https://alive.test/", title: null }]);

    const result = await hydrateGlobalBrowserStore(store);

    expect(result.live).toEqual(["alive"]);
    expect(result.suspended).toEqual(["gone"]);
    expect(store.getState().tabs.alive.suspended).toBe(false);
  });

  it("never touches private tabs", async () => {
    const store = testStore();
    store.upsertTab({ browserId: "secret", url: "https://secret.test/", private: true });
    store.touch("secret");

    const result = await hydrateGlobalBrowserStore(store);

    expect(result.suspended).toEqual([]);
    expect(store.getState().tabs.secret.suspended).toBe(false);
    expect(tauriMocks.ensureBrowser).not.toHaveBeenCalled();
  });

  it("suspends each tab once across re-entrant hydration", async () => {
    const store = testStore();
    store.upsertTab({ browserId: "b1", url: "https://one.test/" });
    store.touch("b1");

    const [first, second] = await Promise.all([hydrateGlobalBrowserStore(store), hydrateGlobalBrowserStore(store)]);

    expect([...first.suspended, ...second.suspended]).toEqual(["b1"]);
    expect(tauriMocks.listBrowsers).toHaveBeenCalledTimes(1);
  });

  it("does nothing when launch restore is disabled", async () => {
    saveBrowserSettings({ restoreTabsOnLaunch: false });
    const store = testStore();
    store.upsertTab({ browserId: "b1", url: "https://one.test/" });

    const result = await hydrateGlobalBrowserStore(store);

    expect(result.suspended).toEqual([]);
    expect(store.getState().tabs.b1.suspended).toBe(false);
  });

  it("revealing a suspended tab calls ensureBrowser once on its own id and clears suspended", async () => {
    const store = testStore();
    store.upsertTab({ browserId: "b1", url: "https://one.test/", profileId: "work" });
    store.touch("b1");
    await hydrateGlobalBrowserStore(store);
    expect(browserSessionPendingOnShow("b1", store)).toBe(true);

    await Promise.all([ensureBrowserSessionOnShow("b1", store), ensureBrowserSessionOnShow("b1", store)]);

    expect(tauriMocks.ensureBrowser).toHaveBeenCalledTimes(1);
    expect(tauriMocks.ensureBrowser).toHaveBeenCalledWith(expect.objectContaining({
      browserId: "b1",
      url: "https://one.test/",
      profile: "work",
      visible: false,
    }));
    expect(store.getState().tabs.b1.suspended).toBe(false);
    expect(browserSessionPendingOnShow("b1", store)).toBe(false);
    await ensureBrowserSessionOnShow("b1", store);
    expect(tauriMocks.ensureBrowser).toHaveBeenCalledTimes(1);
  });

  it("a restored tab saved without its profile keeps the one its session opened in", async () => {
    // Todo 55: such a tab followed the default profile on every restore, so changing the default
    // moved it to another cookie jar. Its first session's profile is kept from then on; a
    // profile the tab already records is never replaced by the one the host used.
    const store = testStore();
    store.upsertTab({ browserId: "legacy", url: "https://one.test/" });
    store.upsertTab({ browserId: "named", url: "https://two.test/", profileId: "work" });
    await hydrateGlobalBrowserStore(store);
    expect(store.getState().tabs.legacy.profileId).toBeUndefined();

    await ensureBrowserSessionOnShow("legacy", store);
    await ensureBrowserSessionOnShow("named", store);

    expect(store.getState().tabs.legacy.profileId).toBe("default");
    expect(store.getState().tabs.named.profileId).toBe("work");
  });

  it("a restore waits for a pending Unload, so the close cannot undo it", async () => {
    const store = testStore();
    store.upsertTab({ browserId: "b1", url: "https://one.test/" });
    let finishClose!: () => void;
    tauriMocks.closeBrowser.mockImplementationOnce(() => new Promise<void>((resolve) => { finishClose = resolve; }));

    const unloading = suspendBrowserSession("b1", store);
    const restoring = ensureBrowserSessionOnShow("b1", store);
    await Promise.resolve();
    expect(tauriMocks.ensureBrowser).not.toHaveBeenCalled();

    finishClose();
    await Promise.all([unloading, restoring]);

    expect(tauriMocks.ensureBrowser).toHaveBeenCalledTimes(1);
    expect(tauriMocks.closeBrowser.mock.invocationCallOrder[0])
      .toBeLessThan(tauriMocks.ensureBrowser.mock.invocationCallOrder[0]);
    expect(store.getState().tabs.b1.suspended).toBe(false);
  });

  it("keeps a tab suspended and records the code when its session cannot be created on show", async () => {
    const store = testStore();
    store.upsertTab({ browserId: "boom", url: "https://boom.test/" });
    await hydrateGlobalBrowserStore(store);
    tauriMocks.ensureBrowser.mockImplementationOnce(async () => {
      throw { code: "BOOM", message: "session died" };
    });

    await expect(ensureBrowserSessionOnShow("boom", store)).rejects.toMatchObject({ code: "BOOM" });

    expect(store.getState().tabs.boom.suspended).toBe(true);
    expect(store.getState().tabs.boom.hydrationError).toBe("BOOM");
  });

  it("writes no live session fields for a tab archived while loading and broken", async () => {
    const storage = memoryStorage();
    const store = createBrowserStore({ storage });
    store.upsertTab({ browserId: "boom", url: "https://boom.test/" });
    store.touch("boom");
    await hydrateGlobalBrowserStore(store);

    // Live state from the host, then a failed restore on show: both are runtime-only.
    applyBrowserStateChangedToStore(store, {
      browserId: "boom",
      url: "https://boom.test/",
      loading: true,
      canGoBack: true,
      canGoForward: true,
    });
    tauriMocks.ensureBrowser.mockImplementation(async () => {
      throw { code: "BOOM", message: "session died" };
    });
    await expect(ensureBrowserSessionOnShow("boom", store)).rejects.toMatchObject({ code: "BOOM" });
    expect(store.getState().tabs.boom.loading).toBe(true);
    expect(store.getState().tabs.boom.hydrationError).toBe("BOOM");

    store.closeTab("boom");

    const raw = storage.getItem(BROWSER_STORE_STORAGE_KEY) ?? "";
    expect(raw).not.toContain("hydrationError");
    expect(raw).not.toContain("BOOM");
    expect(raw).not.toContain("\"loading\"");
    expect(raw).not.toContain("canGoBack");
    expect(raw).not.toContain("canGoForward");

    const reloaded = createBrowserStore({ storage }).getState();
    const archived = reloaded.archive.find((entry) => entry.tab.browserId === "boom")?.tab;
    expect(archived).toBeDefined();
    expect(archived?.loading).toBeUndefined();
    expect(archived?.canGoBack).toBeUndefined();
    expect(archived?.canGoForward).toBeUndefined();
    expect(archived?.hydrationError).toBeUndefined();
  });

  it("updates a background tab from browser_state_changed through the sync hook", async () => {
    const store = testStore();
    const { background } = nineTabsAcrossThreeSpaces(store);

    const { unmount } = renderHook(() => useGlobalBrowserStoreSync(store));
    await act(async () => {});

    expect(tauriMocks.ensureBrowser).not.toHaveBeenCalled();

    const backgroundId = background[0];
    act(() => {
      tauriMocks.stateChangedListener?.({
        browserId: backgroundId,
        url: "https://background.test/next",
        title: "Background page",
      });
    });

    const updated = store.getState().tabs[backgroundId];
    expect(updated.url).toBe("https://background.test/next");
    expect(updated.title).toBe("Background page");

    unmount();
    expect(tauriMocks.stateChangedListener).toBeNull();
  });

  it("lists restored tabs without a session to the host and adopts one a controller resumed", async () => {
    const store = testStore();
    store.upsertTab({ browserId: "b1", url: "https://one.test/" });
    store.upsertTab({ browserId: "b2", url: "https://two.test/" });
    store.upsertTab({ browserId: "secret", url: "https://secret.test/", private: true });

    const { unmount } = renderHook(() => useGlobalBrowserStoreSync(store));
    // Launch hydration suspends b1 and b2; the private tab is never offered.
    await act(async () => {
      await reportOf(["b1", "b2"]);
    });
    const offered = tauriMocks.setSuspendedBrowsers.mock.calls.at(-1)?.[0] ?? [];
    expect(offered[0]).toEqual(expect.objectContaining({ browserId: "b1", url: "https://one.test/", visible: false }));
    expect(tauriMocks.ensureBrowser).not.toHaveBeenCalled();
    expect(tauriMocks.resumedListener).not.toBeNull();

    // A controller's lease made the host create b1's session: the tab adopts it and is live.
    await act(async () => {
      tauriMocks.resumedListener?.({ browserId: "b1" });
      await reportOf(["b2"]);
    });
    expect(tauriMocks.ensureBrowser).toHaveBeenCalledTimes(1);
    expect(tauriMocks.ensureBrowser).toHaveBeenCalledWith(expect.objectContaining({ browserId: "b1", visible: false }));
    expect(store.getState().tabs.b1.suspended).toBe(false);
    expect(store.getState().tabs.b2.suspended).toBe(true);

    unmount();
    expect(tauriMocks.resumedListener).toBeNull();
  });

  it("ignores state changes for browser sessions the store does not know", () => {
    const store = testStore();
    store.upsertTab({ browserId: "known", url: "https://known.test/" });

    expect(applyBrowserStateChangedToStore(store, { browserId: "cli-only", url: "https://cli.test/" })).toBe(false);
    expect(store.getState().tabs["cli-only"]).toBeUndefined();
  });

  it("marks agent-controlled tabs from live controller grants", () => {
    const store = testStore();
    store.upsertTab({ browserId: "granted", url: "https://granted.test/page" });
    store.upsertTab({ browserId: "other", url: "https://other.test/page" });
    store.upsertTab({ browserId: "secret", url: "https://granted.test/private", private: true });

    const overview: BrowserAgentOverview = {
      settings: { requirePairing: true },
      pending: [],
      controllers: [
        {
          id: "controller-1",
          label: "QA agent",
          revoked: false,
          live: true,
          grants: [{ origin: "https://granted.test", scopes: ["read"], persistent: false }],
        },
        {
          id: "controller-2",
          label: "Revoked agent",
          revoked: true,
          live: true,
          grants: [{ origin: "https://other.test", scopes: ["read"], persistent: false }],
        },
      ],
    };

    expect(applyAgentOverviewToStore(store, overview)).toBe(1);
    const state = store.getState();
    expect(state.tabs.granted.agentControlled).toBe(true);
    expect(state.tabs.other.agentControlled).toBe(false);
    expect(state.tabs.secret.agentControlled).toBe(false);

    // A second application with nothing new writes nothing.
    expect(applyAgentOverviewToStore(store, overview)).toBe(0);
  });

  // F3 r2 todo 68: a controller whose process exited keeps its pairing and grants, but no
  // longer marks their tabs; a tab it leased stays marked only while the lease lives.
  it("clears the marks of a controller that exited and keeps leased tabs marked", () => {
    const store = testStore();
    store.upsertTab({ browserId: "granted", url: "https://granted.test/page" });
    store.upsertTab({ browserId: "leased", url: "https://leased.test/page" });
    const controller = {
      id: "controller-1",
      label: "QA agent",
      revoked: false,
      grants: [{ origin: "https://granted.test", scopes: ["read" as const], persistent: true }],
    };
    const overview = (live: boolean, leased: boolean): BrowserAgentOverview => ({
      settings: { requirePairing: true },
      pending: [],
      controllers: [{ ...controller, live }],
      leases: leased ? [{ browserId: "leased", controllerId: controller.id, expiresInMs: 9000 }] : [],
    });

    expect(applyAgentOverviewToStore(store, overview(true, true))).toBe(2);
    expect(store.getState().tabs.granted.agentControlled).toBe(true);
    expect(store.getState().tabs.leased.agentControlled).toBe(true);

    expect(applyAgentOverviewToStore(store, overview(false, true))).toBe(1);
    expect(store.getState().tabs.granted.agentControlled).toBe(false);
    expect(store.getState().tabs.leased.agentControlled).toBe(true);

    expect(applyAgentOverviewToStore(store, overview(false, false))).toBe(1);
    expect(store.getState().tabs.leased.agentControlled).toBe(false);
  });

  it("hoists browser settings reads during suspended reporting and skips redundant reports on active-tab live updates", async () => {
    const store = testStore();
    for (let i = 0; i < 60; i += 1) {
      store.upsertTab({ browserId: `tab-${i}`, url: `https://tab-${i}.test/` });
    }
    // Keep tab-0 live in the host so the remaining 59 tabs become suspended.
    tauriMocks.listBrowsers.mockResolvedValueOnce([{ browserId: "tab-0", url: "https://tab-0.test/", title: null }]);

    const getItemSpy = vi.spyOn(Storage.prototype, "getItem");
    getItemSpy.mockClear();

    const { unmount } = renderHook(() => useGlobalBrowserStoreSync(store));
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(tauriMocks.setSuspendedBrowsers.mock.calls.length).toBeGreaterThanOrEqual(1);
    const latestReport = tauriMocks.setSuspendedBrowsers.mock.calls.at(-1)?.[0] ?? [];
    expect(latestReport).toHaveLength(59);
    // Settings should be read a constant number of times, not O(N) per suspended tab.
    expect(getItemSpy.mock.calls.length).toBeLessThan(10);

    tauriMocks.setSuspendedBrowsers.mockClear();
    // Rapid live-only updates on the active (non-suspended) tab must not re-report suspended browsers.
    act(() => {
      for (let i = 0; i < 20; i += 1) {
        applyBrowserStateChangedToStore(store, {
          browserId: "tab-0",
          url: "https://tab-0.test/",
          loading: i % 2 === 0,
          canGoBack: i % 3 === 0,
        });
      }
    });
    await act(async () => {
      await Promise.resolve();
    });
    expect(tauriMocks.setSuspendedBrowsers).not.toHaveBeenCalled();

    getItemSpy.mockRestore();
    unmount();
  });
});
