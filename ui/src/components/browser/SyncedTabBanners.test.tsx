import { DndContext } from "@dnd-kit/core";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const menuMock = vi.hoisted(() => ({ open: vi.fn() }));
const toastMocks = vi.hoisted(() => ({
  success: vi.fn(),
  error: vi.fn(),
  info: vi.fn(),
  message: vi.fn(),
}));
const browserPaneMock = vi.hoisted(() => ({ calls: [] as Array<{ browserId: string; url: string }> }));
const remotePaneMock = vi.hoisted(() => ({
  calls: [] as Array<{ hostId: string; browserId: string; visible: boolean }>,
}));
const pairedTabsMock = vi.hoisted(() => ({
  openOrReusePairedBrowserTab: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async () => undefined),
  isTauri: () => false,
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => undefined) }));
vi.mock("sonner", () => ({ toast: toastMocks, Toaster: () => null }));
vi.mock("../../lib/nativeMenu", () => ({ openNativePopupMenu: menuMock.open }));
vi.mock("../../lib/pairedBrowserTabs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../lib/pairedBrowserTabs")>();
  return {
    ...actual,
    openOrReusePairedBrowserTab: (...args: unknown[]) => pairedTabsMock.openOrReusePairedBrowserTab(...args),
  };
});
vi.mock("../BrowserPane", () => ({
  BrowserPane: ({ tab }: { tab: { browserId: string; url: string } }) => {
    browserPaneMock.calls.push({ browserId: tab.browserId, url: tab.url });
    return <div data-testid="mock-local-browser-pane" data-browser-id={tab.browserId} data-url={tab.url} />;
  },
}));
vi.mock("../RemoteBrowserPane", () => ({
  RemoteBrowserPane: (props: { hostId: string; browserId: string; visible: boolean }) => {
    remotePaneMock.calls.push(props);
    return (
      <div
        data-testid="remote-browser-pane"
        data-host-id={props.hostId}
        data-browser-id={props.browserId}
      />
    );
  },
}));

import {
  createBrowserStore,
  DEFAULT_PROFILE_ID,
  DEFAULT_SPACE_ID,
  type BrowserStore,
} from "../../state/browserStore";
import type { HostEndpoint } from "../../state/remoteHostStore";
import type { RemoteLiveTabInfo } from "../../lib/syncedTabBehavior";
import { BrowserModeCanvas } from "./maho/BrowserModeCanvas";
import { MahoBrowserTabRow } from "./maho/MahoBrowserTabRow";
import { buildMahoTabContextMenuItems } from "./maho/mahoTabContextMenu";
import {
  SyncedTabBannerStack,
  SyncedTabNavigationBanner,
  SyncedTabOfflineLocalhostView,
  SyncedTabRemotelyClosedBanner,
} from "./SyncedTabBanners";

function makeRegistryStore(): BrowserStore {
  const store = createBrowserStore({ storage: null, now: () => 10_000 });
  store.attachRegistry({
    apply: vi.fn(),
    localDeviceId: "dev-macbook",
    getDeviceNames: () => ({ "dev-macbook": "MacBook", "dev-studio": "Mac Studio" }),
  });
  return store;
}

