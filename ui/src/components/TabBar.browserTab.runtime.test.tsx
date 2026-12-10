import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { newBrowserTabUrl, saveBrowserSettings } from "../lib/browserSettings";
import type { WorkspaceServices } from "../state/workspaceStore";
import { useWorkspaceStore } from "../state/workspaceStore";
import { TerminalSplitView } from "./TerminalSplitView";

const browserMocks = vi.hoisted(() => ({
  BROWSER_SHORTCUT_EVENT: "ferryx:browser-shortcut",
  createBrowser: vi.fn(),
  setBrowserBounds: vi.fn(async () => undefined),
  setBrowserVisible: vi.fn(async () => undefined),
  closeBrowser: vi.fn(async () => undefined),
  navigateBrowser: vi.fn(async () => undefined),
  reloadBrowser: vi.fn(async () => undefined),
  onBrowserShortcutRequested: vi.fn(async () => () => undefined),
  onBrowserDownloadRequested: vi.fn(async () => () => undefined),
  onBrowserDownloadUpdated: vi.fn(async () => () => undefined),
  onBrowserElementPicked: vi.fn(async () => () => undefined),
  // BrowserPane's challenge bar and engine-crash bar subscribe on mount.
  onBrowserChallenge: vi.fn(async () => () => undefined),
  onBrowserChallengeClosed: vi.fn(async () => () => undefined),
  onBrowserEngineCrashed: vi.fn(async () => () => undefined),
  onBrowserStateChanged: vi.fn(async () => () => undefined),
  getBrowserSnapshotCapability: vi.fn(async () => ({ supported: false, formats: [], pick: false })),
  getBrowserState: vi.fn(async () => undefined),
  focusBrowser: vi.fn(async () => undefined),
  goBackBrowser: vi.fn(async () => undefined),
  goForwardBrowser: vi.fn(async () => undefined),
  setBrowserZoom: vi.fn(async () => 1.0),
  openBrowserDevtools: vi.fn(async () => undefined),
  injectBrowserElementPicker: vi.fn(async () => undefined),
  removeBrowserElementPicker: vi.fn(async () => undefined),
  finishBrowserElementPick: vi.fn(async () => ({
    session_id: "browser-1",
    timestamp_ms: Date.now(),
    screenshot_png_base64: "",
    dom_elements: [],
  })),
  deliverDesignFeedback: vi.fn(async () => ({ pngPath: "", prompt: "", bytesWritten: 0 })),
  findBrowser: vi.fn(async () => ({ matchCount: 0, found: false })),
  clearBrowserFind: vi.fn(async () => undefined),
  downloadBrowserUrlWithSession: vi.fn(async () => ({
    id: "dl-1",
    url: "",
    filePath: "",
    status: "completed" as const,
    receivedBytes: 0,
    createdAtMs: 0,
    updatedAtMs: 0,
  })),
  openExternalUrl: vi.fn(async () => undefined),
  extractBrowserErrorCode: vi.fn(() => "UNKNOWN_ERROR"),
}));

const nativeMenu = vi.hoisted(() => ({
  lastCall: null as null | { items: Array<Record<string, unknown>>; onAction: (id: string) => void },
}));

vi.mock("../lib/nativeMenu", () => ({
  openNativePopupMenu: vi.fn(
    async (
      _command: string,
      items: Array<Record<string, unknown>>,
      _position: { x: number; y: number },
      onAction: (id: string) => void,
    ) => {
      nativeMenu.lastCall = { items, onAction };
      return () => undefined;
    },
  ),
}));

function clickNativeMenuItem(id: string) {
  if (!nativeMenu.lastCall) throw new Error("native menu was not opened");
  nativeMenu.lastCall.onAction(id);
}

vi.mock("../lib/browserTauri", () => browserMocks);

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ startDragging: vi.fn() }),
}));

const services: WorkspaceServices = {
  ensureTerminalEvents: vi.fn(async () => undefined),
  spawnTerminal: vi.fn(async () => "backend-unused"),
  getTerminalCwd: vi.fn(async () => null),
  closeTerminal: vi.fn(async () => undefined),
  waitForTerminalExit: vi.fn(async () => undefined),
};

function Harness() {
  const store = useWorkspaceStore({ workspaceId: "workspace-1", services });
  return (
    <TerminalSplitView
      layout={store.state.layout}
      sessions={store.state.sessions}
      onActivateTab={store.activateTab}
      onCloseTab={(tabId) => {
        void store.closeTab(tabId);
      }}
      onAddTab={() => undefined}
      onAddBrowserTab={(url, profileId) => {
        void store.createBrowserTab(url ?? newBrowserTabUrl(), undefined, { profileId });
      }}
    />
  );
}

afterEach(() => {
  cleanup();
  localStorage.clear();
  nativeMenu.lastCall = null;
});

describe("New Browser Tab click creates visible browser content", () => {
  beforeEach(() => {
    localStorage.clear();
    browserMocks.createBrowser.mockReset();
    browserMocks.createBrowser.mockImplementation(async (request: { url: string }) => ({
      browserId: "browser-1",
      webviewLabel: "browser-webview-1",
      workspaceId: "workspace-1",
      worktreePath: null,
      profileId: "default",
      generation: 1,
      url: request.url,
      title: null,
      loading: false,
      canGoBack: false,
      canGoForward: false,
      zoomFactor: 1,
      loadError: null,
      visible: true,
    }));
  });

  it("shows a browser tab and viewport for the configured homepage", async () => {
    saveBrowserSettings({ homePage: "https://example.com/start" });
    render(<Harness />);

    fireEvent.click(screen.getByRole("button", { name: "New tab" }));
    clickNativeMenuItem("new-browser");

    await waitFor(() => {
      expect(browserMocks.createBrowser).toHaveBeenCalledWith(
        expect.objectContaining({ url: "https://example.com/start" }),
      );
    });
    expect(screen.getByRole("tab", { name: /Browser/i })).toBeInTheDocument();
    expect(screen.getByTestId("browser-viewport")).toBeInTheDocument();
    expect(screen.getByDisplayValue("https://example.com/start")).toBeInTheDocument();
  });

  it("shows a browser tab and viewport for a blank homepage", async () => {
    render(<Harness />);

    fireEvent.click(screen.getByRole("button", { name: "New tab" }));
    clickNativeMenuItem("new-browser");

    await waitFor(() => {
      expect(browserMocks.createBrowser).toHaveBeenCalledWith(expect.objectContaining({ url: "about:blank" }));
    });
    expect(screen.getByRole("tab", { name: /Browser/i })).toBeInTheDocument();
    expect(screen.getByTestId("browser-viewport")).toBeInTheDocument();
    expect(screen.getByDisplayValue("about:blank")).toBeInTheDocument();
  });
});
