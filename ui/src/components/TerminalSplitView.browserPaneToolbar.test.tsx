import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { BrowserTab, LayoutState, TerminalSession, TerminalTab } from "../lib/types";
import { setAdvancedFeaturesFallbackForTests } from "../lib/advancedFeatures";

const browserMocks = vi.hoisted(() => ({
  BROWSER_SHORTCUT_EVENT: "ferryx:browser-shortcut",
  setBrowserBounds: vi.fn(async () => undefined),
  setBrowserVisible: vi.fn(async () => undefined),
  onBrowserShortcutRequested: vi.fn(async () => () => undefined),
  onBrowserDownloadRequested: vi.fn(async () => () => undefined),
  onBrowserChallenge: vi.fn(async () => () => undefined),
  onBrowserChallengeClosed: vi.fn(async () => () => undefined),
  onBrowserStateChanged: vi.fn(async () => () => undefined),
  onBrowserEngineCrashed: vi.fn(async () => () => undefined),
  onBrowserDownloadUpdated: vi.fn(async () => () => undefined),
  extractBrowserErrorCode: vi.fn((err: unknown) => String((err as { code?: unknown })?.code ?? "UNKNOWN_ERROR")),
}));

vi.mock("../lib/browserTauri", () => browserMocks);

vi.mock("./TerminalPane", () => ({
  TerminalPane: ({ session }: { session: TerminalSession }) => (
    <div data-testid="terminal-pane" data-session-id={session.id} />
  ),
}));

import { TerminalSplitView } from "./TerminalSplitView";

const BROWSER_ID = "browser-pane-toolbar";

beforeEach(() => {
  browserMocks.setBrowserVisible.mockClear();
});

afterEach(() => {
  cleanup();
});

function browserLayout(): LayoutState {
  const tab: BrowserTab = {
    kind: "browser",
    id: "tab-browser",
    label: "Browser",
    browserId: BROWSER_ID,
    url: "https://example.com",
    loading: false,
    canGoBack: false,
    canGoForward: false,
  };
  return {
    tabs: [tab],
    activeTabId: tab.id,
    tabGroups: { g: { id: "g", tabIds: [tab.id], activeTabId: tab.id } },
    tabGroupLayout: { type: "group", groupId: "g" },
    focusedGroupId: "g",
    layoutsByTabId: {
      [tab.id]: {
        root: { type: "leaf", leafId: "leaf-browser" },
        activeLeafId: "leaf-browser",
        expandedLeafId: null,
        sessionIdsByLeafId: {},
      },
    },
  };
}

function terminalLayout(): LayoutState {
  const tab: TerminalTab = { id: "tab-terminal", label: "main", sessionId: "session-a" };
  return {
    tabs: [tab],
    activeTabId: tab.id,
    tabGroups: { g: { id: "g", tabIds: [tab.id], activeTabId: tab.id } },
    tabGroupLayout: { type: "group", groupId: "g" },
    focusedGroupId: "g",
    layoutsByTabId: {
      [tab.id]: {
        root: { type: "leaf", leafId: "leaf-terminal" },
        activeLeafId: "leaf-terminal",
        expandedLeafId: null,
        sessionIdsByLeafId: { "leaf-terminal": "session-a" },
      },
    },
  };
}

const terminalSession: TerminalSession = {
  id: "session-a",
  cwd: "/repo",
  worktreePath: "/repo",
  workspaceId: "ws-main",
  worktree: { wsId: "ws-main", slug: "main" },
  backendSessionId: "backend-session-a",
  lifecycle: "working",
};

describe("browser pane toolbar placement", () => {
  it("merges the pane drag handle into the unified browser header with zero separate inset", () => {
    render(<TerminalSplitView layout={browserLayout()} sessions={{}} />);

    const toolbar = screen.getByTestId("pane-toolbar");
    const content = screen.getByTestId("pane-content");

    expect(content).toHaveAttribute("data-pane-content-kind", "browser");
    expect(content).toHaveAttribute("data-pane-toolbar-inset", "0");
    expect(content.style.paddingTop).toBe("");
    expect(content.contains(toolbar)).toBe(true);
    expect(screen.getByTestId("browser-toolbar-root").contains(toolbar)).toBe(true);
  });

  it("does not offset terminal content", () => {
    render(<TerminalSplitView layout={terminalLayout()} sessions={{ "session-a": terminalSession }} />);

    const content = screen.getByTestId("pane-content");

    expect(content).toHaveAttribute("data-pane-content-kind", "terminal");
    expect(content).toHaveAttribute("data-pane-toolbar-inset", "0");
    expect(content.style.paddingTop).toBe("");
  });
});