describe("SyncedTabBanners and synced-tab UI integration", () => {
  beforeEach(() => {
    menuMock.open.mockReset().mockResolvedValue(() => undefined);
    browserPaneMock.calls = [];
    remotePaneMock.calls = [];
    toastMocks.success.mockReset();
    toastMocks.error.mockReset();
    toastMocks.info.mockReset();
  });

  afterEach(() => {
    cleanup();
  });

  it("view_live_on_machine_chip_and_menu_open_existing_remote_browser_pane_when_live_elsewhere", () => {
    const store = makeRegistryStore();
    store.hydrateFromRegistrySnapshot({
      revision: 1,
      projected: {
        profiles: [{ profileId: DEFAULT_PROFILE_ID, name: "Default", rank: "", createdAt: 100 }],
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
        tabs: [
          {
            tabId: "tab-shared-1",
            spaceId: DEFAULT_SPACE_ID,
            profileId: DEFAULT_PROFILE_ID,
            section: "today",
            rank: "V",
            url: "https://app.linear.app/issues",
            title: "Linear",
            originMachineId: "dev-studio",
            createdAt: 100,
            placementStamp: { wallMs: 100, counter: 0, deviceId: "dev-studio" },
            contentStamp: { wallMs: 100, counter: 0, deviceId: "dev-studio" },
          },
        ],
      },
      rawState: { profiles: {}, spaces: {}, folders: {}, tabs: {} },
      instances: [
        { tabId: "tab-shared-1", browserId: "local-1", owner: "desktop", state: "live", updatedAt: 100 },
      ],
      agentTabs: [],
      profileDirs: { [DEFAULT_PROFILE_ID]: "default" },
    });
    store.touch("tab-shared-1");

    const remoteLive: RemoteLiveTabInfo = {
      tabId: "tab-shared-1",
      hostId: "https://relay.test/host/dev-studio",
      machineId: "dev-studio",
      machineName: "Mac Studio",
      remoteBrowserId: "studio-browser-99",
      owner: "desktop",
      state: "live",
      url: "https://app.linear.app/issues",
      title: "Linear",
    };
    const remoteMap = new Map<string, readonly RemoteLiveTabInfo[]>([["tab-shared-1", [remoteLive]]]);
    const onViewLive = vi.fn();
    const onSendLogin = vi.fn();

    // 1. Context menu exposes "View live on Mac Studio" AND the Todo 15 "Use this login on <machine>" slot!
    const tab = store.getState().tabs["tab-shared-1"];
    const menuItems = buildMahoTabContextMenuItems({
      tab,
      attachment: null,
      syncedActions: {
        liveViewOffer: {
          hostId: remoteLive.hostId,
          machineId: remoteLive.machineId,
          machineName: remoteLive.machineName,
          remoteBrowserId: remoteLive.remoteBrowserId,
          owner: remoteLive.owner,
          label: "View live on Mac Studio",
        },
        onViewLiveOnMachine: onViewLive,
        sendLoginTargets: [{ machineId: "dev-studio", machineName: "Mac Studio" }],
        onSendLoginToMachine: onSendLogin,
      },
    });
    expect(menuItems.some((item) => item.kind === "item" && item.label === "View live on Mac Studio")).toBe(true);
    expect(menuItems.some((item) => item.kind === "item" && item.label === "Use this login on Mac Studio")).toBe(true);

    // 2. Canvas shows the "View live on Mac Studio" chip and clicking it invokes `onViewLive`,
    //    and entering liveViewByTabId mounts `RemoteBrowserPane`!
    const { rerender } = render(
      <BrowserModeCanvas
        store={store}
        active
        remoteLiveTabsByTabId={remoteMap}
        onViewLiveOnMachine={onViewLive}
        renderRemoteBrowserPane={(props) => {
          remotePaneMock.calls.push(props);
          return (
            <div
              data-testid="remote-browser-pane"
              data-host-id={props.hostId}
              data-browser-id={props.browserId}
            />
          );
        }}
      />,
    );

    const chip = screen.getByTestId("synced-tab-live-view-chip");
    expect(chip).toHaveTextContent("View live on Mac Studio");
    fireEvent.click(chip);
    expect(onViewLive).toHaveBeenCalledWith(
      "tab-shared-1",
      expect.objectContaining({
        hostId: "https://relay.test/host/dev-studio",
        remoteBrowserId: "studio-browser-99",
        machineName: "Mac Studio",
      }),
    );

    const activeOffer = onViewLive.mock.calls[0][1];
    rerender(
      <BrowserModeCanvas
        store={store}
        active
        remoteLiveTabsByTabId={remoteMap}
        liveViewByTabId={{ "tab-shared-1": activeOffer }}
        onViewLiveOnMachine={onViewLive}
        renderRemoteBrowserPane={(props) => {
          remotePaneMock.calls.push(props);
          return (
            <div
              data-testid="remote-browser-pane"
              data-host-id={props.hostId}
              data-browser-id={props.browserId}
            />
          );
        }}
      />,
    );

    const pane = screen.getByTestId("remote-browser-pane");
    expect(pane).toHaveAttribute("data-host-id", "https://relay.test/host/dev-studio");
    expect(pane).toHaveAttribute("data-browser-id", "studio-browser-99");
  });

  it("localhost_variants_open_live_view_when_origin_online_and_only_on_machine_when_offline", () => {
    const store = makeRegistryStore();
    store.hydrateFromRegistrySnapshot({
      revision: 1,
      projected: {
        profiles: [{ profileId: DEFAULT_PROFILE_ID, name: "Default", rank: "", createdAt: 100 }],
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
        tabs: [
          {
            tabId: "tab-localhost",
            spaceId: DEFAULT_SPACE_ID,
            profileId: DEFAULT_PROFILE_ID,
            section: "today",
            rank: "V",
            url: "http://app.localhost:5173/admin",
            title: "Local Dev",
            originMachineId: "dev-studio",
            createdAt: 100,
            placementStamp: { wallMs: 100, counter: 0, deviceId: "dev-studio" },
            contentStamp: { wallMs: 100, counter: 0, deviceId: "dev-studio" },
          },
        ],
      },
      rawState: { profiles: {}, spaces: {}, folders: {}, tabs: {} },
      instances: [],
      agentTabs: [],
      profileDirs: { [DEFAULT_PROFILE_ID]: "default" },
    });
    store.touch("tab-localhost");

    const offlineHost: HostEndpoint = {
      hostId: "https://relay.test/host/dev-studio",
      machineId: "dev-studio",
      name: "Mac Studio",
      displayName: "Mac Studio",
      address: "https://relay.test",
      transport: "relay",
      authStatus: "paired",
      grantScope: "machine",
      online: false,
      generation: "1",
    };

    const { rerender } = render(
      <BrowserModeCanvas
        store={store}
        active
        pairedHosts={[offlineHost]}
        renderRemoteBrowserPane={(props) => (
          <div data-testid="remote-browser-pane" data-host-id={props.hostId} data-browser-id={props.browserId} />
        )}
      />,
    );

    // Offline origin -> "Only on Mac Studio" placeholder, ZERO local BrowserPane mounted!
    expect(screen.getByTestId("synced-tab-offline-localhost")).toHaveTextContent("Only on Mac Studio");
    expect(browserPaneMock.calls).toHaveLength(0);

    // Origin comes online -> automatically switches to Live View through RemoteBrowserPane!
    const onlineHost: HostEndpoint = { ...offlineHost, online: true };
    const remoteMap = new Map<string, readonly RemoteLiveTabInfo[]>([
      [
        "tab-localhost",
        [
          {
            tabId: "tab-localhost",
            hostId: onlineHost.hostId,
            machineId: "dev-studio",
            machineName: "Mac Studio",
            remoteBrowserId: "studio-dev-3",
            owner: "desktop",
            state: "live",
            url: "http://app.localhost:5173/admin",
          },
        ],
      ],
    ]);

    rerender(
      <BrowserModeCanvas
        store={store}
        active
        pairedHosts={[onlineHost]}
        remoteLiveTabsByTabId={remoteMap}
        renderRemoteBrowserPane={(props) => (
          <div data-testid="remote-browser-pane" data-host-id={props.hostId} data-browser-id={props.browserId} />
        )}
      />,
    );

    const livePane = screen.getByTestId("remote-browser-pane");
    expect(livePane).toHaveAttribute("data-host-id", onlineHost.hostId);
    expect(livePane).toHaveAttribute("data-browser-id", "studio-dev-3");
    expect(browserPaneMock.calls).toHaveLength(0);
  });

  it("wakes an asleep foreign localhost tab on an online origin without ever mounting a local BrowserPane or Return-to-local", async () => {
    const store = makeRegistryStore();
    store.hydrateFromRegistrySnapshot({
      revision: 1,
      projected: {
        profiles: [{ profileId: DEFAULT_PROFILE_ID, name: "Default", rank: "", createdAt: 100 }],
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
        tabs: [
          {
            tabId: "tab-asleep-localhost",
            spaceId: DEFAULT_SPACE_ID,
            profileId: DEFAULT_PROFILE_ID,
            section: "today",
            rank: "V",
            url: "http://localhost:5173/admin",
            title: "Asleep Dev",
            originMachineId: "dev-studio",
            createdAt: 100,
            placementStamp: { wallMs: 100, counter: 0, deviceId: "dev-studio" },
            contentStamp: { wallMs: 100, counter: 0, deviceId: "dev-studio" },
          },
        ],
      },
      rawState: { profiles: {}, spaces: {}, folders: {}, tabs: {} },
      instances: [],
      agentTabs: [],
      profileDirs: { [DEFAULT_PROFILE_ID]: "default" },
    });
    store.touch("tab-asleep-localhost");

    const onlineHost: HostEndpoint = {
      hostId: "https://relay.test/host/dev-studio",
      machineId: "dev-studio",
      name: "Mac Studio",
      displayName: "Mac Studio",
      address: "https://relay.test",
      transport: "relay",
      authStatus: "paired",
      grantScope: "machine",
      online: true,
      generation: "2",
    };

    pairedTabsMock.openOrReusePairedBrowserTab.mockResolvedValueOnce({
      browserId: "headless-woken-1",
      title: "Asleep Dev",
      url: "http://localhost:5173/admin",
      visible: true,
    });
    const onViewLive = vi.fn();

    const { rerender } = render(
      <BrowserModeCanvas
        store={store}
        active
        pairedHosts={[onlineHost]}
        onViewLiveOnMachine={onViewLive}
        renderRemoteBrowserPane={(props) => (
          <div data-testid="remote-browser-pane" data-host-id={props.hostId} data-browser-id={props.browserId} />
        )}
      />,
    );

    expect(screen.getByTestId("synced-tab-wake-localhost")).toHaveTextContent("Mac Studio");
    expect(browserPaneMock.calls).toHaveLength(0);

    await vi.waitFor(() => {
      expect(pairedTabsMock.openOrReusePairedBrowserTab).toHaveBeenCalledTimes(1);
      expect(onViewLive).toHaveBeenCalledWith(
        "tab-asleep-localhost",
        expect.objectContaining({
          hostId: onlineHost.hostId,
          remoteBrowserId: "headless-woken-1",
          owner: "headless",
        }),
      );
    });

    // Once switched into explicit live view, "Open locally" must stay hidden for foreign localhost.
    const wokenOffer = onViewLive.mock.calls[0][1];
    rerender(
      <BrowserModeCanvas
        store={store}
        active
        pairedHosts={[onlineHost]}
        liveViewByTabId={{ "tab-asleep-localhost": wokenOffer }}
        onViewLiveOnMachine={onViewLive}
        renderRemoteBrowserPane={(props) => (
          <div data-testid="remote-browser-pane" data-host-id={props.hostId} data-browser-id={props.browserId} />
        )}
      />,
    );
    expect(screen.getByTestId("remote-browser-pane")).toHaveAttribute("data-browser-id", "headless-woken-1");
    expect(screen.queryByTestId("synced-tab-live-open-local")).toBeNull();
    expect(browserPaneMock.calls).toHaveLength(0);
  });

  it("renders newer address banner with Go/dismiss and closed-on-machine banner with Keep/Close actions", () => {
    const onGo = vi.fn();
    const onDismiss = vi.fn();
    const onKeep = vi.fn();
    const onClose = vi.fn();

    render(
      <div>
        <SyncedTabNavigationBanner
          pending={{
            url: "https://example.com/new",
            machineName: "Mac Studio",
            label: "Newer address from Mac Studio",
            receivedAt: 1000,
          }}
          onGo={onGo}
          onDismiss={onDismiss}
        />
        <SyncedTabRemotelyClosedBanner
          remotelyClosed={{ machineName: "Mac Studio", closedAt: 2000 }}
          onKeepOpen={onKeep}
          onCloseNow={onClose}
        />
        <SyncedTabOfflineLocalhostView machineName="Mac Studio" url="http://localhost:3000" />
        <SyncedTabBannerStack />
      </div>,
    );

    expect(screen.getByTestId("synced-tab-navigation-banner")).toHaveTextContent("Newer address from Mac Studio");
    fireEvent.click(screen.getByTestId("synced-tab-nav-go"));
    expect(onGo).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByTestId("synced-tab-nav-dismiss"));
    expect(onDismiss).toHaveBeenCalledTimes(1);

    expect(screen.getByTestId("synced-tab-closed-banner")).toHaveTextContent("Closed on Mac Studio");
    fireEvent.click(screen.getByTestId("synced-tab-closed-keep"));
    expect(onKeep).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByTestId("synced-tab-closed-dismiss"));
    expect(onClose).toHaveBeenCalledTimes(1);

    expect(screen.getByTestId("synced-tab-offline-localhost")).toHaveTextContent("Only on Mac Studio");
  });

  it("worktree_tag_shown_only_where_workspace_exists_locally", () => {
    const store = makeRegistryStore();
    const tab = {
      browserId: "tab-wt-1",
      tabId: "tab-wt-1",
      spaceId: DEFAULT_SPACE_ID,
      url: "https://preview.example.com/",
      title: "Preview",
      section: "today" as const,
      order: 0,
      lastActiveAt: 1000,
      originWorkspaceKey: "ws-ferryx",
    };

    const { rerender } = render(
      <DndContext>
        <MahoBrowserTabRow
          tab={tab}
          store={store}
          onActivate={vi.fn()}
          localWorkspaceKeys={{ "ws-ferryx": "ferryx" }}
        />
      </DndContext>,
    );
    expect(screen.getByTestId("maho-worktree-tag-tab-wt-1")).toHaveTextContent("ferryx");

    // On a machine where `ws-ferryx` does NOT exist locally, hide/omit the workspace tag!
    rerender(
      <DndContext>
        <MahoBrowserTabRow
          tab={tab}
          store={store}
          onActivate={vi.fn()}
          localWorkspaceKeys={{ "ws-other": "other-repo" }}
        />
      </DndContext>,
    );
    expect(screen.queryByTestId("maho-worktree-tag-tab-wt-1")).toBeNull();
  });
});
