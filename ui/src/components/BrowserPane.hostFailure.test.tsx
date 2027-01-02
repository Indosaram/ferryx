import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { BROWSER_ENGINE_CHANGED_EVENT } from "../lib/browserExtensions";
import type { BrowserTab } from "../lib/types";
import { markBrowserSessionFailure } from "../state/browserSessionFailures";
import { browserStore } from "../state/browserStore";
import { BrowserPane } from "./BrowserPane";

type Handler = (event: { payload: unknown }) => void;
const events = vi.hoisted(() => ({ handlers: new Map<string, Handler>() }));

const coreMocks = vi.hoisted(() => ({
  invoke: vi.fn(async (cmd: string) => {
    if (cmd === "cmd_browser_engine_offscreen") return false;
    if (cmd === "cmd_browser_engine_draws_chrome") return false;
    if (cmd === "cmd_browser_downloads_list") return [];
    throw new Error(`unmocked command ${cmd}`);
  }),
}));

const browserMocks = vi.hoisted(() => ({
  setBrowserBounds: vi.fn(async () => undefined),
  setBrowserVisible: vi.fn(async (_browserId: string, _visible: boolean) => undefined),
  onBrowserShortcutRequested: vi.fn(async () => () => undefined),
  onBrowserDownloadRequested: vi.fn(async () => () => undefined),
  openExternalUrl: vi.fn(async () => undefined),
  ensureBrowser: vi.fn(async (request: { browserId: string }) => ({ browserId: request.browserId })),
  installBrowserEngineBundledFirst: vi.fn(async () => ({ state: "installed" as const, version: "156.2.0-ferryx.3" })),
  BROWSER_SHORTCUT_EVENT: "ferryx:browser-shortcut",
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: coreMocks.invoke, isTauri: () => true }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, handler: Handler) => {
    events.handlers.set(name, handler);
    return () => events.handlers.delete(name);
  }),
}));
vi.mock("./BrowserPermissionPrompt", () => ({ BrowserPermissionPrompts: () => null, BrowserMediaCaptureIndicator: () => null }));
vi.mock("./BrowserChallengeBar", () => ({ BrowserChallengeBar: () => null }));
vi.mock("./BrowserVaultBar", () => ({ BrowserVaultBar: () => null }));
vi.mock("./BrowserToolbar", () => ({ BrowserToolbar: () => <div data-testid="browser-toolbar" /> }));
// Like the toolbar, the Chromium tab's pane tools subscribe to browser_state_changed, which this
// file's one-handler-per-event `listen` mock reserves for the pane under test.
vi.mock("./browser/BrowserEngineChromeTools", () => ({ BrowserEngineChromeTools: () => null }));
vi.mock("../lib/browserTauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/browserTauri")>();
  return { ...actual, ...browserMocks };
});

const tab: BrowserTab = {
  kind: "browser",
  id: "tab-browser",
  label: "Browser",
  browserId: "browser-1",
  url: "https://example.test/",
  loading: false,
  canGoBack: false,
  canGoForward: false,
};

function state(overrides: Record<string, unknown>) {
  return {
    browserId: "browser-1",
    generation: 2,
    url: "https://example.test/",
    title: null,
    loading: false,
    canGoBack: false,
    canGoForward: false,
    zoomFactor: 1,
    loadError: null,
    ...overrides,
  };
}

async function fire(name: string, payload: unknown) {
  await waitFor(() => expect(events.handlers.has(name)).toBe(true));
  act(() => events.handlers.get(name)?.({ payload }));
}

afterEach(cleanup);
beforeEach(() => {
  events.handlers.clear();
  window.localStorage.clear();
  browserStore.reset();
  browserMocks.ensureBrowser.mockClear();
  browserMocks.installBrowserEngineBundledFirst.mockReset();
  browserMocks.installBrowserEngineBundledFirst.mockResolvedValue({ state: "installed", version: "156.2.0-ferryx.3" });
});

