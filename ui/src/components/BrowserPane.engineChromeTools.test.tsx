import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { BrowserTab } from "../lib/types";
import { BROWSER_SHORTCUT_EVENT, type BrowserShortcutAction } from "../lib/browserTauri";
import { saveBrowserSettings, searchUrlFor } from "../lib/browserSettings";
import { isBrowserReaderOpen, setBrowserReaderOpen } from "../lib/browserReader";
import { browserStore } from "../state/browserStore";
import { BrowserPane } from "./BrowserPane";

type NativeShortcut = (payload: { browserId: string; action: BrowserShortcutAction }) => void;
const native = vi.hoisted(() => ({ listeners: new Set<NativeShortcut>() }));
type ElementPicked = (payload: { browserId: string }) => void;
const picks = vi.hoisted(() => ({ listeners: new Set<ElementPicked>() }));

const coreMocks = vi.hoisted(() => ({
  legacyEngineDrawsChrome: true,
  invoke: vi.fn(async (cmd: string) => {
    if (cmd === "cmd_browser_engine_offscreen") return false;
    if (cmd === "cmd_browser_engine_draws_chrome") return coreMocks.legacyEngineDrawsChrome;
    if (cmd === "cmd_browser_history_list") {
      return [{ url: "https://history.test/a", title: "History A", visitCount: 3, lastVisitedAt: 1, frecency: 10 }];
    }
    if (cmd === "cmd_browser_search_suggest") return ["ferryx docs"];
    throw new Error(`unmocked command ${cmd}`);
  }),
}));

const browserMocks = vi.hoisted(() => ({
  setBrowserBounds: vi.fn(async () => undefined),
  setBrowserVisible: vi.fn(async (_browserId: string, _visible: boolean) => undefined),
  onBrowserShortcutRequested: vi.fn(async (listener: NativeShortcut) => {
    native.listeners.add(listener);
    return () => { native.listeners.delete(listener); };
  }),
  onBrowserDownloadRequested: vi.fn(async () => () => undefined),
  onBrowserElementPicked: vi.fn(async (listener: ElementPicked) => {
    picks.listeners.add(listener);
    return () => { picks.listeners.delete(listener); };
  }),
  finishBrowserElementPick: vi.fn(async () => ({
    session_id: "s",
    timestamp_ms: 1,
    screenshot_png_base64: "iVBORw0KGgo=",
    dom_elements: [{ id: "bump", tag: "button", bounds: [8, 80, 50, 21] as [number, number, number, number] }],
  })),
  ensureBrowser: vi.fn(async (request: { browserId: string }) => ({ browserId: request.browserId })),
  getBrowserSnapshotCapability: vi.fn(async () => ({ supported: true, formats: ["png"], pick: true })),
  injectBrowserElementPicker: vi.fn(async () => undefined),
  focusBrowser: vi.fn(async () => undefined),
  focusAppWebview: vi.fn(async () => undefined),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: coreMocks.invoke, isTauri: () => true }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => undefined) }));
vi.mock("./BrowserPermissionPrompt", () => ({ BrowserPermissionPrompts: () => null, BrowserMediaCaptureIndicator: () => null }));
vi.mock("./BrowserChallengeBar", () => ({ BrowserChallengeBar: () => null }));
vi.mock("./BrowserVaultBar", () => ({ BrowserVaultBar: () => null }));
vi.mock("./BrowserToolbar", () => ({ BrowserToolbar: () => <div data-testid="browser-toolbar" /> }));
vi.mock("../lib/browserTauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/browserTauri")>();
  return { ...actual, ...browserMocks };
});

const systemTab: BrowserTab = {
  kind: "browser",
  id: "tab-browser",
  label: "Browser",
  browserId: "browser-1",
  url: "https://example.test/",
  engine: "system",
  loading: false,
  canGoBack: false,
  canGoForward: false,
};
const chromiumTab: BrowserTab = { ...systemTab, engine: "chromium" };

function renderPane(tab: BrowserTab, onNavigate = vi.fn(), chromeMode: "default" | "maho-minimal" = "default") {
  render(<BrowserPane tab={tab} chromeMode={chromeMode} onNavigate={onNavigate} onReload={() => undefined} />);
  return onNavigate;
}

