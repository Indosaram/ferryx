// Browser mode canvas contracts, driven through the real store and the real panes.
//
// Only the two things a jsdom cannot own are replaced: the Tauri IPC surface (so the
// native surface calls are observable) and the Ferryx toolbar (so "the canvas never
// draws a duplicate toolbar" is an assertion instead of a guess). `BrowserPane`
// itself stays real - it is what claims the surfaces from
// `browserViewportCoordinator` - and the module mock only records the props it was
// handed before delegating.

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";

import { PRIVATE_BROWSER_PROFILE, saveBrowserSettings } from "../../../lib/browserSettings";
import { browserTabNavigation } from "../../../lib/browserTabNavigation";
import { saveShortcutOverrides } from "../../../lib/shortcutOverrides";
import { BROWSER_SPLIT_RATIO_STORAGE_KEY } from "../../../lib/storageKeys";
import { browserViewportCoordinator } from "../../../lib/browserViewportCoordinator";
import type { BrowserEngine, BrowserTab } from "../../../lib/types";
import {
  createBrowserStore,
  selectFocusedBrowserId,
  selectSplitSecondaryId,
  type BrowserStore,
  type UpsertBrowserTabInput,
} from "../../../state/browserStore";
import {
  DEFAULT_SPLIT_RATIO,
  MAX_SPLIT_RATIO,
  MIN_SPLIT_RATIO,
  BrowserModeCanvas,
  clampSplitRatio,
  readStoredSplitRatio,
  toBrowserPaneTab,
} from "./BrowserModeCanvas";
import { BROWSER_PANE_TOOL_EVENT, BrowserPane, type BrowserPaneToolDetail } from "../../BrowserPane";

type RecordedPaneProps = {
  browserId: string;
  engine?: BrowserEngine;
  visible?: boolean;
  chromeMode?: string;
  surfacePriority?: number;
};

const paneProps = vi.hoisted(() => ({ calls: [] as RecordedPaneProps[] }));
const pageFocusListeners = vi.hoisted(() => new Set<(payload: { browserId: string }) => void>());

const browserMocks = vi.hoisted(() => ({
  setBrowserBounds: vi.fn(async () => undefined),
  setBrowserVisible: vi.fn(async (_browserId: string, _visible: boolean) => undefined),
  onBrowserPageFocused: vi.fn(async (listener: (payload: { browserId: string }) => void) => {
    pageFocusListeners.add(listener);
    return () => {
      pageFocusListeners.delete(listener);
    };
  }),
  onBrowserShortcutRequested: vi.fn(async () => () => undefined),
  onBrowserDownloadRequested: vi.fn(async () => () => undefined),
  onBrowserDownloadUpdated: vi.fn(async () => () => undefined),
  findBrowser: vi.fn(async () => ({ matchCount: 0, found: false })),
  clearBrowserFind: vi.fn(async () => undefined),
  openExternalUrl: vi.fn(async () => undefined),
  focusAppWebview: vi.fn(async () => undefined),
  focusBrowser: vi.fn(async () => undefined),
  navigateBrowser: vi.fn(async () => undefined),
  listBrowsers: vi.fn(async () => []),
  // What the host reports for a tab's session; the address bar reads `certificateOverridden`.
  getBrowserState: vi.fn(async (_browserId: string): Promise<unknown> => {
    throw { code: "BROWSER_NOT_AVAILABLE" };
  }),
}));

vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => undefined) }));
vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (command: string) => {
    // The downloads shelf reads its registry on mount; anything else fails like a host without
    // the browser backend, which the panes report instead of throwing.
    if (command === "cmd_browser_download_list") return [];
    throw { code: "BROWSER_NOT_AVAILABLE" };
  }),
  isTauri: () => false,
}));
vi.mock("../../BrowserPermissionPrompt", () => ({
  BrowserPermissionPrompts: () => null,
  BrowserMediaCaptureIndicator: () => null,
}));
vi.mock("../../BrowserVaultBar", () => ({
  BrowserVaultBar: ({ browserId }: { browserId: string }) => <div data-testid="vault-bar" data-browser-id={browserId} />,
}));
// A Ferryx toolbar that did render would be findable: the canvas must never show one.
vi.mock("../../BrowserToolbar", () => ({ BrowserToolbar: () => <div data-testid="ferryx-toolbar" /> }));
vi.mock("../../../lib/browserTauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../../lib/browserTauri")>();
  return { ...actual, ...browserMocks };
});
vi.mock("../../BrowserPane", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../BrowserPane")>();
  return {
    ...actual,
    BrowserPane: (props: Parameters<typeof actual.BrowserPane>[0]) => {
      paneProps.calls.push({
        browserId: props.tab.browserId,
        engine: props.tab.engine,
        visible: props.visible,
        chromeMode: props.chromeMode,
        surfacePriority: props.surfacePriority,
      });
      return actual.BrowserPane(props);
    },
  };
});

