import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { BrowserTab } from "../lib/types";
import { BrowserPane } from "./BrowserPane";

const eventMocks = vi.hoisted(() => ({
  listen: vi.fn(async () => () => undefined),
}));

const browserMocks = vi.hoisted(() => ({
  BROWSER_SHORTCUT_EVENT: "ferryx:browser-shortcut",
  extractBrowserErrorCode: vi.fn((err: unknown) => {
    if (!err) return "UNKNOWN_ERROR";
    if (typeof err === "object" && "code" in err && typeof (err as { code: unknown }).code === "string") {
      return (err as { code: string }).code;
    }
    return "UNKNOWN_ERROR";
  }),
  getBrowserState: vi.fn(async () => ({
    browserId: "browser-1",
    webviewLabel: "browser-browser-1",
    workspaceId: "workspace-1",
    worktreePath: null,
    profileId: "default" as const,
    generation: 1,
    url: "http://localhost:3000",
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
  onBrowserShortcutRequested: vi.fn(
    async (_listener: (payload: { browserId: string; action: string }) => void) => () => undefined,
  ),
  onBrowserDownloadRequested: vi.fn(async () => () => undefined),
  onBrowserChallenge: vi.fn(async () => () => undefined),
  onBrowserChallengeClosed: vi.fn(async () => () => undefined),
  onBrowserStateChanged: vi.fn(async () => () => undefined),
  onBrowserEngineCrashed: vi.fn(async () => () => undefined),
  onBrowserDownloadUpdated: vi.fn(async () => () => undefined),
  findBrowser: vi.fn(),
  focusAppWebview: vi.fn(async () => undefined),
  clearBrowserFind: vi.fn(),
  downloadBrowserUrl: vi.fn(),
  downloadBrowserUrlWithSession: vi.fn(async () => ({
    id: "dl-1",
    url: "http://localhost:3000/file.zip",
    filePath: "/tmp/file.zip",
    status: "completed" as const,
    receivedBytes: 1024,
    createdAtMs: 1000,
    updatedAtMs: 1000,
  })),
  focusBrowser: vi.fn(async () => undefined),
  goBackBrowser: vi.fn(async () => undefined),
  goForwardBrowser: vi.fn(async () => undefined),
  openExternalUrl: vi.fn(),
}));

vi.mock("@tauri-apps/api/event", () => ({ listen: eventMocks.listen }));
vi.mock("./BrowserPermissionPrompt", () => ({ BrowserPermissionPrompts: () => null, BrowserMediaCaptureIndicator: () => null }));
vi.mock("./BrowserVaultBar", () => ({ BrowserVaultBar: () => null }));
vi.mock("../lib/browserTauri", () => browserMocks);
vi.mock("./BrowserToolbar", () => ({ BrowserToolbar: () => <div data-testid="browser-toolbar" /> }));

const tab: BrowserTab = {
  kind: "browser",
  id: "tab-browser",
  label: "Browser",
  browserId: "browser-1",
  url: "http://localhost:3000",
  loading: false,
  canGoBack: false,
  canGoForward: false,
};

afterEach(cleanup);

describe("BrowserPane native webview lifecycle", () => {
  beforeEach(() => {
    window.localStorage.clear();
    eventMocks.listen.mockClear();
    browserMocks.getBrowserState.mockClear();
    browserMocks.goBackBrowser.mockReset();
    browserMocks.goBackBrowser.mockResolvedValue(undefined);
    browserMocks.goForwardBrowser.mockReset();
    browserMocks.goForwardBrowser.mockResolvedValue(undefined);
    browserMocks.onBrowserShortcutRequested.mockReset();
    browserMocks.onBrowserShortcutRequested.mockResolvedValue(() => undefined);
    browserMocks.setBrowserBounds.mockClear();
    browserMocks.setBrowserVisible.mockClear();
  });

  it.each([undefined, "unrelated", "browser-1"])("accepts find only for its DOM target %s", async (browserId) => {
    await act(async () => { render(<BrowserPane tab={tab} onNavigate={vi.fn()} onReload={vi.fn()} />); });
    // render/act flushes the synchronous DOM subscription before dispatch.
    fireEvent(window, new CustomEvent(browserMocks.BROWSER_SHORTCUT_EVENT, { detail: { browserId, action: "find" } }));
    expect(screen.queryByLabelText("Find in page") !== null).toBe(browserId === tab.browserId);
  });

  it("shows the child webview while mounted and hides it during cleanup", async () => {
    const { unmount } = render(
      <BrowserPane tab={tab} onNavigate={() => undefined} onReload={() => undefined} />,
    );

    await waitFor(() => {
      expect(browserMocks.setBrowserBounds).toHaveBeenCalledWith("browser-1", {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
      });
      expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith("browser-1", true);
    });

    unmount();

    await waitFor(() => {
      expect(browserMocks.setBrowserVisible).toHaveBeenLastCalledWith("browser-1", false);
    });
  });

  it("keeps an explicitly hidden child webview hidden", async () => {
    render(
      <BrowserPane tab={tab} visible={false} onNavigate={() => undefined} onReload={() => undefined} />,
    );

    await waitFor(() => {
      expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith("browser-1", false);
    });
    expect(browserMocks.setBrowserBounds).not.toHaveBeenCalled();
  });

  it("defensively clamps webview top edge to at or below the toolbar bottom", async () => {
    // Override getBoundingClientRect for both toolbar and container
    const originalGetBoundingClientRect = HTMLElement.prototype.getBoundingClientRect;
    HTMLElement.prototype.getBoundingClientRect = function () {
      if (this.getAttribute("data-testid") === "browser-viewport") {
        return {
          x: 10,
          y: 20, // Erroneous y overlapping toolbar (which ends at 50)
          width: 800,
          height: 600,
          top: 20,
          bottom: 620,
          left: 10,
          right: 810,
          toJSON: () => {},
        };
      }
      // Toolbar element wrapper
      if (this.querySelector('[data-testid="browser-toolbar"]') || this.getAttribute("data-testid") === "browser-toolbar") {
        return {
          x: 10,
          y: 10,
          width: 800,
          height: 40,
          top: 10,
          bottom: 50, // Toolbar bottom is at y = 50
          left: 10,
          right: 810,
          toJSON: () => {},
        };
      }
      return originalGetBoundingClientRect.call(this);
    };

    try {
      render(
        <BrowserPane tab={tab} onNavigate={() => undefined} onReload={() => undefined} />,
      );

      await waitFor(() => {
        // Clamped y should be 50 (toolbar bottom), clamped height should be 600 - (50 - 20) = 570
        expect(browserMocks.setBrowserBounds).toHaveBeenCalledWith("browser-1", {
          x: 10,
          y: 50,
          width: 800,
          height: 570,
        });
      });
    } finally {
      HTMLElement.prototype.getBoundingClientRect = originalGetBoundingClientRect;
    }
  });

  it("moves the page with its host when only the position changes, and leaves a hidden page alone", async () => {
    const pane = (layoutKey: string, visible = true) => (
      <BrowserPane tab={tab} visible={visible} layoutKey={layoutKey} onNavigate={() => undefined} onReload={() => undefined} />
    );
    const { rerender } = render(pane("right: 12px"));
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith("browser-1", true));

    screen.getByTestId("browser-viewport").getBoundingClientRect = () => new DOMRect(252, 64, 380, 520);
    rerender(pane("right: 332px"));
    await waitFor(() => expect(browserMocks.setBrowserBounds).toHaveBeenLastCalledWith("browser-1", {
      x: 252, y: 64, width: 380, height: 520,
    }));

    rerender(pane("right: 332px", false));
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenLastCalledWith("browser-1", false));
    browserMocks.setBrowserBounds.mockClear();
    browserMocks.setBrowserVisible.mockClear();
    const rafSpy = vi.spyOn(window, "requestAnimationFrame");
    try {
      rerender(pane("right: 12px", false));
      expect(rafSpy).not.toHaveBeenCalled();
      expect(browserMocks.setBrowserBounds).not.toHaveBeenCalled();
      expect(browserMocks.setBrowserVisible).not.toHaveBeenCalled();
    } finally {
      rafSpy.mockRestore();
    }
  });

  it("skips ResizeObserver when hidden and avoids duplicate setBrowserBounds IPC on identical rects", async () => {
    const observeSpy = vi.fn();
    let observerCallback: ResizeObserverCallback | null = null;
    class TrackingResizeObserver {
      constructor(cb: ResizeObserverCallback) {
        observerCallback = cb;
      }
      observe = observeSpy;
      unobserve = vi.fn();
      disconnect = vi.fn();
    }
    vi.stubGlobal("ResizeObserver", TrackingResizeObserver);
    const rafSpy = vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      cb(0);
      return 1;
    });
    try {
      const { rerender } = render(
        <BrowserPane tab={tab} visible={false} onNavigate={() => undefined} onReload={() => undefined} />,
      );
      await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith("browser-1", false));
      expect(observeSpy).not.toHaveBeenCalled();

      rerender(<BrowserPane tab={tab} visible={true} onNavigate={() => undefined} onReload={() => undefined} />);
      await waitFor(() => expect(browserMocks.setBrowserBounds).toHaveBeenCalledTimes(1));
      expect(observeSpy).toHaveBeenCalledTimes(1);

      act(() => {
        observerCallback?.([], {} as ResizeObserver);
      });
      expect(browserMocks.setBrowserBounds).toHaveBeenCalledTimes(1);
    } finally {
      rafSpy.mockRestore();
      vi.unstubAllGlobals();
    }
  });
});