async function sendNativeShortcut(action: BrowserShortcutAction, browserId = "browser-1") {
  // The pane and its Chromium tools each subscribe; every listener sees the chord.
  await waitFor(() => expect(native.listeners.size).toBeGreaterThan(0));
  act(() => {
    for (const listener of [...native.listeners]) listener({ browserId, action });
  });
}

function overflowItem(id: string): HTMLButtonElement {
  const item = screen.getByTestId("browser-pane-overflow-menu").querySelector<HTMLButtonElement>(`[data-overflow-item="${id}"]`);
  if (!item) throw new Error(`no overflow item ${id}`);
  return item;
}

afterEach(cleanup);
beforeEach(() => {
  native.listeners.clear();
  picks.listeners.clear();
  window.localStorage.clear();
  browserStore.reset();
  browserMocks.injectBrowserElementPicker.mockClear();
  browserMocks.focusBrowser.mockClear();
  coreMocks.legacyEngineDrawsChrome = true;
  coreMocks.invoke.mockClear();
});

describe("BrowserPane on a modern Chromium tab (ChromeToolbarType::NONE)", () => {
  it("renders the unified Ferryx toolbar without a separate overflow row or false offscreen input when the engine hides Chrome chrome", async () => {
    coreMocks.legacyEngineDrawsChrome = false;
    renderPane(chromiumTab);

    await waitFor(() => expect(screen.getByTestId("browser-toolbar")).toBeInTheDocument());
    expect(screen.queryByTestId("browser-pane-overflow")).toBeNull();
    expect(screen.queryByTestId("browser-engine-chrome-tools")).toBeNull();
    expect(screen.queryByTestId("browser-offscreen-input")).toBeNull();
  });
});