function makeStore(): BrowserStore {
  return createBrowserStore({ storage: null, now: () => 1_700_000_000_000 });
}

/** A standalone pane, standing in for the worktree split that owns the same browser. */
function otherSurfaceTab(browserId: string): BrowserTab {
  return {
    kind: "browser",
    id: browserId,
    label: browserId,
    browserId,
    url: `https://${browserId}.example.com/`,
    loading: false,
    canGoBack: false,
    canGoForward: false,
  };
}

function addTab(store: BrowserStore, browserId: string, overrides: Partial<UpsertBrowserTabInput> = {}): void {
  const result = store.upsertTab({
    browserId,
    url: `https://${browserId}.example.com/`,
    title: browserId,
    ...overrides,
  });
  expect(result.ok, `seeded ${browserId}`).toBe(true);
}

function canvas(store: BrowserStore, props: Partial<Parameters<typeof BrowserModeCanvas>[0]> = {}) {
  return <BrowserModeCanvas store={store} active {...props} />;
}

function panes(container: HTMLElement): HTMLElement[] {
  return Array.from(container.querySelectorAll<HTMLElement>('[data-testid="browser-canvas-pane"]'));
}

function paneBrowserIds(container: HTMLElement): string[] {
  return panes(container).map((pane) => pane.dataset.browserId ?? "");
}

/** Visibility flags the native surface IPC saw for one browser, in issue order. */
function visibilityFor(browserId: string): boolean[] {
  return browserMocks.setBrowserVisible.mock.calls
    .filter(([browser]) => browser === browserId)
    .map(([, visible]) => visible);
}

beforeEach(() => {
  paneProps.calls = [];
  pageFocusListeners.clear();
  browserViewportCoordinator.reset();
  browserMocks.setBrowserBounds.mockClear();
  browserMocks.setBrowserVisible.mockClear();
  browserMocks.onBrowserPageFocused.mockClear();
  window.localStorage.clear();
});

afterEach(cleanup);

