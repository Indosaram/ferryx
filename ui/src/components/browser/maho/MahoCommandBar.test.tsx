import { act, fireEvent, render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

const ipc = vi.hoisted(() => ({ invoke: vi.fn() }));
const events = vi.hoisted(() => ({ listen: vi.fn() }));

vi.mock("@tauri-apps/api/core", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/core")>()),
  invoke: ipc.invoke,
}));
vi.mock("@tauri-apps/api/event", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/event")>()),
  listen: events.listen,
}));

import {
  MahoCommandBar,
  buildMahoCommandBarResults,
  expandMahoSiteSearch,
  matchMahoSiteSearch,
  MAHO_SITE_SEARCHES,
  type MahoCommandBarMode,
  type MahoCommandBarInput,
} from "./MahoCommandBar";
import { DEFAULT_BROWSER_SETTINGS } from "../../../lib/browserSettings";
import type { Bookmark, HostHistoryEntry } from "../../../lib/browserLibrary";
import { useNativeTerminalVisibility } from "../../../lib/nativeTerminalVisibility";
import { browserStore, type BrowserSpace, type BrowserStoreTab } from "../../../state/browserStore";

function NativeSurfaceProbe() {
  return <span data-testid="native-surface-probe">{String(useNativeTerminalVisibility())}</span>;
}

const SPACE: BrowserSpace = { id: "space-default", name: "Personal", color: "#6C8CFF", order: 0 };
const spaces: Readonly<Record<string, BrowserSpace>> = { [SPACE.id]: SPACE };

function tab(overrides: Partial<BrowserStoreTab> & { browserId: string; url: string }): BrowserStoreTab {
  return {
    spaceId: SPACE.id,
    title: "",
    section: "today",
    order: 0,
    lastActiveAt: 0,
    ...overrides,
  };
}

function visit(url: string, title: string | null, lastVisitedAt: number): HostHistoryEntry {
  return { url, title, visitCount: 1, lastVisitedAt, frecency: 1 };
}

function bookmark(id: string, url: string, title: string): Bookmark {
  return { id, url, title, parentId: "bar", position: 0, createdAt: 0 };
}

function input(patch: Partial<MahoCommandBarInput> = {}): MahoCommandBarInput {
  return {
    query: "",
    tabs: [],
    spaces,
    bookmarks: [],
    history: [],
    settings: DEFAULT_BROWSER_SETTINGS,
    ...patch,
  };
}

describe("buildMahoCommandBarResults", () => {
  it("ranks an open GitHub tab above history and the web-search fallback for \"git\"", () => {
    const results = buildMahoCommandBarResults(input({
      query: "git",
      tabs: [tab({ browserId: "tab-github", url: "https://github.com/ferryx/ferryx", title: "GitHub", lastActiveAt: 5 })],
      bookmarks: [bookmark("bm-docs", "https://docs.rs/git2", "git2 docs")],
      history: [visit("https://git-scm.com/", "Git", 9)],
    }));

    expect(results[0]).toMatchObject({
      source: "tab",
      browserId: "tab-github",
      url: "https://github.com/ferryx/ferryx",
      spaceName: "Personal",
      spaceColor: "#6C8CFF",
    });
    expect(results[0].score).toBeGreaterThan(results[1].score);
    expect(results.map((row) => row.source)).toEqual(["tab", "history", "action", "bookmark"]);

    // Strong host prefixes outrank the fallback search row; loose title/path matches stay listed below it.
    const action = results.find((row) => row.source === "action");
    expect(action).toMatchObject({ source: "action", isSearch: true });
    expect(action?.url).toBe("https://duckduckgo.com/?q=git");
  });

  it("keeps a favorite tab ahead of a plain open tab with the same match", () => {
    const results = buildMahoCommandBarResults(input({
      query: "docs",
      tabs: [
        tab({ browserId: "tab-plain", url: "https://docs.rs", title: "docs.rs", lastActiveAt: 9 }),
        tab({ browserId: "tab-favorite", url: "https://docs.python.org", title: "docs.python", section: "favorite" }),
      ],
    }));

    // Two tab rows, then the search fallback for anything else.
    expect(results.map((row) => row.source)).toEqual(["tab", "tab", "action"]);
    expect(results.filter((row) => row.source === "tab").map((row) => row.browserId))
      .toEqual(["tab-favorite", "tab-plain"]);
    expect(results[0].favorite).toBe(true);
    expect(results[1].favorite).toBe(false);
    expect(results[results.length - 1]).toMatchObject({ source: "action", isSearch: true });
  });

  it("treats a domain as an address to navigate to", () => {
    const results = buildMahoCommandBarResults(input({ query: "example.com" }));

    expect(results).toHaveLength(1);
    expect(results[0]).toMatchObject({ source: "action", isSearch: false, url: "https://example.com" });
  });

  it("treats a phrase as a web search on the configured engine", () => {
    const results = buildMahoCommandBarResults(input({ query: "how to rust" }));

    expect(results).toHaveLength(1);
    expect(results[0]).toMatchObject({ source: "action", isSearch: true });
    expect(results[0].url).toBe("https://duckduckgo.com/?q=how%20to%20rust");
  });

  it("keeps every open tab, including duplicate URLs, in all-tabs mode", () => {
    const results = buildMahoCommandBarResults(input({ mode: "all-tabs", query: "docs",
      tabs: Array.from({ length: 8 }, (_, index) => tab({ browserId: `tab-${index}`, url: "https://docs.test", title: "Docs" })),
      bookmarks: [bookmark("saved", "https://other-docs.test", "Docs")],
    }));
    expect(results).toHaveLength(8);
    expect(results.every((row) => row.source === "tab")).toBe(true);
  });

  it("expands supported site search tokens and rejects unsafe or missing templates", () => {
    expect(expandMahoSiteSearch("https://example.com/?q=%s&other={searchTerms}", "a & b"))
      .toBe("https://example.com/?q=a+%26+b&other=a+%26+b");
    expect(expandMahoSiteSearch("javascript:{query}", "alert(1)")).toBeNull();
    expect(expandMahoSiteSearch("https://example.com/", "query")).toBeNull();
    expect(matchMahoSiteSearch("github.com rust tools", MAHO_SITE_SEARCHES)?.url)
      .toBe("https://github.com/search?q=rust+tools");
    expect(matchMahoSiteSearch("@youtube cats", MAHO_SITE_SEARCHES)?.engine.name).toBe("YouTube");
  });

  it("caps visible results at five while reserving the search fallback", () => {
    const results = buildMahoCommandBarResults(input({
      query: "docs",
      tabs: Array.from({ length: 8 }, (_, index) => tab({
        browserId: `docs-${index}`,
        url: `https://docs-${index}.test`,
        title: `Docs ${index}`,
      })),
    }));
    expect(results).toHaveLength(5);
    expect(results[4]).toMatchObject({ source: "action", isSearch: true });
  });

  it("retains the open tab favicon for presentation", () => {
    const results = buildMahoCommandBarResults(input({
      tabs: [tab({ browserId: "icon", url: "https://icon.test", faviconUrl: "https://icon.test/favicon.ico" })],
    }));
    expect(results[0].faviconUrl).toBe("https://icon.test/favicon.ico");
  });

  it("behaves like a recency-ordered tab switcher before anything is typed", () => {
    const results = buildMahoCommandBarResults(input({
      tabs: [
        tab({ browserId: "old", url: "https://old.test", title: "Old", lastActiveAt: 1 }),
        tab({ browserId: "new", url: "https://new.test", title: "New", lastActiveAt: 2 }),
      ],
      history: [visit("https://git-scm.com/", "Git", 9)],
    }));

    expect(results.map((row) => row.browserId)).toEqual(["new", "old"]);
  });

  it("offers a private tab only to a bar shown over a private tab", () => {
    const tabs = [
      tab({ browserId: "normal", url: "https://site.test/public", title: "Public" }),
      tab({ browserId: "secret", url: "https://site.test/secret", title: "Secret", private: true }),
    ];

    const fromNormal = buildMahoCommandBarResults(input({ query: "site.test", tabs }));
    expect(fromNormal.map((row) => row.browserId).filter(Boolean)).toEqual(["normal"]);
    expect(fromNormal.some((row) => row.url.includes("secret"))).toBe(false);

    const fromPrivate = buildMahoCommandBarResults(input({ query: "site.test", tabs, privateContext: true }));
    expect(fromPrivate.map((row) => row.browserId).filter(Boolean).sort()).toEqual(["normal", "secret"]);
  });

  it("lists private tabs in Show all tabs, like the Ctrl+Tab switcher it opens from", () => {
    const tabs = [
      tab({ browserId: "normal", url: "https://site.test/public", title: "Public" }),
      tab({ browserId: "secret", url: "https://site.test/secret", title: "Secret", private: true }),
    ];

    const all = buildMahoCommandBarResults(input({ mode: "all-tabs", tabs }));
    expect(all.map((row) => row.browserId).sort()).toEqual(["normal", "secret"]);
    // The private row names its profile, so opening it in a new tab or the Mini Pane stays private.
    expect(all.find((row) => row.browserId === "secret")?.profileId).toBe("private");
    expect(all.find((row) => row.browserId === "normal")?.profileId).toBeUndefined();
  });
});