describe("BrowserPane entry points for toolbar features on a legacy Chromium tab", () => {
  it("offers history, element pick and search suggestions from the pane overflow, each with its shortcut", async () => {
    renderPane(chromiumTab);
    const overflow = await screen.findByTestId("browser-pane-overflow");
    expect(screen.queryByTestId("browser-toolbar")).toBeNull();

    fireEvent.click(overflow);

    expect(overflowItem("history")).toHaveAttribute("data-shortcut", "browser.showHistory");
    expect(overflowItem("pick-element")).toHaveAttribute("data-shortcut", "browser.pickElement");
    expect(overflowItem("search-suggestions")).toHaveAttribute("data-shortcut", "browser.searchSuggestions");
  });

  it("opens the recent history menu from the overflow and navigates to the chosen entry", async () => {
    const onNavigate = renderPane(chromiumTab);
    fireEvent.click(await screen.findByTestId("browser-pane-overflow"));

    fireEvent.click(overflowItem("history"));

    expect(screen.getByRole("menu", { name: "Recent browsing history" })).toBeInTheDocument();
    fireEvent.click(await screen.findByRole("menuitem", { name: /History A/ }));
    expect(onNavigate).toHaveBeenCalledWith("https://history.test/a");
    expect(screen.queryByRole("menu", { name: "Recent browsing history" })).toBeNull();
  });

  it("opens the history menu when the page-focused engine forwards the history chord", async () => {
    renderPane(chromiumTab);
    await screen.findByTestId("browser-pane-overflow");

    await sendNativeShortcut("show-history");

    expect(screen.getByRole("menu", { name: "Recent browsing history" })).toBeInTheDocument();
  });

  it("floats the history menu over the page, hides the page view under it and closes on Escape", async () => {
    // The page view is a native surface drawn above the app: a menu laid out in the toolbar
    // pushed it down, and nothing closed the menu on Escape (todo 59).
    const box = (x: number, y: number, width: number, height: number) => DOMRect.fromRect({ x, y, width, height });
    const rects = vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(function (this: Element) {
      const testId = this.getAttribute("data-testid");
      if (testId === "browser-viewport") return box(0, 40, 800, 600);
      if (testId === "browser-history-popover") return box(468, 44, 320, 300);
      return box(0, 0, 0, 0);
    });
    try {
      renderPane(chromiumTab);
      await screen.findByTestId("browser-pane-overflow");
      const lastVisible = () => browserMocks.setBrowserVisible.mock.calls.at(-1)?.[1];
      await waitFor(() => expect(lastVisible()).toBe(true));

      await sendNativeShortcut("show-history");

      const popover = screen.getByTestId("browser-history-popover");
      expect(popover).toHaveAttribute("role", "dialog");
      expect(within(popover).getByRole("menu", { name: "Recent browsing history" })).toBeInTheDocument();
      await waitFor(() => expect(lastVisible()).toBe(false));

      fireEvent.keyDown(document.body, { key: "Escape" });

      await waitFor(() => expect(screen.queryByTestId("browser-history-popover")).toBeNull());
      await waitFor(() => expect(lastVisible()).toBe(true));
    } finally {
      rects.mockRestore();
    }
  });

  it("arms the element picker for this tab from the app-focused pick chord", async () => {
    renderPane(chromiumTab);
    await screen.findByTestId("browser-pane-overflow");

    act(() => {
      window.dispatchEvent(new CustomEvent(BROWSER_SHORTCUT_EVENT, { detail: { browserId: "browser-1", action: "pick-element" } }));
    });

    expect(browserMocks.injectBrowserElementPicker).toHaveBeenCalledWith("browser-1");
  });

  // Todo 56: the page's hover comes from the host (browser::pick_hover), not from handing the
  // engine focus, which on macOS cannot activate the engine app and only moved the keyboard.
  it("arms the Chromium picker from the overflow without moving focus into the page", async () => {
    renderPane(chromiumTab);
    fireEvent.click(await screen.findByTestId("browser-pane-overflow"));

    fireEvent.click(overflowItem("pick-element"));

    await waitFor(() => expect(browserMocks.injectBrowserElementPicker).toHaveBeenCalledWith("browser-1"));
    await act(async () => undefined);
    expect(browserMocks.focusBrowser).not.toHaveBeenCalled();
  });

  it("floats the design feedback panel over the page, hides the page view under it and cancels on Escape", async () => {
    // Todo 71: the panel a pick opens was laid out in the pane's tools row and pushed the page view
    // down; it now overlays the page like the history popover.
    const box = (x: number, y: number, width: number, height: number) => DOMRect.fromRect({ x, y, width, height });
    const rects = vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(function (this: Element) {
      const testId = this.getAttribute("data-testid");
      if (testId === "browser-viewport") return box(0, 40, 800, 600);
      if (testId === "design-feedback-popover") return box(12, 44, 776, 240);
      return box(0, 0, 0, 0);
    });
    try {
      renderPane(chromiumTab);
      await screen.findByTestId("browser-pane-overflow");
      const lastVisible = () => browserMocks.setBrowserVisible.mock.calls.at(-1)?.[1];
      await waitFor(() => expect(lastVisible()).toBe(true));
      browserMocks.focusAppWebview.mockClear();

      await sendNativeShortcut("pick-element");
      await waitFor(() => expect(picks.listeners.size).toBeGreaterThan(0));
      act(() => {
        for (const listener of [...picks.listeners]) listener({ browserId: "browser-1" });
      });

      const panel = await screen.findByTestId("design-feedback-popover");
      expect(panel).toHaveAttribute("role", "dialog");
      expect(panel).toHaveAttribute("data-native-terminal-occlusion", "rect");
      await waitFor(() => expect(lastVisible()).toBe(false));
      expect(browserMocks.focusAppWebview).toHaveBeenCalled();

      fireEvent.keyDown(document.body, { key: "Escape" });

      await waitFor(() => expect(screen.queryByTestId("design-feedback-popover")).toBeNull());
      await waitFor(() => expect(lastVisible()).toBe(true));
    } finally {
      rects.mockRestore();
    }
  });

  it("ignores a pick chord addressed to another browser tab", () => {
    renderPane(chromiumTab);

    act(() => {
      window.dispatchEvent(new CustomEvent(BROWSER_SHORTCUT_EVENT, { detail: { browserId: "browser-2", action: "pick-element" } }));
    });

    expect(browserMocks.injectBrowserElementPicker).not.toHaveBeenCalled();
  });

  it("offers Ferryx's search suggestions from the suggestions chord and navigates to the chosen one", async () => {
    saveBrowserSettings({ searchSuggestions: true, searchEngine: "duckduckgo" });
    const onNavigate = renderPane(chromiumTab);
    await screen.findByTestId("browser-pane-overflow");
    await sendNativeShortcut("search-suggestions");

    fireEvent.change(screen.getByRole("combobox", { name: "Search with suggestions" }), { target: { value: "ferr" } });
    fireEvent.click(await screen.findByRole("option", { name: /ferryx docs/ }));

    expect(onNavigate).toHaveBeenCalledWith(searchUrlFor("duckduckgo", "ferryx docs"));
    expect(screen.queryByTestId("browser-search-suggestions-panel")).toBeNull();
  });
});