describe("BrowserModeCanvas chrome", () => {
  it("draws the active tab through BrowserPane in Maho chrome with no Ferryx toolbar", () => {
    const store = makeStore();
    addTab(store, "github", { title: "GitHub" });
    store.touch("github");

    const { container } = render(canvas(store));

    expect(paneBrowserIds(container)).toEqual(["github"]);
    expect(paneProps.calls.length).toBeGreaterThan(0);
    expect(paneProps.calls[0]).toMatchObject({ browserId: "github", chromeMode: "maho-minimal", visible: true });
    expect(screen.queryByTestId("ferryx-toolbar")).toBeNull();
    const header = screen.getByRole("toolbar", { name: "Page" });
    expect(header).toHaveAttribute("data-active", "true");
    expect(header).toHaveTextContent("github.example.com");
  });

  it("keeps the password vault bar in Maho chrome", () => {
    const store = makeStore();
    addTab(store, "github", { title: "GitHub" });
    store.touch("github");

    render(canvas(store));

    expect(screen.getByTestId("vault-bar")).toHaveAttribute("data-browser-id", "github");
  });

  it("inherits live Ferryx theme tokens on the canvas without inline Space palette overrides", () => {
    const store = makeStore();
    addTab(store, "github");
    store.touch("github");

    render(canvas(store, { scheme: "light" }));

    const section = screen.getByTestId("browser-mode-canvas");
    expect(section).toHaveAttribute("data-maho-space", store.getState().activeSpaceId);
    expect(section).toHaveAttribute("data-maho-scheme", "light");
    expect(section.style.getPropertyValue("--maho-space-surface")).toBe("");
    expect(section.getAttribute("style")).toBeNull();
  });

  it("routes the contents header to the pane's tab", () => {
    const store = makeStore();
    addTab(store, "github");
    store.touch("github");
    const onReload = vi.fn();
    const onOpenAddress = vi.fn();
    const onCopyUrl = vi.fn();

    render(canvas(store, { onReload, onOpenAddress, onCopyUrl }));

    fireEvent.click(screen.getByRole("button", { name: "Reload" }));
    fireEvent.click(screen.getByRole("button", { name: /^Address: github\.example\.com/ }));
    fireEvent.click(screen.getByRole("button", { name: "Copy URL" }));
    expect(onReload).toHaveBeenCalledWith("github");
    expect(onOpenAddress).toHaveBeenCalledWith("github");
    expect(onCopyUrl).toHaveBeenCalledWith("https://github.example.com/");
  });

  it("marks the connection next to the host in the contents header", async () => {
    browserMocks.getBrowserState.mockImplementation(async (browserId: string) => ({
      browserId,
      url: `https://${browserId}.test/`,
      loading: false,
      certificateOverridden: browserId === "accepted",
    }));
    const cases = [
      { browserId: "plain", url: "http://plain.test/", label: "Not secure" },
      { browserId: "clean", url: "https://clean.test/", label: "Secure connection" },
      { browserId: "accepted", url: "https://accepted.test/", label: "Not secure (certificate error)" },
    ];
    try {
      for (const { browserId, url, label } of cases) {
        const store = makeStore();
        addTab(store, browserId, { url });
        store.touch(browserId);
        const { unmount } = render(canvas(store));

        const header = screen.getByRole("toolbar", { name: "Page" });
        // The certificate state is the host's answer, so the label settles once it arrives.
        const address = await within(header).findByRole("button", {
          name: `Address: ${browserId}.test, ${label}. Press Enter to edit`,
        });
        expect(within(address).getByRole("img", { name: label })).toBeInTheDocument();
        unmount();
      }
    } finally {
      browserMocks.getBrowserState.mockReset();
    }
  });

  it("draws the unified Aside-style header for a Chromium tab (ChromeToolbarType::NONE) and passes the engine through", () => {
    const store = makeStore();
    addTab(store, "cef", { title: "CEF Docs", engine: "chromium" });
    store.touch("cef");

    const { container } = render(canvas(store, { onToggleAgentPanel: vi.fn() }));

    const pane = panes(container)[0];
    expect(pane.dataset.engine).toBe("chromium");
    expect(paneProps.calls[0].engine).toBe("chromium");
    // Browser mode uses MahoContentsHeader and never mounts BrowserToolbar inside the canvas.
    expect(screen.queryByTestId("ferryx-toolbar")).toBeNull();
    const header = within(pane).getByTestId("maho-contents-header");
    expect(header.dataset.engineChrome).toBe("false");
    for (const name of ["Back", "Forward", "Reload", "Copy URL", "Passwords", "Extensions", "Ask Agent"]) {
      expect(within(header).getByRole("button", { name })).toBeInTheDocument();
    }
    expect(within(header).getByRole("button", { name: /^Address:/ })).toBeInTheDocument();
    expect(within(header).getByTestId("maho-contents-header-title")).toHaveTextContent("CEF Docs");
  });

  it("defaults data-engine to chromium when a tab has not reported its engine yet", () => {
    const store = makeStore();
    addTab(store, "fresh", { title: "Fresh Tab" });
    store.touch("fresh");

    const { container } = render(canvas(store));

    const pane = panes(container)[0];
    expect(pane.dataset.engine).toBe("chromium");
  });

  it("keeps the contents header's navigation and address on a system-engine tab", () => {
    const store = makeStore();
    addTab(store, "sys", { title: "System", engine: "system" });
    store.touch("sys");

    const { container } = render(canvas(store));

    const header = within(panes(container)[0]).getByTestId("maho-contents-header");
    expect(header.dataset.engineChrome).toBe("false");
    for (const name of ["Back", "Forward", "Reload"]) {
      expect(within(header).getByRole("button", { name })).toBeInTheDocument();
    }
    expect(within(header).getByRole("button", { name: /^Address:/ })).toBeInTheDocument();
  });

  it("mounts no panes while the mode is off screen", () => {
    const store = makeStore();
    addTab(store, "github");
    store.touch("github");

    const { container } = render(canvas(store, { active: false }));

    // A hidden canvas must not mount a BrowserPane at all: a mount claims the browser's native
    // surface from the coordinator and would hide a live worktree split showing the same tab.
    expect(paneProps.calls).toEqual([]);
    expect(panes(container)).toEqual([]);
    expect(browserMocks.setBrowserVisible).not.toHaveBeenCalled();
    expect(browserViewportCoordinator.getOwner("github")).toBeNull();
  });
});

