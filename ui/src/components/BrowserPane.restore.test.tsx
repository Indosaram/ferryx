import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { saveBrowserSettings } from "../lib/browserSettings";
import type { BrowserState, BrowserTab } from "../lib/types";
import { hydrateGlobalBrowserStore, resetGlobalBrowserHydration } from "../state/browserSessionHydration";
import { browserStore } from "../state/browserStore";
import { BrowserPane } from "./BrowserPane";

function browserState(browserId: string, url: string): BrowserState {
  return {
    browserId,
    webviewLabel: `browser-${browserId}`,
    workspaceId: null,
    worktreePath: null,
    profileId: "default",
    generation: 1,
    url,
    title: "",
    loading: false,
    canGoBack: false,
    canGoForward: false,
    zoomFactor: 1,
    loadError: null,
    visible: false,
    engine: "system",
  };
}

const browserMocks = vi.hoisted(() => ({
  ensureBrowser: vi.fn(),
  listBrowsers: vi.fn(async () => []),
  setBrowserBounds: vi.fn(async () => undefined),
  setBrowserVisible: vi.fn(async () => undefined),
  onBrowserShortcutRequested: vi.fn(async () => () => undefined),
  onBrowserDownloadRequested: vi.fn(async () => () => undefined),
  onBrowserDownloadUpdated: vi.fn(async () => () => undefined),
}));

vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => undefined) }));
vi.mock("./BrowserToolbar", () => ({ BrowserToolbar: () => <div data-testid="browser-toolbar" /> }));
vi.mock("./BrowserPermissionPrompt", () => ({ BrowserPermissionPrompts: () => null, BrowserMediaCaptureIndicator: () => null }));
vi.mock("./BrowserVaultBar", () => ({ BrowserVaultBar: () => null }));
vi.mock("../lib/browserTauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/browserTauri")>();
  return { ...actual, ...browserMocks };
});

function paneTab(browserId: string, url: string): BrowserTab {
  return { kind: "browser", id: `tab-${browserId}`, label: browserId, browserId, url };
}

afterEach(cleanup);

beforeEach(() => {
  window.localStorage.clear();
  saveBrowserSettings({ restoreTabsOnLaunch: true });
  resetGlobalBrowserHydration();
  browserMocks.ensureBrowser.mockReset();
  browserMocks.ensureBrowser.mockImplementation(async (request: { browserId: string; url: string }) =>
    browserState(request.browserId, request.url));
  browserMocks.listBrowsers.mockClear();
});

describe("BrowserPane restore on show", () => {
  it("restores a visible tab once when the store suspends it after the pane mounted", async () => {
    browserStore.upsertTab({ browserId: "b1", url: "https://b1.test/" });
    render(<BrowserPane tab={paneTab("b1", "https://b1.test/")} visible onNavigate={vi.fn()} onReload={vi.fn()} />);
    expect(browserMocks.ensureBrowser).not.toHaveBeenCalled();

    await act(async () => {
      await hydrateGlobalBrowserStore(browserStore);
    });

    await waitFor(() => expect(browserStore.getState().tabs.b1.suspended).toBe(false));
    expect(browserMocks.ensureBrowser).toHaveBeenCalledTimes(1);
    expect(browserMocks.ensureBrowser).toHaveBeenCalledWith(expect.objectContaining({ browserId: "b1", visible: false }));
  });

  it("offers Retry after a failed restore and clears the alert once it succeeds", async () => {
    browserStore.upsertTab({ browserId: "b2", url: "https://b2.test/" });
    await hydrateGlobalBrowserStore(browserStore);
    browserMocks.ensureBrowser.mockRejectedValueOnce({ code: "BROWSER_CREATE_FAILED", message: "no engine" });

    render(<BrowserPane tab={paneTab("b2", "https://b2.test/")} visible onNavigate={vi.fn()} onReload={vi.fn()} />);

    const retry = await screen.findByTestId("browser-retry-restore");
    // The recorded failure must not start a second attempt on its own.
    expect(browserMocks.ensureBrowser).toHaveBeenCalledTimes(1);

    await act(async () => {
      fireEvent.click(retry);
    });

    await waitFor(() => expect(screen.queryByTestId("browser-pane-alert")).toBeNull());
    expect(browserMocks.ensureBrowser).toHaveBeenCalledTimes(2);
    expect(browserStore.getState().tabs.b2.suspended).toBe(false);
  });
});