describe("BrowserPane on a system-webview tab", () => {
  it("keeps the Ferryx toolbar and draws no pane overflow over it", () => {
    renderPane(systemTab);

    expect(screen.getByTestId("browser-toolbar")).toBeInTheDocument();
    expect(screen.queryByTestId("browser-pane-overflow")).toBeNull();
    expect(screen.queryByTestId("browser-engine-chrome-tools")).toBeNull();
  });

  it("leaves the history chord to the toolbar instead of opening a pane menu", async () => {
    renderPane(systemTab);

    await sendNativeShortcut("show-history");

    expect(screen.queryByRole("menu", { name: "Recent browsing history" })).toBeNull();
  });
});

// Browser mode draws Maho's minimal chrome: no Ferryx toolbar on either engine and no pane
// overflow, so the pane itself must answer the chords a page-focused engine forwards.
describe("BrowserPane in Maho's minimal chrome (Browser mode)", () => {
  it("opens the history menu from the page-focused Chromium history chord, without an overflow row", async () => {
    renderPane(chromiumTab, vi.fn(), "maho-minimal");
    expect(screen.queryByTestId("browser-pane-overflow")).toBeNull();

    await sendNativeShortcut("show-history");

    expect(screen.getByRole("menu", { name: "Recent browsing history" })).toBeInTheDocument();
  });

  it("arms the element picker and opens the search suggestions from the forwarded chords", async () => {
    saveBrowserSettings({ searchSuggestions: true, searchEngine: "duckduckgo" });
    renderPane(chromiumTab, vi.fn(), "maho-minimal");

    await sendNativeShortcut("pick-element");
    expect(browserMocks.injectBrowserElementPicker).toHaveBeenCalledWith("browser-1");

    await sendNativeShortcut("search-suggestions");
    expect(screen.getByRole("combobox", { name: "Search with suggestions" })).toBeInTheDocument();
  });

  it("answers the history chord on a system-webview tab too, which has no toolbar here either", async () => {
    renderPane(systemTab, vi.fn(), "maho-minimal");
    expect(screen.queryByTestId("browser-toolbar")).toBeNull();

    await sendNativeShortcut("show-history");

    expect(screen.getByRole("menu", { name: "Recent browsing history" })).toBeInTheDocument();
  });

  it("arms a system-webview picker without moving focus into the page", async () => {
    renderPane(systemTab, vi.fn(), "maho-minimal");

    await sendNativeShortcut("pick-element");

    await waitFor(() => expect(browserMocks.injectBrowserElementPicker).toHaveBeenCalledWith("browser-1"));
    await act(async () => undefined);
    expect(browserMocks.focusBrowser).not.toHaveBeenCalled();
  });
});

