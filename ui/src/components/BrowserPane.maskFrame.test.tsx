import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { BrowserTab } from "../lib/types";
import { browserViewportCoordinator } from "../lib/browserViewportCoordinator";
import { NativeTerminalVisibilityProvider, resetNativeTerminalVisibilityForTests } from "../lib/nativeTerminalVisibility";
import { notePageFocused } from "../lib/browserPageFocus";
import { browserStore, createDefaultBrowserState } from "../state/browserStore";
import { BrowserPane } from "./BrowserPane";

const eventMocks = vi.hoisted(() => ({
  listen: vi.fn(async () => () => undefined),
}));

const browserMocks = vi.hoisted(() => ({
  setBrowserBounds: vi.fn(async () => undefined),
  setBrowserVisible: vi.fn(async (_browserId: string, _visible: boolean) => undefined),
  captureBrowserStill: vi.fn(async (_browserId: string, _width: number, _height: number) => "data:image/png;base64,c3RpbGw="),
  onBrowserShortcutRequested: vi.fn(async () => () => undefined),
  onBrowserDownloadRequested: vi.fn(async () => () => undefined),
  onBrowserDownloadUpdated: vi.fn(async () => () => undefined),
  onBrowserEngineCrashed: vi.fn(async () => () => undefined),
  onBrowserFindResult: vi.fn(async () => () => undefined),
  listBrowsers: vi.fn(async () => []),
  findBrowser: vi.fn(async () => ({ matchCount: 0, found: false })),
  clearBrowserFind: vi.fn(async () => undefined),
  focusBrowser: vi.fn(async () => undefined),
  openExternalUrl: vi.fn(async () => undefined),
  BROWSER_SHORTCUT_EVENT: "ferryx:browser-shortcut",
}));

vi.mock("@tauri-apps/api/event", () => ({ listen: eventMocks.listen }));
vi.mock("./BrowserPermissionPrompt", () => ({ BrowserPermissionPrompts: () => null, BrowserMediaCaptureIndicator: () => null }));
vi.mock("./BrowserVaultBar", () => ({ BrowserVaultBar: () => null }));
vi.mock("./BrowserToolbar", () => ({ BrowserToolbar: () => <div data-testid="browser-toolbar" /> }));
vi.mock("../lib/browserTauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/browserTauri")>();
  return { ...actual, ...browserMocks };
});

const tab: BrowserTab = {
  kind: "browser",
  id: "tab-1",
  label: "Example",
  browserId: "browser-mask-1",
  url: "https://example.com/one",
  title: "Example Page",
  loading: false,
  canGoBack: false,
  canGoForward: false,
};

function stubPaneAndOverlayRects(
  paneRects: Record<string, DOMRect>,
  overlayRects: WeakMap<Element, DOMRect>,
) {
  const original = Element.prototype.getBoundingClientRect;
  vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(function (this: Element) {
    const overlay = overlayRects.get(this);
    if (overlay) return overlay;
    const testId = this.getAttribute("data-testid");
    if (testId === "browser-viewport") {
      const browserId = this.closest("[data-pane-id]")?.getAttribute("data-pane-id");
      if (browserId && paneRects[browserId]) return paneRects[browserId];
      return paneRects.default ?? original.call(this);
    }
    return original.call(this);
  });
}

function makeRect(left: number, top: number, width: number, height: number): DOMRect {
  return {
    x: left,
    y: top,
    left,
    top,
    width,
    height,
    right: left + width,
    bottom: top + height,
    toJSON: () => ({}),
  } as DOMRect;
}

function appendToast(overlayRects: WeakMap<Element, DOMRect>, rect: DOMRect): HTMLDivElement {
  const toast = document.createElement("div");
  toast.setAttribute("data-sonner-toast", "");
  overlayRects.set(toast, rect);
  document.body.appendChild(toast);
  return toast;
}