describe("BrowserModeCanvas surface ownership while hidden", () => {
  it("never takes the surface from a visible pane showing the same browser", async () => {
    const store = makeStore();
    addTab(store, "shared");
    store.touch("shared");

    // The worktree split (or the mini pane) is on screen with this browser.
    const split = render(<BrowserPane tab={otherSurfaceTab("shared")} onNavigate={vi.fn()} onReload={vi.fn()} />);
    await waitFor(() => expect(browserViewportCoordinator.getOwner("shared")).not.toBeNull());
    const splitOwner = browserViewportCoordinator.getOwner("shared");
    await waitFor(() => expect(visibilityFor("shared")).toContain(true));

    browserMocks.setBrowserVisible.mockClear();

    // Browser mode is not on screen: it must not claim (and therefore hide) that surface.
    render(canvas(store, { active: false }));
    await act(async () => undefined);

    expect(browserViewportCoordinator.getOwner("shared")).toEqual(splitOwner);
    expect(visibilityFor("shared")).toEqual([]);

    split.unmount();
  });

  it("hides once when the mode is turned off with no successor claiming the surface", async () => {
    const store = makeStore();
    addTab(store, "solo");
    store.touch("solo");

    const { rerender } = render(canvas(store));
    await waitFor(() => expect(visibilityFor("solo")).toContain(true));

    browserMocks.setBrowserVisible.mockClear();
    rerender(canvas(store, { active: false }));

    // Leaving the mode unmounts the pane, and its release is the one hide that should happen.
    await waitFor(() => expect(visibilityFor("solo")).toEqual([false]));
    expect(browserViewportCoordinator.getOwner("solo")).toBeNull();
  });
});

