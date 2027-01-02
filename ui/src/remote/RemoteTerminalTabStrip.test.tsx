import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { RemoteTerminalTabStrip, stripTabs, type RemoteStripTab } from "./RemoteTerminalTabStrip";
import type { RemoteTerminalTabInfo } from "./RemoteSessionList";

function tab(key: string, overrides: Partial<RemoteStripTab> = {}): RemoteStripTab {
  const pane: RemoteTerminalTabInfo = { id: key, label: key };
  return {
    key,
    label: key,
    ariaLabel: key,
    sessionId: null,
    agentType: null,
    activity: null,
    active: false,
    option: null,
    pane,
    ...overrides,
  };
}

function renderStrip(tabs: readonly RemoteStripTab[]) {
  return render(
    <RemoteTerminalTabStrip
      tabs={tabs}
      paneCount={tabs.length}
      locked={false}
      busyKey={null}
      onSelect={vi.fn()}
      createDisabled={false}
    />,
  );
}

describe("RemoteTerminalTabStrip", () => {
  afterEach(cleanup);

  it("shows waiting and done as distinct shapes with text instead of a ringed or outlined dot", () => {
    // Given: one waiting and one done tab
    renderStrip([tab("build", { activity: "waiting" }), tab("tests", { activity: "done" })]);

    // Then: waiting is a filled dot with text, done is a check glyph with text
    const waiting = screen.getByTestId("tab-waiting-indicator");
    const done = screen.getByTestId("tab-done-indicator");
    expect(waiting.innerHTML).not.toMatch(/ring-|border-/);
    expect(waiting).toHaveTextContent("Needs you");
    expect(done).toHaveTextContent("Done");
    expect(done.querySelector("svg")).not.toBeNull();
  });

  it("moves focus between tabs with arrow keys and keeps one tab in the tab order", () => {
    // Given: three tabs with the middle one active
    renderStrip([tab("a"), tab("b", { active: true }), tab("c")]);
    const tablist = screen.getByRole("tablist", { name: "Terminal tabs" });
    const [a, b, c] = within(tablist).getAllByRole("tab");
    expect([a, b, c].map((el) => el?.getAttribute("tabindex"))).toEqual(["-1", "0", "-1"]);
    expect(b).not.toHaveAttribute("aria-current");

    // When: ArrowRight from the active tab, then End, then ArrowRight wraps
    b?.focus();
    fireEvent.keyDown(tablist, { key: "ArrowRight" });
    expect(document.activeElement).toBe(c);
    fireEvent.keyDown(tablist, { key: "ArrowRight" });

    // Then: focus wraps to the first tab
    expect(document.activeElement).toBe(a);
  });

  it("hides the ordinal when no pane tab is active", () => {
    // Given: no active tab
    renderStrip([tab("a"), tab("b")]);

    // Then: no "? / N" placeholder is rendered
    expect(screen.queryByText(/\?\s*\/\s*2/)).toBeNull();
    expect(screen.queryByLabelText(/Terminal position/)).toBeNull();
  });
});

describe("stripTabs", () => {
  it("orders and names a session only the inventory knows by the shared layout", () => {
    // Given: two open panes and one running session no pane shows
    const inventory = {
      projects: [{
        machineId: null,
        worktrees: [{
          workspaceId: "ws",
          slug: null,
          entries: [
            { kind: "pane", tab: { id: "t1", label: "one", sessionId: "s1" } },
            { kind: "pane", tab: { id: "t2", label: "two", sessionId: "s2" } },
            { kind: "session", key: "k3", label: "Terminal", sessionId: "s3", activity: null, active: false,
              option: {}, selection: { workspaceId: "ws", worktreeSlug: null, sessionId: "s3" } },
          ],
        }],
      }],
      orphanPanes: [],
    } as unknown as Parameters<typeof stripTabs>[0];

    // When: the shared layout puts the unshown session first
    const tabs = stripTabs(inventory, null, {
      workspaceId: "ws",
      worktreeSlug: null,
      worktreeLabel: "main",
      activeMachineId: null,
      sharedPanes: [{ sessionId: "s3", label: "Build" }, { sessionId: "s2", label: "two" }, { sessionId: "s1", label: "one" }],
    });

    // Then: the strip follows that order and name
    expect(tabs.map((row) => [row.sessionId, row.label, row.ariaLabel])).toEqual(
      [["s3", "Build", "Build"], ["s2", "two", "two"], ["s1", "one", "one"]]);
  });

  const panes: RemoteTerminalTabInfo[] = [
    { id: "leaf-1", label: "maho code - ferryx", sessionId: "sess-1" },
    { id: "leaf-2", label: "Terminal", sessionId: "sess-2" },
  ];
  const context = { workspaceId: "ws", worktreeSlug: null, worktreeLabel: "main", activeMachineId: null };

  it("marks the pane showing the attached session active when the active tab is a session id", () => {
    // An account pick records the session id as the active tab; desktop panes carry their own ids.
    const tabs = stripTabs({ projects: [], orphanPanes: panes }, "sess-2", { ...context, activeSessionId: "sess-2" });
    expect(tabs.map((entry) => entry.active)).toEqual([false, true]);
  });

  it("still marks a pane active by its own id", () => {
    const tabs = stripTabs({ projects: [], orphanPanes: panes }, "leaf-1", context);
    expect(tabs.map((entry) => entry.active)).toEqual([true, false]);
  });

  it("shows the name a person gave a tab as it is, whatever its session calls itself", () => {
    const tabs = stripTabs({ projects: [], orphanPanes: panes }, null, {
      ...context,
      sharedPanes: [{ sessionId: "sess-1", label: "zsh", givenName: "main" }, { sessionId: "sess-2", label: "zsh", givenName: "~/logs" }],
    });
    expect(tabs.map((entry) => entry.label)).toEqual(["main", "~/logs"]);
  });

  it("names generic Terminal panes by their running agent and disambiguates duplicates", () => {
    const agentPanes: RemoteTerminalTabInfo[] = [
      { id: "leaf-1", label: "Terminal", agentType: "maho", sessionId: "s-1" },
      { id: "leaf-2", label: "Terminal", sessionId: "s-2" },
      { id: "leaf-3", label: "Terminal", agentType: "maho", sessionId: "s-3" },
    ];
    const tabs = stripTabs({ projects: [], orphanPanes: agentPanes }, "leaf-3", context);
    expect(tabs.map((entry) => entry.label)).toEqual(["Maho", "Terminal", "Maho (2)"]);
    expect(tabs[2]?.ariaLabel).toBe("Maho (2)");
  });

  it("keeps the names a pane brings along when no shared layout was read", () => {
    const orphanPanes: RemoteTerminalTabInfo[] = [
      { id: "leaf-1", label: "Terminal", tabLabel: "Build", sessionId: "s-1" },
      { id: "leaf-2", label: "~/logs", givenName: "~/logs", sessionId: "s-2" },
    ];
    expect(stripTabs({ projects: [], orphanPanes }, null, context).map((entry) => entry.label)).toEqual(["Build", "~/logs"]);
  });
});