describe("BrowserPane host failure states", () => {
  it("names the failure from loadErrorCode and hides the stale page view", async () => {
    render(<BrowserPane tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);
    await fire("browser_state_changed", state({ loadError: "Could not connect to the server.", loadErrorCode: "connection-refused" }));
    const panel = await screen.findByTestId("browser-load-error");
    expect(panel).toHaveAttribute("data-load-error-code", "connection-refused");
    expect(panel).toHaveTextContent("The site refused to connect");
    expect(panel.querySelector("[role='alert'] > span")).not.toHaveTextContent("Could not connect to the server.");
    expect(within(panel).getByTestId("error-detail")).toHaveTextContent("Could not connect to the server.");
    expect(browserMocks.setBrowserVisible).toHaveBeenLastCalledWith("browser-1", false);
  });

  it("names the address that failed, not the page still on screen, and opens that one externally", async () => {
    render(<BrowserPane tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);
    await fire("browser_state_changed", state({ loadErrorCode: "dns", failedUrl: "https://down.invalid/next" }));
    const panel = await screen.findByTestId("browser-load-error");
    expect(panel).toHaveTextContent("https://down.invalid/next");
    fireEvent.click(screen.getByTestId("browser-load-error-open-external"));
    expect(browserMocks.openExternalUrl).toHaveBeenLastCalledWith("https://down.invalid/next");

    await fire("browser_state_changed", state({ loadErrorCode: "dns" }));
    expect(screen.getByTestId("browser-load-error")).toHaveTextContent("https://example.test/");
  });

  it("forgets the previous tab's failed address when the pane shows another tab", async () => {
    const view = render(<BrowserPane tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);
    await fire("browser_state_changed", state({ loadErrorCode: "dns", failedUrl: "https://down.invalid/next" }));
    expect(await screen.findByTestId("browser-load-error")).toHaveTextContent("https://down.invalid/next");

    const second: BrowserTab = { ...tab, id: "tab-browser-2", browserId: "browser-2", url: "https://second.test/", loadError: "Second failed" };
    view.rerender(<BrowserPane tab={second} onNavigate={() => undefined} onReload={() => undefined} />);
    const panel = await screen.findByTestId("browser-load-error");
    expect(panel).toHaveTextContent("https://second.test/");
    expect(panel).not.toHaveTextContent("down.invalid");
    fireEvent.click(screen.getByTestId("browser-load-error-open-external"));
    expect(browserMocks.openExternalUrl).toHaveBeenLastCalledWith("https://second.test/");
  });

  it("shows the panel for a code without a message and falls back for an unknown code", async () => {
    render(<BrowserPane tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);
    await fire("browser_state_changed", state({ loadErrorCode: "timeout" }));
    expect(await screen.findByTestId("browser-load-error")).toHaveTextContent("The site took too long to respond");
    await fire("browser_state_changed", state({ loadError: "Weird failure", loadErrorCode: "brand-new-code" }));
    const panel = screen.getByTestId("browser-load-error");
    expect(panel).toHaveTextContent("This page could not be loaded");
    expect(panel.querySelector("[role='alert'] > span")).not.toHaveTextContent("Weird failure");
    expect(within(panel).getByTestId("error-detail")).toHaveTextContent("Weird failure");
    await fire("browser_state_changed", state({}));
    expect(screen.queryByTestId("browser-load-error")).toBeNull();
  });

  it("shows CEF auto-provisioning progress overlay during manual recovery and reopens after install", async () => {
    let finishInstall: (value: { state: "installed"; version: string }) => void = () => undefined;
    browserMocks.installBrowserEngineBundledFirst.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          finishInstall = resolve;
        }),
    );
    const engineChanged = vi.fn();
    window.addEventListener(BROWSER_ENGINE_CHANGED_EVENT, engineChanged);
    try {
      render(<BrowserPane tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);
      act(() => markBrowserSessionFailure(browserStore, "browser-1", "BROWSER_HOST_UNAVAILABLE"));

      fireEvent.click(await screen.findByTestId("browser-session-install-cef"));
      // Bootstrapping progress renders ahead of the error overlay immediately.
      const bootstrapping = await screen.findByTestId("browser-engine-bootstrapping");
      expect(bootstrapping).toHaveTextContent("Preparing Chromium (CEF) browser engine…");
      expect(screen.getByRole("progressbar")).not.toHaveAttribute("aria-valuenow");

      await fire("browser_engine_install_progress", { receivedBytes: 50, totalBytes: 200 });
      expect(screen.getByTestId("browser-engine-bootstrapping")).toHaveTextContent("Downloading Chromium (CEF) browser engine… 25%");
      expect(screen.getByRole("progressbar")).toHaveAttribute("aria-valuenow", "25");

      // Download complete switches back to indeterminate while verifying and unpacking.
      await fire("browser_engine_install_progress", { receivedBytes: 200, totalBytes: 200 });
      expect(screen.getByTestId("browser-engine-bootstrapping")).toHaveTextContent("Installing Chromium (CEF) browser engine…");
      expect(screen.getByRole("progressbar")).not.toHaveAttribute("aria-valuenow");

      await act(async () => finishInstall({ state: "installed", version: "156.2.0-ferryx.3" }));
      await waitFor(() => expect(screen.queryByTestId("browser-engine-bootstrapping")).toBeNull());
      expect(engineChanged).toHaveBeenCalledTimes(1);
      expect(browserMocks.ensureBrowser).toHaveBeenCalledWith(expect.objectContaining({ browserId: "browser-1" }));
      expect(screen.queryByTestId("browser-session-error")).toBeNull();
    } finally {
      window.removeEventListener(BROWSER_ENGINE_CHANGED_EVENT, engineChanged);
    }
  });

  it("reports an error without reopening when Chromium (CEF) install resolves as notInstalled", async () => {
    browserMocks.installBrowserEngineBundledFirst.mockResolvedValueOnce({ state: "notInstalled" } as never);
    render(<BrowserPane tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);
    act(() => markBrowserSessionFailure(browserStore, "browser-1", "BROWSER_HOST_UNAVAILABLE"));

    await act(async () => {
      fireEvent.click(await screen.findByTestId("browser-session-install-cef"));
    });

    expect(await screen.findByTestId("browser-pane-alert")).toHaveTextContent("Install Chromium engine failed");
    expect(browserMocks.ensureBrowser).not.toHaveBeenCalled();
    expect(screen.getByTestId("browser-session-error")).toBeInTheDocument();
  });

  it("reports a Chromium crash, then offers Reload once restarts gave up", async () => {
    const onReload = vi.fn();
    render(<BrowserPane tab={{ ...tab, engine: "chromium" }} onNavigate={() => undefined} onReload={onReload} />);
    await fire("browser_engine_crashed", { profile: "default", tabs: [{ browserId: "other", url: "x" }], willRetry: false });
    expect(screen.queryByTestId("browser-engine-crashed")).toBeNull();
    await fire("browser_engine_crashed", { profile: "default", tabs: [{ browserId: "browser-1", url: tab.url }], willRetry: true });
    expect(await screen.findByTestId("browser-engine-crashed")).toHaveTextContent("Restoring this tab");
    expect(screen.queryByTestId("browser-engine-crashed-reload")).toBeNull();
    await fire("browser_engine_crashed", { profile: "default", tabs: [{ browserId: "browser-1", url: tab.url }], willRetry: false });
    fireEvent.click(await screen.findByTestId("browser-engine-crashed-reload"));
    expect(onReload).toHaveBeenCalledOnce();
    expect(screen.queryByTestId("browser-engine-crashed")).toBeNull();
  });

  it("clears the crash notice when the restarted engine reports the tab again", async () => {
    render(<BrowserPane tab={{ ...tab, engine: "chromium" }} onNavigate={() => undefined} onReload={() => undefined} />);
    await fire("browser_engine_crashed", { profile: "default", tabs: [{ browserId: "browser-1", url: tab.url }], willRetry: true });
    await screen.findByTestId("browser-engine-crashed");
    await fire("browser_state_changed", state({ engine: "chromium" }));
    expect(screen.queryByTestId("browser-engine-crashed")).toBeNull();
  });

  it.each([
    ["a workspace pane with no Browser-mode row", false],
    ["a pane whose Browser-mode row failed", true],
  ])("shows a session the host ended in %s with a Reopen that recreates it", async (_, withRow) => {
    if (withRow) browserStore.upsertTab({ browserId: "browser-1", url: tab.url });
    render(<BrowserPane tab={{ ...tab, profileId: "work", worktreePath: "/repo/wt" }} onNavigate={() => undefined} onReload={() => undefined} />);
    act(() => markBrowserSessionFailure(browserStore, "browser-1", "BROWSER_CREATE_FAILED"));

    const notice = await screen.findByTestId("browser-session-error");
    expect(notice).toHaveAttribute("data-error-code", "BROWSER_CREATE_FAILED");
    expect(browserMocks.setBrowserVisible).toHaveBeenLastCalledWith("browser-1", false);

    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Reopen tab" })); });
    expect(browserMocks.ensureBrowser).toHaveBeenCalledWith(expect.objectContaining({
      browserId: "browser-1", url: tab.url, profile: "work", worktreePath: "/repo/wt", visible: false,
    }));
    await waitFor(() => expect(screen.queryByTestId("browser-session-error")).toBeNull());
    if (withRow) expect(browserStore.getState().tabs["browser-1"].hydrationError).toBeUndefined();
  });

  it("reopens in the pane's workspace", async () => {
    render(<BrowserPane tab={tab} workspaceId="ws-1" onNavigate={() => undefined} onReload={() => undefined} />);
    act(() => markBrowserSessionFailure(browserStore, "browser-1", "BROWSER_CREATE_FAILED"));
    await act(async () => { fireEvent.click(await screen.findByRole("button", { name: "Reopen tab" })); });
    expect(browserMocks.ensureBrowser).toHaveBeenCalledWith(expect.objectContaining({
      browserId: "browser-1", workspaceId: "ws-1",
    }));
  });

  it("keeps the notice and names the failure when the reopen fails", async () => {
    browserMocks.ensureBrowser.mockRejectedValueOnce({ code: "BROWSER_HOST_UNAVAILABLE" });
    render(<BrowserPane tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);
    act(() => markBrowserSessionFailure(browserStore, "browser-1", "BROWSER_CREATE_FAILED"));
    await act(async () => { fireEvent.click(await screen.findByRole("button", { name: "Reopen tab" })); });

    expect(await screen.findByTestId("browser-pane-alert")).toHaveTextContent("Reopen tab failed");
    expect(screen.getByTestId("browser-session-error")).toBeInTheDocument();
  });
});
