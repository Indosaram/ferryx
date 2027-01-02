import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const tauriMocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  isTauri: vi.fn(() => false),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: tauriMocks.invoke,
  isTauri: tauriMocks.isTauri,
}));

import { OPEN_SETTINGS_EVENT } from "../../../lib/browserExtensions";
import {
  BROWSER_PARITY_COMMANDS,
  listBrowserChannels,
  toggleBrowserChannel,
  type BrowserChannel,
} from "../../../lib/browserParityIpc";
import { createBrowserStore } from "../../../state/browserStore";
import { MahoBrowserSidebar } from "./MahoBrowserSidebar";
import { MahoChannelsPanel } from "./MahoChannelsPanel";

vi.mock("sonner", () => ({
  toast: { success: vi.fn(), error: vi.fn(), info: vi.fn(), message: vi.fn() },
  Toaster: () => null,
}));

const sampleChannels: BrowserChannel[] = [
  {
    id: "hub:slack",
    provider: "slack",
    name: "Slack",
    status: "online",
    statusDetail: "Connected via Hub",
    workspaceLabel: "Maho HQ",
    projectLabel: "ferryx",
    browserRoutingEnabled: true,
  },
  {
    id: "hub:telegram",
    provider: "telegram",
    name: "Telegram",
    status: "attention",
    statusDetail: "Owner ID not set",
    workspaceLabel: "Local Hub",
    projectLabel: null,
    browserRoutingEnabled: false,
  },
  {
    id: "hub:discord",
    provider: "discord",
    name: "Discord",
    status: "disconnected",
    statusDetail: "Not connected",
    workspaceLabel: null,
    projectLabel: null,
    browserRoutingEnabled: false,
  },
];

beforeEach(() => {
  window.localStorage.clear();
  tauriMocks.invoke.mockReset();
  tauriMocks.isTauri.mockReturnValue(false);
});

afterEach(() => {
  cleanup();
});

describe("MahoChannelsPanel", () => {
  it("lists Slack, Telegram, and Discord channels with status, toggles routing, and opens Settings", async () => {
    const listChannels = vi.fn(async () => sampleChannels);
    const toggleChannel = vi.fn(async (id: string, enabled: boolean) => {
      const target = sampleChannels.find((item) => item.id === id)!;
      return { ...target, browserRoutingEnabled: enabled };
    });
    const onOpenSettings = vi.fn();

    render(
      <MahoChannelsPanel
        listChannels={listChannels}
        toggleChannel={toggleChannel}
        onOpenSettings={onOpenSettings}
      />,
    );

    expect(await screen.findByTestId("maho-channel-row-slack")).toBeInTheDocument();
    expect(screen.getByTestId("maho-channels-online-count")).toHaveTextContent("1/3");
    expect(screen.getByTestId("maho-channel-status-slack")).toHaveTextContent("Online");
    expect(screen.getByTestId("maho-channel-status-telegram")).toHaveTextContent("Needs attention");
    expect(screen.getByTestId("maho-channel-status-discord")).toHaveTextContent("Disconnected");
    expect(screen.getByText("Maho HQ")).toBeInTheDocument();
    expect(screen.getByText("ferryx")).toBeInTheDocument();

    const telegramSwitch = screen.getByTestId("maho-channel-route-telegram");
    expect(telegramSwitch).toHaveAttribute("aria-checked", "false");
    fireEvent.click(telegramSwitch);

    await waitFor(() => expect(toggleChannel).toHaveBeenCalledWith("hub:telegram", true));
    expect(screen.getByTestId("maho-channel-route-telegram")).toHaveAttribute("aria-checked", "true");

    fireEvent.click(screen.getByTestId("maho-channels-settings-btn"));
    expect(onOpenSettings).toHaveBeenCalledTimes(1);
  });

  it("dispatches OPEN_SETTINGS_EVENT by default when onOpenSettings is omitted", async () => {
    const settingsEvents: unknown[] = [];
    const listener = (event: Event) => settingsEvents.push((event as CustomEvent).detail);
    window.addEventListener(OPEN_SETTINGS_EVENT, listener);
    try {
      render(<MahoChannelsPanel listChannels={async () => sampleChannels} />);
      await screen.findByTestId("maho-channel-row-slack");
      fireEvent.click(screen.getByTestId("maho-channels-settings-btn"));
      expect(settingsEvents).toEqual([{ section: "remote" }]);
    } finally {
      window.removeEventListener(OPEN_SETTINGS_EVENT, listener);
    }
  });

  it("mounts cleanly inside MahoBrowserSidebar when activeDrawerPanel is channels", async () => {
    const store = createBrowserStore({ storage: null, now: () => 100 });
    render(
      <MahoBrowserSidebar
        store={store}
        activeDrawerPanel="channels"
        channelsContent={<MahoChannelsPanel listChannels={async () => sampleChannels} />}
      />,
    );

    expect(screen.getByTestId("maho-sidebar-channels-slot")).toBeInTheDocument();
    expect(await screen.findByTestId("maho-channel-row-slack")).toBeInTheDocument();
  });
});