describe("BrowserPane shortcuts without mounted Ferryx toolbar", () => {
  beforeEach(() => {
    window.localStorage.clear();
    browserMocks.goBackBrowser.mockReset();
    browserMocks.goBackBrowser.mockResolvedValue(undefined);
    browserMocks.goForwardBrowser.mockReset();
    browserMocks.goForwardBrowser.mockResolvedValue(undefined);
    browserMocks.onBrowserShortcutRequested.mockReset();
    browserMocks.onBrowserShortcutRequested.mockResolvedValue(() => undefined);
    browserMocks.setBrowserBounds.mockResolvedValue(undefined);
    browserMocks.setBrowserVisible.mockResolvedValue(undefined);
  });

  it("handles reload, reload-hard, back, and forward once for its browserId in maho-minimal chrome", async () => {
    const nativeListeners = new Set<(payload: { browserId: string; action: string }) => void>();
    browserMocks.onBrowserShortcutRequested.mockImplementation(async (listener) => {
      nativeListeners.add(listener);
      return () => {
        nativeListeners.delete(listener);
      };
    });
    const emitNative = (browserId: string, action: string) =>
      act(() => {
        for (const listener of nativeListeners) listener({ browserId, action });
      });
    const onReload = vi.fn();

    render(<BrowserPane tab={tab} chromeMode="maho-minimal" onNavigate={vi.fn()} onReload={onReload} />);
    await waitFor(() => expect(nativeListeners.size).toBeGreaterThan(0));

    fireEvent(window, new CustomEvent(browserMocks.BROWSER_SHORTCUT_EVENT, { detail: { browserId: "browser-1", action: "reload" } }));
    fireEvent(window, new CustomEvent(browserMocks.BROWSER_SHORTCUT_EVENT, { detail: { browserId: "browser-1", action: "reload-hard" } }));
    fireEvent(window, new CustomEvent(browserMocks.BROWSER_SHORTCUT_EVENT, { detail: { browserId: "browser-1", action: "back" } }));
    fireEvent(window, new CustomEvent(browserMocks.BROWSER_SHORTCUT_EVENT, { detail: { browserId: "browser-1", action: "forward" } }));
    // Unrelated tab shortcuts are ignored.
    fireEvent(window, new CustomEvent(browserMocks.BROWSER_SHORTCUT_EVENT, { detail: { browserId: "other-browser", action: "reload" } }));

    expect(onReload).toHaveBeenCalledTimes(2);
    expect(onReload).toHaveBeenNthCalledWith(1);
    expect(onReload).toHaveBeenNthCalledWith(2, { ignoreCache: true });
    await waitFor(() => {
      expect(browserMocks.goBackBrowser).toHaveBeenCalledTimes(1);
      expect(browserMocks.goForwardBrowser).toHaveBeenCalledTimes(1);
    });

    emitNative("browser-1", "reload-hard");
    emitNative("browser-1", "back");
    emitNative("browser-1", "forward");
    emitNative("other-browser", "back");

    expect(onReload).toHaveBeenCalledTimes(3);
    await waitFor(() => {
      expect(browserMocks.goBackBrowser).toHaveBeenCalledTimes(2);
      expect(browserMocks.goForwardBrowser).toHaveBeenCalledTimes(2);
    });
  });

  it("surfaces minimal-chrome shortcut failures in paneAlert and clears on a later success", async () => {
    browserMocks.goBackBrowser.mockRejectedValueOnce({ code: "BROWSER_NOT_FOUND", message: "gone" });
    render(<BrowserPane tab={tab} chromeMode="maho-minimal" onNavigate={vi.fn()} onReload={vi.fn()} />);

    fireEvent(window, new CustomEvent(browserMocks.BROWSER_SHORTCUT_EVENT, { detail: { browserId: "browser-1", action: "back" } }));

    const alert = await screen.findByTestId("browser-pane-alert");
    const visible = alert.querySelector("[role='alert'] > span");
    expect(visible).toHaveTextContent("Back failed: This tab is no longer open.");
    expect(visible).not.toHaveTextContent("BROWSER_NOT_FOUND");
    expect(within(alert).getByTestId("error-detail")).toHaveTextContent("BROWSER_NOT_FOUND");

    browserMocks.goBackBrowser.mockResolvedValueOnce(undefined);
    fireEvent(window, new CustomEvent(browserMocks.BROWSER_SHORTCUT_EVENT, { detail: { browserId: "browser-1", action: "back" } }));
    await waitFor(() => expect(screen.queryByTestId("browser-pane-alert")).toBeNull());
  });

  it("lets paneAlert be dismissed and prevents an older action from clearing or overwriting a newer alert", async () => {
    let rejectOlderBack!: (err: unknown) => void;
    browserMocks.goBackBrowser.mockImplementationOnce(() => new Promise((_, reject) => { rejectOlderBack = reject; }));
    browserMocks.goForwardBrowser.mockRejectedValueOnce({ code: "INTERNAL_ERROR", message: "newer" });

    render(<BrowserPane tab={tab} chromeMode="maho-minimal" onNavigate={vi.fn()} onReload={vi.fn()} />);

    fireEvent(window, new CustomEvent(browserMocks.BROWSER_SHORTCUT_EVENT, { detail: { browserId: "browser-1", action: "back" } }));
    fireEvent(window, new CustomEvent(browserMocks.BROWSER_SHORTCUT_EVENT, { detail: { browserId: "browser-1", action: "forward" } }));

    const alert = await screen.findByTestId("browser-pane-alert");
    expect(alert).toHaveTextContent("Forward failed: An internal browser error occurred.");

    await act(async () => {
      rejectOlderBack({ code: "BROWSER_NOT_FOUND", message: "stale" });
    });
    expect(screen.getByTestId("browser-pane-alert")).toHaveTextContent("Forward failed: An internal browser error occurred.");

    fireEvent.click(within(screen.getByTestId("browser-pane-alert")).getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByTestId("browser-pane-alert")).toBeNull();
  });
});