describe("BrowserModeCanvas tab ownership", () => {
  it("offers a retry instead of a blank page for a tab whose session failed", () => {
    const store = makeStore();
    addTab(store, "broken");
    store.touch("broken");
    store.setState((prev) => ({ ...prev, tabs: { ...prev.tabs, broken: { ...prev.tabs.broken, hydrationError: "BROWSER_HOST_UNAVAILABLE" } } }));
    const onRetrySession = vi.fn();

    render(canvas(store, { onRetrySession }));

    const notice = screen.getByTestId("browser-canvas-session-error");
    expect(notice.getAttribute("data-error-code")).toBe("BROWSER_HOST_UNAVAILABLE");
    expect(notice.textContent).not.toContain("BROWSER_HOST_UNAVAILABLE");
    // No live session backs the tab, so no BrowserPane claims a native surface for it.
    expect(paneProps.calls).toHaveLength(0);
    expect(browserViewportCoordinator.getOwner("broken")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Reopen tab" }));
    expect(onRetrySession).toHaveBeenCalledWith("broken");
  });
  it("claims the new browserId on a tab switch and releases the previous one without hiding the new surface", async () => {
    const store = makeStore();
    addTab(store, "browser-a");
    addTab(store, "browser-b");
    store.touch("browser-b");
    store.touch("browser-a");

    const { container } = render(canvas(store));

    await waitFor(() => expect(browserViewportCoordinator.getOwner("browser-a")).not.toBeNull());
    expect(browserViewportCoordinator.getOwner("browser-b")).toBeNull();
    expect(visibilityFor("browser-a")).toContain(true);

    act(() => {
      store.touch("browser-b");
    });

    await waitFor(() => expect(browserViewportCoordinator.getOwner("browser-b")).not.toBeNull());
    expect(paneBrowserIds(container)).toEqual(["browser-b"]);

    // The old surface is released (hidden on unmount) and the new one is only ever revealed:
    // a hide between its claim and its reveal would be the visible flash this canvas removes.
    await waitFor(() => expect(browserViewportCoordinator.getOwner("browser-a")).toBeNull());
    expect(visibilityFor("browser-b")).toContain(true);
    expect(visibilityFor("browser-b")).not.toContain(false);
    expect(visibilityFor("browser-a").slice(-1)).toEqual([false]);
  });

  it("selects the next MRU tab of the Space when the active tab is closed", async () => {
    const store = makeStore();
    addTab(store, "browser-a");
    addTab(store, "browser-b");
    addTab(store, "browser-c");
    store.touch("browser-c");
    store.touch("browser-b");
    store.touch("browser-a");

    const { container } = render(canvas(store));
    expect(paneBrowserIds(container)).toEqual(["browser-a"]);

    act(() => {
      store.closeTab("browser-a");
    });

    await waitFor(() => expect(paneBrowserIds(container)).toEqual(["browser-b"]));
    expect(store.getState().activeBrowserIdBySpace["space-default"]).toBe("browser-b");
    expect(store.getState().tabs["browser-a"]).toBeUndefined();
  });

  it("renders the empty state when the mini page is the Space's only tab", () => {
    const store = makeStore();
    store.upsertTab({ browserId: "mini:1", url: "https://mini.test/", title: "Mini" });
    store.setMini("mini:1");
    render(canvas(store, {}));
    expect(screen.getByRole("button", { name: "New Tab" })).toBeInTheDocument();
    expect(paneProps.calls).toEqual([]);
  });

  it("renders the Maho empty state for a Space without tabs", () => {
    const store = makeStore();
    const onNewTab = vi.fn();

    render(canvas(store, { onNewTab }));

    expect(screen.getByTestId("browser-mode-canvas")).toHaveAttribute("data-empty", "true");
    expect(screen.getByRole("toolbar", { name: "Page" })).toHaveTextContent("Search or Enter URL...");
    expect(screen.queryByText("No tabs in this Space")).toBeNull();
    expect(paneProps.calls).toEqual([]);

    fireEvent.click(screen.getByRole("button", { name: "New Tab" }));
    expect(onNewTab).toHaveBeenCalledTimes(1);
  });

  it("hints the rebound shortcuts on the empty state and drops an unbound one", () => {
    saveShortcutOverrides({ "tab.newTerminal": { key: "j", mod: true } });
    const { container } = render(canvas(makeStore()));
    const pillKey = () => container.querySelector(".maho-canvas__empty-pill-kbd")?.textContent;
    const hintKeys = () => [...container.querySelectorAll(".maho-canvas__empty-hint-kbd")].map((key) => key.textContent);

    expect(hintKeys()).toEqual([expect.stringMatching(/J$/), pillKey(), expect.stringMatching(/Tab$/)]);

    act(() => {
      saveShortcutOverrides({ "browser.focusAddress": null });
    });
    expect(pillKey()).toBeUndefined();
    expect(hintKeys()).toEqual([expect.stringMatching(/T$/), expect.stringMatching(/Tab$/)]);
  });
});

describe("BrowserModeCanvas in-browser split", () => {
  it("renders the split divider between both panes and accounts for its width in the primary pane", async () => {
    const store = makeStore();
    addTab(store, "browser-a");
    addTab(store, "browser-b");
    store.touch("browser-b");
    store.touch("browser-a");

    const { container } = render(canvas(store));
    fireEvent.click(screen.getByRole("button", { name: "Split view" }));

    const wrapper = container.querySelector(".maho-canvas__panes");
    expect(wrapper).not.toBeNull();
    const children = Array.from(wrapper!.children);
    expect(children).toHaveLength(3);
    expect(children[0]).toHaveAttribute("data-browser-id", "browser-a");
    expect(children[1]).toHaveAttribute("role", "separator");
    expect(children[2]).toHaveAttribute("data-browser-id", "browser-b");
    expect((children[0] as HTMLElement).style.flex).toContain("var(--maho-rail-inset-right, 6px)");
  });

  it("updates focused pane when activating the secondary pane without making it primary or collapsing the split", async () => {
    const store = makeStore();
    addTab(store, "browser-a");
    addTab(store, "browser-b");
    store.touch("browser-b");
    store.touch("browser-a");
    const onOpenAddress = vi.fn();

    const { container } = render(canvas(store, { onOpenAddress }));
    fireEvent.click(screen.getByRole("button", { name: "Split view" }));

    const allPanes = panes(container);
    const secondaryHeader = within(allPanes[1]).getByRole("toolbar", { name: "Page" });
    fireEvent.pointerDown(secondaryHeader);

    expect(selectFocusedBrowserId(store.getState())).toBe("browser-b");
    expect(selectSplitSecondaryId(store.getState())).toBe("browser-b");
    expect(paneBrowserIds(container)).toEqual(["browser-a", "browser-b"]);
    expect(allPanes[1]).toHaveAttribute("data-focused", "true");
    expect(secondaryHeader).toHaveAttribute("data-active", "true");

    fireEvent.click(within(secondaryHeader).getByRole("button", { name: /^Address:/ }));
    expect(onOpenAddress).toHaveBeenCalledWith("browser-b");
  });

  it("focuses the secondary split pane on browser_page_focused without remounting or swapping panes", async () => {
    const store = makeStore();
    addTab(store, "browser-a");
    addTab(store, "browser-b");
    store.touch("browser-b");
    store.touch("browser-a");

    const { container } = render(canvas(store));
    fireEvent.click(screen.getByRole("button", { name: "Split view" }));
    await waitFor(() => {
      expect(browserViewportCoordinator.getOwner("browser-a")).not.toBeNull();
      expect(browserViewportCoordinator.getOwner("browser-b")).not.toBeNull();
      expect(pageFocusListeners.size).toBe(1);
    });
    const ownerBeforeA = browserViewportCoordinator.getOwner("browser-a")?.surfaceId;
    const ownerBeforeB = browserViewportCoordinator.getOwner("browser-b")?.surfaceId;
    browserMocks.setBrowserVisible.mockClear();

    await act(async () => {
      for (const listener of pageFocusListeners) {
        listener({ browserId: "browser-b" });
      }
    });

    const allPanes = panes(container);
    expect(selectFocusedBrowserId(store.getState())).toBe("browser-b");
    expect(selectSplitSecondaryId(store.getState())).toBe("browser-b");
    expect(paneBrowserIds(container)).toEqual(["browser-a", "browser-b"]);
    expect(allPanes[0]).toHaveAttribute("data-focused", "false");
    expect(allPanes[1]).toHaveAttribute("data-focused", "true");
    // No remount or surface hide occurred when focus moved into the secondary page.
    expect(browserViewportCoordinator.getOwner("browser-a")?.surfaceId).toBe(ownerBeforeA);
    expect(browserViewportCoordinator.getOwner("browser-b")?.surfaceId).toBe(ownerBeforeB);
    expect(browserMocks.setBrowserVisible.mock.calls.filter(([, visible]) => visible === false)).toEqual([]);
  });

  it("ignores browser_page_focused for unrelated, mini, or non-split tabs", async () => {
    const store = makeStore();
    addTab(store, "browser-a");
    addTab(store, "browser-b");
    addTab(store, "browser-mini");
    addTab(store, "browser-other");
    store.touch("browser-b");
    store.touch("browser-a");
    store.setMini("browser-mini");

    render(canvas(store));
    fireEvent.click(screen.getByRole("button", { name: "Split view" }));
    await waitFor(() => expect(pageFocusListeners.size).toBe(1));

    const focusSpy = vi.spyOn(store, "focusSplitPane");
    await act(async () => {
      for (const listener of pageFocusListeners) {
        listener({ browserId: "browser-mini" });
        listener({ browserId: "browser-other" });
        listener({ browserId: "unknown-id" });
      }
    });

    expect(focusSpy).not.toHaveBeenCalled();
    expect(selectFocusedBrowserId(store.getState())).toBe("browser-a");
    expect(selectSplitSecondaryId(store.getState())).toBe("browser-b");

    // Closing the split stops reacting to single-pane focus events too.
    fireEvent.click(screen.getByRole("button", { name: "Close split pane" }));
    await act(async () => {
      for (const listener of pageFocusListeners) {
        listener({ browserId: "browser-a" });
      }
    });
    expect(focusSpy).not.toHaveBeenCalled();
  });

  it("renders both panes with distinct native surfaces", async () => {
    const store = makeStore();
    addTab(store, "browser-a");
    addTab(store, "browser-b");
    store.touch("browser-b");
    store.touch("browser-a");

    const { container } = render(canvas(store));
    fireEvent.click(screen.getByRole("button", { name: "Split view" }));

    expect(paneBrowserIds(container)).toEqual(["browser-a", "browser-b"]);
    expect(screen.getByRole("separator", { name: "Resize split" })).toBeInTheDocument();

    await waitFor(() => {
      expect(browserViewportCoordinator.getOwner("browser-a")).not.toBeNull();
      expect(browserViewportCoordinator.getOwner("browser-b")).not.toBeNull();
    });
    // Two panes, two surfaces: neither may drive the other's webview.
    const primary = browserViewportCoordinator.getOwner("browser-a");
    const secondary = browserViewportCoordinator.getOwner("browser-b");
    expect(primary?.surfaceId).not.toBe(secondary?.surfaceId);
  });

  it("swaps the panes, moving both native pages without hiding either", async () => {
    const store = makeStore();
    addTab(store, "browser-a");
    addTab(store, "browser-b");
    store.touch("browser-b");
    store.touch("browser-a");

    const { container } = render(canvas(store));
    // Both halves have the same size, so only their position tells them apart.
    const rectSpy = vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      const pane = this.dataset.testid === "browser-viewport"
        ? this.closest<HTMLElement>('[data-testid="browser-canvas-pane"]')
        : null;
      return pane ? new DOMRect(panes(container).indexOf(pane) * 500, 0, 500, 600) : new DOMRect();
    });
    onTestFinished(() => rectSpy.mockRestore());
    fireEvent.click(screen.getByRole("button", { name: "Split view" }));
    await waitFor(() => {
      expect(browserViewportCoordinator.getOwner("browser-a")).not.toBeNull();
      expect(browserViewportCoordinator.getOwner("browser-b")).not.toBeNull();
      expect(browserMocks.setBrowserBounds).toHaveBeenCalledWith("browser-b", { x: 500, y: 0, width: 500, height: 600 });
    });

    browserMocks.setBrowserVisible.mockClear();
    browserMocks.setBrowserBounds.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "Swap split panes" }));
    await waitFor(() => {
      expect(browserMocks.setBrowserBounds).toHaveBeenCalledWith("browser-a", { x: 500, y: 0, width: 500, height: 600 });
      expect(browserMocks.setBrowserBounds).toHaveBeenCalledWith("browser-b", { x: 0, y: 0, width: 500, height: 600 });
    });
    await act(async () => undefined);

    // The swap reorders two mounted panes; a remount would release each surface and hide it.
    expect(paneBrowserIds(container)).toEqual(["browser-b", "browser-a"]);
    expect(browserMocks.setBrowserVisible.mock.calls.filter(([, visible]) => visible === false)).toEqual([]);
    expect(browserViewportCoordinator.getOwner("browser-a")).not.toBeNull();
    expect(browserViewportCoordinator.getOwner("browser-b")).not.toBeNull();
  });

  it("persists the split ratio across a remount", () => {
    const store = makeStore();
    addTab(store, "browser-a");
    addTab(store, "browser-b");
    addTab(store, "browser-c");
    store.touch("browser-b");
    store.touch("browser-a");

    const first = render(canvas(store));
    fireEvent.click(screen.getByRole("button", { name: "Split view" }));
    // A split already open has its own swap and close buttons, so this one has nothing left to do.
    expect(screen.getByRole("button", { name: "Split view" })).toBeDisabled();
    fireEvent.keyDown(screen.getByRole("separator", { name: "Resize split" }), { key: "End" });

    expect(screen.getByRole("separator", { name: "Resize split" })).toHaveAttribute("aria-valuenow", "75");
    expect(window.localStorage.getItem(BROWSER_SPLIT_RATIO_STORAGE_KEY)).toBe("0.75");

    first.unmount();

    render(canvas(store));
    expect(screen.getByRole("separator", { name: "Resize split" })).toHaveAttribute("aria-valuenow", "75");
  });

  it("clamps the ratio to the 0.25-0.75 band and ignores an unreadable stored value", () => {
    expect(clampSplitRatio(0.9)).toBe(MAX_SPLIT_RATIO);
    expect(clampSplitRatio(0.1)).toBe(MIN_SPLIT_RATIO);
    expect(clampSplitRatio(Number.NaN)).toBe(DEFAULT_SPLIT_RATIO);
    expect(readStoredSplitRatio(null)).toBe(DEFAULT_SPLIT_RATIO);

    window.localStorage.setItem(BROWSER_SPLIT_RATIO_STORAGE_KEY, "not-a-number");
    expect(readStoredSplitRatio()).toBe(DEFAULT_SPLIT_RATIO);

    window.localStorage.setItem(BROWSER_SPLIT_RATIO_STORAGE_KEY, "0.94");
    expect(readStoredSplitRatio()).toBe(MAX_SPLIT_RATIO);
  });

  it("returns to a single fullscreen pane when the secondary is closed", async () => {
    const store = makeStore();
    addTab(store, "browser-a");
    addTab(store, "browser-b");
    store.touch("browser-b");
    store.touch("browser-a");

    const { container } = render(canvas(store));
    fireEvent.click(screen.getByRole("button", { name: "Split view" }));
    await waitFor(() => expect(browserViewportCoordinator.getOwner("browser-b")).not.toBeNull());

    fireEvent.click(screen.getByRole("button", { name: "Close split pane" }));

    expect(paneBrowserIds(container)).toEqual(["browser-a"]);
    expect(screen.queryByRole("separator", { name: "Resize split" })).toBeNull();
    await waitFor(() => expect(browserViewportCoordinator.getOwner("browser-b")).toBeNull());
    expect(browserViewportCoordinator.getOwner("browser-a")).not.toBeNull();
    expect(store.getState().tabs["browser-b"]).toBeDefined();
  });
});

