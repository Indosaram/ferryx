import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { LayoutState, TerminalSession, TerminalTab } from "../lib/types";

vi.mock("../lib/browserTauri", () => ({
  BROWSER_SHORTCUT_EVENT: "ferryx:browser-shortcut",
  setBrowserBounds: vi.fn(async () => undefined),
  setBrowserVisible: vi.fn(async () => undefined),
  onBrowserShortcutRequested: vi.fn(async () => () => undefined),
  onBrowserDownloadRequested: vi.fn(async () => () => undefined),
  onBrowserDownloadUpdated: vi.fn(async () => () => undefined),
  extractBrowserErrorCode: vi.fn((err: unknown) => String((err as { code?: unknown })?.code ?? "UNKNOWN_ERROR")),
}));

vi.mock("./TerminalPane", () => ({
  TerminalPane: ({ session }: { session: TerminalSession }) => (
    <div data-testid="terminal-pane" data-session-id={session.id} />
  ),
}));

vi.mock("./BrowserPane", () => ({
  BrowserPane: ({ paneDragHandle }: { paneDragHandle?: { trailingActions?: React.ReactNode } }) => (
    <div data-testid="browser-pane">
      {paneDragHandle?.trailingActions}
    </div>
  ),
}));

vi.mock("./MailPane", () => ({
  MailPane: ({ visible }: { visible?: boolean }) => (
    <div data-testid="mail-pane" data-visible={visible ? "true" : "false"} />
  ),
}));

vi.mock("./RemoteDesktopPane", () => ({
  RemoteDesktopPane: ({ visible }: { visible?: boolean }) => (
    <div data-testid="remote-desktop-pane" data-visible={visible ? "true" : "false"} />
  ),
}));

import { TerminalSplitView } from "./TerminalSplitView";

import type { PaneContent } from "../lib/types";

afterEach(() => {
  cleanup();
});

const session: TerminalSession = {
  id: "s-a",
  cwd: "/repo",
  worktreePath: "/repo",
  workspaceId: "ws-main",
  worktree: { wsId: "ws-main", slug: "main" },
  backendSessionId: "backend-a",
  lifecycle: "working",
};

function twoPaneLayout(second: PaneContent): LayoutState {
  const tab: TerminalTab = { id: "tab-main", label: "main", sessionId: "s-a" };
  return {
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
          first: { type: "leaf", leafId: "leaf-a" },
          second: { type: "leaf", leafId: "leaf-b" },
          ratio: 0.5,
        },
        activeLeafId: "leaf-a",
        expandedLeafId: null,
        sessionIdsByLeafId: { "leaf-a": "s-a", "leaf-b": "" },
        contentsByLeafId: {
          "leaf-a": { kind: "terminal", sessionId: "s-a" },
          "leaf-b": second,
        },
      },
    },
  };
}

const PANE_KINDS = [
  { name: "mail", content: { kind: "mail" } as PaneContent, testId: "mail-pane" },
  { name: "browser", content: { kind: "browser", browserId: "b-1" } as PaneContent, testId: "browser-pane" },
  { name: "remoteDesktop", content: { kind: "remoteDesktop", hostId: "h-1" } as PaneContent, testId: "remote-desktop-pane" },
] as const;

describe("pane toolbar split-with actions", () => {
  const SPLIT_ACTIONS = [
    { name: "mail", testId: "pane-split-mail" },
    { name: "browser", testId: "pane-split-browser" },
    { name: "remote desktop", testId: "pane-split-remote-desktop" },
  ] as const;

  // These buttons are only reachable through the whole prop chain: TabGroupLayoutRenderer ->
  // TabGroupView -> PaneRenderer -> PaneLeafView. A forward dropped anywhere in that chain leaves
  // the JSX in place but renders nothing, which is exactly how they shipped dead once before.
  it.each(SPLIT_ACTIONS)("renders the $name split-with button on a pane toolbar", ({ testId }) => {
    render(
      <TerminalSplitView
        layout={twoPaneLayout({ kind: "mail" })}
        sessions={{ "s-a": session }}
        onSplitWithMail={vi.fn()}
        onSplitWithBrowser={vi.fn()}
        onSplitWithRemoteDesktop={vi.fn()}
      />,
    );

    // Two toolbars exist (one per leaf); the action must reach every leaf.
    expect(screen.getAllByTestId(testId)).toHaveLength(2);
  });

  it("omits the split-with buttons when the host wires no handler", () => {
    render(<TerminalSplitView layout={twoPaneLayout({ kind: "mail" })} sessions={{ "s-a": session }} />);

    for (const { testId } of SPLIT_ACTIONS) {
      expect(screen.queryByTestId(testId)).toBeNull();
    }
  });

  it("invokes the handler with the tab, leaf and direction", () => {
    const onSplitWithMail = vi.fn();
    render(
      <TerminalSplitView
        layout={twoPaneLayout({ kind: "mail" })}
        sessions={{ "s-a": session }}
        onSplitWithMail={onSplitWithMail}
      />,
    );

    fireEvent.click(screen.getAllByTestId("pane-split-mail")[1]);
    expect(onSplitWithMail).toHaveBeenCalledWith("tab-main", "leaf-b", "horizontal");
  });
});

