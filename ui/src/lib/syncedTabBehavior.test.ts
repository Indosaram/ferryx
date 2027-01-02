import { describe, expect, it, vi } from "vitest";

import {
  clearLocalProfileData,
  findRemoteLiveTabForTab,
  isForeignLocalhostTab,
  isLocalhostUrl,
  isTabProtectedFromRemoteClose,
  PAGE_STATE_WRITE_INTERVAL_MS,
  PageStateThrottle,
  resolveRemoteNavigationForLiveTab,
  resolveSyncedTabOpenStrategy,
  resolveVisibleWorkspaceTag,
  shouldApplyPageState,
  type RemoteLiveTabInfo,
} from "./syncedTabBehavior";
import { indexRemoteLiveTabs, listLiveTabsAcrossPairedHosts } from "./pairedBrowserTabs";
import { BROWSER_HISTORY_STORAGE_KEY, BROWSER_SCROLL_STORAGE_KEY } from "./storageKeys";
import type { BrowserRegistryOp } from "./browserRegistryModel";
import type { HostEndpoint } from "../state/remoteHostStore";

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

describe("syncedTabBehavior", () => {
  it("localhost_variants_open_live_view_when_origin_online_and_only_on_machine_when_offline", () => {
    const positiveUrls = [
      "http://localhost:3000/dashboard",
      "https://LOCALHOST/login",
      "http://app.localhost:5173/preview",
      "https://api.sub.localhost/v1",
      "http://127.0.0.1:8080/",
      "http://[::1]:4000/docs",
      "http://0.0.0.0:3000/dev",
      "http://[::]:5173/",
    ];
    for (const url of positiveUrls) {
      expect(isLocalhostUrl(url), `expected localhost match for ${url}`).toBe(true);
    }

    const negativeUrls = [
      "https://notlocalhost.example.com/",
      "https://localhost.example.com/",
      "https://127.0.0.1.nip.io/",
      "https://example.com/?next=http://localhost:3000",
      "file:///localhost/index.html",
      "about:blank",
      "not a url",
    ];
    for (const url of negativeUrls) {
      expect(isLocalhostUrl(url), `expected non-localhost for ${url}`).toBe(false);
    }

    const remoteLive: RemoteLiveTabInfo = {
      tabId: "tab-local-1",
      hostId: "https://relay.test/host/mac-studio",
      machineId: "mac-studio",
      machineName: "Mac Studio",
      remoteBrowserId: "desktop-browser-7",
      owner: "desktop",
      state: "live",
      url: "http://app.localhost:5173/",
    };

    for (const url of positiveUrls) {
      const tab = {
        browserId: "tab-local-1",
        tabId: "tab-local-1",
        url,
        profileId: "work",
        originMachineId: "mac-studio",
      };

      expect(isForeignLocalhostTab(tab, "macbook")).toBe(true);
      expect(isForeignLocalhostTab(tab, "mac-studio")).toBe(false);

      // Foreign localhost + origin online -> opens Live View on origin machine.
      const onlineStrategy = resolveSyncedTabOpenStrategy({
        tab,
        localMachineId: "macbook",
        remoteLiveTab: remoteLive,
        originMachineOnline: true,
        originMachineName: "Mac Studio",
      });
      expect(onlineStrategy).toEqual({
        mode: "live-view",
        hostId: "https://relay.test/host/mac-studio",
        machineId: "mac-studio",
        machineName: "Mac Studio",
        remoteBrowserId: "desktop-browser-7",
        reason: "foreign-localhost",
        label: "View live on Mac Studio",
      });

      // Foreign localhost + origin online + asleep (no live tab) -> wake-foreign-localhost.
      const wakeStrategy = resolveSyncedTabOpenStrategy({
        tab,
        localMachineId: "macbook",
        remoteLiveTab: null,
        originMachineOnline: true,
        originMachineName: "Mac Studio",
        originHostId: "https://relay.test/host/mac-studio",
      });
      expect(wakeStrategy).toEqual({
        mode: "wake-foreign-localhost",
        hostId: "https://relay.test/host/mac-studio",
        machineId: "mac-studio",
        machineName: "Mac Studio",
        url,
        label: "Open live on Mac Studio",
      });

      // Foreign localhost + origin offline -> "Only on <machine>", never local webview.
      const offlineStrategy = resolveSyncedTabOpenStrategy({
        tab,
        localMachineId: "macbook",
        remoteLiveTab: null,
        originMachineOnline: false,
        originMachineName: "Mac Studio",
      });
      expect(offlineStrategy).toEqual({
        mode: "offline-only-on-machine",
        machineId: "mac-studio",
        machineName: "Mac Studio",
        label: "Only on Mac Studio",
      });

      // Same machine (originMachineId === localMachineId) -> opens locally as normal!
      const ownStrategy = resolveSyncedTabOpenStrategy({
        tab,
        localMachineId: "mac-studio",
        originMachineOnline: false,
      });
      expect(ownStrategy).toMatchObject({
        mode: "open-local",
        profileId: "work",
      });
    }

    // Negative host `notlocalhost.example.com` opens locally even from another origin machine.
    const nonLocalStrategy = resolveSyncedTabOpenStrategy({
      tab: {
        browserId: "tab-web-1",
        tabId: "tab-web-1",
        url: "https://notlocalhost.example.com/app",
        profileId: "work",
        originMachineId: "mac-studio",
      },
      localMachineId: "macbook",
      originMachineOnline: false,
    });
    expect(nonLocalStrategy.mode).toBe("open-local");
  });

  it("selecting_asleep_tab_loads_in_same_profile_and_restores_page_state_only_when_url_matches", () => {
    const matchingPageState = {
      scrollX: 40,
      scrollY: 1280,
      zoom: 1.25,
      forUrl: "https://docs.example.com/guide",
    };

    // Matching URL restores scroll & zoom in the same profileId.
    expect(shouldApplyPageState(matchingPageState, "https://docs.example.com/guide")).toBe(true);
    const matchingStrategy = resolveSyncedTabOpenStrategy({
      tab: {
        browserId: "tab-1",
        tabId: "tab-1",
        url: "https://docs.example.com/guide",
        profileId: "prof-work",
        originMachineId: "mac-studio",
        pageState: matchingPageState,
      },
      localMachineId: "macbook",
    });
    expect(matchingStrategy).toEqual({
      mode: "open-local",
      profileId: "prof-work",
      restorePageState: matchingPageState,
      liveViewOffer: null,
    });

    // Different URL MUST NOT apply stale pageState!
    expect(shouldApplyPageState(matchingPageState, "https://docs.example.com/other")).toBe(false);
    const mismatchedStrategy = resolveSyncedTabOpenStrategy({
      tab: {
        browserId: "tab-1",
        tabId: "tab-1",
        url: "https://docs.example.com/other",
        profileId: "prof-work",
        originMachineId: "mac-studio",
        pageState: matchingPageState,
      },
      localMachineId: "macbook",
    });
    expect(mismatchedStrategy).toEqual({
      mode: "open-local",
      profileId: "prof-work",
      restorePageState: null,
      liveViewOffer: null,
    });

    // PageStateThrottle writes at most once every 5 s per tabId and deduplicates unchanged state.
    let nowMs = 10_000;
    const emitted: Array<Extract<BrowserRegistryOp, { op: "updateTabPageState" }>> = [];
    const throttle = new PageStateThrottle({
      now: () => nowMs,
      onEmit: (op) => emitted.push(op),
    });

    expect(PAGE_STATE_WRITE_INTERVAL_MS).toBe(5_000);
    expect(throttle.record("tab-1", matchingPageState)).toBe(true);
    expect(emitted).toHaveLength(1);
    expect(emitted[0]).toEqual({
      op: "updateTabPageState",
      tabId: "tab-1",
      pageState: matchingPageState,
    });

    // Multiple rapid scroll changes inside 5 s window are buffered, not emitted immediately.
    nowMs += 1_000;
    expect(throttle.record("tab-1", { ...matchingPageState, scrollY: 1400 })).toBe(false);
    nowMs += 2_000;
    expect(throttle.record("tab-1", { ...matchingPageState, scrollY: 1950 })).toBe(false);
    expect(throttle.flushDue()).toBe(0);
    expect(emitted).toHaveLength(1);

    // At exactly 5_000 ms elapsed, only the latest buffered snapshot is flushed.
    nowMs += 2_000;
    expect(throttle.flushDue()).toBe(1);
    expect(emitted).toHaveLength(2);
    expect(emitted[1].pageState?.scrollY).toBe(1950);

    // Identical state after another 10 s is deduplicated (no redundant registry op).
    nowMs += 10_000;
    expect(throttle.record("tab-1", { ...matchingPageState, scrollY: 1950 })).toBe(false);
    expect(emitted).toHaveLength(2);
    throttle.dispose();
  });

  it("remote_navigation_never_navigates_live_page_and_shows_newer_address_banner_with_go", () => {
    const pending = resolveRemoteNavigationForLiveTab({
      localLiveUrl: "https://mail.example.com/inbox",
      incomingSharedUrl: "https://mail.example.com/thread/42",
      incomingTitle: "Thread 42",
      sourceMachineId: "dev-desktop",
      sourceMachineName: "Mac Studio",
      now: 55_000,
    });
    expect(pending).toEqual({
      url: "https://mail.example.com/thread/42",
      title: "Thread 42",
      machineId: "dev-desktop",
      machineName: "Mac Studio",
      label: "Newer address from Mac Studio",
      receivedAt: 55_000,
    });

    // Same URL produces no banner.
    expect(
      resolveRemoteNavigationForLiveTab({
        localLiveUrl: "https://mail.example.com/inbox",
        incomingSharedUrl: "https://mail.example.com/inbox",
        sourceMachineName: "Mac Studio",
      }),
    ).toBeNull();

    // Dismissed URL stays suppressed until a newer different URL arrives.
    expect(
      resolveRemoteNavigationForLiveTab({
        localLiveUrl: "https://mail.example.com/inbox",
        incomingSharedUrl: "https://mail.example.com/thread/42",
        sourceMachineName: "Mac Studio",
        dismissedUrl: "https://mail.example.com/thread/42",
      }),
    ).toBeNull();

    const newerAfterDismiss = resolveRemoteNavigationForLiveTab({
      localLiveUrl: "https://mail.example.com/inbox",
      incomingSharedUrl: "https://mail.example.com/thread/99",
      sourceMachineName: "Mac Studio",
      dismissedUrl: "https://mail.example.com/thread/42",
    });
    expect(newerAfterDismiss?.url).toBe("https://mail.example.com/thread/99");
  });

  it("protects a live tab from remote close iff visible, playing media, has unsaved input, or agent-driven", () => {
    expect(
      isTabProtectedFromRemoteClose({
        isVisible: false,
        isPlayingMedia: false,
        hasUnsavedInput: false,
        isAgentDriven: false,
      }),
    ).toBe(false);
    expect(isTabProtectedFromRemoteClose({ isVisible: true })).toBe(true);
    expect(isTabProtectedFromRemoteClose({ isPlayingMedia: true })).toBe(true);
    expect(isTabProtectedFromRemoteClose({ hasUnsavedInput: true })).toBe(true);
    expect(isTabProtectedFromRemoteClose({ isAgentDriven: true })).toBe(true);
  });

  it("worktree_tag_shown_only_where_workspace_exists_locally", () => {
    expect(resolveVisibleWorkspaceTag("ws-alpha", new Set(["ws-alpha", "ws-beta"]))).toBe("ws-alpha");
    expect(resolveVisibleWorkspaceTag("ws-gamma", new Set(["ws-alpha", "ws-beta"]))).toBeNull();
    expect(resolveVisibleWorkspaceTag("ws-alpha", ["ws-alpha"])).toBe("ws-alpha");
    expect(resolveVisibleWorkspaceTag("ws-gamma", ["ws-alpha"])).toBeNull();
    expect(resolveVisibleWorkspaceTag("ws-alpha", { "ws-alpha": "ferryx" })).toBe("ferryx");
    expect(resolveVisibleWorkspaceTag("ws-missing", { "ws-alpha": "ferryx" })).toBeNull();
    expect(resolveVisibleWorkspaceTag(undefined, new Set(["ws-alpha"]))).toBeNull();
  });

  it("collects and indexes remote live tabs carrying tabId, machineId, owner, and state", async () => {
    const hosts: HostEndpoint[] = [
      {
        hostId: "https://relay.test/host/mac-studio",
        machineId: "mac-studio",
        name: "Mac Studio",
        displayName: "Mac Studio",
        address: "https://relay.test",
        transport: "relay",
        authStatus: "paired",
        grantScope: "machine",
        online: true,
        generation: "1",
      },
      {
        hostId: "https://relay.test/host/offline-box",
        machineId: "offline-box",
        name: "Offline Box",
        address: "https://relay.test",
        transport: "relay",
        authStatus: "paired",
        grantScope: "machine",
        online: false,
        generation: "1",
      },
    ];

    const listHost = vi.fn(async () => ({
      canOpen: true,
      tabs: [
        {
          browserId: "desktop-live-9",
          tabId: "shared-tab-1",
          machineId: "mac-studio",
          owner: "desktop" as const,
          state: "live" as const,
          url: "https://linear.app/",
          title: "Linear",
        },
        {
          browserId: "shared-tab-2",
          tabId: "shared-tab-2",
          machineId: "mac-studio",
          owner: "none" as const,
          state: "asleep" as const,
          url: "https://github.com/",
          title: "GitHub",
        },
      ],
    }));

    const live = await listLiveTabsAcrossPairedHosts(hosts, { listHost });
    expect(listHost).toHaveBeenCalledTimes(1);
    expect(live).toHaveLength(1);
    expect(live[0]).toMatchObject({
      tabId: "shared-tab-1",
      browserId: "desktop-live-9",
      machineId: "mac-studio",
      machineName: "Mac Studio",
      owner: "desktop",
      state: "live",
    });

    const indexed = indexRemoteLiveTabs(live);
    const match = findRemoteLiveTabForTab(
      { browserId: "shared-tab-1", tabId: "shared-tab-1", originMachineId: "mac-studio" },
      indexed,
      "macbook",
    );
    expect(match?.remoteBrowserId).toBe("desktop-live-9");
    expect(match?.machineName).toBe("Mac Studio");

    // Local machine's own entries are excluded from remote live-view offers.
    expect(
      findRemoteLiveTabForTab(
        { browserId: "shared-tab-1", tabId: "shared-tab-1", originMachineId: "mac-studio" },
        indexed,
        "mac-studio",
      ),
    ).toBeNull();
  });

  it("clearing_history_or_profile_data_stays_local_without_mutating_shared_registry", async () => {
    const storage = memoryStorage();
    storage.setItem(
      BROWSER_SCROLL_STORAGE_KEY,
      JSON.stringify({
        "tab-work-1:https://work.example/": { x: 0, y: 400 },
        "tab-personal-1:https://personal.example/": { x: 0, y: 200 },
      }),
    );
    storage.setItem(
      BROWSER_HISTORY_STORAGE_KEY,
      JSON.stringify([
        { id: "h1", browserId: "tab-work-1", url: "https://work.example/", title: "Work", visitedAt: 1000 },
        { id: "h2", browserId: "tab-personal-1", url: "https://personal.example/", title: "Personal", visitedAt: 2000 },
      ]),
    );
    const clearedNavIds: string[] = [];
    const clearHostProfileData = vi.fn(async () => undefined);

    await clearLocalProfileData("prof-work", {
      storage,
      profileTabIds: ["tab-work-1"],
      clearTabNavigation: (id) => clearedNavIds.push(id),
      clearHostProfileData,
    });

    expect(clearedNavIds).toEqual(["tab-work-1"]);
    expect(clearHostProfileData).toHaveBeenCalledWith("prof-work");
    const remainingScroll = JSON.parse(storage.getItem(BROWSER_SCROLL_STORAGE_KEY) ?? "{}");
    expect(remainingScroll["tab-work-1:https://work.example/"]).toBeUndefined();
    expect(remainingScroll["tab-personal-1:https://personal.example/"]).toEqual({ x: 0, y: 200 });
    const remainingHistory = JSON.parse(storage.getItem(BROWSER_HISTORY_STORAGE_KEY) ?? "[]");
    expect(remainingHistory).toHaveLength(1);
    expect(remainingHistory[0].browserId).toBe("tab-personal-1");
  });
});
