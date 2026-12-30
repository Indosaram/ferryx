import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { BrowserTab } from "../lib/types";

const { invoke } = vi.hoisted(() => ({
  invoke: vi.fn(async (cmd: string) => {
    if (cmd === "cmd_browser_history_list") {
      return [{ url: "https://history.test/a", title: "History A", visitCount: 3, lastVisitedAt: 1, frecency: 10 }];
    }
    return undefined;
  }),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke, isTauri: () => false }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => undefined) }));
vi.mock("../lib/browserTauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/browserTauri")>()),
}));

const browserTauri = await import("../lib/browserTauri");
const { act, cleanup, render, screen } = await import("@testing-library/react");
const { BrowserToolbar } = await import("./BrowserToolbar");

const tab: BrowserTab = {
  kind: "browser",
  id: "tab-1",
  label: "Example",
  browserId: "browser-42",
  url: "https://example.com",
  loading: false,
  canGoBack: false,
  canGoForward: false,
};

function sendShortcut(action: import("../lib/browserTauri").BrowserShortcutAction) {
  act(() => {
    window.dispatchEvent(new CustomEvent(browserTauri.BROWSER_SHORTCUT_EVENT, { detail: { browserId: tab.browserId, action } }));
  });
}

describe("BrowserToolbar answers the toolbar-feature chords on a system-webview tab", () => {
  beforeEach(() => {
    cleanup();
    localStorage.clear();
    vi.spyOn(browserTauri, "getBrowserSnapshotCapability").mockResolvedValue({ supported: true, formats: ["png"], pick: true });
  });
  afterEach(cleanup);

  it("opens the recent history menu on the history chord", async () => {
    render(<BrowserToolbar tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);

    sendShortcut("show-history");

    expect(screen.getByRole("menu", { name: "Recent browsing history" })).toBeInTheDocument();
    expect(await screen.findByRole("menuitem", { name: /History A/ })).toBeInTheDocument();
  });

  it("arms the element picker on the pick chord", () => {
    const inject = vi.spyOn(browserTauri, "injectBrowserElementPicker").mockResolvedValue(undefined);
    render(<BrowserToolbar tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);

    sendShortcut("pick-element");

    expect(inject).toHaveBeenCalledWith("browser-42");
    expect(screen.getByRole("button", { name: "Select element" })).toHaveAttribute("aria-pressed", "true");
  });

  it("focuses the address bar, whose list carries the suggestions, on the suggestions chord", () => {
    render(<BrowserToolbar tab={tab} onNavigate={() => undefined} onReload={() => undefined} />);

    sendShortcut("search-suggestions");

    expect(document.activeElement).toBe(screen.getByRole("combobox", { name: "URL address bar" }));
  });
});