describe("browser pane drag handle keyboard activation", () => {
  async function renderBrowserPane() {
    render(<TerminalSplitView layout={browserLayout()} sessions={{}} />);
    await waitFor(() => expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith(BROWSER_ID, true));
    browserMocks.setBrowserVisible.mockClear();
    return screen.getByTestId("pane-toolbar");
  }

  it("does not start a pane drag on Enter after a pointer press focused the handle", async () => {
    const handle = await renderBrowserPane();

    fireEvent.pointerDown(handle, { button: 0, pointerId: 1 });
    handle.focus();
    expect(document.activeElement).toBe(handle);
    fireEvent.keyDown(handle, { key: "Enter", code: "Enter" });
    fireEvent.keyDown(handle, { key: " ", code: "Space" });

    expect(screen.queryByTestId("workspace-drag-overlay")).toBeNull();
    expect(browserMocks.setBrowserVisible).not.toHaveBeenCalledWith(BROWSER_ID, false);
  });

  it("starts a pane drag on Enter when the handle was focused without a pointer", async () => {
    const handle = await renderBrowserPane();

    handle.focus();
    fireEvent.keyDown(handle, { key: "Enter", code: "Enter" });

    await waitFor(() => expect(screen.getByTestId("workspace-drag-overlay")).toHaveAttribute("data-preview-kind", "pane"));
    // The preview names the browser tab, never a terminal.
    expect(screen.getByTestId("workspace-drag-overlay")).toHaveTextContent("Browser");
    expect(screen.queryByText("Terminal pane")).toBeNull();
    expect(browserMocks.setBrowserVisible).toHaveBeenCalledWith(BROWSER_ID, false);
  });

  it("re-enables keyboard drag once the pointer-focused handle loses focus", async () => {
    const handle = await renderBrowserPane();

    fireEvent.pointerDown(handle, { button: 0, pointerId: 1 });
    handle.focus();
    handle.blur();
    handle.focus();
    fireEvent.keyDown(handle, { key: "Enter", code: "Enter" });

    await waitFor(() => expect(screen.getByTestId("workspace-drag-overlay")).toBeInTheDocument());
  });

  it("gates the pane-split-browser button behind advanced features", () => {
    setAdvancedFeaturesFallbackForTests(false);
    const { rerender } = render(
      <TerminalSplitView
        layout={terminalLayout()}
        sessions={{ "session-a": terminalSession }}
        onSplitWithBrowser={vi.fn()}
      />,
    );
    expect(screen.queryByTestId("pane-split-browser")).toBeNull();

    setAdvancedFeaturesFallbackForTests(true);
    rerender(
      <TerminalSplitView
        layout={terminalLayout()}
        sessions={{ "session-a": terminalSession }}
        onSplitWithBrowser={vi.fn()}
      />,
    );
    expect(screen.getByTestId("pane-split-browser")).toBeInTheDocument();
  });

  it("does not start a pane drag when typing Space or Enter inside the browser URL address bar", async () => {
    await renderBrowserPane();
    const input = screen.getByRole("combobox", { name: "URL address bar" });

    fireEvent.focus(input);
    fireEvent.keyDown(input, { key: " ", code: "Space" });
    fireEvent.keyDown(input, { key: "Enter", code: "Enter" });

    expect(screen.queryByTestId("workspace-drag-overlay")).toBeNull();
    expect(browserMocks.setBrowserVisible).not.toHaveBeenCalledWith(BROWSER_ID, false);
  });

  it("hides the Ask Agent button when no enabled and available chat agent exists", () => {
    render(
      <TerminalSplitView
        layout={browserLayout()}
        sessions={{}}
        chatViewAvailable
        onSplitChat={vi.fn()}
        agents={[{ name: "claude", label: "Claude", command: "claude", args: "", enabled: false, available: false } as never]}
      />,
    );

    expect(screen.queryByTestId("browser-toolbar-ask-agent")).toBeNull();
  });

  it("keeps Maximize and Detach inline while collapsing split actions into the More row on browser panes", () => {
    setAdvancedFeaturesFallbackForTests(true);
    const tab: TerminalTab = { id: "tab-split", label: "main", sessionId: "session-a" };
    const splitLayout: LayoutState = {
      tabs: [tab],
      activeTabId: tab.id,
      tabGroups: { g: { id: "g", tabIds: [tab.id], activeTabId: tab.id } },
      tabGroupLayout: { type: "group", groupId: "g" },
      focusedGroupId: "g",
      layoutsByTabId: {
        [tab.id]: {
          root: {
            type: "split",
            direction: "horizontal",
            ratio: 0.5,
            first: { type: "leaf", leafId: "leaf-terminal" },
            second: { type: "leaf", leafId: "leaf-browser" },
          },
          activeLeafId: "leaf-browser",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-terminal": "session-a" },
          contentsByLeafId: {
            "leaf-browser": {
              kind: "browser",
              browser: {
                browserId: BROWSER_ID,
                url: "https://example.com/docs",
                title: "Example Docs",
              },
            },
          },
        },
      },
    };

    render(
      <TerminalSplitView
        layout={splitLayout}
        sessions={{ "session-a": terminalSession }}
        onTogglePaneExpanded={vi.fn()}
        onSplitPane={vi.fn()}
        onSplitWithBrowser={vi.fn()}
        onSplitWithRemoteDesktop={vi.fn()}
        onSplitWithMail={vi.fn()}
        onDetachBrowserPane={vi.fn()}
      />,
    );

    const browserToolbarRoot = screen.getByTestId("browser-toolbar-root");
    const primaryBar = within(browserToolbarRoot).getByTestId("pane-toolbar");

    // Maximize and Detach stay inline in the primary browser toolbar.
    expect(within(primaryBar).getByTestId("pane-toggle-expanded")).toBeInTheDocument();
    expect(within(primaryBar).getByTestId("pane-browser-detach")).toBeInTheDocument();

    // Split actions do not crowd the primary top bar.
    expect(within(primaryBar).queryByTestId("pane-split-browser")).toBeNull();
    expect(within(primaryBar).queryByLabelText("Split pane right")).toBeNull();
    expect(within(primaryBar).queryByLabelText("Split pane down")).toBeNull();

    // Clicking More reveals the split actions inside the More row.
    fireEvent.click(within(primaryBar).getByTestId("browser-toolbar-more"));
    const moreRow = within(browserToolbarRoot).getByTestId("browser-toolbar-more-row");
    expect(within(moreRow).getByTestId("pane-split-browser")).toBeInTheDocument();
    expect(within(moreRow).getByTestId("pane-split-remote-desktop")).toBeInTheDocument();
    expect(within(moreRow).getByTestId("pane-split-mail")).toBeInTheDocument();
    expect(within(moreRow).getByLabelText("Split pane right")).toBeInTheDocument();
    expect(within(moreRow).getByLabelText("Split pane down")).toBeInTheDocument();
  });

  it("invokes onAskBrowserAgent with tabId and browserTab details when Ask Agent is clicked", () => {
    const onAskBrowserAgent = vi.fn();
    const layout = browserLayout();
    const tab = layout.tabs[0] as BrowserTab;
    tab.title = "Example Home";

    render(
      <TerminalSplitView
        layout={layout}
        sessions={{}}
        onAskBrowserAgent={onAskBrowserAgent}
      />,
    );

    fireEvent.click(screen.getByTestId("browser-toolbar-ask-agent"));

    expect(onAskBrowserAgent).toHaveBeenCalledTimes(1);
    expect(onAskBrowserAgent).toHaveBeenCalledWith(
      "tab-browser",
      expect.objectContaining({
        browserId: BROWSER_ID,
        url: "https://example.com",
        title: "Example Home",
      }),
    );
  });
});