describe("toBrowserPaneTab", () => {
  it("maps a store tab onto the pane's tab shape including profileId, private profile, worktreePath, and nav flags", () => {
    const store = makeStore();
    addTab(store, "cef", {
      title: "Cef",
      url: "https://cef.example.com/",
      engine: "chromium",
      profileId: "work",
      worktreeTag: { workspaceId: "ws-1", worktreePath: "/repo/wt", label: "wt" },
    });
    store.setState((prev) => ({
      ...prev,
      tabs: {
        ...prev.tabs,
        cef: { ...prev.tabs.cef, loading: true, canGoBack: true, canGoForward: false },
      },
    }));
    const pane = toBrowserPaneTab(store.getState().tabs.cef);

    expect(pane).toMatchObject({
      kind: "browser",
      id: "cef",
      browserId: "cef",
      url: "https://cef.example.com/",
      engine: "chromium",
      label: "Cef",
      profileId: "work",
      loading: true,
      canGoBack: true,
      canGoForward: false,
      worktreePath: "/repo/wt",
      worktreeLabel: "wt",
    });

    addTab(store, "secret", { title: "Secret", url: "https://secret.test/", private: true });
    expect(toBrowserPaneTab(store.getState().tabs.secret).profileId).toBe(PRIVATE_BROWSER_PROFILE.id);
  });

  it("shows a private indicator in the contents header and enables restored Back/Forward navigation", async () => {
    browserTabNavigation.clear();
    browserMocks.navigateBrowser.mockClear();
    saveBrowserSettings({ restoreTabsOnLaunch: true, rememberBrowsingHistory: true });
    browserTabNavigation.record("restored", "https://first.test/", "First", "default");
    browserTabNavigation.record("restored", "https://second.test/", "Second", "default");
    browserTabNavigation.restore("restored", "https://second.test/", false);

    const store = makeStore();
    addTab(store, "restored", { title: "Second", url: "https://second.test/", private: true });
    store.setState((prev) => ({
      ...prev,
      tabs: {
        ...prev.tabs,
        restored: { ...prev.tabs.restored, canGoBack: false, canGoForward: false },
      },
    }));
    store.touch("restored");

    render(canvas(store, {
      onBack: (id) => { void browserTabNavigation.planBack(id); },
    }));

    const header = screen.getByRole("toolbar", { name: "Page" });
    expect(within(header).getByRole("img", { name: "Private tab" })).toBeInTheDocument();
    const back = within(header).getByRole("button", { name: "Back" });
    expect(back).toBeEnabled();
    expect(within(header).getByRole("button", { name: "Forward" })).toBeDisabled();
    browserTabNavigation.clear();
  });

  it("applies trafficLightClearancePx only to the left-most contents header", () => {
    const store = makeStore();
    addTab(store, "browser-a");
    addTab(store, "browser-b");
    store.touch("browser-b");
    store.touch("browser-a");

    const { container } = render(canvas(store, { trafficLightClearancePx: 24 }));
    fireEvent.click(screen.getByRole("button", { name: "Split view" }));

    const allPanes = panes(container);
    const primaryHeader = within(allPanes[0]).getByTestId("maho-contents-header");
    const secondaryHeader = within(allPanes[1]).getByTestId("maho-contents-header");
    expect(primaryHeader.style.paddingLeft).toBe("32px");
    expect(secondaryHeader.style.paddingLeft).toBe("");
  });

  it("opens the More page tools menu with native occlusion and dispatches BrowserPane tool events", () => {
    const store = makeStore();
    addTab(store, "cef", { title: "CEF Docs", engine: "chromium" });
    store.touch("cef");

    const dispatched: BrowserPaneToolDetail[] = [];
    const listener = (event: Event) => {
      dispatched.push((event as CustomEvent<BrowserPaneToolDetail>).detail);
    };
    window.addEventListener(BROWSER_PANE_TOOL_EVENT, listener);
    onTestFinished(() => window.removeEventListener(BROWSER_PANE_TOOL_EVENT, listener));

    render(canvas(store));

    const moreButton = screen.getByTestId("maho-contents-header-more");
    fireEvent.click(moreButton);

    const menu = screen.getByTestId("maho-contents-header-more-menu");
    expect(menu).toHaveAttribute("role", "dialog");
    expect(menu).toHaveAttribute("data-native-terminal-occlusion", "rect");

    fireEvent.click(within(menu).getByRole("button", { name: "Translate page" }));
    expect(screen.queryByTestId("maho-contents-header-more-menu")).toBeNull();
    expect(dispatched).toEqual([{ browserId: "cef", action: "toggle-translate" }]);

    fireEvent.click(moreButton);
    const reopenedMenu = screen.getByTestId("maho-contents-header-more-menu");
    expect(within(reopenedMenu).queryByRole("button", { name: /Switch to System WebView/i })).toBeNull();
    expect(within(reopenedMenu).getByRole("button", { name: "Find in page" })).toBeInTheDocument();
    expect(within(reopenedMenu).getByRole("button", { name: "Print page" })).toBeInTheDocument();
    expect(within(reopenedMenu).getByRole("button", { name: "Developer Tools" })).toBeInTheDocument();
  });
});
