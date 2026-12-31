// Transient Mini Pane contracts, driven through the real store.
//
// `BrowserPane` is replaced by a probe: the point of these cases is the slot's lifecycle
// (replace, promote, close), not the native page surface, which the pane's own suite covers.
// Everything else - `browserStore`, Space fallback, the key handling - is the shipped code.

import { act, cleanup, fireEvent, render, renderHook, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { BrowserReloadOptions } from "../../../lib/browserTauri";

let lastBrowserPaneOnReload: ((options?: BrowserReloadOptions) => void) | undefined;

vi.mock("../../BrowserPane", () => ({
  BrowserPane: ({
    tab,
    chromeMode,
    visible,
    layoutKey,
    onReload,
  }: {
    tab: { browserId: string };
    chromeMode?: string;
    visible?: boolean;
    layoutKey?: string;
    onReload?: (options?: BrowserReloadOptions) => void;
  }) => {
    lastBrowserPaneOnReload = onReload;
    return (
      <div
        data-testid="browser-pane-probe"
        data-browser-id={tab.browserId}
        data-chrome={chromeMode}
        data-visible={String(visible)}
        data-layout-key={layoutKey}
      />
    );
  },
}));

/** The native page-focused shortcut events (`browser:shortcut-requested`) the pane subscribes to. */
const shortcutListeners = vi.hoisted(() => new Set<(payload: { browserId: string; action: string }) => void>());

vi.mock("../../../lib/browserTauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../../lib/browserTauri")>();
  return {
    ...actual,
    navigateBrowser: vi.fn(() => Promise.resolve()),
    reloadBrowser: vi.fn(() => Promise.resolve()),
    setBrowserVisible: vi.fn(() => Promise.resolve()),
    setBrowserBounds: vi.fn(() => Promise.resolve()),
    focusBrowser: vi.fn(() => Promise.resolve()),
    focusAppWebview: vi.fn(() => Promise.resolve()),
    onBrowserShortcutRequested: vi.fn((listener: (payload: { browserId: string; action: string }) => void) => {
      shortcutListeners.add(listener);
      return Promise.resolve(() => { shortcutListeners.delete(listener); });
    }),
  };
});

const toastMocks = vi.hoisted(() => ({ info: vi.fn(), success: vi.fn(), error: vi.fn() }));
vi.mock("sonner", () => ({ toast: toastMocks }));
vi.mock("../../ui/sonner", () => ({ toast: toastMocks }));

import {
  DEFAULT_SPACE_ID,
  createBrowserStore,
  selectTodayTabs,
  type BrowserStore,
} from "../../../state/browserStore";
import { browserViewportCoordinator } from "../../../lib/browserViewportCoordinator";
import { focusAppWebview, focusBrowser, navigateBrowser, reloadBrowser, setBrowserVisible } from "../../../lib/browserTauri";
import {
  notifyNativeSurfaceOcclusionChanged,
  resetNativeTerminalVisibilityForTests,
  useNativeSurfaceUnobstructed,
  useNativeTerminalVisibilityState,
} from "../../../lib/nativeTerminalVisibility";
import { MAHO_MINI_PANE_PREFS_STORAGE_KEY } from "../../../lib/storageKeys";
import {
  DEFAULT_MINI_PANE_GEOMETRY,
  DEFAULT_MINI_PANE_HEIGHT,
  DEFAULT_MINI_PANE_WIDTH,
  MINI_PANE_VIEWPORT_MARGIN,
  loadMahoMiniPaneGeometry,
  saveMahoMiniPaneGeometry,
} from "../../../lib/mahoMiniPanePrefs";
import { toast } from "../../ui/sonner";
import { MahoMiniPane } from "./MahoMiniPane";

function makeStore(): BrowserStore {
  return createBrowserStore({ storage: null, now: () => 1_700_000_000_000 });
}

function seed(store: BrowserStore, browserId: string, url = `https://${browserId}.test/`): void {
  expect(store.upsertTab({ browserId, url, title: browserId }).ok).toBe(true);
}

function paneProps(store: BrowserStore) {
  return {
    store,
    scheme: "dark" as const,
    onDestroyMiniSession: vi.fn(),
    onPromoted: vi.fn(),
  };
}

