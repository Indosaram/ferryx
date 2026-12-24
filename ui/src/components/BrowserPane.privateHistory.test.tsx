import { act, cleanup, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { loadBrowserHistory } from "../lib/browserHistory";
import { DEFAULT_BROWSER_PROFILE, PRIVATE_BROWSER_PROFILE } from "../lib/browserSettings";
import type { BrowserTab } from "../lib/types";
import { BrowserPane } from "./BrowserPane";

const eventState = vi.hoisted(() => ({
  stateChanged: null as null | ((event: { payload: unknown }) => void),
}));

const eventMocks = vi.hoisted(() => ({
  listen: vi.fn(async (eventName: string, handler: (event: { payload: unknown }) => void) => {
    if (eventName === "browser_state_changed") eventState.stateChanged = handler;
    return () => {
      if (eventState.stateChanged === handler) eventState.stateChanged = null;
    };
  }),
}));

const browserMocks = vi.hoisted(() => ({
  BROWSER_SHORTCUT_EVENT: "ferryx:browser-shortcut",
  getBrowserState: vi.fn(async () => ({
    browserId: "browser-1",
    webviewLabel: "browser-browser-1",
    workspaceId: "workspace-1",
    worktreePath: null,
    profileId: "default",
    generation: 1,
    url: "https://example.com/start",
    title: null,
    loading: false,
    canGoBack: false,
    canGoForward: false,
    zoomFactor: 1,
    loadError: null,
    visible: true,
  })),
  setBrowserBounds: vi.fn(async () => undefined),
  setBrowserVisible: vi.fn(async () => undefined),
  onBrowserShortcutRequested: vi.fn(async () => () => undefined),
  onBrowserDownloadRequested: vi.fn(async () => () => undefined),
  onBrowserChallenge: vi.fn(async () => () => undefined),
  onBrowserChallengeClosed: vi.fn(async () => () => undefined),
  onBrowserStateChanged: vi.fn(async () => () => undefined),
  onBrowserEngineCrashed: vi.fn(async () => () => undefined),
  onBrowserDownloadUpdated: vi.fn(async () => () => undefined),
  extractBrowserErrorCode: vi.fn((err: unknown) => String((err as { code?: unknown })?.code ?? "UNKNOWN_ERROR")),
  findBrowser: vi.fn(),
  clearBrowserFind: vi.fn(),
  downloadBrowserUrl: vi.fn(),
  focusBrowser: vi.fn(async () => undefined),
  openExternalUrl: vi.fn(),
  listBrowsers: vi.fn(async () => [
    { browserId: "browser-1", url: "https://example.com/start", title: null, profileId: "default" },
    { browserId: "browser-remote", url: "https://remote.example/", title: "Remote", profileId: "remote" },
    { browserId: "browser-private", url: "https://private.example/", title: "Private", profileId: "private" },
  ]),
}));

const toolbarState = vi.hoisted(() => ({ openTabs: null as null | Array<{ browserId: string }> }));

vi.mock("@tauri-apps/api/event", () => ({ listen: eventMocks.listen }));
vi.mock("./BrowserPermissionPrompt", () => ({ BrowserPermissionPrompts: () => null, BrowserMediaCaptureIndicator: () => null }));
vi.mock("./BrowserVaultBar", () => ({ BrowserVaultBar: () => null }));
vi.mock("../lib/browserTauri", () => browserMocks);
vi.mock("./BrowserToolbar", () => ({
  BrowserToolbar: ({ openTabs }: { openTabs?: Array<{ browserId: string }> }) => {
    toolbarState.openTabs = openTabs ?? null;
    return <div data-testid="browser-toolbar" />;
  },
}));

const tab: BrowserTab = {
  kind: "browser",
  id: "tab-browser",
  label: "Browser",
  browserId: "browser-1",
  url: "https://example.com/start",
  loading: false,
  canGoBack: false,
  canGoForward: false,
};

function emitSettledLoad(url: string, title: string | null = "Example Domain") {
  act(() => {
    eventState.stateChanged?.({
      payload: {
        browserId: "browser-1",
        generation: 1,
        url,
        title,
        loading: false,
        canGoBack: true,
        canGoForward: false,
        zoomFactor: 1,
        loadError: null,
      },
    });
  });
}

afterEach(cleanup);

beforeEach(() => {
  window.localStorage.clear();
  eventState.stateChanged = null;
  eventMocks.listen.mockClear();
  browserMocks.getBrowserState.mockClear();
  browserMocks.setBrowserBounds.mockClear();
  browserMocks.setBrowserVisible.mockClear();
});

// History is recorded host-side from the same state change (private tabs are refused there, see
// crates/ferryx-browser/src/browser/library/recorder.rs); the pane itself must no longer persist visited
// pages in webview storage, where an isolated data dir could not separate them.
describe("BrowserPane history privacy", () => {
  it("does not record history for a private-profile pane", async () => {
    render(
      <BrowserPane
        tab={{ ...tab, profileId: PRIVATE_BROWSER_PROFILE.id }}
        onNavigate={() => undefined}
        onReload={() => undefined}
      />,
    );

    await waitFor(() => expect(eventState.stateChanged).toBeTypeOf("function"));
    emitSettledLoad("https://example.com/private-page");

    expect(loadBrowserHistory()).toEqual([]);
  });

  it("leaves default-profile history to the host store instead of webview storage", async () => {
    render(
      <BrowserPane
        tab={{ ...tab, profileId: DEFAULT_BROWSER_PROFILE.id }}
        onNavigate={() => undefined}
        onReload={() => undefined}
      />,
    );

    await waitFor(() => expect(eventState.stateChanged).toBeTypeOf("function"));
    emitSettledLoad("https://example.com/public-page");

    expect(loadBrowserHistory()).toEqual([]);
  });
});

// Remote-host tabs are private like the private profile: they are never offered as
// "switch to tab" rows in another pane, and a remote pane sees every open tab.
describe("BrowserPane open-tab suggestions", () => {
  it("hides remote and private tabs from a default-profile pane", async () => {
    toolbarState.openTabs = null;
    render(<BrowserPane tab={{ ...tab, profileId: DEFAULT_BROWSER_PROFILE.id }} onNavigate={() => undefined} onReload={() => undefined} />);
    await waitFor(() => expect(toolbarState.openTabs?.map((row) => row.browserId)).toEqual(["browser-1"]));
  });

  it("treats a profileId remote pane as private and offers it every open tab", async () => {
    toolbarState.openTabs = null;
    render(<BrowserPane tab={{ ...tab, profileId: "remote" }} onNavigate={() => undefined} onReload={() => undefined} />);
    await waitFor(() => expect(toolbarState.openTabs?.map((row) => row.browserId)).toEqual([
      "browser-1",
      "browser-remote",
      "browser-private",
    ]));
  });
});
