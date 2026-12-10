import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
const listen = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen }));

import { DEFAULT_BROWSER_SETTINGS, loadBrowserSettings, saveBrowserSettings } from "./browserSettings";
import {
  applySyncedBrowserSettings,
  browserSyncErrorText,
  startBrowserSyncBridge,
  SYNCED_BROWSER_SETTING_KEYS,
  syncedSpacesFrom,
} from "./browserSync";
import { createDefaultBrowserState, DEFAULT_SPACE_ID, type BrowserStoreTab } from "../state/browserStore";

function tab(browserId: string, url: string, extra: Partial<BrowserStoreTab> = {}): BrowserStoreTab {
  return {
    browserId,
    spaceId: DEFAULT_SPACE_ID,
    url,
    title: browserId,
    section: "today",
    order: 0,
    lastActiveAt: 0,
    ...extra,
  } as BrowserStoreTab;
}

describe("syncedSpacesFrom", () => {
  it("lists web tabs per Space in order and leaves private and non-web tabs out", () => {
    const state = {
      ...createDefaultBrowserState(),
      tabs: {
        b: tab("b", "https://b.example/", { order: 1, section: "pinned" }),
        a: tab("a", "https://a.example/", { order: 0 }),
        secret: tab("secret", "https://private.example/", { private: true }),
        local: tab("local", "file:///Users/me/notes.html"),
      },
    };
    const [space] = syncedSpacesFrom(state);
    expect(space.id).toBe(DEFAULT_SPACE_ID);
    expect(space.tabs).toEqual([
      { url: "https://a.example/", title: "a", section: "today" },
      { url: "https://b.example/", title: "b", section: "pinned" },
    ]);
  });
});

describe("applySyncedBrowserSettings", () => {
  beforeEach(() => localStorage.clear());

  it("applies only the synced keys that differ and reports whether it changed anything", () => {
    saveBrowserSettings({ homePage: "https://old.example/" });
    expect(applySyncedBrowserSettings({ homePage: "https://new.example/", defaultProfileId: "work" })).toBe(true);
    const settings = loadBrowserSettings();
    expect(settings.homePage).toBe("https://new.example/");
    expect(settings.defaultProfileId).toBe(DEFAULT_BROWSER_SETTINGS.defaultProfileId);
    expect(applySyncedBrowserSettings({ homePage: "https://new.example/" })).toBe(false);
  });

  it("never syncs device-local profiles", () => {
    expect(SYNCED_BROWSER_SETTING_KEYS).not.toContain("profiles");
    expect(SYNCED_BROWSER_SETTING_KEYS).not.toContain("defaultProfileId");
  });
});

describe("startBrowserSyncBridge", () => {
  beforeEach(() => {
    localStorage.clear();
    invoke.mockReset();
    listen.mockReset();
    listen.mockResolvedValue(() => {});
  });
  afterEach(() => vi.useRealTimers());

  it("publishes settings and tabs at start and applies the synced settings it gets back", async () => {
    invoke.mockImplementation(async (command: string) =>
      command === "cmd_browser_sync_publish_settings" ? { searchEngine: "brave" } : undefined,
    );
    const dispose = startBrowserSyncBridge();
    await vi.waitFor(() => expect(loadBrowserSettings().searchEngine).toBe("brave"));
    const commands = invoke.mock.calls.map(([command]) => command);
    expect(commands).toContain("cmd_browser_sync_publish_tabs");
    const publish = invoke.mock.calls.find(([command]) => command === "cmd_browser_sync_publish_settings");
    expect(publish?.[1]).toMatchObject({ defaults: { searchEngine: DEFAULT_BROWSER_SETTINGS.searchEngine } });
    dispose();
  });

  it("reports a host failure instead of throwing", async () => {
    invoke.mockImplementation(() => {
      throw new Error("not in Tauri");
    });
    const onError = vi.fn();
    const dispose = startBrowserSyncBridge(onError);
    await vi.waitFor(() => expect(onError).toHaveBeenCalled());
    dispose();
  });
});

describe("browserSyncErrorText", () => {
  it("names known codes in plain words and keeps unknown codes identifiable", () => {
    expect(browserSyncErrorText("SYNC_NEEDS_KEY")).toMatch(/sync key/);
    expect(browserSyncErrorText("SOMETHING_ELSE")).toBe("SOMETHING_ELSE");
  });
});