// Todo 50: Browser mode shows a tab that the hidden Worktrees layout also keeps mounted. A chord
// is addressed by browser id only, so both panes answered it (two history menus; the hidden
// pane's pick failed). Only the pane that owns the tab's surface - the one on screen - answers.
describe("BrowserPane when two panes render the same tab", () => {
  function renderBoth() {
    render(
      <>
        <section data-testid="worktree-pane"><BrowserPane tab={chromiumTab} onNavigate={vi.fn()} onReload={() => undefined} /></section>
        <section data-testid="browser-mode-pane"><BrowserPane tab={chromiumTab} chromeMode="maho-minimal" onNavigate={vi.fn()} onReload={() => undefined} /></section>
      </>,
    );
    const worktree = within(screen.getByTestId("worktree-pane"));
    const browserMode = within(screen.getByTestId("browser-mode-pane"));
    return { worktree, browserMode };
  }

  afterEach(() => setBrowserReaderOpen("browser-1", false));

  it("answers the forwarded history and pick chords in the pane that owns the surface only", async () => {
    const { worktree, browserMode } = renderBoth();

    await sendNativeShortcut("show-history");
    expect(browserMode.getByRole("menu", { name: "Recent browsing history" })).toBeInTheDocument();
    expect(worktree.queryByRole("menu", { name: "Recent browsing history" })).toBeNull();
    expect(screen.getAllByRole("menu", { name: "Recent browsing history" })).toHaveLength(1);

    await sendNativeShortcut("pick-element");
    await waitFor(() => expect(browserMocks.injectBrowserElementPicker).toHaveBeenCalledTimes(1));
    await act(async () => undefined);
    expect(browserMocks.injectBrowserElementPicker).toHaveBeenCalledTimes(1);
  });

  it("opens find and toggles the reader once for an app-focused chord", () => {
    const { worktree, browserMode } = renderBoth();

    act(() => {
      window.dispatchEvent(new CustomEvent(BROWSER_SHORTCUT_EVENT, { detail: { browserId: "browser-1", action: "find" } }));
    });
    expect(browserMode.getByLabelText("Find in page")).toBeInTheDocument();
    expect(worktree.queryByLabelText("Find in page")).toBeNull();

    act(() => {
      window.dispatchEvent(new CustomEvent(BROWSER_SHORTCUT_EVENT, { detail: { browserId: "browser-1", action: "reader-toggle" } }));
    });
    expect(isBrowserReaderOpen("browser-1")).toBe(true);
  });
});

// Todo 53: leaving Browser mode while the Worktrees layout shows the same tab. The layout pane
// must become the surface owner again: place and show the page, answer chords, show the reader.
describe("BrowserPane when the Browser-mode pane of a shared tab goes away", () => {
  function Panes({ browserMode }: { browserMode: boolean }) {
    return (
      <>
        <section data-testid="worktree-pane"><BrowserPane tab={chromiumTab} visible={!browserMode} onNavigate={vi.fn()} onReload={() => undefined} /></section>
        {browserMode ? (
          <section data-testid="browser-mode-pane"><BrowserPane tab={chromiumTab} chromeMode="maho-minimal" onNavigate={vi.fn()} onReload={() => undefined} /></section>
        ) : null}
      </>
    );
  }

  afterEach(() => setBrowserReaderOpen("browser-1", false));

  it("shows the page in the remaining pane and lets it answer the tab's chords", async () => {
    const view = render(<Panes browserMode />);
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenLastCalledWith("browser-1", true));
    browserMocks.setBrowserVisible.mockClear();
    browserMocks.setBrowserBounds.mockClear();

    view.rerender(<Panes browserMode={false} />);

    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenLastCalledWith("browser-1", true));
    await within(screen.getByTestId("worktree-pane")).findByTestId("browser-pane-overflow");
    expect(browserMocks.setBrowserBounds).toHaveBeenCalled();
    await sendNativeShortcut("show-history");
    expect(within(screen.getByTestId("worktree-pane")).getByRole("menu", { name: "Recent browsing history" })).toBeInTheDocument();
  });

  it("shows the page again in a remaining pane that never stopped being visible", async () => {
    // No visibility change reruns the remaining pane's geometry here: only being made the owner does.
    const both = (second: boolean) => (
      <>
        <section data-testid="worktree-pane"><BrowserPane tab={chromiumTab} onNavigate={vi.fn()} onReload={() => undefined} /></section>
        {second ? <section data-testid="browser-mode-pane"><BrowserPane tab={chromiumTab} onNavigate={vi.fn()} onReload={() => undefined} /></section> : null}
      </>
    );
    const view = render(both(true));
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenLastCalledWith("browser-1", true));
    browserMocks.setBrowserVisible.mockClear();

    view.rerender(both(false));

    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenLastCalledWith("browser-1", true));
  });

  it("draws the reader once, in the pane that shows the tab, and moves it with the surface", async () => {
    setBrowserReaderOpen("browser-1", true);
    const view = render(<Panes browserMode />);

    await waitFor(() => expect(screen.getAllByTestId("browser-reader")).toHaveLength(1));
    expect(within(screen.getByTestId("browser-mode-pane")).getByTestId("browser-reader")).toBeInTheDocument();

    view.rerender(<Panes browserMode={false} />);

    await waitFor(() => expect(within(screen.getByTestId("worktree-pane")).getByTestId("browser-reader")).toBeInTheDocument());
    expect(screen.getAllByTestId("browser-reader")).toHaveLength(1);
  });
});