describe("MahoMiniPane", () => {
  beforeEach(() => {
    window.localStorage.clear();
    browserViewportCoordinator.reset();
  });

  it("renders the live mini browser through BrowserPane with minimal chrome", () => {
    const store = makeStore();
    seed(store, "mini-1", "https://example.com/docs");
    expect(store.setMini("mini-1").ok).toBe(true);

    render(<MahoMiniPane store={store} scheme="dark" onDestroyMiniSession={vi.fn()} />);

    const probe = screen.getByTestId("browser-pane-probe");
    expect(probe).toHaveAttribute("data-browser-id", "mini-1");
    expect(probe).toHaveAttribute("data-chrome", "maho-minimal");
    expect(probe).toHaveAttribute("data-visible", "true");
    // The address field is centered on the bare host, Maho-style.
    expect(screen.getByRole("textbox", { name: "Address" })).toHaveValue("example.com");
    expect(screen.getByTestId("maho-mini-space-chip")).toHaveTextContent("Personal");
  });

  it("keeps the bar's room for the host: the shortcut lives in the tooltip, not as bar text", () => {
    const store = makeStore();
    seed(store, "mini-1", "https://example.com/docs");
    expect(store.setMini("mini-1").ok).toBe(true);

    render(<MahoMiniPane store={store} scheme="dark" onDestroyMiniSession={vi.fn()} />);

    const promote = screen.getByRole("button", { name: "Open in Personal" });
    expect(promote.querySelector("kbd")).toBeNull();
    expect(promote.getAttribute("aria-keyshortcuts")).toMatch(/^(Meta|Control)\+O$/);
    expect(promote.getAttribute("title")).toMatch(/\((⌘O|Ctrl\+O)\)$/);
    // The Space name is its own element, so the stylesheet can collapse the chip to its icon.
    expect(screen.getByTestId("maho-mini-space-chip").querySelector(".maho-mini-space-name")).toHaveTextContent("Personal");
  });

  it("replaces a single slot and destroys the previous transient session", () => {
    const store = makeStore();
    seed(store, "mini-1");
    seed(store, "mini-2");
    expect(store.setMini("mini-1").ok).toBe(true);
    const props = paneProps(store);

    render(<MahoMiniPane {...props} />);
    expect(screen.getByTestId("browser-pane-probe")).toHaveAttribute("data-browser-id", "mini-1");

    act(() => {
      expect(store.setMini("mini-2").ok).toBe(true);
    });

    expect(screen.getByTestId("browser-pane-probe")).toHaveAttribute("data-browser-id", "mini-2");
    expect(props.onDestroyMiniSession).toHaveBeenCalledTimes(1);
    expect(props.onDestroyMiniSession).toHaveBeenCalledWith("mini-1");
  });

  it("promotes the same browserId into the target Space on Cmd/Ctrl+O without destroying it", () => {
    const store = makeStore();
    const work = store.createSpace({ name: "Work" });
    expect(work.ok).toBe(true);
    if (!work.ok) return;
    seed(store, "mini-1");
    expect(store.setMini("mini-1").ok).toBe(true);
    const props = paneProps(store);

    render(<MahoMiniPane {...props} targetSpaceId={work.value.id} />);
    fireEvent.keyDown(window, { key: "o", metaKey: true });

    expect(props.onPromoted).toHaveBeenCalledTimes(1);
    expect(props.onPromoted).toHaveBeenCalledWith("mini-1", work.value.id);
    expect(store.getState().miniBrowserId).toBeNull();
    // Same browserId, now a real tab in the target Space's Today - no reload, no re-create.
    expect(selectTodayTabs(store.getState(), work.value.id).map((tab) => tab.browserId)).toEqual(["mini-1"]);
    expect(props.onDestroyMiniSession).not.toHaveBeenCalled();
  });

  it("promotes from the Open in <Space> button too", () => {
    const store = makeStore();
    seed(store, "mini-1");
    expect(store.setMini("mini-1").ok).toBe(true);
    const props = paneProps(store);

    render(<MahoMiniPane {...props} />);
    fireEvent.click(screen.getByRole("button", { name: "Open in Personal" }));

    expect(props.onPromoted).toHaveBeenCalledWith("mini-1", DEFAULT_SPACE_ID);
    expect(props.onDestroyMiniSession).not.toHaveBeenCalled();
  });

  it("falls back to the active Space when the target Space was deleted", () => {
    const store = makeStore();
    const work = store.createSpace({ name: "Work" });
    expect(work.ok).toBe(true);
    if (!work.ok) return;
    seed(store, "mini-1");
    expect(store.setMini("mini-1").ok).toBe(true);
    const props = paneProps(store);

    render(<MahoMiniPane {...props} targetSpaceId={work.value.id} />);
    act(() => {
      expect(store.deleteSpace(work.value.id).ok).toBe(true);
    });

    const promoteButton = screen.getByRole("button", { name: "Open in Personal" });
    fireEvent.click(promoteButton);

    expect(props.onPromoted).toHaveBeenCalledWith("mini-1", DEFAULT_SPACE_ID);
    expect(selectTodayTabs(store.getState(), DEFAULT_SPACE_ID).map((tab) => tab.browserId)).toEqual(["mini-1"]);
    expect(store.getState().miniBrowserId).toBeNull();
  });

  it("closes on Esc, clearing the slot and terminating the transient session", () => {
    const store = makeStore();
    seed(store, "mini-1");
    expect(store.setMini("mini-1").ok).toBe(true);
    const props = paneProps(store);

    render(<MahoMiniPane {...props} />);
    fireEvent.keyDown(window, { key: "Escape" });

    expect(store.getState().miniBrowserId).toBeNull();
    expect(props.onDestroyMiniSession).toHaveBeenCalledTimes(1);
    expect(props.onDestroyMiniSession).toHaveBeenCalledWith("mini-1");
    expect(props.onPromoted).not.toHaveBeenCalled();
    expect(screen.queryByTestId("browser-pane-probe")).toBeNull();
  });

  it("closes on the × button exactly once", () => {
    const store = makeStore();
    seed(store, "mini-1");
    expect(store.setMini("mini-1").ok).toBe(true);
    const props = paneProps(store);
    const onClose = vi.fn();

    render(<MahoMiniPane {...props} onClose={onClose} />);
    fireEvent.click(screen.getByRole("button", { name: "Close mini" }));

    expect(store.getState().miniBrowserId).toBeNull();
    expect(props.onDestroyMiniSession).toHaveBeenCalledTimes(1);
    expect(props.onDestroyMiniSession).toHaveBeenCalledWith("mini-1");
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("ignores the promote shortcut while the host hides it", () => {
    const store = makeStore();
    seed(store, "mini-1");
    expect(store.setMini("mini-1").ok).toBe(true);
    const props = paneProps(store);

    render(<MahoMiniPane {...props} visible={false} />);
    fireEvent.keyDown(window, { key: "o", metaKey: true });

    expect(props.onPromoted).not.toHaveBeenCalled();
    expect(store.getState().miniBrowserId).toBe("mini-1");
  });

  it("never claims or hides the native surface of a live pane while the host hides it", async () => {
    const store = makeStore();
    seed(store, "mini-1");
    expect(store.setMini("mini-1").ok).toBe(true);

    // A live worktree split (or Browser-mode pane) already owns the one native surface.
    const liveOwner = browserViewportCoordinator.claim("mini-1", "worktree-split-surface", 0);
    expect(browserViewportCoordinator.getOwner("mini-1")).toEqual({
      surfaceId: "worktree-split-surface",
      priority: 0,
    });

    render(<MahoMiniPane store={store} scheme="dark" visible={false} onDestroyMiniSession={vi.fn()} />);
    await act(async () => {});

    // No BrowserPane mounts while hidden, so nothing claims the surface and nothing hides it.
    expect(screen.queryByTestId("browser-pane-probe")).toBeNull();
    expect(screen.getByTestId("maho-mini-pane")).toHaveAttribute("data-visible", "false");
    expect(browserViewportCoordinator.getOwner("mini-1")).toEqual({
      surfaceId: "worktree-split-surface",
      priority: 0,
    });
    expect(liveOwner.isOwner()).toBe(true);
    expect(vi.mocked(setBrowserVisible)).not.toHaveBeenCalledWith("mini-1", false);
    expect(vi.mocked(setBrowserVisible)).not.toHaveBeenCalledWith("mini-1", true);
    // The transient session itself survives: only the surface is untouched.
    expect(store.getState().miniBrowserId).toBe("mini-1");

    liveOwner.release();
  });

  it("claims the surface once the host shows it again", async () => {
    const store = makeStore();
    seed(store, "mini-1");
    expect(store.setMini("mini-1").ok).toBe(true);

    const { rerender } = render(<MahoMiniPane store={store} scheme="dark" visible={false} onDestroyMiniSession={vi.fn()} />);
    expect(screen.queryByTestId("browser-pane-probe")).toBeNull();

    rerender(<MahoMiniPane store={store} scheme="dark" visible onDestroyMiniSession={vi.fn()} />);
    expect(screen.getByTestId("browser-pane-probe")).toHaveAttribute("data-browser-id", "mini-1");
  });

  it("compacts without destroying the session and expands the same browser", () => {
    const store = makeStore();
    seed(store, "mini-1");
    store.setMini("mini-1");
    const props = paneProps(store);
    render(<MahoMiniPane {...props} />);
    fireEvent.click(screen.getByRole("button", { name: "Compact Mini window" }));
    expect(screen.getByTestId("maho-mini-pane")).toHaveAttribute("data-compact", "true");
    expect(screen.queryByTestId("browser-pane-probe")).toBeNull();
    expect(props.onDestroyMiniSession).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Expand Mini window" }));
    expect(screen.getByTestId("browser-pane-probe")).toHaveAttribute("data-browser-id", "mini-1");
  });

  it("copies the full URL rather than the displayed host", () => {
    const store = makeStore();
    seed(store, "mini-1", "https://example.com/docs");
    store.setMini("mini-1");
    const onCopyUrl = vi.fn();
    render(<MahoMiniPane {...paneProps(store)} onCopyUrl={onCopyUrl} />);
    fireEvent.click(screen.getByRole("button", { name: "Copy link" }));
    expect(onCopyUrl).toHaveBeenCalledWith("https://example.com/docs");
  });

  it("tints the card with the light Space palette in the light scheme", () => {
    const store = makeStore();
    seed(store, "mini-1");
    store.setMini("mini-1");
    const { rerender } = render(<MahoMiniPane {...paneProps(store)} scheme="light" />);
    const lightSurface = screen.getByTestId("maho-mini-pane").style.getPropertyValue("--maho-space-surface");
    rerender(<MahoMiniPane {...paneProps(store)} scheme="dark" />);
    const darkSurface = screen.getByTestId("maho-mini-pane").style.getPropertyValue("--maho-space-surface");
    expect(lightSurface).not.toBe("");
    expect(lightSurface).not.toBe(darkSurface);
  });

  it("renders nothing without a mini slot", () => {
    const store = makeStore();
    render(<MahoMiniPane store={store} scheme="dark" onDestroyMiniSession={vi.fn()} />);
    expect(screen.queryByTestId("maho-mini-pane")).toBeNull();
  });
});

describe("MahoMiniPane as Peek's card", () => {
  beforeEach(() => {
    window.localStorage.clear();
    browserViewportCoordinator.reset();
    resetNativeTerminalVisibilityForTests();
    lastBrowserPaneOnReload = undefined;
    vi.mocked(navigateBrowser).mockClear();
    vi.mocked(reloadBrowser).mockClear();
    vi.mocked(focusBrowser).mockClear();
    vi.mocked(focusAppWebview).mockClear();
  });

  afterEach(() => {
    cleanup();
    resetNativeTerminalVisibilityForTests();
    document.body.innerHTML = "";
  });

  function openMini(url = "https://www.docs.example.co.uk/guide"): { store: BrowserStore; props: ReturnType<typeof paneProps> } {
    const store = makeStore();
    seed(store, "mini-1", url);
    expect(store.setMini("mini-1").ok).toBe(true);
    return { store, props: paneProps(store) };
  }

  it("presents a rounded card over the canvas edge, docked to the right margin", () => {
    const { props } = openMini();
    render(<MahoMiniPane {...props} />);

    const card = screen.getByTestId("maho-mini-pane");
    expect(card).toHaveAttribute("data-presentation", "peek");
    expect(card).toHaveAttribute("data-docked", "true");
    expect(card.className).toContain("maho-mini-card");
    expect(card.style.width).toBe(`${DEFAULT_MINI_PANE_WIDTH}px`);
    expect(card.style.height).toBe(`${DEFAULT_MINI_PANE_HEIGHT}px`);
    expect(card.style.position).toBe("fixed");
    // Docked to the canvas's right margin, not to a 0 offset that would clip the shadow.
    expect(card.style.right).toBe(`${MINI_PANE_VIEWPORT_MARGIN}px`);
    expect(card.style.left).toBe("");
  });

  it("shortens the address pill and tab label to the registrable domain", () => {
    const { props } = openMini("https://www.docs.example.co.uk/guide");
    render(<MahoMiniPane {...props} />);

    expect(screen.getByRole("textbox", { name: "Address" })).toHaveValue("example.co.uk");
    expect(screen.getByRole("textbox", { name: "Address" })).toHaveAttribute("title", "example.co.uk");
  });

  it("keeps a hosting-platform subdomain whole instead of folding it to the platform", () => {
    const { props } = openMini("https://ferryx.github.io/ferryx/");
    render(<MahoMiniPane {...props} />);

    expect(screen.getByRole("textbox", { name: "Address" })).toHaveValue("ferryx.github.io");
  });

  it("forwards keyboard focus to the native page when the page area is clicked", () => {
    const { props } = openMini();
    const onFocusPage = vi.fn();
    render(<MahoMiniPane {...props} onFocusPage={onFocusPage} />);

    fireEvent.pointerDown(screen.getByTestId("maho-mini-page"));
    expect(onFocusPage).toHaveBeenCalledTimes(1);
    expect(onFocusPage).toHaveBeenCalledWith("mini-1");
  });

  it("calls focusBrowser when the host does not supply its own focus forwarding", () => {
    const { props } = openMini();
    render(<MahoMiniPane {...props} />);

    fireEvent.pointerDown(screen.getByTestId("maho-mini-page"));
    expect(vi.mocked(focusBrowser)).toHaveBeenCalledWith("mini-1");
  });

  it("restores the stored card geometry, including a dragged position", () => {
    const { props } = openMini();
    saveMahoMiniPaneGeometry({ width: 440, height: 560, x: 88, y: 132 }, window.localStorage);
    render(<MahoMiniPane {...props} />);

    const card = screen.getByTestId("maho-mini-pane");
    expect(card).toHaveAttribute("data-docked", "false");
    expect(card.style.width).toBe("440px");
    expect(card.style.height).toBe("560px");
    expect(card.style.left).toBe("88px");
    expect(card.style.top).toBe("132px");
  });

  it("reads an unusable stored geometry as the docked default instead of failing", () => {
    const { props } = openMini();
    window.localStorage.setItem(MAHO_MINI_PANE_PREFS_STORAGE_KEY, "{not json");
    render(<MahoMiniPane {...props} />);

    const card = screen.getByTestId("maho-mini-pane");
    expect(card).toHaveAttribute("data-docked", "true");
    expect(card.style.width).toBe(`${DEFAULT_MINI_PANE_GEOMETRY.width}px`);
  });

  it("takes geometry from the host, and drags by the bar and resizes from the corner grip", () => {
    const { props } = openMini();
    render(<MahoMiniPane {...props} initialGeometry={{ width: 420, height: 500, x: 40, y: 60 }} />);

    const card = screen.getByTestId("maho-mini-pane");
    expect(card.style.left).toBe("40px");

    // Both gestures are exposed as grab surfaces; the page area itself is never a drag handle.
    expect(document.querySelector('[data-maho-mini-drag="move"]')).not.toBeNull();
    expect(document.querySelector('[data-maho-mini-drag="resize"]')).not.toBeNull();
    expect(screen.getByRole("button", { name: "Resize Mini window" })).toBeInTheDocument();
  });

  it("moves a docked card from where it is drawn, keeps it undocked past an edge, and leaves it docked on a click", () => {
    const { props } = openMini();
    render(<MahoMiniPane {...props} />);
    const card = screen.getByTestId("maho-mini-pane");
    card.getBoundingClientRect = () => new DOMRect(632, 64, 380, 520);
    const bar = document.querySelector<HTMLElement>('[data-maho-mini-drag="move"]')!;

    fireEvent.pointerDown(bar, { clientX: 700, clientY: 80 });
    fireEvent.pointerMove(window, { clientX: 700, clientY: 80 });
    fireEvent.pointerUp(window, { clientX: 700, clientY: 80 });
    expect(card).toHaveAttribute("data-docked", "true");
    expect(loadMahoMiniPaneGeometry(window.localStorage)).toEqual(DEFAULT_MINI_PANE_GEOMETRY);

    fireEvent.pointerDown(bar, { clientX: 700, clientY: 80 });
    fireEvent.pointerMove(window, { clientX: 600, clientY: 80 });
    expect(card).toHaveAttribute("data-docked", "false");
    expect([card.style.left, card.style.top]).toEqual(["532px", "64px"]);

    fireEvent.pointerMove(window, { clientX: 600, clientY: -200 });
    fireEvent.pointerUp(window, { clientX: 600, clientY: -200 });
    expect(card).toHaveAttribute("data-docked", "false");
    expect([card.style.left, card.style.top]).toEqual(["532px", `${MINI_PANE_VIEWPORT_MARGIN}px`]);
  });

  it("tells its page the card moved when the agent panel opens or the card is dragged", () => {
    const { props } = openMini();
    const { rerender } = render(<MahoMiniPane {...props} />);
    const layoutKey = () => screen.getByTestId("browser-pane-probe").getAttribute("data-layout-key");
    const closed = layoutKey();

    rerender(<MahoMiniPane {...props} rightOffset={320} />);
    const beside = layoutKey();
    expect(beside).not.toBe(closed);

    const bar = document.querySelector<HTMLElement>('[data-maho-mini-drag="move"]')!;
    fireEvent.pointerDown(bar, { clientX: 400, clientY: 80 });
    fireEvent.pointerMove(window, { clientX: 440, clientY: 100 });
    const dragged = layoutKey();
    expect(dragged).not.toBe(beside);
    fireEvent.pointerMove(window, { clientX: 460, clientY: 100 });
    expect(layoutKey()).not.toBe(dragged);
    fireEvent.pointerUp(window, { clientX: 460, clientY: 100 });
  });

  it("hides the card without dropping the session when the host hides it", () => {
    const { store, props } = openMini();
    render(<MahoMiniPane {...props} visible={false} />);

    expect(screen.getByTestId("maho-mini-pane")).toHaveAttribute("data-visible", "false");
    expect(store.getState().miniBrowserId).toBe("mini-1");
  });

  // r2 new 2: outside Browser mode nothing else answers a page-focused Cmd/Ctrl+L on the mini.
  it("focuses its Address field on a page-focused Cmd+L for its own page when the host asks it to", async () => {
    const { props } = openMini();
    render(<MahoMiniPane {...props} answersAddressShortcut />);
    await act(async () => {});
    const address = screen.getByRole("textbox", { name: "Address" });
    expect(address).not.toHaveFocus();

    act(() => { for (const listener of shortcutListeners) listener({ browserId: "other", action: "focus-address" }); });
    act(() => { for (const listener of shortcutListeners) listener({ browserId: "mini-1", action: "reload" }); });
    expect(address).not.toHaveFocus();

    await act(async () => { for (const listener of shortcutListeners) listener({ browserId: "mini-1", action: "focus-address" }); });
    expect(address).toHaveFocus();
    expect(vi.mocked(focusAppWebview)).toHaveBeenCalledTimes(1);
  });

  it("leaves Cmd+L alone when the host routes it (Browser mode's Command Bar)", async () => {
    const { props } = openMini();
    render(<MahoMiniPane {...props} />);
    await act(async () => {});
    expect(shortcutListeners.size).toBe(0);
  });

  it("exposes a browser-only rect occluder that masks overlapped sibling panes, keeps its own page visible, and updates on move/resize without yielding terminals", async () => {
    const { props } = openMini();
    const terminalHook = renderHook(() => useNativeTerminalVisibilityState());

    const overlappedPane = document.createElement("div");
    overlappedPane.getBoundingClientRect = () => ({ left: 40, top: 40, right: 500, bottom: 600, width: 460, height: 560, x: 40, y: 40, toJSON: () => ({}) } as DOMRect);
    const splitPane = document.createElement("div");
    splitPane.getBoundingClientRect = () => ({ left: 560, top: 40, right: 980, bottom: 600, width: 420, height: 560, x: 560, y: 40, toJSON: () => ({}) } as DOMRect);
    document.body.append(overlappedPane, splitPane);

    const overlappedHook = renderHook(() => useNativeSurfaceUnobstructed({ current: overlappedPane }));
    const splitHook = renderHook(() => useNativeSurfaceUnobstructed({ current: splitPane }));

    render(<MahoMiniPane {...props} initialGeometry={{ width: 380, height: 500, x: 50, y: 60 }} />);
    const card = screen.getByTestId("maho-mini-pane");
    expect(card).toHaveAttribute("data-native-browser-occlusion", "rect");
    let cardBox = { left: 50, top: 60, right: 430, bottom: 560, width: 380, height: 500, x: 50, y: 60, toJSON: () => ({}) } as DOMRect;
    card.getBoundingClientRect = () => cardBox;

    const innerProbe = screen.getByTestId("browser-pane-probe");
    innerProbe.getBoundingClientRect = () => cardBox;
    const innerHook = renderHook(() => useNativeSurfaceUnobstructed({ current: innerProbe }));

    await act(async () => {
      notifyNativeSurfaceOcclusionChanged();
    });

    expect(overlappedHook.result.current).toBe(false);
    expect(splitHook.result.current).toBe(true);
    expect(innerHook.result.current).toBe(true);
    expect(terminalHook.result.current).toEqual({ visible: true, interactive: true });

    // Dragging the mini card's bar onto the split pane moves the occlusion rect with it.
    const bar = document.querySelector<HTMLElement>('[data-maho-mini-drag="move"]');
    if (!bar) throw new Error("Expected mini drag bar");
    cardBox = { left: 570, top: 60, right: 950, bottom: 560, width: 380, height: 500, x: 570, y: 60, toJSON: () => ({}) } as DOMRect;
    await act(async () => {
      fireEvent.pointerDown(bar, { pointerId: 1, button: 0, clientX: 100, clientY: 80 });
      fireEvent.pointerMove(window, { pointerId: 1, clientX: 620, clientY: 80 });
      fireEvent.pointerUp(window, { pointerId: 1, clientX: 620, clientY: 80 });
    });

    expect(overlappedHook.result.current).toBe(true);
    expect(splitHook.result.current).toBe(false);
    expect(innerHook.result.current).toBe(true);
    expect(terminalHook.result.current).toEqual({ visible: true, interactive: true });
  });

  it("ignores Escape when prevented, handled by find bar, blocked by command bar/menus/IME, or typed in a terminal", () => {
    const { store, props } = openMini();
    const findClosed = vi.fn();
    render(
      <div>
        <div data-testid="native-terminal-pane">
          <textarea data-testid="terminal-input" />
        </div>
        <div data-testid="browser-find-bar">
          <input
            aria-label="Find in page"
            onKeyDown={(event) => {
              if (event.key === "Escape") {
                event.preventDefault();
                findClosed();
              }
            }}
          />
        </div>
        <MahoMiniPane {...props} />
      </div>,
    );

    // 1. Find bar bubbles Escape to window with defaultPrevented=true: find closes, mini survives.
    const findInput = screen.getByRole("textbox", { name: "Find in page" });
    findInput.focus();
    fireEvent.keyDown(findInput, { key: "Escape" });
    expect(findClosed).toHaveBeenCalledTimes(1);
    expect(store.getState().miniBrowserId).toBe("mini-1");
    expect(props.onDestroyMiniSession).not.toHaveBeenCalled();

    // 2. Escape typed into a focused terminal never destroys the floating mini.
    const terminalInput = screen.getByTestId("terminal-input");
    terminalInput.focus();
    fireEvent.keyDown(terminalInput, { key: "Escape" });
    fireEvent.keyDown(window, { key: "Escape" });
    expect(store.getState().miniBrowserId).toBe("mini-1");
    expect(props.onDestroyMiniSession).not.toHaveBeenCalled();

    // Move focus back to the mini's Address bar for the remaining overlay/IME checks.
    const address = screen.getByRole("textbox", { name: "Address" });
    address.focus();

    // 3. Explicit defaultPrevented event is ignored.
    const prevented = new KeyboardEvent("keydown", { key: "Escape", cancelable: true, bubbles: true });
    prevented.preventDefault();
    window.dispatchEvent(prevented);
    expect(store.getState().miniBrowserId).toBe("mini-1");

    // 4. IME composition Escape (including WebKit post-compositionend keyCode 229) is ignored.
    fireEvent.compositionStart(address);
    fireEvent.keyDown(address, { key: "Escape", isComposing: true });
    fireEvent.compositionEnd(address);
    fireEvent.keyDown(address, { key: "Escape", isComposing: false, keyCode: 229 });
    expect(store.getState().miniBrowserId).toBe("mini-1");

    // 5. Command bar or open menu mounted after the mini keeps ownership of Escape.
    const commandBar = document.createElement("div");
    commandBar.setAttribute("data-maho-command-bar", "true");
    commandBar.setAttribute("role", "dialog");
    document.body.appendChild(commandBar);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(store.getState().miniBrowserId).toBe("mini-1");
    commandBar.remove();

    const menu = document.createElement("div");
    menu.setAttribute("role", "menu");
    document.body.appendChild(menu);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(store.getState().miniBrowserId).toBe("mini-1");
    menu.remove();

    // 6. An unconsumed Escape with no higher surface or terminal focus still closes the mini.
    fireEvent.keyDown(window, { key: "Escape" });
    expect(store.getState().miniBrowserId).toBeNull();
    expect(props.onDestroyMiniSession).toHaveBeenCalledTimes(1);
  });

  it("ignores IME-composing Enter (including WebKit post-compositionend keyCode 229) and navigates on normal Enter", () => {
    const { props } = openMini("https://example.com");
    render(<MahoMiniPane {...props} />);
    const address = screen.getByRole("textbox", { name: "Address" });
    fireEvent.change(address, { target: { value: "ferryx.dev" } });

    fireEvent.compositionStart(address);
    fireEvent.keyDown(address, { key: "Enter", isComposing: true });
    fireEvent.compositionEnd(address);
    fireEvent.keyDown(address, { key: "Enter", isComposing: false, keyCode: 229 });
    expect(vi.mocked(navigateBrowser)).not.toHaveBeenCalled();

    fireEvent.keyDown(address, { key: "Enter" });
    expect(vi.mocked(navigateBrowser)).toHaveBeenCalledTimes(1);
    expect(vi.mocked(navigateBrowser)).toHaveBeenCalledWith("mini-1", "https://ferryx.dev");
  });

  it("does not double-handle reload, reload-hard, back, or forward and forwards reload options from BrowserPane", async () => {
    const { props } = openMini();
    render(<MahoMiniPane {...props} answersAddressShortcut />);
    await act(async () => {});

    for (const action of ["reload", "reload-hard", "back", "forward"]) {
      act(() => {
        for (const listener of shortcutListeners) listener({ browserId: "mini-1", action });
      });
    }
    fireEvent.keyDown(window, { key: "r", metaKey: true });
    fireEvent.keyDown(window, { key: "r", metaKey: true, shiftKey: true });
    fireEvent.keyDown(window, { key: "[", metaKey: true });
    fireEvent.keyDown(window, { key: "]", metaKey: true });
    expect(vi.mocked(reloadBrowser)).not.toHaveBeenCalled();

    lastBrowserPaneOnReload?.({ ignoreCache: true });
    expect(vi.mocked(reloadBrowser)).toHaveBeenCalledTimes(1);
    expect(vi.mocked(reloadBrowser)).toHaveBeenCalledWith("mini-1", { ignoreCache: true });
  });

  it("offsets docked mini by rightOffset and keeps dragged mini out of the agent panel and reachable on 900px windows", () => {
    const originalInnerWidth = window.innerWidth;
    Object.defineProperty(window, "innerWidth", { configurable: true, value: 900 });
    try {
      const { props } = openMini();
      render(<MahoMiniPane {...props} rightOffset={320} />);
      const dockedCard = screen.getByTestId("maho-mini-pane");
      expect(dockedCard.style.position).toBe("fixed");
      expect(dockedCard.style.top).toBe("64px");
      expect(dockedCard.style.right).toBe(`${MINI_PANE_VIEWPORT_MARGIN + 320}px`);
      expect(dockedCard.style.maxWidth).toBe(`calc(100vw - ${MINI_PANE_VIEWPORT_MARGIN * 2 + 320}px)`);

      // Dragged mini positioned over the panel at x=520 clamps left to 900 - 320 - 380 - 12 = 188px.
      cleanup();
      render(
        <MahoMiniPane
          {...props}
          rightOffset={320}
          initialGeometry={{ width: DEFAULT_MINI_PANE_WIDTH, height: DEFAULT_MINI_PANE_HEIGHT, x: 520, y: 80 }}
        />,
      );
      const clampedDraggedCard = screen.getByTestId("maho-mini-pane");
      expect(clampedDraggedCard.style.left).toBe("188px");
      expect(
        Number.parseInt(clampedDraggedCard.style.left, 10) + Number.parseInt(clampedDraggedCard.style.width, 10),
      ).toBeLessThanOrEqual(900 - 320 - MINI_PANE_VIEWPORT_MARGIN);

      // Oversized dragged mini at 900px shrinks width to 900 - 320 - 24 = 556px and stays reachable at left=12px.
      cleanup();
      render(
        <MahoMiniPane
          {...props}
          rightOffset={320}
          initialGeometry={{ width: 650, height: DEFAULT_MINI_PANE_HEIGHT, x: 400, y: 80 }}
        />,
      );
      const oversizedCard = screen.getByTestId("maho-mini-pane");
      expect(oversizedCard.style.width).toBe(`${900 - 320 - MINI_PANE_VIEWPORT_MARGIN * 2}px`);
      expect(oversizedCard.style.left).toBe(`${MINI_PANE_VIEWPORT_MARGIN}px`);
    } finally {
      Object.defineProperty(window, "innerWidth", { configurable: true, value: originalInnerWidth });
    }
  });

  it("reports mini reload failures exactly once via reportMahoActionFailure", async () => {
    vi.mocked(toast.error).mockClear();
    vi.mocked(reloadBrowser).mockRejectedValueOnce(new Error("mini-reload-boom"));
    const { props } = openMini();
    render(<MahoMiniPane {...props} />);

    lastBrowserPaneOnReload?.();
    await vi.waitFor(() => expect(vi.mocked(toast.error)).toHaveBeenCalledTimes(1));
    expect(vi.mocked(toast.error)).toHaveBeenCalledWith(
      "Reload failed. Something went wrong. Try again.",
      { action: { label: "Copy details", onClick: expect.any(Function) } },
    );
  });
});