describe("BrowserPane masked still frame fallback", () => {
  beforeEach(() => {
    notePageFocused(null);
    browserStore.setState(() => createDefaultBrowserState());
    // Cleared after the store reset, which persists: the private-tab test expects empty storage.
    window.localStorage.clear();
    window.sessionStorage.clear();
    resetNativeTerminalVisibilityForTests();
    browserMocks.setBrowserBounds.mockReset().mockResolvedValue(undefined);
    browserMocks.setBrowserVisible.mockReset().mockResolvedValue(undefined);
    browserMocks.captureBrowserStill.mockReset().mockResolvedValue("data:image/png;base64,c3RpbGw=");
    browserMocks.focusBrowser.mockReset().mockResolvedValue(undefined);
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
    cleanup();
    resetNativeTerminalVisibilityForTests();
    document.body.innerHTML = "";
  });

  it("hides the page at once, without a still frame, when its mode goes off screen", async () => {
    stubPaneAndOverlayRects({ default: makeRect(0, 40, 800, 600) }, new WeakMap());
    const pane = (visible: boolean) => (
      <NativeTerminalVisibilityProvider visible={visible}>
        <BrowserPane tab={tab} onNavigate={vi.fn()} onReload={vi.fn()} />
      </NativeTerminalVisibilityProvider>
    );
    const view = render(pane(true));
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenLastCalledWith(tab.browserId, true));
    view.rerender(pane(false));
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenLastCalledWith(tab.browserId, false));
    expect(browserMocks.captureBrowserStill).not.toHaveBeenCalled();
  });

  it("leaves the page with the pane on screen when a hidden mode mounts another pane for it", async () => {
    stubPaneAndOverlayRects({ default: makeRect(0, 40, 800, 600) }, new WeakMap());
    render(<BrowserPane tab={tab} onNavigate={vi.fn()} onReload={vi.fn()} />);
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenLastCalledWith(tab.browserId, true));
    const owner = browserViewportCoordinator.getOwner(tab.browserId);
    render(
      <NativeTerminalVisibilityProvider visible={false}>
        <BrowserPane tab={tab} onNavigate={vi.fn()} onReload={vi.fn()} />
      </NativeTerminalVisibilityProvider>,
    );
    await act(async () => undefined);
    expect(browserViewportCoordinator.getOwner(tab.browserId)).toEqual(owner);
    expect(browserMocks.setBrowserVisible).toHaveBeenLastCalledWith(tab.browserId, true);
  });

  it("hides the page at once, without a still frame, while its owner is dragging", async () => {
    stubPaneAndOverlayRects({ default: makeRect(0, 40, 800, 600) }, new WeakMap());
    const pane = (occluded: boolean) => (
      <NativeTerminalVisibilityProvider visible occluded={occluded}>
        <BrowserPane tab={tab} onNavigate={vi.fn()} onReload={vi.fn()} />
      </NativeTerminalVisibilityProvider>
    );
    const view = render(pane(false));
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenLastCalledWith(tab.browserId, true));
    view.rerender(pane(true));
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenLastCalledWith(tab.browserId, false));
    expect(browserMocks.captureBrowserStill).not.toHaveBeenCalled();
  });

  it("captures a still frame before hiding when overlapped by a toast and drops it on reveal", async () => {
    const overlayRects = new WeakMap<Element, DOMRect>();
    stubPaneAndOverlayRects({ default: makeRect(0, 40, 800, 600) }, overlayRects);

    const callOrder: string[] = [];
    browserMocks.captureBrowserStill.mockImplementation(async () => {
      callOrder.push("capture");
      return "data:image/png;base64,ZnJhbWU=";
    });
    browserMocks.setBrowserVisible.mockImplementation(async (_id, visible) => {
      callOrder.push(`visible:${String(visible)}`);
    });

    render(<BrowserPane tab={tab} onNavigate={vi.fn()} onReload={vi.fn()} />);
    await waitFor(() => expect(callOrder).toContain("visible:true"));

    const toast = appendToast(overlayRects, makeRect(600, 500, 180, 80));

    const frame = await screen.findByTestId("browser-mask-frame");
    expect(frame).toHaveAttribute("src", "data:image/png;base64,ZnJhbWU=");
    expect(callOrder.indexOf("capture")).toBeGreaterThan(-1);
    await waitFor(() => expect(callOrder).toContain("visible:false"));
    expect(callOrder.indexOf("capture")).toBeLessThan(callOrder.indexOf("visible:false"));

    const toast2 = appendToast(overlayRects, makeRect(550, 450, 180, 80));
    await act(async () => undefined);
    expect(browserMocks.captureBrowserStill).toHaveBeenCalledTimes(1);
    expect(browserMocks.setBrowserVisible.mock.calls.filter(([, v]) => v === true)).toHaveLength(1);

    toast.remove();
    toast2.remove();
    await waitFor(() => expect(screen.queryByTestId("browser-mask-frame")).toBeNull());
    await waitFor(() =>
      expect(browserMocks.setBrowserVisible.mock.calls.filter(([, v]) => v === true).length).toBeGreaterThanOrEqual(2),
    );
  });

  it("still hides the native surface and shows a calm title placeholder when capture fails", async () => {
    const overlayRects = new WeakMap<Element, DOMRect>();
    stubPaneAndOverlayRects({ default: makeRect(0, 40, 800, 600) }, overlayRects);
    browserMocks.captureBrowserStill.mockRejectedValueOnce({ code: "UNSUPPORTED", message: "no capture" });

    render(<BrowserPane tab={tab} onNavigate={vi.fn()} onReload={vi.fn()} />);
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith(tab.browserId, true));

    appendToast(overlayRects, makeRect(600, 500, 180, 80));

    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith(tab.browserId, false));
    expect(screen.queryByTestId("browser-mask-frame")).toBeNull();
    expect(screen.getByTestId("browser-mask-placeholder")).toHaveTextContent("Example Page");
  });

  it("hides the native surface after the bounded capture wait if capture hangs", async () => {
    const overlayRects = new WeakMap<Element, DOMRect>();
    stubPaneAndOverlayRects({ default: makeRect(0, 40, 800, 600) }, overlayRects);
    browserMocks.captureBrowserStill.mockImplementation(() => new Promise<string>(() => undefined));

    render(<BrowserPane tab={tab} onNavigate={vi.fn()} onReload={vi.fn()} />);
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith(tab.browserId, true));

    vi.useFakeTimers();
    await act(async () => {
      appendToast(overlayRects, makeRect(600, 500, 180, 80));
    });

    expect(browserMocks.setBrowserVisible).not.toHaveBeenCalledWith(tab.browserId, false);
    await act(async () => {
      vi.advanceTimersByTime(150);
    });
    expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith(tab.browserId, false);
    expect(screen.getByTestId("browser-mask-placeholder")).toHaveTextContent("Example Page");
  });

  it("keeps private tab frames in pane memory only and drops them on navigation", async () => {
    const overlayRects = new WeakMap<Element, DOMRect>();
    stubPaneAndOverlayRects({ default: makeRect(0, 40, 800, 600) }, overlayRects);
    const privateTab: BrowserTab = { ...tab, browserId: "private-1", profileId: "private:ws-1" };

    const { rerender } = render(<BrowserPane tab={privateTab} onNavigate={vi.fn()} onReload={vi.fn()} />);
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith("private-1", true));

    appendToast(overlayRects, makeRect(600, 500, 180, 80));
    expect(await screen.findByTestId("browser-mask-frame")).toHaveAttribute("src", "data:image/png;base64,c3RpbGw=");

    expect(window.localStorage.length).toBe(0);
    expect(window.sessionStorage.length).toBe(0);
    expect(browserStore.getState().tabs["private-1"]).toBeUndefined();

    rerender(
      <BrowserPane
        tab={{ ...privateTab, url: "https://example.com/two", title: "Second Page" }}
        onNavigate={vi.fn()}
        onReload={vi.fn()}
      />,
    );
    expect(screen.queryByTestId("browser-mask-frame")).toBeNull();
    expect(screen.getByTestId("browser-mask-placeholder")).toHaveTextContent("Second Page");
  });

  it("leaves non-overlapped split panes visible without capturing or hiding them", async () => {
    const overlayRects = new WeakMap<Element, DOMRect>();
    stubPaneAndOverlayRects(
      {
        "pane-a": makeRect(0, 40, 400, 600),
        "pane-b": makeRect(420, 40, 400, 600),
      },
      overlayRects,
    );

    render(
      <>
        <div data-pane-id="pane-a">
          <BrowserPane tab={{ ...tab, id: "t-a", browserId: "pane-a" }} onNavigate={vi.fn()} onReload={vi.fn()} />
        </div>
        <div data-pane-id="pane-b">
          <BrowserPane tab={{ ...tab, id: "t-b", browserId: "pane-b" }} onNavigate={vi.fn()} onReload={vi.fn()} />
        </div>
      </>,
    );

    await waitFor(() => {
      expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith("pane-a", true);
      expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith("pane-b", true);
    });

    appendToast(overlayRects, makeRect(10, 500, 150, 80));

    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith("pane-a", false));
    expect(browserMocks.captureBrowserStill).toHaveBeenCalledTimes(1);
    expect(browserMocks.captureBrowserStill).toHaveBeenCalledWith("pane-a", expect.any(Number), expect.any(Number));
    expect(browserMocks.setBrowserVisible).not.toHaveBeenCalledWith("pane-b", false);
  });

  it("hides immediately without waiting for capture when a modal dialog opens", async () => {
    const overlayRects = new WeakMap<Element, DOMRect>();
    stubPaneAndOverlayRects({ default: makeRect(0, 40, 800, 600) }, overlayRects);
    browserMocks.captureBrowserStill.mockImplementation(() => new Promise<string>(() => undefined));

    render(<BrowserPane tab={tab} onNavigate={vi.fn()} onReload={vi.fn()} />);
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith(tab.browserId, true));

    const dialog = document.createElement("div");
    dialog.setAttribute("role", "dialog");
    dialog.setAttribute("aria-modal", "true");
    document.body.appendChild(dialog);

    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith(tab.browserId, false));
    expect(browserMocks.captureBrowserStill).not.toHaveBeenCalled();
  });

  it("drops a late capture frame when the URL changed before capture resolved", async () => {
    const overlayRects = new WeakMap<Element, DOMRect>();
    stubPaneAndOverlayRects({ default: makeRect(0, 40, 800, 600) }, overlayRects);
    let resolveCapture!: (dataUrl: string) => void;
    browserMocks.captureBrowserStill.mockImplementation(
      () => new Promise<string>((resolve) => { resolveCapture = resolve; }),
    );

    const { rerender } = render(<BrowserPane tab={tab} onNavigate={vi.fn()} onReload={vi.fn()} />);
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith(tab.browserId, true));

    appendToast(overlayRects, makeRect(600, 500, 180, 80));
    await waitFor(() => expect(browserMocks.captureBrowserStill).toHaveBeenCalledTimes(1));

    rerender(
      <BrowserPane
        tab={{ ...tab, url: "https://example.com/two", title: "Second Page" }}
        onNavigate={vi.fn()}
        onReload={vi.fn()}
      />,
    );
    await act(async () => {
      resolveCapture("data:image/png;base64,c3RhbGU=");
    });

    expect(screen.queryByTestId("browser-mask-frame")).toBeNull();
    expect(screen.getByTestId("browser-mask-placeholder")).toHaveTextContent("Second Page");
  });

  it("restores page focus on reveal only when the page held focus and no app input or terminal took it", async () => {
    const overlayRects = new WeakMap<Element, DOMRect>();
    stubPaneAndOverlayRects({ default: makeRect(0, 40, 800, 600) }, overlayRects);

    render(
      <>
        <input aria-label="App input" />
        <BrowserPane tab={tab} onNavigate={vi.fn()} onReload={vi.fn()} />
      </>,
    );
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith(tab.browserId, true));

    // The user types in the other page of a split: this pane must not pull focus over.
    notePageFocused("another-page");
    const otherToast = appendToast(overlayRects, makeRect(600, 500, 180, 80));
    await screen.findByTestId("browser-mask-frame");
    otherToast.remove();
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenLastCalledWith(tab.browserId, true));
    await waitFor(() => expect(screen.queryByTestId("browser-mask-frame")).not.toBeInTheDocument());
    expect(browserMocks.focusBrowser).not.toHaveBeenCalled();

    notePageFocused(tab.browserId);
    const toast = appendToast(overlayRects, makeRect(600, 500, 180, 80));
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenLastCalledWith(tab.browserId, false));
    toast.remove();
    await waitFor(() => expect(browserMocks.focusBrowser).toHaveBeenCalledWith(tab.browserId));

    browserMocks.focusBrowser.mockClear();
    notePageFocused(tab.browserId);
    await waitFor(() => expect(screen.queryByTestId("browser-mask-frame")).not.toBeInTheDocument());
    const toast2 = appendToast(overlayRects, makeRect(600, 500, 180, 80));
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenLastCalledWith(tab.browserId, false));
    await screen.findByTestId("browser-mask-frame");
    const input = screen.getByLabelText("App input");
    input.focus();
    toast2.remove();
    // The reveal drops the frame in the same step that decides about focus.
    await waitFor(() => expect(screen.queryByTestId("browser-mask-frame")).not.toBeInTheDocument());
    expect(browserMocks.focusBrowser).not.toHaveBeenCalled();

    // Native focus went back to the app without any DOM element taking it.
    input.blur();
    notePageFocused(tab.browserId);
    window.dispatchEvent(new Event("focus"));
    const toast3 = appendToast(overlayRects, makeRect(600, 500, 180, 80));
    await screen.findByTestId("browser-mask-frame");
    toast3.remove();
    await waitFor(() => expect(screen.queryByTestId("browser-mask-frame")).not.toBeInTheDocument());
    expect(browserMocks.focusBrowser).not.toHaveBeenCalled();
  });
});