describe("MahoCommandBar", () => {
  beforeEach(() => {
    window.localStorage.clear();
    browserStore.reset();
    ipc.invoke.mockReset();
    ipc.invoke.mockResolvedValue(null);
    events.listen.mockReset();
    events.listen.mockImplementation(async () => () => {});
  });

  function renderBar(props: { open: boolean; initialQuery?: string; mode?: MahoCommandBarMode } = { open: true }) {
    const onClose = vi.fn();
    const onNavigate = vi.fn();
    const onSelectOpenTab = vi.fn();
    const view = render(
      <MahoCommandBar
        open={props.open}
        initialQuery={props.initialQuery}
        mode={props.mode}
        onClose={onClose}
        onNavigate={onNavigate}
        onSelectOpenTab={onSelectOpenTab}
      />,
    );
    return { ...view, onClose, onNavigate, onSelectOpenTab };
  }

  it("takes the keyboard back from the native page view when it opens", async () => {
    // A page-focused Cmd+L opens the bar while the page view owns OS focus; without this call
    // typed keys and Return stay in the page.
    renderBar();
    expect(ipc.invoke).toHaveBeenCalledWith("cmd_browser_focus_app");
    const field = screen.getByRole("combobox");
    await act(async () => {});
    expect(document.activeElement).toBe(field);
  });

  it("focuses the field again once the native focus move lands", async () => {
    let land: () => void = () => {};
    ipc.invoke.mockImplementation((cmd: string) => (cmd === "cmd_browser_focus_app" ? new Promise<null>((resolve) => { land = () => resolve(null); }) : Promise.resolve(null)));
    renderBar();
    const field = screen.getByRole("combobox");
    field.blur();
    expect(document.activeElement).not.toBe(field);
    await act(async () => { land(); });
    expect(document.activeElement).toBe(field);
  });

  it("hands the keyboard back to the page when dismissed, and not after a navigation", async () => {
    // The native page view holds the keyboard: the app document reports no focus.
    const hasFocus = vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const view = render(<MahoCommandBar open activeBrowserId="tab-1" onClose={vi.fn()} onNavigate={vi.fn()} onSelectOpenTab={vi.fn()} />);
    await act(async () => {});
    view.rerender(<MahoCommandBar open={false} activeBrowserId="tab-1" onClose={vi.fn()} onNavigate={vi.fn()} onSelectOpenTab={vi.fn()} />);
    expect(ipc.invoke).toHaveBeenCalledWith("cmd_browser_focus", { browserId: "tab-1", address: false });

    ipc.invoke.mockClear();
    const onNavigate = vi.fn();
    view.rerender(<MahoCommandBar open activeBrowserId="tab-1" onClose={vi.fn()} onNavigate={onNavigate} onSelectOpenTab={vi.fn()} />);
    await act(async () => {});
    fireEvent.change(screen.getByRole("combobox"), { target: { value: "example.com" } });
    fireEvent.keyDown(screen.getByRole("combobox"), { key: "Enter" });
    expect(onNavigate).toHaveBeenCalled();
    view.rerender(<MahoCommandBar open={false} activeBrowserId="tab-1" onClose={vi.fn()} onNavigate={onNavigate} onSelectOpenTab={vi.fn()} />);
    expect(ipc.invoke).not.toHaveBeenCalledWith("cmd_browser_focus", expect.anything());
    hasFocus.mockRestore();
  });

  it("hands the keyboard back after a command row, and not when the bar unmounts", async () => {
    const hasFocus = vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const run = vi.fn();
    const commands = [{ id: "reload", title: "Reload tab", run }];
    const view = render(<MahoCommandBar open activeBrowserId="tab-1" commands={commands} initialQuery=">reload"
      onClose={vi.fn()} onNavigate={vi.fn()} onSelectOpenTab={vi.fn()} />);
    await act(async () => {});
    fireEvent.keyDown(screen.getByRole("combobox"), { key: "Enter" });
    expect(run).toHaveBeenCalled();
    view.rerender(<MahoCommandBar open={false} activeBrowserId="tab-1" commands={commands}
      onClose={vi.fn()} onNavigate={vi.fn()} onSelectOpenTab={vi.fn()} />);
    expect(ipc.invoke).toHaveBeenCalledWith("cmd_browser_focus", { browserId: "tab-1", address: false });

    ipc.invoke.mockClear();
    view.rerender(<MahoCommandBar open activeBrowserId="tab-1" onClose={vi.fn()} onNavigate={vi.fn()} onSelectOpenTab={vi.fn()} />);
    await act(async () => {});
    view.unmount();
    expect(ipc.invoke).not.toHaveBeenCalledWith("cmd_browser_focus", expect.anything());
    hasFocus.mockRestore();
  });

  it("leaves focus in the app when the bar was opened from app chrome", async () => {
    const hasFocus = vi.spyOn(document, "hasFocus").mockReturnValue(true);
    const view = render(<MahoCommandBar open activeBrowserId="tab-1" onClose={vi.fn()} onNavigate={vi.fn()} onSelectOpenTab={vi.fn()} />);
    await act(async () => {});
    view.rerender(<MahoCommandBar open={false} activeBrowserId="tab-1" onClose={vi.fn()} onNavigate={vi.fn()} onSelectOpenTab={vi.fn()} />);
    expect(ipc.invoke).not.toHaveBeenCalledWith("cmd_browser_focus", expect.anything());
    hasFocus.mockRestore();
  });

    it("runs a filtered command without navigating", () => {
    const run = vi.fn();
    const onNavigate = vi.fn();
    const onClose = vi.fn();
    render(<MahoCommandBar open commands={[{ id: "reload", title: "Reload tab", run }]}
      onClose={onClose} onNavigate={onNavigate} onSelectOpenTab={vi.fn()} />);
    const field = screen.getByRole("combobox");
    fireEvent.change(field, { target: { value: ">reload" } });
    fireEvent.keyDown(field, { key: "Enter" });
    expect(run).toHaveBeenCalledTimes(1);
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(onNavigate).not.toHaveBeenCalled();
  });

  it("navigates the mini page instead of opening it as a tab when its own address is entered", () => {
    browserStore.upsertTab({ browserId: "mini:1", url: "https://mini.test/", title: "Mini" });
    browserStore.setMini("mini:1");
    const onNavigate = vi.fn();
    const onSelectOpenTab = vi.fn();
    render(<MahoCommandBar open activeBrowserId="mini:1" initialQuery="https://mini.test/"
      onClose={vi.fn()} onNavigate={onNavigate} onSelectOpenTab={onSelectOpenTab} />);
    fireEvent.keyDown(screen.getByRole("combobox"), { key: "Enter" });
    expect(onSelectOpenTab).not.toHaveBeenCalled();
    expect(onNavigate).toHaveBeenCalledTimes(1);
  });

  it("loads the page again when its own address is entered", () => {
    browserStore.upsertTab({ browserId: "tab-1", url: "https://own.test/", title: "Own" });
    const onNavigate = vi.fn();
    const onSelectOpenTab = vi.fn();
    render(<MahoCommandBar open activeBrowserId="tab-1" initialQuery="https://own.test/"
      onClose={vi.fn()} onNavigate={onNavigate} onSelectOpenTab={onSelectOpenTab} />);
    fireEvent.keyDown(screen.getByRole("combobox"), { key: "Enter" });
    expect(onSelectOpenTab).not.toHaveBeenCalled();
    expect(onNavigate).toHaveBeenCalledWith("https://own.test/", "current");

    // Part of the address only finds the page; loading it again would lose what was typed in it.
    onNavigate.mockClear();
    fireEvent.change(screen.getByRole("combobox"), { target: { value: "own" } });
    fireEvent.click(screen.getByText("Own"));
    expect(onNavigate).not.toHaveBeenCalled();
    expect(onSelectOpenTab).toHaveBeenCalledWith("tab-1");
  });

  it("runs a command matched by a later word of its title on Enter", () => {
    const run = vi.fn();
    render(<MahoCommandBar open commands={[{ id: "devtools", title: "Developer Tools", run }]}
      onClose={vi.fn()} onNavigate={vi.fn()} onSelectOpenTab={vi.fn()} />);
    const field = screen.getByRole("combobox");
    fireEvent.change(field, { target: { value: ">tools" } });
    fireEvent.keyDown(field, { key: "Enter" });
    expect(run).toHaveBeenCalledTimes(1);
  });

  it("routes domain queries and supports Tab entry and Escape exit from site search", () => {
    const { onNavigate, onClose } = renderBar();
    const field = screen.getByRole("combobox");
    fireEvent.change(field, { target: { value: "github.com rust tools" } });
    fireEvent.keyDown(field, { key: "Enter" });
    expect(onNavigate).toHaveBeenLastCalledWith("https://github.com/search?q=rust+tools", "current");
    fireEvent.change(field, { target: { value: "youtube.com" } });
    fireEvent.keyDown(field, { key: "Tab" });
    expect(field).toHaveValue("");
    fireEvent.change(field, { target: { value: "cats" } });
    fireEvent.keyDown(field, { key: "Enter" });
    expect(onNavigate).toHaveBeenLastCalledWith("https://www.youtube.com/results?search_query=cats", "current");
    onClose.mockClear();
    fireEvent.keyDown(field, { key: "Escape" });
    expect(field).toHaveValue("");
    expect(onClose).not.toHaveBeenCalled();
  });

  it("picks a site search engine with a working keyboard-focused input", () => {
    const { onNavigate } = renderBar();
    fireEvent.click(screen.getByRole("button", { name: "Choose search mode or engine" }));
    fireEvent.click(screen.getByRole("button", { name: "Wikipedia" }));
    const field = screen.getByRole("combobox");
    expect(field).toHaveFocus();
    fireEvent.change(field, { target: { value: "ferries" } });
    fireEvent.keyDown(field, { key: "Enter" });
    expect(onNavigate).toHaveBeenCalledWith("https://en.wikipedia.org/w/index.php?search=ferries", "current");
  });

  it("uses the tab favicon and preserves the active-descendant relationship", () => {
    browserStore.upsertTab({
      browserId: "tab-icon", url: "https://icon.test", title: "Icon",
      faviconUrl: "https://icon.test/favicon.ico",
    });
    renderBar();
    const option = screen.getByRole("option");
    expect(option.querySelector("img")).toHaveAttribute("src", "https://icon.test/favicon.ico");
    expect(screen.getByRole("combobox")).toHaveAttribute("aria-activedescendant", option.id);
  });

  it("maps Enter, Cmd/Ctrl+Enter and Shift+Enter to current, new-tab and mini", () => {
    const { onNavigate } = renderBar();
    const field = screen.getByTestId("maho-command-bar-input");
    fireEvent.change(field, { target: { value: "example.com" } });

    fireEvent.keyDown(field, { key: "Enter" });
    expect(onNavigate).toHaveBeenLastCalledWith("https://example.com", "current");

    fireEvent.keyDown(field, { key: "Enter", metaKey: true });
    expect(onNavigate).toHaveBeenLastCalledWith("https://example.com", "new-tab");

    fireEvent.keyDown(field, { key: "Enter", ctrlKey: true });
    expect(onNavigate).toHaveBeenLastCalledWith("https://example.com", "new-tab");

    fireEvent.keyDown(field, { key: "Enter", shiftKey: true });
    expect(onNavigate).toHaveBeenLastCalledWith("https://example.com", "mini");
  });

  it("lands a typed address in a new tab when the bar was opened as Cmd+T", () => {
    const { onNavigate } = renderBar({ open: true, mode: "new-tab" });
    const field = screen.getByTestId("maho-command-bar-input");
    fireEvent.change(field, { target: { value: "example.com" } });
    fireEvent.keyDown(field, { key: "Enter" });

    expect(onNavigate).toHaveBeenLastCalledWith("https://example.com", "new-tab");
  });

  it("keeps a typed address, a search and a history row in the private profile over a private tab", async () => {
    browserStore.upsertTab({ browserId: "secret", url: "https://secret.test/", title: "Secret", private: true });
    ipc.invoke.mockImplementation(async (command: string, args?: { query?: string }) =>
      command === "cmd_browser_history_list" && args?.query === "f3pub"
        ? [visit("http://127.0.0.1:5000/target?f3pub", "f3", 1)]
        : null);
    const onNavigate = vi.fn();
    render(<MahoCommandBar open activeBrowserId="secret" onClose={vi.fn()} onNavigate={onNavigate} onSelectOpenTab={vi.fn()} />);
    const field = screen.getByTestId("maho-command-bar-input");

    fireEvent.change(field, { target: { value: "example.com" } });
    fireEvent.keyDown(field, { key: "Enter" });
    expect(onNavigate).toHaveBeenLastCalledWith("https://example.com", "current", "private");
    fireEvent.keyDown(field, { key: "Enter", metaKey: true });
    expect(onNavigate).toHaveBeenLastCalledWith("https://example.com", "new-tab", "private");
    fireEvent.keyDown(field, { key: "Enter", shiftKey: true });
    expect(onNavigate).toHaveBeenLastCalledWith("https://example.com", "mini", "private");

    fireEvent.change(field, { target: { value: "cats and dogs" } });
    fireEvent.keyDown(field, { key: "Enter", metaKey: true });
    expect(onNavigate).toHaveBeenLastCalledWith(expect.stringContaining("cats"), "new-tab", "private");

    fireEvent.change(field, { target: { value: "f3pub" } });
    await screen.findByRole("option", { name: /127\.0\.0\.1:5000\/target\?f3pub/ });
    // Loose query-string history stays listed below the default search row; arrowing down selects it.
    fireEvent.keyDown(field, { key: "ArrowDown" });
    fireEvent.keyDown(field, { key: "Enter", metaKey: true });
    expect(onNavigate).toHaveBeenLastCalledWith("http://127.0.0.1:5000/target?f3pub", "new-tab", "private");
  });

  it("keeps OS spelling correction off the address field", () => {
    renderBar();
    const field = screen.getByTestId("maho-command-bar-input");
    expect(field.getAttribute("spellcheck")).toBe("false");
    expect(field.getAttribute("autocorrect")).toBe("off");
    expect(field.getAttribute("autocapitalize")).toBe("off");
  });

  it("offers the host's history for the typed text", async () => {
    ipc.invoke.mockImplementation(async (command: string, args?: { query?: string }) =>
      command === "cmd_browser_history_list" && args?.query === "f3pub"
        ? [visit("http://127.0.0.1:5000/target?f3pub", "f3", 1)]
        : null);
    renderBar();
    fireEvent.change(screen.getByTestId("maho-command-bar-input"), { target: { value: "f3pub" } });

    expect(await screen.findByRole("option", { name: /127\.0\.0\.1:5000\/target\?f3pub/ })).toBeTruthy();
  });

  it("switches to an open tab instead of navigating to its address", () => {
    browserStore.upsertTab({ browserId: "tab-github", url: "https://github.com/ferryx/ferryx", title: "GitHub" });
    const { onNavigate, onSelectOpenTab, onClose } = renderBar();
    const field = screen.getByTestId("maho-command-bar-input");
    fireEvent.change(field, { target: { value: "github" } });
    fireEvent.keyDown(field, { key: "Enter" });

    expect(onSelectOpenTab).toHaveBeenCalledWith("tab-github");
    expect(onNavigate).not.toHaveBeenCalled();
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("moves the highlight with ArrowDown/ArrowUp", () => {
    browserStore.upsertTab({ browserId: "tab-github", url: "https://github.com/ferryx/ferryx", title: "GitHub" });
    renderBar();
    const field = screen.getByTestId("maho-command-bar-input");
    fireEvent.change(field, { target: { value: "git" } });

    const options = screen.getAllByRole("option");
    expect(options.length).toBeGreaterThan(1);
    expect(options[0]).toHaveAttribute("aria-selected", "true");

    fireEvent.keyDown(field, { key: "ArrowDown" });
    expect(screen.getAllByRole("option")[1]).toHaveAttribute("aria-selected", "true");

    fireEvent.keyDown(field, { key: "ArrowUp" });
    expect(screen.getAllByRole("option")[0]).toHaveAttribute("aria-selected", "true");

    // Wrapping up from the first row lands on the last one.
    fireEvent.keyDown(field, { key: "ArrowUp" });
    const rows = screen.getAllByRole("option");
    expect(rows[rows.length - 1]).toHaveAttribute("aria-selected", "true");
  });

  it("closes on Esc and hands focus back to whoever opened it", () => {
    const onClose = vi.fn();
    const bar = (open: boolean) => (
      <>
        <button type="button">Opener</button>
        <MahoCommandBar
          open={open}
          onClose={onClose}
          onNavigate={vi.fn()}
          onSelectOpenTab={vi.fn()}
        />
      </>
    );
    const { rerender } = render(bar(false));
    const opener = screen.getByRole("button", { name: "Opener" });
    opener.focus();
    expect(opener).toHaveFocus();

    rerender(bar(true));
    const field = screen.getByTestId("maho-command-bar-input");
    expect(field).toHaveFocus();

    fireEvent.keyDown(field, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);

    rerender(bar(false));
    expect(screen.queryByTestId("maho-command-bar-input")).toBeNull();
    expect(opener).toHaveFocus();
  });

  // Gate #6: the worktree terminal behind Browser mode can still hold DOM focus (the surface is
  // only [hidden]). Returning focus there fired its focus-capture handler, which activated the
  // hidden layout's tab.
  it("does not return focus to an opener inside a hidden surface", () => {
    const bar = (open: boolean) => (
      <>
        <main hidden>
          <textarea aria-label="Hidden terminal input" />
        </main>
        <MahoCommandBar open={open} onClose={vi.fn()} onNavigate={vi.fn()} onSelectOpenTab={vi.fn()} />
      </>
    );
    const { rerender } = render(bar(false));
    const hiddenInput = screen.getByLabelText("Hidden terminal input");
    const focusins: EventTarget[] = [];
    hiddenInput.addEventListener("focus", (event) => focusins.push(event.target!));
    hiddenInput.focus();
    focusins.length = 0;

    rerender(bar(true));
    expect(screen.getByTestId("maho-command-bar-input")).toHaveFocus();
    rerender(bar(false));
    expect(focusins).toEqual([]);
    expect(hiddenInput).not.toHaveFocus();
  });

  it("hides native surfaces while open and shows them again when closed", async () => {
    const bar = (open: boolean) => (
      <>
        <NativeSurfaceProbe />
        <MahoCommandBar
          open={open}
          onClose={vi.fn()}
          onNavigate={vi.fn()}
          onSelectOpenTab={vi.fn()}
        />
      </>
    );
    const { rerender } = render(bar(false));
    await act(async () => {});
    expect(screen.getByTestId("native-surface-probe")).toHaveTextContent("true");

    rerender(bar(true));
    await act(async () => {});
    expect(document.querySelector('[role="dialog"][aria-label="Maho command bar"]')).not.toBeNull();
    expect(screen.getByTestId("native-surface-probe")).toHaveTextContent("false");

    rerender(bar(false));
    await act(async () => {});
    expect(screen.getByTestId("native-surface-probe")).toHaveTextContent("true");
  });

  it("releases native occlusion when it unmounts while open", async () => {
    // A separate root owns the probe, so it outlives the palette and observes the release.
    render(<NativeSurfaceProbe />);
    const { unmount } = renderBar();
    await act(async () => {});
    expect(document.querySelector('[role="dialog"][aria-label="Maho command bar"]')).not.toBeNull();
    expect(screen.getByTestId("native-surface-probe")).toHaveTextContent("false");

    unmount();
    await act(async () => {});
    expect(document.querySelector('[role="dialog"][aria-label="Maho command bar"]')).toBeNull();
    expect(screen.getByTestId("native-surface-probe")).toHaveTextContent("true");
  });

  it("switches to Ask Agent mode via picker or ? prefix and dispatches the page prompt", () => {
    const onAskPage = vi.fn();
    const onClose = vi.fn();
    render(
      <MahoCommandBar
        open
        onClose={onClose}
        onNavigate={vi.fn()}
        onSelectOpenTab={vi.fn()}
        onAskPage={onAskPage}
        activePageTitle="GitHub PR"
        activePageUrl="https://github.com/Indosaram/ferryx/pull/1"
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "Choose search mode or engine" }));
    fireEvent.click(screen.getByRole("button", { name: "Ask Agent" }));

    const field = screen.getByTestId("maho-command-bar-input");
    fireEvent.change(field, { target: { value: "Review the diff and summarize blockers" } });
    expect(screen.getByRole("option")).toHaveTextContent("Ask Agent on GitHub PR");

    fireEvent.keyDown(field, { key: "Enter" });
    expect(onAskPage).toHaveBeenCalledWith("Review the diff and summarize blockers");
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("mentions an open tab with @ in ask mode and passes its browser id", () => {
    browserStore.upsertTab({ browserId: "tab-pr", url: "https://github.com/ferryx/ferryx/pull/1", title: "GitHub PR" });
    browserStore.upsertTab({ browserId: "tab-docs", url: "https://docs.example.com/api", title: "API docs" });
    const onAskPage = vi.fn();
    render(
      <MahoCommandBar
        open
        mode="ask"
        onClose={vi.fn()}
        onNavigate={vi.fn()}
        onSelectOpenTab={vi.fn()}
        onAskPage={onAskPage}
        activePageTitle="GitHub PR"
        activeBrowserId="tab-pr"
      />,
    );
    const field = screen.getByTestId("maho-command-bar-input") as HTMLInputElement;
    fireEvent.change(field, { target: { value: "Compare with @ap" } });
    const options = screen.getAllByRole("option");
    expect(options[0]).toHaveTextContent("API docs");
    expect(options.some((option) => option.textContent?.includes("GitHub PR") && option.textContent.includes("Mention"))).toBe(false);
    fireEvent.keyDown(field, { key: "Enter" });
    expect(onAskPage).not.toHaveBeenCalled();
    expect(field.value).toBe("Compare with @API-docs ");
    fireEvent.change(field, { target: { value: "Compare with @API-docs please" } });
    fireEvent.keyDown(field, { key: "Enter" });
    expect(onAskPage).toHaveBeenCalledWith("Compare with @API-docs please", ["tab-docs"]);
  });

  it("keeps literal search as default when only loose title or subsequence matches exist", () => {
    browserStore.upsertTab({ browserId: "tab-notes", url: "https://notes.example.com/page", title: "Rust architecture notes" });
    browserStore.upsertTab({ browserId: "tab-gh", url: "https://github.com/ferryx", title: "Ferryx" });
    const { onNavigate, onSelectOpenTab } = renderBar();
    const field = screen.getByTestId("maho-command-bar-input");

    // Loose title match ("rust") and subsequence match ("ghub") must stay listed but never preselected.
    fireEvent.change(field, { target: { value: "rust" } });
    const rustOptions = screen.getAllByRole("option");
    expect(rustOptions[0]).toHaveAttribute("aria-selected", "true");
    expect(rustOptions[0]).toHaveAttribute("data-source", "action");
    expect(rustOptions.some((opt) => opt.textContent?.includes("Rust architecture notes"))).toBe(true);
    fireEvent.keyDown(field, { key: "Enter" });
    expect(onSelectOpenTab).not.toHaveBeenCalled();
    expect(onNavigate).toHaveBeenLastCalledWith("https://duckduckgo.com/?q=rust", "current");
  });

  it("never switches to an existing tab by default in new-tab mode", () => {
    browserStore.upsertTab({ browserId: "tab-github", url: "https://github.com/ferryx/ferryx", title: "GitHub" });
    const { onNavigate, onSelectOpenTab } = renderBar({ open: true, mode: "new-tab" });
    const field = screen.getByTestId("maho-command-bar-input");

    fireEvent.change(field, { target: { value: "github.com" } });
    const options = screen.getAllByRole("option");
    expect(options[0]).toHaveAttribute("aria-selected", "true");
    expect(options[0]).toHaveAttribute("data-source", "action");
    expect(options.some((opt) => opt.getAttribute("data-browser-id") === "tab-github")).toBe(true);

    fireEvent.keyDown(field, { key: "Enter" });
    expect(onSelectOpenTab).not.toHaveBeenCalled();
    expect(onNavigate).toHaveBeenLastCalledWith("https://github.com", "new-tab");
  });

  it("opens a history row in a new tab in new-tab mode, never over the current page", async () => {
    ipc.invoke.mockImplementation(async (command: string) => (
      command === "cmd_browser_history_list" ? [visit("https://github.com/indosaram", "Indosaram", 10)] : null
    ));
    const { onNavigate } = renderBar({ open: true, mode: "new-tab" });
    const field = screen.getByTestId("maho-command-bar-input");
    fireEvent.change(field, { target: { value: "github.com/ind" } });
    fireEvent.click(await screen.findByText("Indosaram"));
    expect(onNavigate).toHaveBeenLastCalledWith("https://github.com/indosaram", "new-tab");
  });

  it("opens a new tab rather than switching when tab, bookmark, and history share one URL in new-tab mode", async () => {
    browserStore.upsertTab({ browserId: "tab-shared", url: "https://example.com/", title: "Example" });
    ipc.invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_browser_bookmarks_get") {
        return {
          tree: { version: 1, folders: [], bookmarks: [bookmark("bm-shared", "https://example.com/", "Example")] },
          recovery: null,
        };
      }
      if (command === "cmd_browser_history_list") {
        return [visit("https://example.com/", "Example", 10)];
      }
      return null;
    });

    const { onNavigate, onSelectOpenTab } = renderBar({ open: true, mode: "new-tab" });
    const field = screen.getByTestId("maho-command-bar-input");
    fireEvent.change(field, { target: { value: "example.com" } });
    await act(async () => {});

    fireEvent.keyDown(field, { key: "Enter" });
    expect(onSelectOpenTab).not.toHaveBeenCalled();
    expect(onNavigate).toHaveBeenLastCalledWith("https://example.com/", "new-tab");
  });

  it("preserves hash, trailing slash, scheme, www, query, and path case as default Enter target", async () => {
    browserStore.upsertTab({ browserId: "tab-ex", url: "https://example.com/", title: "Example" });
    ipc.invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_browser_bookmarks_get") {
        return {
          tree: {
            version: 1,
            folders: [],
            bookmarks: [
              bookmark("bm-ex", "https://example.com/", "Example"),
              bookmark("bm-path", "https://example.com/path", "Path"),
            ],
          },
          recovery: null,
        };
      }
      if (command === "cmd_browser_history_list") {
        return [visit("https://example.com/", "Example", 10)];
      }
      return null;
    });

    const { onNavigate, onSelectOpenTab } = renderBar();
    const field = screen.getByTestId("maho-command-bar-input");
    await act(async () => {});

    for (const [typed, expectedUrl] of [
      ["example.com#sec", "https://example.com#sec"],
      ["example.com/path/", "https://example.com/path/"],
      ["http://example.com/", "http://example.com/"],
      ["www.example.com", "https://www.example.com"],
      ["example.com/?a=1", "https://example.com/?a=1"],
      ["example.com/Path", "https://example.com/Path"],
    ]) {
      onNavigate.mockClear();
      onSelectOpenTab.mockClear();
      fireEvent.change(field, { target: { value: typed } });
      await act(async () => {});
      expect(screen.getAllByRole("option").some((opt) => opt.getAttribute("aria-selected") === "true")).toBe(true);
      fireEvent.keyDown(field, { key: "Enter" });
      expect(onSelectOpenTab).not.toHaveBeenCalled();
      expect(onNavigate).toHaveBeenCalledWith(expectedUrl, "current");
    }
  });

  it("does not change which row Enter activates when async history arrives after typing or moving selection", async () => {
    let resolveHistory: ((entries: HostHistoryEntry[]) => void) | null = null;
    ipc.invoke.mockImplementation((command: string) => {
      if (command === "cmd_browser_history_list") {
        return new Promise<HostHistoryEntry[]>((resolve) => {
          resolveHistory = resolve;
        });
      }
      return Promise.resolve(null);
    });

    browserStore.upsertTab({ browserId: "tab-docs", url: "https://docs.example.com/start", title: "Start" });
    const { onNavigate } = renderBar();
    const field = screen.getByTestId("maho-command-bar-input");

    fireEvent.change(field, { target: { value: "git" } });
    // Before async history resolves, the search row is the active default.
    expect(screen.getAllByRole("option")[0]).toHaveAttribute("data-source", "action");

    // Flush the microtask queued by the history effect before resolving the in-flight query.
    await act(async () => {});
    expect(resolveHistory).not.toBeNull();

    // Async arrival of a strong host match ("git-scm.com") inserts at top, but must NOT hijack Enter.
    await act(async () => {
      resolveHistory?.([visit("https://git-scm.com/", "Git", 10)]);
    });
    const optionsAfter = await screen.findAllByRole("option");
    expect(optionsAfter[0]).toHaveTextContent("Git");
    expect(optionsAfter[0]).toHaveAttribute("aria-selected", "false");
    expect(optionsAfter[1]).toHaveAttribute("data-source", "action");
    expect(optionsAfter[1]).toHaveAttribute("aria-selected", "true");

    fireEvent.keyDown(field, { key: "Enter" });
    expect(onNavigate).toHaveBeenCalledWith("https://duckduckgo.com/?q=git", "current");
  });

  it("opens the typed address when only a deeper page or lookalike host exists", () => {
    browserStore.upsertTab({ browserId: "tab-evil", url: "https://example.com.evil.com/", title: "Evil" });
    browserStore.upsertTab({ browserId: "tab-deep", url: "https://example.com/deeper", title: "Deeper" });
    const { onNavigate, onSelectOpenTab } = renderBar();
    const field = screen.getByTestId("maho-command-bar-input");

    fireEvent.change(field, { target: { value: "example.com" } });
    const options = screen.getAllByRole("option");
    expect(options[0]).toHaveAttribute("data-source", "action");
    expect(options[0]).toHaveAttribute("aria-selected", "true");

    fireEvent.keyDown(field, { key: "Enter" });
    expect(onSelectOpenTab).not.toHaveBeenCalled();
    expect(onNavigate).toHaveBeenCalledWith("https://example.com", "current");
  });

  it("keeps the action target after ArrowDown when late history dedupes the action row", async () => {
    let resolveHistory: ((entries: HostHistoryEntry[]) => void) | null = null;
    ipc.invoke.mockImplementation((command: string) => {
      if (command === "cmd_browser_history_list") {
        return new Promise<HostHistoryEntry[]>((resolve) => {
          resolveHistory = resolve;
        });
      }
      return Promise.resolve(null);
    });

    browserStore.upsertTab({ browserId: "tab-www", url: "https://www.example.com/", title: "WWW Example" });
    const { onNavigate, onSelectOpenTab } = renderBar();
    const field = screen.getByTestId("maho-command-bar-input");

    fireEvent.change(field, { target: { value: "example.com" } });
    expect(screen.getAllByRole("option")[0]).toHaveAttribute("data-browser-id", "tab-www");
    fireEvent.keyDown(field, { key: "ArrowDown" });
    expect(screen.getAllByRole("option")[1]).toHaveAttribute("data-source", "action");
    expect(screen.getAllByRole("option")[1]).toHaveAttribute("aria-selected", "true");

    await act(async () => {});
    expect(resolveHistory).not.toBeNull();

    await act(async () => {
      resolveHistory?.([visit("https://example.com/", "Example", 10)]);
    });

    const optionsAfter = await screen.findAllByRole("option");
    expect(optionsAfter[0]).toHaveAttribute("data-browser-id", "tab-www");
    expect(optionsAfter[0]).toHaveAttribute("aria-selected", "false");
    expect(optionsAfter[1]).toHaveAttribute("data-source", "history");
    expect(optionsAfter[1]).toHaveAttribute("aria-selected", "true");

    fireEvent.keyDown(field, { key: "Enter" });
    expect(onSelectOpenTab).not.toHaveBeenCalled();
    expect(onNavigate).toHaveBeenCalledWith("https://example.com/", "current");
  });

  it("keeps a pinned default action target when late results add both a deduping row and a higher-scoring row", async () => {
    let resolveBookmarks: ((view: { tree: { version: number; folders: unknown[]; bookmarks: Bookmark[] }; recovery: null }) => void) | null = null;
    let resolveHistory: ((entries: HostHistoryEntry[]) => void) | null = null;
    ipc.invoke.mockImplementation((command: string) => {
      if (command === "cmd_browser_bookmarks_get") {
        return new Promise((resolve) => {
          resolveBookmarks = resolve;
        });
      }
      if (command === "cmd_browser_history_list") {
        return new Promise<HostHistoryEntry[]>((resolve) => {
          resolveHistory = resolve;
        });
      }
      return Promise.resolve(null);
    });

    const { onNavigate } = renderBar();
    const field = screen.getByTestId("maho-command-bar-input");
    fireEvent.change(field, { target: { value: "example.com" } });
    expect(screen.getAllByRole("option")[0]).toHaveAttribute("data-source", "action");

    await act(async () => {});
    expect(resolveBookmarks).not.toBeNull();
    expect(resolveHistory).not.toBeNull();

    await act(async () => {
      resolveBookmarks?.({
        tree: { version: 1, folders: [], bookmarks: [bookmark("bm-www", "https://www.example.com/", "WWW Example")] },
        recovery: null,
      });
      resolveHistory?.([visit("https://example.com/", "Example", 10)]);
    });

    const optionsAfter = await screen.findAllByRole("option");
    expect(optionsAfter[0]).toHaveAttribute("data-source", "bookmark");
    expect(optionsAfter[0]).toHaveAttribute("aria-selected", "false");
    expect(optionsAfter[1]).toHaveAttribute("data-source", "history");
    expect(optionsAfter[1]).toHaveAttribute("aria-selected", "true");

    fireEvent.keyDown(field, { key: "Enter" });
    expect(onNavigate).toHaveBeenCalledWith("https://example.com/", "current");
  });

  it("keeps all-tabs mode selecting its first tab", () => {
    browserStore.upsertTab({ browserId: "tab-a", url: "https://a.test", title: "Alpha" });
    browserStore.upsertTab({ browserId: "tab-b", url: "https://b.test", title: "Beta" });
    renderBar({ open: true, mode: "all-tabs" });

    const options = screen.getAllByRole("option");
    expect(options[0]).toHaveAttribute("aria-selected", "true");
    expect(options[0]).toHaveAttribute("data-source", "tab");
  });

  it("supports Korean/CJK queries and blocks Enter submission during IME and WebKit post-composition keyCode 229", () => {
    browserStore.upsertTab({ browserId: "tab-loose-kr", url: "https://portal.test/home", title: "오늘의 한글 뉴스" });
    const { onNavigate, onSelectOpenTab } = renderBar();
    const field = screen.getByTestId("maho-command-bar-input");

    fireEvent.compositionStart(field);
    fireEvent.change(field, { target: { value: "한글" } });
    fireEvent.keyDown(field, { key: "Enter", isComposing: true });
    expect(onNavigate).not.toHaveBeenCalled();

    // WebKit fires compositionEnd before the trailing keydown with keyCode 229.
    fireEvent.compositionEnd(field);
    fireEvent.keyDown(field, { key: "Enter", keyCode: 229, isComposing: false });
    expect(onNavigate).not.toHaveBeenCalled();
    expect(onSelectOpenTab).not.toHaveBeenCalled();

    fireEvent.change(field, { target: { value: "한글 뉴스" } });
    fireEvent.keyDown(field, { key: "Enter" });
    expect(onSelectOpenTab).not.toHaveBeenCalled();
    expect(onNavigate).toHaveBeenCalledTimes(1);
    expect(onNavigate).toHaveBeenCalledWith("https://duckduckgo.com/?q=%ED%95%9C%EA%B8%80%20%EB%89%B4%EC%8A%A4", "current");
  });

  it("preselects the best command for loose and prefix matches so Enter runs it", () => {
    const runToggle = vi.fn();
    const runReload = vi.fn();
    render(
      <MahoCommandBar
        open
        mode="commands"
        onClose={vi.fn()}
        onNavigate={vi.fn()}
        onSelectOpenTab={vi.fn()}
        commands={[
          { id: "toggle-sidebar", title: "Toggle sidebar", run: runToggle },
          { id: "reload", title: "Reload tab", run: runReload },
        ]}
      />,
    );
    const field = screen.getByTestId("maho-command-bar-input");

    // Loose subsequence "tsb" matches only "Toggle sidebar".
    fireEvent.change(field, { target: { value: "tsb" } });
    const looseOptions = screen.getAllByRole("option");
    expect(looseOptions[0]).toHaveTextContent("Toggle sidebar");
    expect(looseOptions[0]).toHaveAttribute("aria-selected", "true");
    fireEvent.keyDown(field, { key: "Enter" });
    expect(runToggle).toHaveBeenCalledTimes(1);

    // Title prefix "tog".
    fireEvent.change(field, { target: { value: "tog" } });
    expect(screen.getAllByRole("option")[0]).toHaveAttribute("aria-selected", "true");
    fireEvent.keyDown(field, { key: "Enter" });
    expect(runToggle).toHaveBeenCalledTimes(2);
    expect(runReload).not.toHaveBeenCalled();
  });

  it("short-circuits result computation while closed and populates immediately when opened", () => {
    for (let i = 0; i < 100; i += 1) {
      browserStore.upsertTab({ browserId: `bg-${i}`, url: `https://bg-${i}.test`, title: `Background ${i}` });
    }
    const { rerender } = render(
      <MahoCommandBar
        open={false}
        mode="navigate"
        onClose={vi.fn()}
        onNavigate={vi.fn()}
        onSelectOpenTab={vi.fn()}
      />,
    );
    expect(screen.queryByRole("option")).toBeNull();

    // Background tab churn while closed renders nothing.
    act(() => {
      browserStore.setState((prev) => ({
        ...prev,
        tabs: { ...prev.tabs, "bg-0": { ...prev.tabs["bg-0"], loading: true } },
      }));
      browserStore.upsertTab({ browserId: "bg-1", title: "Updated Background 1" });
    });
    expect(screen.queryByRole("option")).toBeNull();

    // Opening immediately populates results including the updated tab.
    rerender(
      <MahoCommandBar
        open
        mode="navigate"
        onClose={vi.fn()}
        onNavigate={vi.fn()}
        onSelectOpenTab={vi.fn()}
      />,
    );
    expect(screen.getAllByRole("option").length).toBeGreaterThan(0);
  });
});