describe("pane maximize toggle", () => {
  it.each(PANE_KINDS)("renders a maximize toggle on a $name pane", ({ content, testId }) => {
    render(
      <TerminalSplitView
        layout={twoPaneLayout(content)}
        sessions={{ "s-a": session }}
        onTogglePaneExpanded={vi.fn()}
      />,
    );

    expect(screen.getByTestId(testId)).toBeInTheDocument();
    expect(screen.getAllByTestId("pane-toggle-expanded")).toHaveLength(2);
  });

  it.each(PANE_KINDS)("collapses a maximized $name pane to a single visible surface", ({ content }) => {
    const onTogglePaneExpanded = vi.fn();
    render(
      <TerminalSplitView
        layout={twoPaneLayout(content)}
        sessions={{ "s-a": session }}
        onTogglePaneExpanded={onTogglePaneExpanded}
      />,
    );

    const toggles = screen.getAllByTestId("pane-toggle-expanded");
    fireEvent.click(toggles[1]);
    expect(onTogglePaneExpanded).toHaveBeenCalledWith("tab-main", "leaf-b");
  });

  it.each(PANE_KINDS)("keeps the non-maximized sibling mounted while a $name pane is maximized", ({ content, testId }) => {
    const layout = twoPaneLayout(content);
    const expanded: LayoutState = {
      ...layout,
      layoutsByTabId: {
        "tab-main": { ...layout.layoutsByTabId["tab-main"], expandedLeafId: "leaf-b" },
      },
    };

    render(<TerminalSplitView layout={expanded} sessions={{ "s-a": session }} />);

    // Maximizing hides the sibling rather than unmounting it: tearing down the tree would destroy
    // the pane's PTY-backed session and, for native panes, its child surface.
    expect(screen.getByTestId(testId)).toBeInTheDocument();
    expect(screen.getByTestId("terminal-pane")).toBeInTheDocument();

    const zoomedOut = document.querySelector('[data-pane-zoom-hidden="true"]');
    expect(zoomedOut).not.toBeNull();
    expect(zoomedOut).not.toContainElement(screen.getByTestId(testId));
  });

  it("marks hidden siblings invisible so native surfaces yield", () => {
    const layout = twoPaneLayout({ kind: "remoteDesktop", hostId: "h-1" });
    const expanded: LayoutState = {
      ...layout,
      layoutsByTabId: {
        "tab-main": { ...layout.layoutsByTabId["tab-main"], expandedLeafId: "leaf-b" },
      },
    };

    render(<TerminalSplitView layout={expanded} sessions={{ "s-a": session }} />);

    // A hidden ancestor cannot hide a native child window, so the pane has to be told it is hidden.
    expect(screen.getByTestId("remote-desktop-pane")).toHaveAttribute("data-visible", "true");
  });

  it("hides the toggle on a single-leaf tab, where it would be a no-op", () => {
    const tab: TerminalTab = { id: "tab-main", label: "main", sessionId: "s-a" };
    const single: LayoutState = {
      tabs: [tab],
      activeTabId: tab.id,
      tabGroups: { g: { id: "g", tabIds: [tab.id], activeTabId: tab.id } },
      tabGroupLayout: { type: "group", groupId: "g" },
      focusedGroupId: "g",
      layoutsByTabId: {
        [tab.id]: {
          root: { type: "leaf", leafId: "leaf-a" },
          activeLeafId: "leaf-a",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-a": "s-a" },
          contentsByLeafId: { "leaf-a": { kind: "terminal", sessionId: "s-a" } },
        },
      },
    };

    render(<TerminalSplitView layout={single} sessions={{ "s-a": session }} onTogglePaneExpanded={vi.fn()} />);

    expect(screen.queryByTestId("pane-toggle-expanded")).toBeNull();
  });
});