describe("browserParityIpc channels bridge", () => {
  it("strips any unexpected token/secret properties from backend channel payloads", async () => {
    tauriMocks.isTauri.mockReturnValue(true);
    tauriMocks.invoke.mockResolvedValueOnce([
      {
        id: "hub:slack",
        provider: "slack",
        name: "Slack",
        status: "online",
        statusDetail: "Connected",
        workspaceLabel: "Acme",
        projectLabel: "web",
        browserRoutingEnabled: true,
        botToken: "xoxb-secret-should-never-appear",
        token: "secret-token",
      },
    ]);

    const channels = await listBrowserChannels();
    expect(tauriMocks.invoke).toHaveBeenCalledWith(BROWSER_PARITY_COMMANDS.channelsList);
    expect(channels).toHaveLength(1);
    expect(JSON.stringify(channels)).not.toContain("xoxb-secret");
    expect(JSON.stringify(channels)).not.toContain("secret-token");
  });

  it("falls back to cmd_supervisor_snapshot when cmd_browser_channels_list is unregistered (structured or Tauri v2 string)", async () => {
    tauriMocks.isTauri.mockReturnValue(true);
    tauriMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === BROWSER_PARITY_COMMANDS.channelsList) {
        throw "Command cmd_browser_channels_list not found";
      }
      if (cmd === BROWSER_PARITY_COMMANDS.supervisorSnapshot) {
        return {
          hub: {
            available: true,
            running: true,
            holderLabel: "Mac Studio",
            messengers: [
              { id: "slack", buttons: true, maxText: 3900 },
              { id: "discord", buttons: true, maxText: 2000 },
            ],
            slack: {
              configured: true,
              running: true,
            },
            telegram: {
              configured: true,
              owner: true,
              running: true,
              polling: true,
              conflict: null,
              lastError: null,
              uncertainOutbox: 0,
            },
          },
          lanes: [],
          watched: [],
          actions: [],
        };
      }
      return null;
    });

    const channels = await listBrowserChannels();
    expect(channels.find((item) => item.provider === "slack")?.status).toBe("online");
    expect(channels.find((item) => item.provider === "telegram")?.status).toBe("online");
    // Discord is built-in in `messengers` only (no configured channel state) -> stays disconnected.
    expect(channels.find((item) => item.provider === "discord")?.status).toBe("disconnected");
  });

  it("persists local routing toggles when outside Tauri", async () => {
    const updated = await toggleBrowserChannel("hub:discord", true);
    expect(updated.browserRoutingEnabled).toBe(true);
    const listed = await listBrowserChannels();
    expect(listed.find((item) => item.id === "hub:discord")?.browserRoutingEnabled).toBe(true);
  });
});
